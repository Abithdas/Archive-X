"""The server must be able to speak WebSocket: without a library uvicorn answers every /ws handshake 404, which the page shows only as
"closed (1006), never opened" (the packaged app went without live updates for that reason)."""
import asyncio
import threading
import time

import pytest
import uvicorn
from fastapi import FastAPI, WebSocket

from telegram_archive.main import websocket_available


def test_uvicorn_finds_a_websocket_library():
    assert websocket_available(uvicorn.Config(FastAPI(), log_level="warning")), "install websockets (requirements.txt): /ws would answer 404"


def test_a_missing_library_is_noticed():
    assert websocket_available(uvicorn.Config(FastAPI(), log_level="warning", ws="none")) is False


def test_a_real_handshake_opens(unused_tcp_port=None):
    websockets = pytest.importorskip("websockets")
    app = FastAPI()

    @app.websocket("/ws")
    async def ws(w: WebSocket):
        await w.accept()
        await w.send_text("hello")
        await w.close()

    import socket
    s = socket.socket(); s.bind(("127.0.0.1", 0)); port = s.getsockname()[1]; s.close()
    server = uvicorn.Server(uvicorn.Config(app, host="127.0.0.1", port=port, log_level="error"))
    threading.Thread(target=server.run, daemon=True).start()
    for _ in range(100):
        if server.started:
            break
        time.sleep(0.05)

    async def go():
        async with websockets.connect(f"ws://127.0.0.1:{port}/ws") as c:
            return await c.recv()
    try:
        assert asyncio.run(go()) == "hello"
    finally:
        server.should_exit = True
