"""End-to-end check of the Rust job manager, the way the desktop launcher starts it (on by default).

    python tools/parity/run_rust_jobs.py [--ax-server target/release/ax-server] [--keep]

1. Starts the Python backend with `ARCHIVE_X_RUST_JOBS=1` and `ax-server --rust-jobs` in front of it.
2. Waits until the front door has claimed the jobs: `/api/watchdogs` is answered by it (`x-served-by: rust`).
3. Starts a backup (`POST /api/backup/create`, a job that needs no Telegram) and waits until it finishes: the job row must end
   `COMPLETED`, its file must be written, `/api/status` must be answered by the front door all the while, and the job's completion
   line must reach the backend's log (as `SUCCESS`, as Python's manager logs it).
4. Checks that the backend has the front door's watchdog view (its `/api/jobs/{id}` reads the watchdog). Opens the live updates
   (`/ws`): the front door must answer them, their first status must be `/api/status`'s, and a pause and a resume asked of the
   backend (`/api/control/pause`, `resume`) must be heard on them within 5 s.
5. Exits as the launcher does: `POST /desktop/shutdown` to the backend while the front door runs. The backend has the front door's
   manager stop first (it ends the runs over the backend's calls and writes the clean-shutdown marker), then exits by itself, in
   the launcher's 12 s, with no traceback in its log; the open live connection is closed as a restart (1012). The front door is
   then ended.

Exit code 0 only when every step holds. The scratch data is removed afterwards unless `--keep` is given.
"""
import argparse
import contextlib
import json
import shutil
import sqlite3
import sys
import tempfile
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import run_parity  # noqa: E402
from compare import Client  # noqa: E402

ROOT = run_parity.ROOT


def wait(what: str, check, timeout: float = 90.0, every: float = 0.5):
    deadline = time.time() + timeout
    last = None
    while time.time() < deadline:
        try:
            last = check()
        except Exception as exc:  # the server may still be starting
            last = exc
        if last and not isinstance(last, Exception):
            return last
        time.sleep(every)
    sys.exit(f"FAIL: {what} (last: {last!r})")


def get(client: Client, path: str) -> tuple[int, dict, object]:
    status, headers, body = client.request("GET", path)
    h = {k.lower(): v for k, v in headers}
    try:
        data = json.loads(body or b"null")
    except ValueError:
        data = body
    return status, h, data


def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--ax-server", default=str(ROOT / "target" / "release" / "ax-server"))
    ap.add_argument("--keep", action="store_true")
    args = ap.parse_args()
    exe = Path(args.ax_server)
    if not exe.exists():
        sys.exit(f"{exe} not found: build it with `cargo build --release -p ax-server`")

    scratch = Path(tempfile.mkdtemp(prefix="ax-rust-jobs-"))
    procs = []
    closing = contextlib.ExitStack()
    import os
    os.environ["ARCHIVE_X_RUST_JOBS"] = "1"  # read by the backend run_parity starts, and by the front door
    try:
        data = scratch / "data"
        data.mkdir()
        backend, bport = run_parity.start_python_backend(data, scratch / "backend.log", exe.resolve())
        procs.append(backend)
        db = data / "database" / "archive.db"
        dist = scratch / "dist"
        dist.mkdir()
        fd, fport = run_parity.start_front_door(exe, bport, db, "all", dist)
        procs.append(fd)
        fd_lines: list[str] = []
        import threading
        threading.Thread(target=lambda: fd_lines.extend(fd.stdout), daemon=True).start()   # a full pipe would block the front door
        os.environ["ARCHIVE_X_PARITY_SECRET"] = run_parity.SECRET
        client = Client(f"http://127.0.0.1:{fport}", "", "")
        direct = Client(f"http://127.0.0.1:{bport}", "", "")

        wait("the front door claims the jobs", lambda: get(client, "/api/watchdogs")[1].get("x-served-by") == "rust", 60)
        print("claimed: /api/watchdogs is served by the front door")

        status, headers, body = client.request("POST", "/api/backup/create", json.dumps({"backup_type": "configuration"}),
                                               {"Content-Type": "application/json", "Origin": f"http://127.0.0.1:{fport}"})
        if status != 200:
            sys.exit(f"FAIL: the backup did not start: {status} {body[:300]!r}")
        jid = json.loads(body)["id"]
        print(f"backup job {jid} submitted")

        def row():
            c = sqlite3.connect(f"file:{db}?mode=ro", uri=True)
            try:
                r = c.execute("SELECT status, COALESCE(error,'') FROM jobs WHERE id=?", (jid,)).fetchone()
            finally:
                c.close()
            return r if r and r[0] in ("COMPLETED", "FAILED", "CANCELLED") else None

        served = set()

        def finished():
            st, h, _ = get(client, "/api/status")
            served.add((st, h.get("x-served-by")))
            return row()

        final = wait("the backup finishes", finished, 180)
        print(f"backup ended {final[0]} {final[1]!r}; /api/status answered as {sorted(served, key=str)}")
        if served != {(200, "rust")}:
            sys.exit("FAIL: /api/status was not answered by the front door's manager every time")
        if final[0] != "COMPLETED":
            sys.exit(f"FAIL: the backup ended {final}")
        # backups are kept beside the data folder (`core/backup/manager.default_repository`)
        backups = [p for p in scratch.rglob("*") if p.is_file() and data not in p.parents and p.suffix not in (".log",)]
        print(f"backup files: {[str(p.relative_to(scratch)) for p in backups]}")
        if not backups:
            sys.exit("FAIL: the backup wrote no file")

        st, h, view = get(client, f"/api/jobs/{jid}")
        if st != 200:
            sys.exit(f"FAIL: /api/jobs/{jid} answered {st}")
        st, h, wd = get(client, "/api/watchdogs")
        if not isinstance(wd, dict) or "jobs" not in wd:
            sys.exit(f"FAIL: the watchdog snapshot has no jobs: {wd!r}")
        print(f"watchdog snapshot from the front door: {len(wd['jobs'])} job(s)")

        # the live updates: answered by the front door from its manager; a pause asked of the backend reaches the page through them
        from websockets.sync.client import connect as ws_connect
        live = closing.enter_context(ws_connect(f"ws://127.0.0.1:{fport}/ws", open_timeout=10,
                                                additional_headers={"Cookie": client.cookie, "Origin": f"http://127.0.0.1:{fport}"}))
        if (live.response.headers.get("x-served-by") or "") != "rust":
            sys.exit(f"FAIL: /ws was answered by {live.response.headers.get('x-served-by')!r}, not the front door")
        first = json.loads(live.recv(timeout=5))
        _, _, route = get(client, "/api/status")
        if sorted(first) != sorted(route) or first.get("paused") is not False:
            sys.exit(f"FAIL: the first live status is not /api/status's: {sorted(set(first) ^ set(route))}, paused={first.get('paused')!r}")

        def heard(paused: bool):
            deadline = time.time() + 5
            while time.time() < deadline:
                if json.loads(live.recv(timeout=max(0.1, deadline - time.time()))).get("paused") is paused:
                    return True
            return False
        for action, paused in (("pause", True), ("resume", False)):
            st, _, _ = client.request("POST", f"/api/control/{action}", "{}", {"Content-Type": "application/json", "Origin": f"http://127.0.0.1:{fport}"})
            if st != 200 or not heard(paused):
                sys.exit(f"FAIL: the {action} ({st}) did not reach the live updates")
        print("live updates: served by the front door, the pause and the resume heard")

        # the launcher's exit: the backend is asked to stop (the front door still runs), then the front door is ended
        status, _, _ = direct.request("POST", "/desktop/shutdown", "", {"X-Archive-X-Desktop": run_parity.SECRET, "Content-Length": "0"})
        if status != 202:
            sys.exit(f"FAIL: /desktop/shutdown answered {status}")
        try:
            backend.wait(12)
        except Exception:
            sys.exit("FAIL: the backend did not exit within the launcher's 12 s")
        procs.remove(backend)
        print(f"backend exited {backend.returncode}")
        # the open live connection was closed as a restart (1012) when the manager stopped, and the page connects again
        try:
            while True:
                live.recv(timeout=5)
        except Exception as exc:
            code = getattr(getattr(exc, "rcvd", None), "code", None)
            if code != 1012:
                sys.exit(f"FAIL: the live connection ended with {code!r} ({type(exc).__name__}), not 1012")
        print("live updates closed as a restart at the exit")
        if backend.returncode != 0:
            sys.exit("FAIL: the backend's exit was not clean")
        c = sqlite3.connect(f"file:{db}?mode=ro", uri=True)
        try:
            marker = c.execute("SELECT value FROM settings WHERE key='recovery.clean_shutdown'").fetchone()
            line = c.execute("SELECT message FROM events WHERE message LIKE '%clean shutdown marker%' ORDER BY id DESC LIMIT 1").fetchone()
        finally:
            c.close()
        print(f"clean-shutdown marker: {marker and marker[0]}; log: {line and line[0]}")
        if not marker or '"clean": true' not in marker[0].replace("True", "true").lower():
            sys.exit("FAIL: no clean-shutdown marker")
        fd.terminate()
        fd.wait(10)
        procs.remove(fd)
        log = (scratch / "backend.log").read_text(errors="replace")
        if "Traceback" in log:
            print(log[-4000:])
            sys.exit("FAIL: the backend logged a traceback")
        refused = [x for x in fd_lines if "could not" in x or "refused" in x]
        if refused:
            sys.exit("FAIL: the front door could not reach the backend:\n" + "".join(refused[-10:]))
        c = sqlite3.connect(f"file:{db}?mode=ro", uri=True)
        try:
            late = c.execute("SELECT message FROM events WHERE message LIKE '%did not stop before the exit%'").fetchall()
            done = c.execute("SELECT level FROM events WHERE message LIKE '%Backup completed%'").fetchall()
        finally:
            c.close()
        if late:
            sys.exit(f"FAIL: {late}")
        if [r[0] for r in done] != ["SUCCESS"]:
            sys.exit(f"FAIL: the job's completion line is not in the backend's log once as SUCCESS: {done}")
        print("the completion line reached the backend's log; the front door's log has no refusals")
        print("OK")
    finally:
        closing.close()
        for p in procs:
            p.terminate()
        for p in procs:
            try:
                p.wait(10)
            except Exception:
                p.kill()
        if args.keep:
            print(f"kept {scratch}")
        else:
            shutil.rmtree(scratch, ignore_errors=True)


if __name__ == "__main__":
    main()
