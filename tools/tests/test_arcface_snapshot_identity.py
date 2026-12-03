"""The stronger face recogniser for video snapshots: 512 numbers, its own references and thresholds, and nothing of the photo faces touched."""
import json

import numpy as np

from test_snapshot_identity import (Faces, make_video, performer, private_db, vec, _frames_folder)  # noqa: F401  (the fixture applies to these tests too)
from telegram_archive.engines import arcface
from telegram_archive.engines import snapshot_identity as si


def avec(seed, base=None, noise=0.0):
    rng = np.random.default_rng(seed)
    v = rng.normal(size=arcface.DIM).astype(np.float32) if base is None else base + rng.normal(size=arcface.DIM).astype(np.float32) * noise
    return (v / np.linalg.norm(v)).astype(np.float32)


class ArcFaces(Faces):
    arcface = True
    reader = None


def add_arc_reference(db, pid, v, key="p:1"):
    arcface.ensure_tables(db)
    with db.lock:
        db.conn.execute("INSERT OR REPLACE INTO performer_arc_refs(performer_id,key,source,embedding_json,updated_at) VALUES (?,?,'profile',?,'t')", (pid, key, json.dumps(v.tolist())))
        db.conn.commit()


def test_without_the_models_the_standard_recogniser_is_used(tmp_path, monkeypatch):
    db = private_db(tmp_path)
    monkeypatch.setattr(arcface, "installed", lambda: False)
    assert si.use_arcface(db) is False


def test_the_setting_keeps_the_older_recogniser(tmp_path, monkeypatch):
    db = private_db(tmp_path)
    monkeypatch.setattr(arcface, "installed", lambda: True)
    assert si.use_arcface(db) is True
    db.set_setting("face_model", "sface")
    assert si.use_arcface(db) is False


def test_a_performer_is_suggested_from_512_number_faces(tmp_path):
    db = private_db(tmp_path)
    p, other = performer(db, "Arc Match"), performer(db, "Arc Other")
    ref = avec(1)
    add_arc_reference(db, p, ref)
    add_arc_reference(db, other, avec(2))
    vid = make_video(db, tmp_path, 300)
    extract = ArcFaces(lambda path: [avec(int(path[-6:-4]), ref, 0.02)] if int(path[-6:-4]) % 3 == 0 else [])
    si.identify_video(db, vid, extract=extract)
    sug = si.suggestions(db, vid)
    assert [(s["kind"], s["id"]) for s in sug] == [("performer", p)]


def test_the_128_number_references_are_not_used_by_the_new_recogniser(tmp_path):
    db = private_db(tmp_path)
    p = performer(db, "Old Reference")
    with db.lock:
        db.conn.execute("INSERT OR REPLACE INTO performer_face_embeddings(performer_id,image_key,embedding_json,updated_at) VALUES (?,?,?,'t')", (p, "k", json.dumps(vec(5).tolist())))
        db.conn.commit()
    ids, matrix = si._references(db, ArcFaces(lambda path: []))
    assert not ids and matrix is None


def test_a_confirmed_face_becomes_a_512_number_reference_and_leaves_the_old_table_alone(tmp_path):
    db = private_db(tmp_path)
    p = performer(db, "Arc Learner")
    ref = avec(21)
    add_arc_reference(db, p, ref)
    vid = make_video(db, tmp_path, 310)
    si.identify_video(db, vid, extract=ArcFaces(lambda path: [avec(int(path[-6:-4]), ref, 0.02)]))
    assert len(si.suggestions(db, vid)) == 1
    assert si.settle(db, vid, [p], None)["face_references_added"] == si.FACE_KEEP
    ids, matrix = arcface.references(db)
    assert ids.count(p) == 1 + si.FACE_KEEP and matrix.shape == (len(ids), arcface.DIM)
    with db.lock:
        assert db.conn.execute("SELECT COUNT(*) FROM video_face_references").fetchone()[0] == 0


def test_a_video_looked_at_with_the_old_model_is_looked_at_again_with_the_new_one(tmp_path):
    db = private_db(tmp_path)
    p = performer(db, "Relook")
    ref = avec(31)
    add_arc_reference(db, p, ref)
    vid = make_video(db, tmp_path, 320)
    si.identify_video(db, vid, extract=Faces(lambda path: []), refs=([p], vec(1)[None, :]))      # looked at with the old model
    old = si.unresolved_videos(db, 50, face_refs=len([p]), studio_marks=0)
    new = si.unresolved_videos(db, 50, face_refs=len([p]) + 1_000_000, studio_marks=0)
    assert vid not in old and vid in new
