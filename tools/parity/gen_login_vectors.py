"""Record what Python's password check does, for the Rust sign-in in crates/ax-server/src/native_login.rs to repeat.

    python tools/parity/gen_login_vectors.py          # rewrite crates/ax-server/tests/login_cases.json
    python tools/parity/gen_login_vectors.py --check  # fail if the file is out of date

* `pbkdf2`: `hashlib.pbkdf2_hmac("sha256", ...)` for passwords and salts of several lengths (all as hex);
* `verify`: `auth.verify_password(password, stored)` for stored hashes in the usual and in unusual spellings;
* `account`: the sign-in the front-door tests use (a stored hash in `hash_password`'s format, with a fixed salt so the file is stable),
  and wrong passwords for the failed-attempt limiter.
The tests read the values from the file, so no password or salt is written in their code.
"""
import hashlib
import json
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))
OUT = ROOT / "crates" / "ax-server" / "tests" / "login_cases.json"


def pbkdf2(password: bytes, salt: bytes, rounds: int) -> str:
    return hashlib.pbkdf2_hmac("sha256", password, salt, rounds).hex()


def build() -> dict:
    from telegram_archive.core.auth import verify_password
    pbkdf2_cases = []
    for password, salt, rounds in [(b"password", b"salt", 1000), (b"passwd", b"salt", 1), (b"k" * 100, b"", 3),
                                   ("pässwörd €".encode(), bytes(range(16)), 50), (b"", b"\x00" * 8, 2), (b"x" * 64, b"s" * 33, 7)]:
        pbkdf2_cases.append({"password": password.hex(), "salt": salt.hex(), "rounds": rounds, "digest": pbkdf2(password, salt, rounds)})
    secret = "correct horse battery"
    salt = "4620720a2bfe8fbeb21cb84851796b91"
    stored = f"pbkdf2_sha256$1000${salt}${pbkdf2(secret.encode(), bytes.fromhex(salt), 1000)}"
    assert verify_password(secret, stored)
    digest = stored.rsplit("$", 1)[1]
    spellings = [
        stored, stored.upper().replace("PBKDF2_SHA256", "pbkdf2_sha256"), f"pbkdf2_sha256$1000${salt.upper()}${digest}",
        f"pbkdf2_sha256$1000${salt}", f"md5$1000${salt}${digest}", f"pbkdf2_sha256$0${salt}${digest}",
        f"pbkdf2_sha256$1000${salt}$é", f"pbkdf2_sha256$1000${salt}${digest}$extra", f"pbkdf2_sha256$ 1000${salt}${digest}",
        f"pbkdf2_sha256$+1000${salt}${digest}", f"pbkdf2_sha256$1_000${salt}${digest}", f"pbkdf2_sha256$1000${salt[:4]} {salt[4:]}${digest}",
        f"pbkdf2_sha256$1000${salt}x${digest}", "", "pbkdf2_sha256", f"pbkdf2_sha256$999${salt}${digest}",
    ]
    verify = [{"stored": s, "password": p, "python": verify_password(p, s)} for s in spellings for p in (secret, secret + "!", "")]
    return {
        "pbkdf2": pbkdf2_cases,
        "verify": verify,
        "account": {"username": "me", "password": secret, "stored_hash": stored,
                    "wrong_passwords": ["wrong", "", "x", "y", "z", secret.upper(), secret + " "]},
    }


def main() -> int:
    text = json.dumps(build(), indent=1, ensure_ascii=False) + "\n"
    if "--check" in sys.argv:
        if not OUT.exists() or OUT.read_text(encoding="utf-8") != text:
            print(f"{OUT} is out of date: run python tools/parity/gen_login_vectors.py", file=sys.stderr)
            return 1
        print(f"{OUT.name} is up to date")
        return 0
    OUT.write_text(text, encoding="utf-8")
    print(f"wrote {OUT}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
