"""Record Telethon's `extensions.html.parse` for `ax_telegram::html`: the text Telegram keeps of an HTML caption and its entities (class,
offset, length in UTF-16 units, and what an entity carries).

The inputs are captions `engines/telegram_sender.render_caption` makes from the default templates (with names that need escaping,
emoji and Hindi), and HTML that takes the parser's odd paths: an unfinished tag or `&` at the end, a `<` that opens no tag, comments,
nested and unclosed tags, links, `<pre><code class=…>`, white space around entities.

`crates/ax-telegram/tests/html.rs` replays them.

    python tools/parity/gen_html_vectors.py            # rewrite the cases
    python tools/parity/gen_html_vectors.py --check    # fail when they are out of date (CI)
"""
from __future__ import annotations

import json
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))

OUT = ROOT / "crates" / "ax-telegram" / "tests" / "html_cases.json"

from telethon.extensions import html  # noqa: E402

from telegram_archive.engines import telegram_sender as ts  # noqa: E402

BASE = {"filename": "clip.mp4", "tags": [], "duration": 0, "height": 0}
FIELDS = [
    {**BASE, "title": "Sunset & Co <Part 1>", "studio": "Studio \"Q\"", "performers": ["A'B", "C"], "date": "2024-01-02", "duration": 3725,
     "height": 2160},
    {**BASE, "title": "छुट्टियाँ 🎉 2024", "studio": "", "performers": ["राम & श्याम"], "date": ""},
    {**BASE, "title": "  spaced  ", "studio": "S", "performers": [], "date": "2020", "height": 720},
    {**BASE, "title": "", "studio": "", "performers": [], "date": ""},
]

EDGES = [
    "", "plain text", "  <b>  padded  </b>  ", "<b>bold</b> and <i>italic</i>", "<B>Upper</B>", "<strong>s</strong><em>e</em>",
    "<u>u</u><s>s</s><del>d</del>", "<b><i>both</i></b>", "<b>open", "<b>a</b><b>b</b>", "<b>x<b>y</b>z</b>",
    "a < b > c", "a <3", "x<", "<", "tail &amp", "tail &am", "tail & more", "&amp;&lt;&gt;&quot;&#x27;&#39;&apos;",
    "&nbsp;x&nbsp;", "&#128512; smile", "&#x1F600;", "&#0;&#55296;", "&#150;", "&copy &ampx &unknown; &", "🎬 <b>🎉</b> 🙂",
    "<a href=\"https://example.com/a?b=1&amp;c=2\">link</a>", "<a href='mailto:me@example.com'>mail</a>", "<a>no href</a>",
    "<a href=x>bare</a>", "<a href=\"u\" >s</a>", "<pre>code</pre>", "<pre><code class=\"language-python\">x = 1</code></pre>",
    "<code>c</code>", "<blockquote>q</blockquote>", "<blockquote expandable>q</blockquote>", "<tg-emoji emoji-id=\"5368324170671202286\">👍</tg-emoji>",
    "<tg-emoji emoji-id=\"no\">x</tg-emoji>", "a<!-- c -->b", "a<!-- open", "a<?pi?>b", "a<!DOCTYPE html>b", "a</>b", "a</ x>b",
    "a<br/>b", "a<br>b", "<b>a</i>b</b>", "<b attr=\"1\" other>x</b>", "<b\nclass=y>x</b>", "<b/>x", "<unknown>x</unknown>",
    "\n\n<b>\n</b>\n", "<b> </b>x", "x<b> </b>", "<i>a</i>   ", "   <i>a</i>", "<b>a <i>b</i></b>  ", "<a href=\"u\">a <b>b</b></a>",
    "<b>unterminated <i", "<a href=\"open>x", "x</b", "<b>x</b>&", "<b>x</b>& ;", "a&#", "a&#x", "a&#xZ", "&#65&#66;",
    "&hearts; &frac12; &notin; &NotEqualTilde; &ampx;", "<a href=\"?a=1&copy=2\">c</a>", "<a href=\"?a&amp;b&copy;c&copyd&#38;e&#x26f&zz;\">d</a>", "&#13;&#x80;&#xD800;",
    "x&" + "a" * 40, "x&" + "a" * 20, "&copy &ampx &unknown; & end", "&apos x", "&lt2 &gt;3", "<b/>x</b>", "<b =a>x</b>",
    "<a href=\"u\"\"x\">y</a>", "<b a=\"1\"b=\"2\">x</b>", "<b/ >x</b>", "<b / >x</b>", "<b a=1/>x</b>", "<b a='1' / >x</b>",
]


def entity(e) -> dict:
    out = {"class": type(e).__name__, "offset": e.offset, "length": e.length}
    for key in ("url", "language", "collapsed", "document_id"):
        if getattr(e, key, None) not in (None, False):
            out[key] = getattr(e, key)
    return out


def case(source: str) -> dict:
    text, entities = html.parse(source)
    return {"html": source, "text": text, "entities": [entity(e) for e in entities]}


def record() -> list[dict]:
    templates = (ts.DEFAULT_TEMPLATE, "<b>{title}</b> · <i>{resolution}</i> {duration}\n<a href=\"https://example.com\">{filename}</a>")
    rendered = [ts.render_caption(t, f) for t in templates for f in FIELDS]
    seen: list[str] = []
    for s in rendered + EDGES:
        if s not in seen:
            seen.append(s)
    return [case(s) for s in seen]


def main() -> int:
    # html.parser reads links' entity names differently from 3.13 on (`&copy=2` is kept as written there); the app ships 3.12 and CI
    # checks with it, so the answers are Python 3.12's
    if sys.version_info[:2] != (3, 12):
        print(f"run this with Python 3.12 (the version the app ships), not {sys.version.split()[0]}")
        return 1
    text = json.dumps(record(), sort_keys=True, indent=1, ensure_ascii=False) + "\n"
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
    sys.exit(main())
