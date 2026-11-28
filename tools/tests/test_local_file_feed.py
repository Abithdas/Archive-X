"""The player feed sends a local video in plain chunks with byte ranges, whatever its size (aiohttp's FileResponse failed on a 4.9 GB file on Windows: ffmpeg got "Stream ends prematurely at 0")."""
import asyncio

import pytest
from aiohttp import web
from aiohttp.test_utils import TestClient, TestServer

from telegram_archive.playback import stream_server as ss


@pytest.mark.parametrize("header,size,want", [
    (None, 100, None), ("", 100, None), ("items=0-5", 100, None),
    ("bytes=0-", 100, (0, 99)), ("bytes=10-19", 100, (10, 19)), ("bytes=90-500", 100, (90, 99)), ("bytes=-5", 100, (95, 99)), ("bytes=-500", 100, (0, 99)),
    ("bytes=100-", 100, "bad"), ("bytes=20-10", 100, "bad"), ("bytes=-0", 100, "bad"), ("bytes=0-1,5-9", 100, (0, 1)),
])
def test_ranges_are_read_like_http_says(header, size, want):
    assert ss.parse_byte_range(header, size) == want


def _run(path, requests):
    async def go():
        app = web.Application()

        async def handle(request):
            return await ss.serve_file_ranges(web, request, str(path), "video/x-matroska")
        app.router.add_route("GET", "/v", handle)
        app.router.add_route("HEAD", "/v", handle)
        async with TestClient(TestServer(app)) as c:
            out = []
            for method, headers in requests:
                r = await c.request(method, "/v", headers=headers)
                out.append((r.status, dict(r.headers), await r.read()))
            return out
    return asyncio.run(go())


def test_whole_file_a_range_a_tail_and_head(tmp_path):
    f = tmp_path / "a.mkv"
    data = bytes(range(256)) * 40
    f.write_bytes(data)
    whole, part, tail, head, bad = _run(f, [("GET", {}), ("GET", {"Range": "bytes=100-299"}), ("GET", {"Range": "bytes=-50"}), ("HEAD", {}), ("GET", {"Range": f"bytes={len(data)}-"})])
    assert whole[0] == 200 and whole[2] == data and whole[1]["Accept-Ranges"] == "bytes"
    assert part[0] == 206 and part[2] == data[100:300] and part[1]["Content-Range"] == f"bytes 100-299/{len(data)}"
    assert tail[0] == 206 and tail[2] == data[-50:]
    assert head[0] == 200 and head[2] == b"" and head[1]["Content-Length"] == str(len(data))
    assert bad[0] == 416 and bad[1]["Content-Range"] == f"bytes */{len(data)}"


def test_a_file_over_four_gigabytes_is_read_from_its_end(tmp_path):
    f = tmp_path / "big.mkv"
    size = 4_934_894_893                                    # the size in the failing log
    with open(f, "wb") as fh:
        fh.truncate(size)
        fh.seek(size - 5)
        fh.write(b"END!!")
    first, tail = _run(f, [("GET", {"Range": "bytes=0-9"}), ("GET", {"Range": f"bytes={size - 5}-"})])
    assert first[0] == 206 and first[1]["Content-Range"] == f"bytes 0-9/{size}" and first[2] == b"\0" * 10
    assert tail[0] == 206 and tail[2] == b"END!!" and tail[1]["Content-Range"] == f"bytes {size - 5}-{size - 1}/{size}"
