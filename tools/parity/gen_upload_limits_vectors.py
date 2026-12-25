"""Record the account tier and the upload size limits (`telegram/capabilities.py`, `core/upload_limits.py`) for
`ax_telegram::limits`.

What is kept:
- `human_size` and `normalize_oversized_file_policy` of chosen values (the policy's errors among them);
- the profile and the upload policy of each tier, as their dicts, and the text of a refused upload;
- `get_upload_policy` on the Python fake Telegram, step by step, with a clock the case moves: the policy, the calls made, and
  whether the account was asked again (the policy is kept 5 minutes; a failed lookup is the Free tier);
- `ensure_upload_allowed` on files of chosen sizes in a temporary folder (refused, allowed, missing).

`crates/ax-telegram/tests/limits.rs` replays them.

    python tools/parity/gen_upload_limits_vectors.py            # rewrite the cases
    python tools/parity/gen_upload_limits_vectors.py --check    # fail when they are out of date (CI)
"""
from __future__ import annotations

import asyncio
import json
import sys
import tempfile
from pathlib import Path
from types import SimpleNamespace

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))
sys.path.insert(0, str(ROOT / "tools" / "tests"))

OUT = ROOT / "crates" / "ax-telegram" / "tests" / "limits_cases.json"

import fake_telegram as fake  # noqa: E402
from telegram_archive.core import upload_limits as ul  # noqa: E402
from telegram_archive.telegram import capabilities as cap  # noqa: E402

SIZES = [0, -5, 1, 999, 1000, 1049, 1050, 1051, 999_949, 999_950, 999_999, 1_000_000, 25_000_000, 1_899_999_999, 1_900_000_000,
         1_950_000_000, 3_900_000_000, 999_950_000_000, 1_000_000_000_000, 5_250_000_000_000, 10**16]

POLICIES = [
    {"value": None}, {"value": ""}, {"value": "  "}, {"value": None, "legacy": True}, {"value": "", "legacy": True},
    {"value": "SKIP"}, {"value": " Split "}, {"value": "optimize", "legacy": True}, {"value": "move"}, {"value": 0},
    {"value": None, "default": "skip"}, {"value": None, "default": ""}, {"value": None, "default": "bogus"},
    {"value": "OPTİMİZE"}, {"value": "ſkip"},
]

ACCOUNTS = [
    {"name": "free account, asked once in five minutes", "me": {"id": 1, "premium": False},
     "steps": [0.0, 10.0, 299.9, 300.0, 301.0, 1000.0]},
    {"name": "premium account", "me": {"id": 2, "premium": True}, "steps": [5.0, 6.0, 400.0]},
    {"name": "signed out is the free tier", "me": {"id": 3, "authorized": False, "premium": True}, "steps": [0.0, 100.0, 301.0]},
    {"name": "a known profile is not asked", "me": {"id": 4, "premium": False}, "profile": True, "steps": [0.0, 1.0, 500.0]},
    {"name": "a known free profile wins over a premium account", "me": {"id": 5, "premium": True}, "profile": False, "steps": [0.0]},
]

FILES = [1, 1_899_999_999, 1_900_000_000, 1_900_000_001, 3_900_000_000, 3_900_000_001]


class Clock:
    t = 0.0

    def monotonic(self):
        return self.t


def profile(premium: bool) -> dict:
    p = cap.TelegramAccountProfile(premium=premium, checked_at="2026-01-01T00:00:00+00:00")
    return p.to_dict()


def policy(premium: bool) -> ul.UploadPolicy:
    limit = cap.PREMIUM_MAX_UPLOAD_BYTES if premium else cap.FREE_MAX_UPLOAD_BYTES
    return ul.UploadPolicy(premium=premium, telegram_limit_bytes=limit, safe_limit_bytes=limit - ul.SAFETY_MARGIN_BYTES)


async def accounts() -> list:
    clock = Clock()
    ul.time = SimpleNamespace(monotonic=clock.monotonic)
    out = []
    for a in ACCOUNTS:
        tg = fake.FakeTelegram({"channels": [], "me": a["me"]})
        if "profile" in a:
            tg._telegram_archive_account_profile = cap.TelegramAccountProfile(premium=a["profile"], checked_at="x")
        steps = []
        for t in a["steps"]:
            clock.t = t
            before = dict(tg.calls)
            p = await ul.get_upload_policy(tg)
            asked = tg.calls.get("get_me", 0) - before.get("get_me", 0)
            steps.append({"at": t, "policy": ul.upload_policy_dict(p), "asked": asked})
        out.append({"name": a["name"], "me": a["me"], "profile": a.get("profile"), "steps": steps})
    return out


async def files() -> list:
    out = []
    with tempfile.TemporaryDirectory() as tmp:
        for premium in (False, True):
            tg = fake.FakeTelegram({"channels": [], "me": {"id": 9, "premium": premium}})
            for size in FILES + [None]:
                p = Path(tmp) / f"clip {size}.mp4"
                if size is not None:
                    with open(p, "wb") as f:
                        f.truncate(size)
                try:
                    got = {"allowed": ul.upload_policy_dict(await ul.ensure_upload_allowed(tg, p))}
                except ul.UploadLimitExceeded as e:
                    got = {"refused": str(e), "size": e.size_bytes}
                except RuntimeError as e:
                    got = {"missing": str(e).replace(tmp, "<dir>")}
                out.append({"premium": premium, "size": size, **got})
                if size is not None:
                    p.unlink()
    return out


def build() -> str:
    def norm(c):
        try:
            return {"answer": ul.normalize_oversized_file_policy(c["value"], legacy_split_upload=c.get("legacy", False),
                                                                 default=c.get("default", "optimize"))}
        except ValueError as e:
            return {"error": str(e)}
    cases = {
        "sizes": [[n, ul.human_size(n)] for n in SIZES],
        "policies": [{**c, **norm(c)} for c in POLICIES],
        "profiles": {"free": profile(False), "premium": profile(True)},
        "tiers": {"free": ul.upload_policy_dict(policy(False)), "premium": ul.upload_policy_dict(policy(True))},
        "refused": [{"name": "Movie (2024).mkv", "size": 1_950_000_000, "premium": False,
                     "text": str(ul.UploadLimitExceeded("/x/Movie (2024).mkv", 1_950_000_000, policy(False)))},
                    {"name": "big.mp4", "size": 3_900_000_001, "premium": True,
                     "text": str(ul.UploadLimitExceeded("big.mp4", 3_900_000_001, policy(True)))}],
        "accounts": asyncio.run(accounts()),
        "files": asyncio.run(files()),
    }
    return json.dumps(cases, indent=1, sort_keys=True, ensure_ascii=False) + "\n"


def main():
    text = build()
    if "--check" in sys.argv:
        if not OUT.exists() or OUT.read_text() != text:
            sys.exit(f"{OUT} is out of date: run python tools/parity/gen_upload_limits_vectors.py")
        print("up to date")
        return
    OUT.write_text(text)
    print("wrote", OUT)


if __name__ == "__main__":
    main()
