"""Record the local uploader's commit of a verified delivery (`engines/uploader.py`, `_commit_verified_local_delivery`) for
`ax_telegram::uploader::commit_verified_local_delivery`.

Each case commits one verified post against a small database (the staged video of `gen_uploader_prepare_vectors.py`, a Library row
of the post) and the fake Telegram. The stores the commit writes through (the thumbnail cache, the split group, the ledger, the
identity carried, the playback assets, the registry, the caption sync) and the job's log and activity are recorded in order as
events; the Library's and the channel list's rows are recorded after it, with Telegram's calls and the result.

`crates/ax-telegram/tests/uploader_commit.rs` replays them.

    python tools/parity/gen_uploader_commit_vectors.py            # rewrite the cases
    python tools/parity/gen_uploader_commit_vectors.py --check    # fail when they are out of date (CI)
"""
from __future__ import annotations

import asyncio
import contextlib
import json
import os
import sys
import tempfile
from pathlib import Path
from types import SimpleNamespace

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))
sys.path.insert(0, str(ROOT / "tools" / "tests"))
sys.path.insert(0, str(ROOT / "tools" / "parity"))

OUT = ROOT / "crates" / "ax-telegram" / "tests" / "uploader_commit_cases.json"

from fake_telegram import FakeTelegram  # noqa: E402
from gen_uploader_prepare_vectors import OSHASH, checks, norm, world  # noqa: E402

from telegram_archive.core import split_files, telegram_registry  # noqa: E402
from telegram_archive.engines import caption_sync, delivery_ledger, local_upload_bridge, thumbnail_cache  # noqa: E402
from telegram_archive.engines import delivery_pipeline as dp  # noqa: E402
from telegram_archive.engines import uploader as u  # noqa: E402

DST = -1001000000010
MTIME_NS = 1_700_000_000_123_456_700
META = {"duration": 30.0, "width": 1920, "height": 1080, "fps": 25.0, "bitrate": 4000000, "video_codec": "h264", "audio_codec": "aac",
        "video_phash": "ab12"}
WORLD = {"channels": [{"id": DST, "title": "Library", "messages": [
    {"id": 40, "text": "", "document": {"id": 9040, "name": "Clip One.mp4", "mime": "video/mp4", "size": 5000,
                                        "video": {"w": 1280, "h": 720, "duration": 61.5}}},
    {"id": 41, "text": "", "document": {"id": 9041, "name": "Clip One.jpg", "mime": "image/jpeg", "size": 300}},
    {"id": 42, "text": "", "document": {"id": 9042, "name": "notes.pdf", "mime": "application/pdf", "size": 700}},
]}]}
SPLIT = {"group_id": "g1", "logical_filename": "Clip One.mp4", "total_size": 900, "mime_type": "video/mp4",
         "parts": [{"part_index": 1, "message_id": 40, "size": 600}, {"part_index": 2, "message_id": 42, "size": 300}]}

CASES = [
    {"label": "committed"},
    {"label": "the source gone", "file": None},
    {"label": "the source empty", "file": 0},
    {"label": "the staging id only in the manifest", "prepared_media_id": 0, "oshash": "", "manifest": {"media_id": 7}},
    {"label": "the staging id from the hash, its message id given", "prepared_media_id": 0, "source_message_id": 99},
    {"label": "a probe naming both codecs", "meta": {**META, "codec": "avc1", "phash": "cd34"}},
    {"label": "a video id of 0", "video_id": 0},
    {"label": "the staging id from the manifest", "prepared_media_id": 0, "manifest": {"media_id": 7}},
    {"label": "the staging id from the hash", "prepared_media_id": 0, "oshash": f"  {OSHASH.upper()} "},
    {"label": "the hash from the manifest", "prepared_media_id": 0, "oshash": "", "manifest": {"oshash": OSHASH}},
    {"label": "no staging record", "prepared_media_id": 0, "oshash": "unknown-oshash"},
    {"label": "the message id given", "source_message_id": 99},
    {"label": "the message id from the manifest", "source_message_id": 0, "row_message": None, "manifest": {"media_message_id": 55}},
    {"label": "changed since it was prepared", "manifest": {"metadata_signature": {"size": 6, "mtime_ns": MTIME_NS}}},
    {"label": "touched since it was prepared", "manifest": {"metadata_signature": {"size": 5, "mtime_ns": MTIME_NS + 100}}},
    {"label": "unchanged since it was prepared", "manifest": {"metadata_signature": {"size": 5, "mtime_ns": MTIME_NS}}},
    {"label": "a size that does not read", "manifest": {"metadata_signature": {"size": "five"}}},
    {"label": "an empty signature", "manifest": {"metadata_signature": {}}},
    {"label": "the manifest from the saved state", "manifest": None, "state": {"file_manifest": {"{src}": {"caption": "From state", "media_id": 7}}},
     "caption": ""},
    {"label": "no saved state", "manifest": None, "state": {}, "caption": ""},
    {"label": "the probe from the manifest", "meta": {}, "manifest": {"probe": {"duration": 12.5, "width": 640, "height": 360}}},
    {"label": "the probe completed from Telegram", "meta": {"video_codec": "hevc"}},
    {"label": "the probe from a message without video", "meta": {}, "video_id": 42},
    {"label": "no message found", "meta": {}, "video_id": 77},
    {"label": "the given message used", "given_message": 40},
    {"label": "another message given", "given_message": 42},
    {"label": "the representative made", "representative": None},
    {"label": "the representative empty", "representative": "empty"},
    {"label": "the caption from the manifest", "caption": "  ", "manifest": {"caption": " <i>From manifest</i> "}},
    {"label": "the caption built", "caption": ""},
    {"label": "a split delivery", "split": SPLIT},
    {"label": "a split without parts", "split": {**SPLIT, "parts": []}},
    {"label": "a split without names", "split": {"group_id": "g2", "parts": [{"part_index": 1, "message_id": 40, "size": 600}]}},
    {"label": "the ledger failing", "fail": ["record_verified_delivery"]},
    {"label": "the identity not carried", "fail": ["carry_identity"]},
    {"label": "the playback assets failing", "fail": ["register_playback_assets"]},
    {"label": "the registry failing", "fail": ["register_known_message"]},
    {"label": "the high-water mark failing", "fail": ["advance_high_water"]},
    {"label": "the caption sync needing a retry", "caption_sync": {"status": "failed", "ok": False, "detail": "x" * 600}},
    {"label": "the caption sync without detail", "caption_sync": {"status": "failed", "ok": False}},
    {"label": "no Library video", "ledger": {}},
    {"label": "a Library id as text", "ledger": {"library_media_id": "77"}},
    {"label": "the converted copy delivered", "upload": 9, "video_id": 77},
    {"label": "a converted copy gone", "upload": None, "video_id": 77},
    {"label": "not ready to register", "quality": {"ready": False}},
    {"label": "a destination named by its username", "title": None, "username": "lib"},
    {"label": "a destination without a name", "title": None, "username": None},
    {"label": "a split finalized failing", "split": SPLIT, "fail": ["finalize_split_group"]},
]


def failing(case: dict, name: str):
    if name in case.get("fail", []):
        raise RuntimeError(f"{name} failed")


async def run_case(case: dict, folder: Path) -> dict:
    db, source = world(folder, case)
    db.conn.execute("ALTER TABLE media ADD COLUMN oshash TEXT")
    db.conn.execute("ALTER TABLE media ADD COLUMN identity_key TEXT")
    db.conn.execute("UPDATE media SET oshash=?, identity_key=? WHERE id=7", (OSHASH, "os-" + OSHASH))
    if "row_message" in case:
        db.conn.execute("UPDATE media SET source_message_id=? WHERE id=7", (case["row_message"],))
    db.conn.execute("INSERT INTO media(id,source_channel,source_message_id,filename,size) VALUES(8,?,40,'Clip One.ts',5000)", (str(DST),))
    db.conn.execute("CREATE TABLE channels(telegram_id TEXT PRIMARY KEY, title TEXT, username TEXT, updated_at TEXT)")
    if source.exists():
        os.utime(source, ns=(MTIME_NS, MTIME_NS))
    events: list = []
    db.log = lambda message, level="INFO", **_k: events.append(["log", [message, level]])
    fake = FakeTelegram(WORLD)
    probe = FakeTelegram(WORLD)
    representative = folder / "rep.jpg"
    if case.get("representative", "rep") is None:
        representative = None
    elif case.get("representative") == "empty":
        representative = folder / "empty.jpg"
        representative.write_bytes(b"")
    upload = None
    if "upload" in case:
        upload = folder / "Clip One_upload.mp4"
        if case["upload"] is not None:
            upload.write_bytes(b"u" * case["upload"])
    state = json.loads(json.dumps(case.get("state", {})).replace("{src}", str(source).replace("\\", "\\\\")))
    ctx = SimpleNamespace(
        db=db, telegram=SimpleNamespace(client=fake), load_state=lambda default=None: state,
        activity=lambda message, **kw: events.append(["activity", {"message": message, **kw}]),
    )

    async def prepare(db_, path, *, source_oshash=None, video_meta=None, ctx=None):
        events.append(["prepare_assets", [str(path), source_oshash, video_meta]])
        made = folder / "made.jpg"
        made.write_bytes(b"made still")
        return made, folder / "made-sheet.jpg"

    async def caption(db_, video, meta, *, oshash_value=None, media_id=None):
        events.append(["build_caption", [str(video), meta, oshash_value, media_id]])
        return "<i>Built</i>"

    def store_thumb(db_, channel, video_id, thumb_id, mime, w, h, image, kind):
        events.append(["store_thumb", [channel, video_id, thumb_id, image.decode()]])

    def store_split_group(db_, **kw):
        events.append(["store_split_group", kw])

    def finalize(db_, group_id, status=""):
        failing(case, "finalize_split_group")
        events.append(["finalize_split_group", [group_id, status]])

    def ledger(db_, **kw):
        failing(case, "record_verified_delivery")
        events.append(["record_verified_delivery", {**kw, "file_path": str(kw["file_path"])}])
        return dict(case.get("ledger", {"library_media_id": 77}))

    def carry(db_, path, media_id):
        failing(case, "carry_identity")
        events.append(["carry_identity", [str(path), media_id]])

    async def register(db_, client, destination, channel, video_id, *, source_channel, source_message_id, file_path, original_oshash,
                       video_meta, destination_message=None):
        failing(case, "register_playback_assets")
        events.append(["register_playback_assets", [{
            "destination_channel": channel, "video_id": video_id, "source_channel": source_channel, "source_message_id": source_message_id,
            "file_path": str(file_path), "original_oshash": original_oshash, "video_meta": video_meta},
            getattr(destination_message, "id", None)]])

    def known(db_, *, channel_id, message_id, record, media_id=None, thumbnail_message_id=None):
        failing(case, "register_known_message")
        events.append(["register_known_message", [channel_id, message_id, record, media_id, thumbnail_message_id]])

    def prepared(db_, *, channel_id, message_id, prepared, oshash="", phash=""):
        events.append(["mark_prepared", [channel_id, message_id, prepared, oshash, phash]])

    def high_water(db_, channel_id, message_id, status=""):
        failing(case, "advance_high_water")
        events.append(["advance_high_water", [channel_id, message_id, status]])

    async def sync(db_, telegram, media_id):
        events.append(["sync_caption", media_id])
        return dict(case.get("caption_sync", {"status": "synced", "ok": True}))

    patches = [(dp, "prepare_local_delivery_assets", prepare), (u, "build_local_upload_caption", caption),
               (thumbnail_cache, "_store_thumb_sync", store_thumb), (split_files, "store_split_group", store_split_group),
               (split_files, "finalize_split_group", finalize), (delivery_ledger, "record_verified_delivery", ledger),
               (local_upload_bridge, "carry_identity", carry), (dp, "register_verified_playback_assets", register),
               (telegram_registry, "register_known_message", known), (telegram_registry, "mark_prepared", prepared),
               (telegram_registry, "advance_channel_high_water", high_water), (caption_sync, "sync_verified_delivery_caption", sync)]
    saved = [(m, n, getattr(m, n)) for m, n, _ in patches]
    for m, n, f in patches:
        setattr(m, n, f)
    given = None
    if case.get("given_message"):
        given = await probe.get_messages(SimpleNamespace(_archive_x_peer=DST), ids=case["given_message"])
    destination = SimpleNamespace(id=1000000010, title=case.get("title", "Library"), username=case.get("username"), _archive_x_peer=DST)
    with checks(case, events):
        try:
            got = await u._commit_verified_local_delivery(
                ctx, destination=destination, destination_channel=str(DST), source_path=source, upload_path=upload,
                prepared_media_id=case.get("prepared_media_id", 7), source_message_id=case.get("source_message_id", 0),
                source_oshash=case.get("oshash", OSHASH), video_id=case.get("video_id", 40), thumb_id=41,
                video_meta=dict(case.get("meta", META)), caption=case.get("caption", "<b>Clip</b>"),
                manifest_entry=case.get("manifest"), representative_path=representative, destination_message=given,
                split_delivery=case.get("split"))
            result = {"ok": got}
        except Exception as exc:  # noqa: BLE001 - the error is what is recorded
            result = {"error": type(exc).__name__, "text": str(exc)}
        finally:
            for m, n, f in saved:
                setattr(m, n, f)
    media = [list(r) for r in db.conn.execute("SELECT id,filename FROM media ORDER BY id")]
    channels = [list(r) for r in db.conn.execute("SELECT telegram_id,title,username FROM channels")]
    return norm({**case, "result": result, "events": events, "media": media, "channels": channels, "calls": dict(sorted(fake.calls.items())),
                 "state": state}, folder)


async def record() -> dict:
    out = {"world": WORLD, "commits": []}
    for case in CASES:
        with tempfile.TemporaryDirectory() as tmp:
            out["commits"].append(await run_case(case, Path(tmp)))
    return out


def main() -> int:
    text = json.dumps(asyncio.run(record()), sort_keys=True, indent=1, ensure_ascii=False) + "\n"
    if "--check" in sys.argv:
        if not OUT.exists() or OUT.read_text(encoding="utf-8") != text:
            print(f"{OUT.relative_to(ROOT)} is out of date: run python {Path(__file__).relative_to(ROOT)}")
            return 1
        print("up to date")
        return 0
    OUT.write_text(text, encoding="utf-8")
    print(f"wrote {OUT}")
    return 0


if __name__ == "__main__":
    with contextlib.suppress(KeyboardInterrupt):
        sys.exit(main())
