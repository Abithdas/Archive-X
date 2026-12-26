"""Record the thumbnail engine's range bridge (`media_manager/mm_thumbnail_engine.py`: `RangeHandler`, `start_temp_http_server`) for
`ax_telegram::range_bridge`.

Each case starts Python's real server over a stand-in source (its size, type, chunk size, bytes and faults), sends one raw request
over a socket and records the whole response, with the `Server` and `Date` headers' values replaced (they name Python's version and
the time), and the lines the handler printed.

A request line that is broken (a bad or 2.x version, one word or four with a bad version, `HEAD` without a version, a line over 64 KiB)
and HTTP/0.9's headers are answered differently by Python 3.12 and by 3.13, which fixed them (an error with its status line and headers,
and no headers read from an HTTP/0.9 request); these cases are left out, and `range_bridge_py313.json` keeps 3.13's answers to them,
which Rust follows. 3.12 also calls 416 by its older name, written here as 3.13 does.

`crates/ax-telegram/tests/range_bridge.rs` replays them.

    python tools/parity/gen_range_bridge_vectors.py            # rewrite the cases
    python tools/parity/gen_range_bridge_vectors.py --check    # fail when they are out of date (CI)
"""
from __future__ import annotations

import builtins
import json
import re
import socket
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))

OUT = ROOT / "crates" / "ax-telegram" / "tests" / "range_bridge_cases.json"

from telegram_archive.media_manager import telegram_media_manager as t  # noqa: E402

DATA = bytes((i * 7 + 3) % 256 for i in range(5000))


class Source:
    def __init__(self, spec: dict):
        self.size = spec.get("size", len(DATA))
        self.mime = spec.get("mime", "video/mp4")
        self.CHUNK = spec.get("chunk", 1024)
        self.spec = spec
        self.calls = []

    def get_range_sync(self, start, length):
        self.calls.append(["range", start, length])
        fault = self.spec.get("range_fault")
        if fault == "empty":
            return b""
        if fault:
            raise _exc(fault)
        short = self.spec.get("short")
        data = DATA[start:start + length]
        return data[:short] if short else data

    def _get_chunk_sync(self, idx):
        self.calls.append(["chunk", idx])
        fault = self.spec.get("chunk_fault")
        if fault and fault[0] == idx:
            if fault[1] == "empty":
                return b""
            raise _exc(fault[1])
        return DATA[idx * self.CHUNK:(idx + 1) * self.CHUNK]


def _exc(spec: str) -> Exception:
    name, _, text = spec.partition(":")
    cls = getattr(builtins, name)
    return cls(text)


GET = b"GET /video HTTP/1.1\r\nHost: 127.0.0.1\r\n"


def req(extra: bytes = b"", line: bytes = GET) -> bytes:
    return line + extra + b"\r\n"


CASES = [
    ("head", {}, b"HEAD /video HTTP/1.1\r\n\r\n"),
    ("head, empty video", {"size": 0}, b"HEAD /video HTTP/1.1\r\n\r\n"),
    ("get, empty video", {"size": 0}, req()),
    ("get, negative size", {"size": -1}, req()),
    ("get without range", {}, req()),
    ("get without range, small limit", {"max_response": 1500}, req()),
    ("get without range, limit under 1024", {"max_response": 10}, req()),
    ("get without range, limit 0", {"max_response": 0}, req()),
    ("get without range, range fails", {"range_fault": "ValueError:bad"}, req()),
    ("get without range, range empty", {"range_fault": "empty"}, req()),
    ("range 0-99", {}, req(b"Range: bytes=0-99\r\n")),
    ("range open end", {}, req(b"Range: bytes=4990-\r\n")),
    ("range past end", {}, req(b"Range: bytes=5000-\r\n")),
    ("range end before start", {}, req(b"Range: bytes=10-5\r\n")),
    ("range end past size", {}, req(b"Range: bytes=4000-999999\r\n")),
    ("range huge start", {}, req(b"Range: bytes=99999999999999999999999999-\r\n")),
    ("range huge end", {}, req(b"Range: bytes=100-99999999999999999999999999\r\n")),
    ("range limited", {"max_response": 1024}, req(b"Range: bytes=100-4000\r\n")),
    ("range one byte", {}, req(b"Range: bytes=4999-4999\r\n")),
    ("range short read", {"short": 10}, req(b"Range: bytes=0-99\r\n")),
    ("range fails", {"range_fault": "ConnectionResetError:gone"}, req(b"Range: bytes=0-99\r\n")),
    ("range fails, runtime", {"range_fault": "RuntimeError:<b>&"}, req(b"Range: bytes=7-\r\n")),
    ("range empty", {"range_fault": "empty"}, req(b"Range: bytes=7-20\r\n")),
    ("range malformed", {}, req(b"Range: bytes=a-\r\n")),
    ("range suffix", {}, req(b"Range: bytes=-500\r\n")),
    ("range two parts", {}, req(b"Range: bytes=0-1,5-6\r\n")),
    ("range in other unit", {}, req(b"Range: items=0-1\r\n")),
    ("range spaced", {}, req(b"Range:    bytes=3-9   \r\n")),
    ("range lower case header", {}, req(b"range: bytes=3-9\r\n")),
    ("range twice", {}, req(b"Range: bytes=3-9\r\nRange: bytes=0-1\r\n")),
    ("range empty value", {}, req(b"Range:\r\n")),
    ("range folded", {}, req(b"Range: bytes=3-\r\n 9\r\n")),
    ("range after a broken header", {}, req(b"Broken header\r\nRange: bytes=3-9\r\n")),
    ("range with a tab", {}, req(b"Range:\tbytes=3-9\r\n")),
    ("range folded with a tab", {}, req(b"Range: bytes=3-\r\n\t9\r\n")),
    ("range after a header with a space in its name", {}, req(b"X Y: 1\r\nRange: bytes=3-9\r\n")),
    ("headers end at a bare newline", {}, b"GET /video HTTP/1.1\nRange: bytes=1-2\n\n" + b"X: 1\n" * 101),
    ("range fails past the end", {"range_fault": "ValueError:bad"}, req(b"Range: bytes=5-99999\r\n")),
    ("method with markup", {}, b"<a&b> /video HTTP/1.1\r\n\r\n"),
    ("range with bare newlines", {}, b"GET /video HTTP/1.0\nRange: bytes=1-2\n\n"),
    ("range, other type", {"mime": "video/x-matroska"}, req(b"Range: bytes=0-3\r\n")),
    ("stream", {}, req(line=b"GET /video/stream HTTP/1.1\r\n")),
    ("stream, trailing slash", {}, req(line=b"GET /video/stream/ HTTP/1.1\r\n")),
    ("stream with a query", {}, req(line=b"GET /video/stream?x=1 HTTP/1.1\r\n")),
    ("stream, chunk empty", {"chunk_fault": [2, "empty"]}, req(line=b"GET /stream HTTP/1.1\r\n")),
    ("stream, chunk fails", {"chunk_fault": [1, "ValueError:broken chunk"]}, req(line=b"GET /stream HTTP/1.1\r\n")),
    ("stream, chunk os error", {"chunk_fault": [1, "OSError:disk"]}, req(line=b"GET /stream HTTP/1.1\r\n")),
    ("stream, uneven chunks", {"chunk": 3000}, req(line=b"GET /stream HTTP/1.1\r\n")),
    ("stream with a range", {}, req(b"Range: bytes=0-9\r\n", line=b"GET /stream HTTP/1.1\r\n")),
    ("double slash path", {}, req(line=b"GET //x//stream HTTP/1.1\r\n")),
    ("post", {}, b"POST /video HTTP/1.1\r\n\r\n"),
    ("lower case get", {}, b"get /video HTTP/1.1\r\n\r\n"),
    ("four words", {}, b"GET /a b HTTP/1.1\r\n\r\n"),
    ("version 1.0", {}, b"GET /video HTTP/1.0\r\nRange: bytes=0-4\r\n\r\n"),
    ("version 0.9 get", {}, b"GET /video\r\n\r\n"),
    ("empty request", {}, b""),
    ("blank line", {}, b"\r\n"),
    ("latin-1 path", {}, "GET /vid\u00e9o\u00a0x HTTP/1.1\r\n\r\n".encode("latin-1")),
    ("odd whitespace splits", {}, b"GET\x1c/video\x1fHTTP/1.1\r\n\r\n"),
    ("too many headers", {}, req(b"".join(b"X-%d: 1\r\n" % i for i in range(101)))),
    ("a hundred headers", {}, req(b"".join(b"X-%d: 1\r\n" % i for i in range(98)) + b"Range: bytes=0-0\r\n")),
    ("as many headers as allowed", {}, req(b"".join(b"X-%d: 1\r\n" % i for i in range(97)) + b"Range: bytes=0-0\r\n")),
    ("too many headers, head", {}, b"HEAD /video HTTP/1.1\r\n" + b"".join(b"X-%d: 1\r\n" % i for i in range(101)) + b"\r\n"),
    ("header line too long", {}, GET + b"X-Long: " + b"a" * 65529),
]


def run(spec: dict, payload: bytes) -> dict:
    source = Source(spec)
    printed = []
    keep = builtins.print
    builtins.print = lambda *a, **k: printed.append(" ".join(str(x) for x in a))
    server, thread, url = t.start_temp_http_server(source, max_response=spec.get("max_response"))
    try:
        port = server.server_address[1]
        with socket.create_connection(("127.0.0.1", port), timeout=10) as sock:
            sock.sendall(payload)
            sock.shutdown(socket.SHUT_WR)
            chunks = []
            while True:
                part = sock.recv(65536)
                if not part:
                    break
                chunks.append(part)
        response = b"".join(chunks)
    finally:
        server.shutdown()
        server.server_close()
        thread.join(timeout=2)
        builtins.print = keep
    response = re.sub(rb"\r\nServer: [^\r]*", b"\r\nServer: <server>", response, count=1)
    response = re.sub(rb"\r\nDate: [^\r]*", b"\r\nDate: <date>", response, count=1)
    # Python 3.12 still calls 416 by its older name
    response = response.replace(b" 416 Requested Range Not Satisfiable\r\n", b" 416 Range Not Satisfiable\r\n", 1)
    return {"response": response.decode("latin-1"), "printed": printed, "calls": source.calls}


def build() -> str:
    cases = []
    for label, spec, payload in CASES:
        cases.append({"label": label, "spec": spec, "request": payload.decode("latin-1"), **run(spec, payload)})
    out = {"data": DATA.hex(), "max_response": t.RangeHandler.MAX_RESPONSE, "cases": cases}
    return json.dumps(out, indent=1, sort_keys=True, ensure_ascii=False) + "\n"


def main():
    text = build()
    if "--check" in sys.argv:
        if not OUT.exists() or OUT.read_text(encoding="utf-8") != text:
            sys.exit(f"{OUT} is out of date: run python tools/parity/gen_range_bridge_vectors.py")
        print("up to date")
        return
    OUT.write_text(text, encoding="utf-8")
    print("wrote", OUT)


if __name__ == "__main__":
    main()
