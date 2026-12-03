"""Extra clues from the common release-name shapes the general parser misses.

The general parser (`parser.parse_scene_name`) handles `Studio.YY.MM.DD.Title` and `[Studio] Performer - Title`. A real library also holds names like

    BangBros18.24.12.29.Cheerleader.Kait.XXX.1080p...      a studio name that ends in digits (the first "date" it finds is 18.24.12)
    FuckingPornstars.E68.Sara.Retali.XXX.1080p...          an episode number instead of a date
    OnlyFans_2023_Musclebarbie_3Some_Kayla_XXX...          a platform, a year, then the creator
    Gia_Milana_ShareMyBF_com_2019_Club_Stall_Bare_it...    the performer first, then the site
    [AnalMom.com] - Cherry Kiss - Stepmom's Birthday       a dash after the bracket
    [Brazzers.com] Tru Kait - Blindfolded Cheater Oct 30, 2020

Everything here is a SEARCH CLUE, like the rest of the parser: a provider's own cast must confirm a performer before it is used, and nothing
here creates a record. The result only fills what the general parser left empty; it never replaces a field that parser got.
"""
from __future__ import annotations

import re
from datetime import date

PLATFORMS = {"onlyfans", "manyvids", "fansly", "clips4sale", "pornhub", "modelhub", "loyalfans", "chaturbate", "myfreecams"}
# the words after which a release name stops being a name: quality, codec and release-group tags
_STOP = {"xxx", "1080p", "720p", "2160p", "1440p", "480p", "576p", "4k", "uhd", "fhd", "hd", "hevc", "x264", "x265", "h264", "h265", "avc", "prt",
         "web", "webrip", "webdl", "bluray", "brrip", "hdr", "10bit", "proper", "repack", "mp4", "mkv", "sample"}
# words that begin a title far more often than a second name
_TITLE_STARTERS = {"the", "a", "an", "and", "with", "in", "on", "at", "my", "her", "his", "for", "of", "to", "is", "i", "me", "you", "your", "our", "it",
                   "first", "big", "hot", "new", "best", "teen", "milf", "anal", "sexy", "cum", "she", "he", "we", "they", "from", "by"}
_CODE_TOKEN = re.compile(r"^(?:[A-Za-z]{0,2}\d{1,4}|\d+|s\d+e\d+)$", re.I)
_CODE_WORDS = {"episode", "ep", "scene", "part", "vol", "volume", "chapter", "clip"}
_MONTHS = {m: i for i, m in enumerate(["jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec"], 1)}
_TEXT_DATE_MDY = re.compile(r"(?i)\b(jan|feb|mar|apr|may|jun|jul|aug|sep|oct|nov|dec)[a-z]*\.?\s+(\d{1,2})(?:st|nd|rd|th)?,?\s+((?:19|20)\d{2})\b")
_TEXT_DATE_DMY = re.compile(r"(?i)\b(\d{1,2})(?:st|nd|rd|th)?\s+(jan|feb|mar|apr|may|jun|jul|aug|sep|oct|nov|dec)[a-z]*\.?,?\s+((?:19|20)\d{2})\b")
_SITE_COM = re.compile(r"^(?P<perf>[A-Za-z][A-Za-z'’]+(?:_[A-Za-z][A-Za-z'’]+){0,2})_(?P<site>[A-Za-z0-9]{3,30})_com_(?P<year>(?:19|20)\d{2})(?:_|$)")
_WORD = re.compile(r"^[A-Za-zÀ-ÿ][A-Za-zÀ-ÿ'’-]*$")
_VIDEO_EXT = re.compile(r"\.(?:mp4|m4v|mkv|mov|avi|wmv|webm|ts|flv|mpg|mpeg)$", re.I)


def _valid(y: int, m: int, d: int) -> str | None:
    try:
        return date(y, m, d).isoformat() if 1990 <= y <= 2100 else None
    except ValueError:
        return None


def _date_at(tokens: list[str], i: int) -> tuple[str | None, int]:
    """A date starting at token i (YY MM DD, YYYY MM DD or DD MM YYYY): (ISO date, tokens used)."""
    if i + 2 >= len(tokens) or not all(t.isdigit() for t in tokens[i:i + 3]):
        return None, 0
    a, b, c = tokens[i:i + 3]
    if len(a) == 4:
        return _valid(int(a), int(b), int(c)), 3
    if len(a) == 2 and len(b) == 2 and len(c) == 2:
        return _valid(2000 + int(a), int(b), int(c)), 3
    if len(a) == 2 and len(b) == 2 and len(c) == 4:
        return _valid(int(c), int(b), int(a)), 3
    return None, 0


def _is_name_word(word: str) -> bool:
    return bool(_WORD.match(word)) and len(word.strip("'’-")) >= 2 and word.lower() not in _TITLE_STARTERS and word.lower() not in _STOP


def leading_name(tokens: list[str]) -> str | None:
    """The performer a release name leads with, after any code or episode number: one or two words, an initial counting as the second.

    Two words are taken only when the second is a name-like word or a single capital initial ("Bella D", "Lana C"); a title word, a digit or a quality tag
    ends the name. A tentative clue: the title may begin sooner."""
    i = 0
    while i < len(tokens) and (tokens[i].lower() in _CODE_WORDS or _CODE_TOKEN.match(tokens[i])):
        i += 1
    words = []
    for t in tokens[i:i + 2]:
        if t.lower() in _STOP:
            break
        words.append(t)
    if not words or not _is_name_word(words[0]):
        return None
    name = [words[0]]
    if len(words) > 1:
        second = words[1]
        if _is_name_word(second) or (len(second) == 1 and second.isupper() and second.lower() not in {"i", "a"}):
            name.append(second)
    return " ".join(name)


def _split_names(text: str) -> list[str]:
    return [p.strip() for p in re.split(r"\s*(?:,|&|\band\b|\+)\s*", text, flags=re.I) if p.strip()]


def plausible_name(text: str) -> bool:
    """A real name has a lowercase letter or more than three letters: "SV" and "TS" are initials, not something to search for."""
    letters = re.sub(r"[^A-Za-z]", "", text)
    return len(letters) >= 4 or any(ch.islower() for ch in letters)


def release_clues(name: str) -> dict:
    """{'studio','date','year','performers','candidates','episode'}: whatever these shapes show; empty values when they show nothing."""
    stem = _VIDEO_EXT.sub("", str(name or "").strip())
    out: dict = {"studio": None, "date": None, "year": None, "performers": [], "candidates": [], "episode": None}
    if not stem:
        return out

    # [Studio] Performer - Title [Mon DD, YYYY] (the dash right after the bracket is optional)
    br = re.match(r"^\[([^\]]{2,70})\]\s*(?:-\s*)?(.+)$", stem)
    if br:
        out["studio"] = br.group(1).strip()
        rest = br.group(2)
        m = _TEXT_DATE_MDY.search(rest)
        if m:
            out["date"] = _valid(int(m.group(3)), _MONTHS[m.group(1).lower()[:3]], int(m.group(2)))
        else:
            m = _TEXT_DATE_DMY.search(rest)
            if m:
                out["date"] = _valid(int(m.group(3)), _MONTHS[m.group(2).lower()[:3]], int(m.group(1)))
        parts = re.split(r"\s+-\s+", rest, maxsplit=1)
        if len(parts) == 2:
            names = [n for n in _split_names(parts[0]) if plausible_name(n)]
            out["performers"] = names
        if out["date"]:
            out["year"] = int(out["date"][:4])
        return out

    # Performer_Site_com_YEAR_Title
    sc = _SITE_COM.match(stem)
    if sc:
        out["studio"] = f"{sc.group('site')}.com"
        out["year"] = int(sc.group("year"))
        out["candidates"] = [sc.group("perf").replace("_", " ")]
        return out

    tokens = [t for t in re.split(r"[._\s]+", stem) if t]
    if len(tokens) < 3:
        return out

    # Site_com_Performer_Title (the site first, then the cast)
    if len(tokens) > 3 and tokens[1].lower() == "com" and _is_name_word(tokens[0]):
        out["studio"] = f"{tokens[0]}.com"
        who = leading_name(tokens[2:])
        if who:
            out["candidates"] = [who]
        return out

    # PDP_TWB_16_Performer_Title / PDP_HerLimit_Performer_Title (a network, a series, an optional number, then the cast)
    if tokens[0].upper() == "PDP" and len(tokens) > 3:
        j = 2
        out["studio"] = " ".join(tokens[:2])
        if j < len(tokens) and tokens[j].isdigit():
            out["episode"] = tokens[j]
            j += 1
        who = leading_name(tokens[j:])
        if who:
            out["candidates"] = [who]
        return out

    # Platform_YEAR_Creator...
    if tokens[0].lower() in PLATFORMS and re.fullmatch(r"(?:19|20)\d{2}", tokens[1]):
        out["studio"] = tokens[0]
        out["year"] = int(tokens[1])
        who = leading_name(tokens[2:])
        if who:
            out["candidates"] = [who]
        return out

    # Studio words, then a date: the first position where three numbers form a real date (a studio name may itself end in digits: BangBros18.24.12.29)
    for i in range(1, min(len(tokens) - 2, 4)):
        found, used = _date_at(tokens, i)
        if found:
            out["date"], out["year"] = found, int(found[:4])
            out["studio"] = " ".join(tokens[:i])
            who = leading_name(tokens[i + used:])
            if who:
                out["candidates"] = [who]
            return out

    # Studio words, then an episode number: FuckingPornstars.E68.Sara.Retali.XXX
    for i in range(1, min(len(tokens) - 1, 4)):
        if re.fullmatch(r"(?:e|ep|episode)\d{1,4}", tokens[i], re.I) or re.fullmatch(r"s\d{1,2}e\d{1,4}", tokens[i], re.I):
            out["studio"] = " ".join(tokens[:i])
            out["episode"] = tokens[i].upper()
            who = leading_name(tokens[i + 1:])
            if who:
                out["candidates"] = [who]
            return out

    # A date late in the name (…_24_04_2020_1080P): the date alone, nothing certain about who or what precedes it
    for i in range(1, len(tokens) - 2):
        found, _used = _date_at(tokens, i)
        if found and tokens[i + 2].isdigit() and len(tokens[i + 2]) == 4:
            out["date"], out["year"] = found, int(found[:4])
            out["studio"] = tokens[0]
            who = leading_name(tokens[1:i])
            if who:
                out["candidates"] = [who]
            return out
    return out
