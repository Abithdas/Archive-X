"""A stronger face recogniser for identifying performers in a video's snapshots (ArcFace with the SCRFD detector, run through onnxruntime).

The default recogniser (SFace, 128 numbers per face) is good on clean photos but weak on what snapshots really are: small, soft, compressed faces compared
with a clean profile picture. On a public benchmark of 434 faces of 60 people, one clean picture per person against blurred low-resolution probes, SFace named
88.8 % right and this model 99.3 %. It is an optional download (about 190 MB, checked against fixed checksums); nothing changes until it is on this PC.

It is used for videos only. Photos keep their own groups and references (SFace), so no confirmed group is touched. Its faces and references live in their own
tables, 512 numbers each, and never meet the 128-number ones.

Licence: the InsightFace models are published for non-commercial research use.
"""
from __future__ import annotations

import hashlib
import json
import threading
from pathlib import Path
from typing import Any, Callable

from .. import config

DET_NAME, REC_NAME = "det_10g.onnx", "w600k_r50.onnx"
_BASE = "https://huggingface.co/public-data/insightface/resolve/main/models/buffalo_l/"
FILES = {
    DET_NAME: (_BASE + DET_NAME, "5838f7fe053675b1c7a08b633df49e7af5495cee0493c7dcf6697200b85b5b91", 16923827),
    REC_NAME: (_BASE + REC_NAME, "4c06341c33c2ca1f86781dab0e829f88ad5b64be9fba56e56bc9ebdefc619e43", 174383860),
}
DIM = 512
# Cosine thresholds measured on the benchmark above (clean picture against a degraded face): different people almost never reach 0.30, the same person
# usually does. A face votes for a performer from MIN_SCORE, by at least MARGIN over the runner-up.
FACE_MIN_SCORE = 0.32
FACE_MARGIN = 0.05
FACE_MIN_MEAN = 0.34
FACE_MIN_FRAMES = 3
REFERENCE_FLOOR = 0.25      # a performer's reference this unlike their others (cosine) is dropped: a provider gallery holds other people
MIN_FACE_PIXELS = 24
MODEL_LOCK = threading.Lock()

_ARC_TEMPLATE = [[38.2946, 51.6963], [73.5318, 51.5014], [56.0252, 71.7366], [41.5493, 92.3655], [70.7299, 92.2041]]


def models_dir() -> Path:
    from .photo_face_clustering import _cache_root
    return _cache_root() / "models"


def installed() -> bool:
    root = models_dir()
    return all((root / name).is_file() and (root / name).stat().st_size == size for name, (_u, _h, size) in FILES.items())


def _sha256(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()


def download(on_progress: Callable[[str], None] | None = None) -> None:
    """Fetch both model files once, each checked against its fixed SHA-256 (a file that does not match is not kept)."""
    from .photo_face_clustering import _download_checked
    root = models_dir()
    root.mkdir(parents=True, exist_ok=True)
    for name, (url, digest, size) in FILES.items():
        path = root / name
        if path.is_file() and path.stat().st_size == size and _sha256(path) == digest:
            continue
        if on_progress:
            on_progress(f"Downloading {name}")
        _download_checked(url, path, digest)


# ---------------------------------------------------------------- detector and recogniser ----------------------------------------------------------
class Detector:
    """SCRFD: faces with a score and five landmarks (eyes, nose, mouth corners)."""

    def __init__(self, path: Path, size: int = 640, threshold: float = 0.45, nms: float = 0.4):
        import onnxruntime as ort
        self.session = ort.InferenceSession(str(path), providers=["CPUExecutionProvider"])
        self.input = self.session.get_inputs()[0].name
        self.size, self.threshold, self.nms = size, threshold, nms

    def detect(self, bgr) -> list[dict[str, Any]]:
        import cv2
        import numpy as np
        h, w = bgr.shape[:2]
        scale = self.size / max(h, w)
        nh, nw = max(1, int(h * scale)), max(1, int(w * scale))
        canvas = np.zeros((self.size, self.size, 3), np.uint8)
        canvas[:nh, :nw] = cv2.resize(bgr, (nw, nh))
        blob = cv2.dnn.blobFromImage(canvas, 1 / 128.0, (self.size, self.size), (127.5, 127.5, 127.5), swapRB=True)
        with MODEL_LOCK:
            outs = self.session.run(None, {self.input: blob})
        scores, boxes, points = [], [], []
        for i, stride in enumerate((8, 16, 32)):
            sc = outs[i].reshape(-1)
            bb = outs[i + 3].reshape(-1, 4) * stride
            kp = outs[i + 6].reshape(-1, 10) * stride
            n = self.size // stride
            ys, xs = np.mgrid[:n, :n]
            centres = np.repeat(np.stack([xs, ys], -1).reshape(-1, 2).astype(np.float32) * stride, 2, axis=0)
            keep = sc >= self.threshold
            if not keep.any():
                continue
            c, b, k = centres[keep], bb[keep], kp[keep]
            boxes.append(np.stack([c[:, 0] - b[:, 0], c[:, 1] - b[:, 1], c[:, 0] + b[:, 2], c[:, 1] + b[:, 3]], 1))
            points.append(k.reshape(-1, 5, 2) + c[:, None, :])
            scores.append(sc[keep])
        if not scores:
            return []
        S, B, K = np.concatenate(scores), np.concatenate(boxes) / scale, np.concatenate(points) / scale
        keep = cv2.dnn.NMSBoxes([[float(a), float(b_), float(c_ - a), float(d - b_)] for a, b_, c_, d in B], S.tolist(), self.threshold, self.nms)
        return [{"box": B[i], "score": float(S[i]), "kps": K[i]} for i in np.array(keep).reshape(-1)]


class Recogniser:
    """ArcFace (ResNet-50, trained on WebFace600K): 512 numbers for a 112 x 112 aligned face, as the mean of the face and its mirror image."""

    def __init__(self, path: Path):
        import onnxruntime as ort
        self.session = ort.InferenceSession(str(path), providers=["CPUExecutionProvider"])
        self.input = self.session.get_inputs()[0].name

    @staticmethod
    def align(bgr, landmarks):
        import cv2
        import numpy as np
        matrix, _ = cv2.estimateAffinePartial2D(np.asarray(landmarks, dtype=np.float32), np.asarray(_ARC_TEMPLATE, dtype=np.float32), method=cv2.LMEDS)
        if matrix is None:
            return None
        return cv2.warpAffine(bgr, matrix, (112, 112), borderValue=0.0)

    def embed(self, aligned):
        import cv2
        import numpy as np

        def one(img):
            blob = cv2.dnn.blobFromImage(img, 1 / 127.5, (112, 112), (127.5, 127.5, 127.5), swapRB=True)
            with MODEL_LOCK:
                v = self.session.run(None, {self.input: blob})[0].reshape(-1).astype(np.float32)
            n = float(np.linalg.norm(v))
            return v / n if n and np.isfinite(n) else None
        first = one(aligned)
        if first is None:
            return None
        mirrored = one(cv2.flip(aligned, 1))
        if mirrored is None:
            return first
        mean = first + mirrored
        n = float(np.linalg.norm(mean))
        return mean / n if n and np.isfinite(n) else first


def make_reader() -> Callable[[str], list[dict]]:
    """image path -> faces as {bbox [x, y, w, h], embedding (512), confidence}. Raises when the models are not installed (it never downloads by itself)."""
    if not installed():
        raise RuntimeError("The ArcFace models are not installed yet")
    root = models_dir()
    detector, recogniser = Detector(root / DET_NAME), Recogniser(root / REC_NAME)

    def read(path: str) -> list[dict]:
        import cv2
        import numpy as np
        from PIL import Image, ImageOps
        with Image.open(path) as source:
            source = ImageOps.exif_transpose(source).convert("RGB")
            if max(source.size) > 3200:
                ratio = 3200 / max(source.size)
                source = source.resize((max(1, int(source.width * ratio)), max(1, int(source.height * ratio))))
            bgr = cv2.cvtColor(np.asarray(source), cv2.COLOR_RGB2BGR)
        out = []
        for face in sorted(detector.detect(bgr), key=lambda f: -float(f["score"]))[:30]:
            x1, y1, x2, y2 = (float(v) for v in face["box"])
            if min(x2 - x1, y2 - y1) < MIN_FACE_PIXELS:
                continue
            aligned = recogniser.align(bgr, face["kps"])
            vector = recogniser.embed(aligned) if aligned is not None else None
            if vector is None:
                continue
            out.append({"bbox": [round(x1, 2), round(y1, 2), round(x2 - x1, 2), round(y2 - y1, 2)], "embedding": vector.astype(float).tolist(),
                        "confidence": round(float(face["score"]), 4)})
        return out
    return read


# ---------------------------------------------------------------- references (512 numbers, their own tables) ----------------------------------------
def ensure_tables(db) -> None:
    with db.lock:
        db.conn.execute("""CREATE TABLE IF NOT EXISTS performer_arc_refs (
            performer_id INTEGER NOT NULL, key TEXT NOT NULL, source TEXT NOT NULL DEFAULT '', embedding_json TEXT NOT NULL,
            updated_at TEXT NOT NULL DEFAULT '', PRIMARY KEY (performer_id, key))""")
        db.conn.execute("""CREATE TABLE IF NOT EXISTS performer_arc_checked (
            performer_id INTEGER NOT NULL, key TEXT NOT NULL, PRIMARY KEY (performer_id, key))""")
        db.conn.execute("""CREATE TABLE IF NOT EXISTS video_arc_references (
            id INTEGER PRIMARY KEY AUTOINCREMENT, performer_id INTEGER NOT NULL, video_id INTEGER NOT NULL, embedding_json TEXT NOT NULL, created_at TEXT NOT NULL DEFAULT '')""")
        db.conn.commit()


def build_references(db, reader: Callable[[str], list[dict]], limit: int = 400) -> int:
    """Read the face in each performer picture kept on this PC (profile picture and gallery) that has not been read with this model yet.
    Returns how many pictures were read now; the rest follow on the next call."""
    import tempfile
    ensure_tables(db)
    with db.reading_unfiltered() as conn:
        done = {(int(r[0]), str(r[1])) for r in conn.execute("SELECT performer_id,key FROM performer_arc_checked").fetchall()}
        profile = conn.execute("SELECT performer_id,url,length(data) AS n FROM performer_image_cache WHERE data IS NOT NULL").fetchall()
        gallery = conn.execute("SELECT performer_id,id,file_path,url_hash FROM performer_gallery WHERE status='ACTIVE' AND COALESCE(file_path,'')<>''").fetchall()
    todo: list[tuple[int, str, str, Any]] = []
    for r in profile:
        key = "p:" + hashlib.sha1(f"{r['url']}|{r['n']}".encode("utf-8", "ignore")).hexdigest()
        if (int(r["performer_id"]), key) not in done:
            todo.append((int(r["performer_id"]), key, "profile", None))
    for r in gallery:
        key = "g:" + str(r["url_hash"] or r["id"])
        if (int(r["performer_id"]), key) not in done and Path(str(r["file_path"])).is_file():
            todo.append((int(r["performer_id"]), key, "gallery", str(r["file_path"])))
    read = 0
    for pid, key, source, path in todo[:max(1, int(limit))]:
        vector = None
        try:
            if source == "profile":
                with db.reading_unfiltered() as conn:
                    row = conn.execute("SELECT data FROM performer_image_cache WHERE performer_id=?", (pid,)).fetchone()
                if row and row[0]:
                    with tempfile.NamedTemporaryFile(suffix=".img", delete=False) as handle:
                        handle.write(bytes(row[0]))
                        path = handle.name
                    try:
                        faces = reader(path)
                    finally:
                        Path(path).unlink(missing_ok=True)
                else:
                    faces = []
            else:
                faces = reader(path)
            if faces:
                from .performer_gallery import pick_reference_face
                _count, vector = pick_reference_face(faces)      # a picture of two people (no clear largest face) teaches nothing
        except Exception:
            vector = None
        with db.lock:
            if vector:
                db.conn.execute("INSERT OR REPLACE INTO performer_arc_refs(performer_id,key,source,embedding_json,updated_at) VALUES (?,?,?,?,?)",
                                (pid, key, source, json.dumps(list(vector)), config.now_iso()))
            db.conn.execute("INSERT OR IGNORE INTO performer_arc_checked(performer_id,key) VALUES (?,?)", (pid, key))
            db.conn.commit()
        read += 1
    return read


def references(db):
    """(performer ids, matrix of unit vectors) of every ArcFace reference: pictures read above and faces confirmed from snapshots."""
    import numpy as np
    ensure_tables(db)
    with db.reading_unfiltered() as conn:
        rows = [(int(r[0]), r[1]) for r in conn.execute("SELECT performer_id,embedding_json FROM performer_arc_refs").fetchall()]
        rows += [(int(r[0]), r[1]) for r in conn.execute("SELECT performer_id,embedding_json FROM video_arc_references").fetchall()]
    ids, vecs = [], []
    for pid, text in rows:
        try:
            v = np.asarray(json.loads(text), dtype=np.float32)
        except Exception:
            continue
        n = float(np.linalg.norm(v))
        if v.shape == (DIM,) and n and np.isfinite(n):
            ids.append(pid)
            vecs.append(v / n)
    if not vecs:
        return ids, None
    from .performer_gallery import clean_references
    return clean_references(ids, np.stack(vecs), floor=REFERENCE_FLOOR)


def keep_confirmed(db, performer_id: int, video_id: int, embeddings: list[list[float]]) -> int:
    """Faces that were confirmed as a performer become references for the next video."""
    ensure_tables(db)
    kept = 0
    with db.lock:
        for emb in embeddings:
            if isinstance(emb, list) and len(emb) == DIM:
                db.conn.execute("INSERT INTO video_arc_references(performer_id,video_id,embedding_json,created_at) VALUES (?,?,?,?)",
                                (int(performer_id), int(video_id), json.dumps(emb), config.now_iso()))
                kept += 1
        db.conn.commit()
    return kept
