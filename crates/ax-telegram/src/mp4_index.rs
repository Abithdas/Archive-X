//! The Media Manager's MP4 index reader (the first part of `media_manager/mm_thumbnail_engine.py`): the top-level boxes walked to find a
//! video's `moov` with as few Telegram range reads as possible, the first video track's sample tables read from it (where each sample
//! lies, when it is shown, which samples are key frames), H.264 and H.265 samples turned into an Annex-B stream a decoder reads, and the
//! samples a snapshot at a given time needs.
//!
//! A malformed file fails as Python fails: the same exception class and text (`RuntimeError`, `struct.error`'s
//! `unpack_from requires a buffer of at least ...`, `IndexError`), so the job's log reads the same.

use serde_json::{json, Value};

/// A box: its type, where it starts and ends, and where its payload starts (`(type, start, end, payload_start)`).
pub type Box4 = ([u8; 4], usize, usize, usize);

/// An exception Python raises: its class and text, and for `MoovNotFoundError` whether the file was read far enough to know there is no
/// index.
#[derive(Debug, Clone, PartialEq)]
pub struct Mp4Error {
    pub class: String,
    pub text: String,
    pub definitive: bool,
}

impl Mp4Error {
    fn new(class: &'static str, text: impl Into<String>) -> Self {
        Self { class: class.into(), text: text.into(), definitive: false }
    }

    fn runtime(text: impl Into<String>) -> Self {
        Self::new("RuntimeError", text)
    }

    fn moov(text: impl Into<String>, definitive: bool) -> Self {
        Self { class: "MoovNotFoundError".into(), text: text.into(), definitive }
    }
}

type R<T> = Result<T, Mp4Error>;

/// `unpack_from(">" + n bytes, data, offset)` of one big-endian number.
fn unpack(data: &[u8], offset: usize, n: usize) -> R<u64> {
    unpack_n(data, offset, n, n)
}

/// One number of `n` bytes at `offset`, Python's error naming the `total` bytes the whole format unpacks.
fn unpack_n(data: &[u8], offset: usize, n: usize, total: usize) -> R<u64> {
    if offset + total > data.len() {
        return Err(Mp4Error::new(
            "error",
            format!(
                "unpack_from requires a buffer of at least {} bytes for unpacking {total} bytes at offset {offset} (actual buffer size is {})",
                offset + total,
                data.len()
            ),
        ));
    }
    Ok(data[offset..offset + n].iter().fold(0u64, |acc, b| (acc << 8) | u64::from(*b)))
}

fn u32_at(data: &[u8], offset: usize) -> R<u64> {
    unpack(data, offset, 4)
}

/// `p[i]` of a byte string.
fn byte_at(data: &[u8], i: usize) -> R<u8> {
    data.get(i).copied().ok_or_else(|| Mp4Error::new("IndexError", "index out of range"))
}

fn kind(data: &[u8], pos: usize) -> [u8; 4] {
    let mut t = [0u8; 4];
    t.copy_from_slice(&data[pos + 4..pos + 8]);
    t
}

/// `_bmff_boxes(data, start, end)`: the valid boxes one after another from `start`, up to the first that does not fit.
pub fn boxes(data: &[u8], start: usize, end: Option<usize>) -> Vec<Box4> {
    let end = end.unwrap_or(data.len());
    let mut out = Vec::new();
    let mut pos = start;
    while pos + 8 <= end {
        let size32 = u32_at(data, pos).expect("inside the data");
        let typ = kind(data, pos);
        let (size, header): (u128, usize) = if size32 == 1 {
            if pos + 16 > end {
                break;
            }
            (u128::from(unpack(data, pos + 8, 8).expect("inside the data")), 16)
        } else if size32 == 0 {
            ((end - pos) as u128, 8)
        } else {
            (u128::from(size32), 8)
        };
        if size < header as u128 || pos as u128 + size > end as u128 {
            break;
        }
        let size = size as usize;
        out.push((typ, pos, pos + size, pos + header));
        pos += size;
    }
    out
}

/// `_bmff_child(data, parent, wanted_type)`
pub fn child(data: &[u8], parent: Option<Box4>, wanted: &[u8; 4]) -> Option<Box4> {
    let parent = parent?;
    boxes(data, parent.3, Some(parent.2)).into_iter().find(|b| &b.0 == wanted)
}

/// `_bmff_payload(data, box)`
pub fn payload(data: &[u8], b: Box4) -> &[u8] {
    &data[b.3..b.2]
}

/// `bytes.find(needle, start, end)`
fn find(data: &[u8], needle: &[u8], start: usize, end: usize) -> Option<usize> {
    let end = end.min(data.len());
    if start > end || end - start < needle.len() {
        return None;
    }
    (start..=end - needle.len()).find(|&i| &data[i..i + needle.len()] == needle)
}

/// `_find_box_signature(data, parent, wanted_types)`: an `avcC` or `hvcC` box inside a visual sample entry, found by its name and
/// checked by the size before it. (Python walks a set, in no fixed order; an entry holds one of the two.)
pub fn find_box_signature(data: &[u8], parent: Box4, wanted: &[&[u8; 4]]) -> Option<Box4> {
    let (p0, p1) = (parent.1 + 8, parent.2);
    for typ in wanted {
        let mut q = find(data, &typ[..], p0, p1);
        while let Some(at) = q.filter(|&at| at >= 4) {
            let size = u32_at(data, at - 4).ok()? as usize;
            let start = at - 4;
            if size >= 8 && start + size <= p1 {
                return Some((**typ, start, start + size, at + 4));
            }
            q = find(data, &typ[..], at + 4, p1);
        }
    }
    None
}

/// `_find_moov_from_window(window, base_offset, total_size)`: where a `moov` box starts in the file and its size, from a window read at
/// `base` (a whole box at the window's start, else the last name `moov` whose size fits the file).
pub fn find_moov_from_window(window: &[u8], base: u64, total: u64) -> Option<(u64, u64)> {
    if let Some(b) = boxes(window, 0, None).into_iter().find(|b| &b.0 == b"moov") {
        return Some((base + b.1 as u64, (b.2 - b.1) as u64));
    }
    let mut candidates = Vec::new();
    let mut pos = 0;
    while let Some(q) = find(window, b"moov", pos, window.len()) {
        if q < 4 {
            pos = q + 4;
            continue;
        }
        let start = q - 4;
        let size32 = u32_at(window, start).expect("inside the window");
        let (size, header): (i128, i128) = if size32 == 1 {
            if start + 16 > window.len() {
                pos = q + 4;
                continue;
            }
            (i128::from(unpack(window, start + 8, 8).expect("inside the window")), 16)
        } else if size32 == 0 {
            (i128::from(total) - i128::from(base) - start as i128, 8)
        } else {
            (i128::from(size32), 8)
        };
        let abs_start = i128::from(base) + start as i128;
        if size >= header && abs_start >= 0 && abs_start + size <= i128::from(total) {
            candidates.push((abs_start as u64, size as u64));
        }
        pos = q + 4;
    }
    candidates.pop()
}

/// `MOOV_MAX_BYTES`: the largest index the snapshot path reads (a two-hour 60 fps HEVC file with audio has 5 to 15 MiB).
pub const MOOV_MAX_BYTES: u64 = 96 * 1024 * 1024;
/// `_BOX_WALK_MAX_BOXES`
pub const BOX_WALK_MAX_BOXES: usize = 64;

/// `_plausible_box_type(typ)`: printable ASCII, or `©`.
pub fn plausible_box_type(typ: &[u8]) -> bool {
    typ.len() == 4 && typ.iter().all(|&c| (32..127).contains(&c) || c == 0xA9)
}

/// A read that failed: `flood` for `TelegramRangeFloodError` (Telegram asked to wait), which no step swallows.
#[derive(Debug, Clone, PartialEq)]
pub struct RangeError {
    pub flood: bool,
    pub class: String,
    pub text: String,
}

/// What finding a remote file's index reads from.
pub trait RangeSource {
    /// `source.size`
    fn size(&self) -> i64;
    /// `source.get_range_sync(offset, length)`: up to `length` bytes from `offset`.
    fn get_range(&self, offset: u64, length: u64) -> Result<Vec<u8>, RangeError>;
    /// `print(line, flush=True)`
    fn print(&self, line: &str);
}

impl From<RangeError> for Mp4Error {
    fn from(e: RangeError) -> Self {
        // a flood is the only failure of a read that leaves the probe
        let class = if e.flood { "TelegramRangeFloodError".into() } else { e.class };
        Self { class, text: e.text, definitive: false }
    }
}

/// What the box walk found: the index and where it starts (or none), the top-level boxes seen, and whether the walk reached the end
/// through valid boxes.
pub struct Walk {
    pub moov: Option<(Vec<u8>, u64)>,
    pub seen: Vec<String>,
    pub clean: bool,
}

/// `_locate_moov_by_box_walk(source, total)`: the `moov` found exactly by walking the file's top-level boxes, each read by its header
/// alone (`ftyp` gives where the next box starts, `mdat` where the media ends and a trailing index begins).
pub fn locate_moov_by_box_walk<S: RangeSource>(source: &S, total: u64) -> Result<Walk, Mp4Error> {
    let mut pos = 0u64;
    let mut seen = Vec::new();
    let broken = |seen: Vec<String>| Ok(Walk { moov: None, seen, clean: false });
    while pos + 8 <= total && seen.len() < BOX_WALK_MAX_BOXES {
        let hdr = source.get_range(pos, 16.min(total - pos)).map_err(Mp4Error::from)?;
        if hdr.len() < 8 {
            return broken(seen);
        }
        let size32 = u32_at(&hdr, 0)?;
        let typ = kind(&hdr, 0);
        let (size, header): (u128, u128) = if size32 == 1 {
            if hdr.len() < 16 {
                return broken(seen);
            }
            (u128::from(unpack(&hdr, 8, 8)?), 16)
        } else if size32 == 0 {
            (u128::from(total - pos), 8)
        } else {
            (u128::from(size32), 8)
        };
        if !plausible_box_type(&typ) || size < header || u128::from(pos) + size > u128::from(total) {
            return broken(seen);
        }
        seen.push(typ.iter().map(|&b| char::from(b)).collect());
        let size = size as u64;
        if &typ == b"moov" {
            if size > MOOV_MAX_BYTES {
                return Err(Mp4Error::moov(
                    format!("MP4 index is {:.1} MiB, larger than the {} MiB snapshot limit", size as f64 / 1_048_576.0, MOOV_MAX_BYTES / 1_048_576),
                    true,
                ));
            }
            let data = source.get_range(pos, size).map_err(Mp4Error::from)?;
            if data.len() as u64 == size {
                return Ok(Walk { moov: Some((data, pos)), seen, clean: true });
            }
            return broken(seen);
        }
        pos += size;
    }
    let clean = pos >= total;
    Ok(Walk { moov: None, seen, clean })
}

/// `_load_moov(source)`: the `moov` and where it starts. The exact walk first; when the box chain is damaged, the last and then the first
/// 4 MiB, then 8 MiB (never more: each read is Telegram range requests).
pub fn load_moov<S: RangeSource>(source: &S) -> Result<(Vec<u8>, u64), Mp4Error> {
    let total = source.size();
    if total <= 0 {
        return Err(Mp4Error::runtime("Invalid Telegram video size"));
    }
    let total = total as u64;
    let mut walked = Vec::new();
    match locate_moov_by_box_walk(source, total) {
        Ok(walk) => {
            if let Some(found) = walk.moov {
                return Ok(found);
            }
            if walk.clean {
                let seen = if walk.seen.is_empty() { "none".to_string() } else { walk.seen.join(", ") };
                return Err(Mp4Error::moov(format!("MP4 has no moov index (top-level boxes: {seen})"), true));
            }
            walked = walk.seen;
        }
        Err(e) if e.class == "TelegramRangeFloodError" || e.class == "MoovNotFoundError" => return Err(e),
        // any other failure of the walk leaves the window probes to try (and names no boxes)
        Err(_) => {}
    }
    let fetch = |offset: u64, size: u64| -> Result<Option<Vec<u8>>, Mp4Error> {
        match source.get_range(offset, size) {
            Ok(data) => Ok(Some(data)),
            Err(e) if e.flood => Err(e.into()),
            Err(_) => Ok(None),
        }
    };
    for mb in [4u64, 8] {
        let window = total.min(mb * 1024 * 1024);
        // the tail first: an MP4 that is not fast-start keeps its index at the end
        let base = total.saturating_sub(window);
        source.print(&format!("  Thumbnail probe: reading last {mb} MiB of video..."));
        if let Some(tail) = fetch(base, window)? {
            if let Some((start, size)) = find_moov_from_window(&tail, base, total) {
                if base <= start && start + size <= base + tail.len() as u64 {
                    let a = (start - base) as usize;
                    return Ok((tail[a..a + size as usize].to_vec(), start));
                }
                if 0 < size && size <= 2 * 1024 * 1024 {
                    if let Some(data) = fetch(start, size)? {
                        return Ok((data, start));
                    }
                }
            }
        }
        // the front: a fast-start MP4 keeps its index near the beginning
        source.print(&format!("  Thumbnail probe: reading first {mb} MiB of video..."));
        if let Some(front) = fetch(0, window)? {
            if let Some((start, size)) = find_moov_from_window(&front, 0, total) {
                if start + size <= front.len() as u64 {
                    return Ok((front[start as usize..(start + size) as usize].to_vec(), start));
                }
                if 0 < size && size <= 2 * 1024 * 1024 {
                    if let Some(data) = fetch(start, size)? {
                        return Ok((data, start));
                    }
                }
            }
        }
    }
    let boxes = if walked.is_empty() { String::new() } else { format!(" (top-level boxes: {})", walked.join(", ")) };
    Err(Mp4Error::moov(format!("Could not locate a complete MP4/MOV moov atom within the bounded 4/8 MiB front/tail probes{boxes}"), false))
}

/// `_parse_mdhd_timescale(data, mdia)`
pub fn parse_mdhd_timescale(data: &[u8], mdia: Option<Box4>) -> R<u64> {
    let mdhd = child(data, mdia, b"mdhd").ok_or_else(|| Mp4Error::runtime("MP4 video track has no mdhd"))?;
    let p = payload(data, mdhd);
    if byte_at(p, 0)? == 1 {
        if p.len() < 32 {
            return Err(Mp4Error::runtime("Invalid version-1 mdhd"));
        }
        return u32_at(p, 20);
    }
    if p.len() < 20 {
        return Err(Mp4Error::runtime("Invalid mdhd"));
    }
    u32_at(p, 12)
}

/// `_parse_stts(data, stbl)`: `(count, delta)` runs.
pub fn parse_stts(data: &[u8], stbl: Option<Box4>) -> R<Vec<(u64, u64)>> {
    let b = child(data, stbl, b"stts").ok_or_else(|| Mp4Error::runtime("MP4 video track has no stts"))?;
    let p = payload(data, b);
    if p.len() < 8 {
        return Err(Mp4Error::runtime("Invalid stts"));
    }
    let count = u32_at(p, 4)?;
    let mut out = Vec::new();
    let mut off = 8;
    for _ in 0..count {
        if off + 8 > p.len() {
            return Err(Mp4Error::runtime("Truncated stts"));
        }
        out.push((u32_at(p, off)?, u32_at(p, off + 4)?));
        off += 8;
    }
    Ok(out)
}

/// `_parse_ctts(data, stbl)`: `(count, offset)` runs (a version-1 offset may be negative); none when there is no `ctts`.
pub fn parse_ctts(data: &[u8], stbl: Option<Box4>) -> Vec<(u64, i64)> {
    let Some(b) = child(data, stbl, b"ctts") else { return Vec::new() };
    let p = payload(data, b);
    if p.len() < 8 {
        return Vec::new();
    }
    let version = p[0];
    let count = u32_at(p, 4).expect("eight bytes");
    let mut out = Vec::new();
    let mut off = 8;
    for _ in 0..count {
        if off + 8 > p.len() {
            break;
        }
        let n = u32_at(p, off).expect("checked");
        let mut val = u32_at(p, off + 4).expect("checked") as i64;
        if version == 1 && val & 0x8000_0000 != 0 {
            val -= 1 << 32;
        }
        out.push((n, val));
        off += 8;
    }
    out
}

/// `_parse_sync_samples(data, stbl, sample_count)`: the key frames, from 0 (every sample without an `stss`).
pub fn parse_sync_samples(data: &[u8], stbl: Option<Box4>, sample_count: usize) -> Vec<usize> {
    let Some(b) = child(data, stbl, b"stss") else { return (0..sample_count).collect() };
    let p = payload(data, b);
    if p.len() < 8 {
        return (0..sample_count).collect();
    }
    let count = u32_at(p, 4).expect("eight bytes");
    let mut out = Vec::new();
    for i in 0..count as usize {
        let off = 8 + i * 4;
        if off + 4 > p.len() {
            break;
        }
        let one_based = u32_at(p, off).expect("checked") as usize;
        if (1..=sample_count).contains(&one_based) {
            out.push(one_based - 1);
        }
    }
    if out.is_empty() {
        vec![0]
    } else {
        out
    }
}

/// `_parse_sample_sizes(data, stbl)`: each sample's size, from `stsz` or the compact `stz2`.
pub fn parse_sample_sizes(data: &[u8], stbl: Option<Box4>) -> R<Vec<u64>> {
    if let Some(b) = child(data, stbl, b"stsz") {
        let p = payload(data, b);
        if p.len() < 12 {
            return Err(Mp4Error::runtime("Invalid stsz"));
        }
        let fixed = u32_at(p, 4)?;
        let count = u32_at(p, 8)?;
        if fixed != 0 {
            return Ok(vec![fixed; count as usize]);
        }
        let mut sizes = Vec::new();
        let mut off = 12;
        for _ in 0..count {
            if off + 4 > p.len() {
                return Err(Mp4Error::runtime("Truncated stsz"));
            }
            sizes.push(u32_at(p, off)?);
            off += 4;
        }
        return Ok(sizes);
    }
    let b = child(data, stbl, b"stz2").ok_or_else(|| Mp4Error::runtime("MP4 video track has no stsz/stz2"))?;
    let p = payload(data, b);
    if p.len() < 12 {
        return Err(Mp4Error::runtime("Invalid stz2"));
    }
    let field_size = p[3];
    let count = u32_at(p, 4)? as usize;
    let off = 8;
    match field_size {
        4 => {
            let mut sizes = Vec::new();
            for i in 0..count {
                if off >= p.len() {
                    return Err(Mp4Error::runtime("Truncated stz2"));
                }
                let byte = byte_at(p, off + i / 2)?;
                sizes.push(u64::from(if i % 2 == 0 { (byte >> 4) & 0xF } else { byte & 0xF }));
            }
            Ok(sizes)
        }
        8 => Ok(p[off..(off + count).min(p.len())].iter().map(|&b| u64::from(b)).collect()),
        16 => {
            let mut sizes = Vec::new();
            for i in 0..count {
                let q = off + i * 2;
                if q + 2 > p.len() {
                    return Err(Mp4Error::runtime("Truncated stz2"));
                }
                sizes.push(unpack(p, q, 2)?);
            }
            Ok(sizes)
        }
        other => Err(Mp4Error::runtime(format!("Unsupported stz2 field size {other}"))),
    }
}

/// `_parse_chunk_map(data, stbl)`: the `stsc` entries (first chunk, samples per chunk, description) and each chunk's offset.
pub fn parse_chunk_map(data: &[u8], stbl: Option<Box4>) -> R<(Vec<[u64; 3]>, Vec<u64>)> {
    let stsc = child(data, stbl, b"stsc").ok_or_else(|| Mp4Error::runtime("MP4 video track has no stsc"))?;
    let p = payload(data, stsc);
    let count = u32_at(p, 4)?;
    let mut entries = Vec::new();
    let mut off = 8;
    for _ in 0..count {
        if off + 12 > p.len() {
            return Err(Mp4Error::runtime("Truncated stsc"));
        }
        entries.push([u32_at(p, off)?, u32_at(p, off + 4)?, u32_at(p, off + 8)?]);
        off += 12;
    }
    let co = child(data, stbl, b"co64").or_else(|| child(data, stbl, b"stco")).ok_or_else(|| Mp4Error::runtime("MP4 video track has no stco/co64"))?;
    let p = payload(data, co);
    let count = u32_at(p, 4)?;
    let mut offsets = Vec::new();
    let mut off = 8;
    let (width, name) = if &co.0 == b"co64" { (8, "co64") } else { (4, "stco") };
    for _ in 0..count {
        if off + width > p.len() {
            return Err(Mp4Error::runtime(format!("Truncated {name}")));
        }
        offsets.push(unpack(p, off, width)?);
        off += width;
    }
    Ok((entries, offsets))
}

/// `_build_sample_offsets(sizes, stsc_entries, chunk_offsets)`: where each sample starts in the file.
pub fn build_sample_offsets(sizes: &[u64], stsc: &[[u64; 3]], chunk_offsets: &[u64]) -> R<Vec<u64>> {
    let count = sizes.len();
    let mut out = vec![0u64; count];
    let mut sample = 0usize;
    let mut entry = 0usize;
    for (n, &chunk_offset) in chunk_offsets.iter().enumerate() {
        let chunk_no = n as u64 + 1;
        while entry + 1 < stsc.len() && chunk_no >= stsc[entry + 1][0] {
            entry += 1;
        }
        let [_, per_chunk, description] = *stsc.get(entry).ok_or_else(|| Mp4Error::new("IndexError", "list index out of range"))?;
        if description == 0 {
            return Err(Mp4Error::runtime("Invalid stsc sample description index"));
        }
        let mut cursor = chunk_offset;
        for _ in 0..per_chunk {
            if sample >= count {
                break;
            }
            out[sample] = cursor;
            cursor += sizes[sample];
            sample += 1;
        }
        if sample >= count {
            break;
        }
    }
    if sample != count {
        return Err(Mp4Error::runtime(format!("Could not map all video samples to chunks ({sample}/{count})")));
    }
    Ok(out)
}

/// `_build_pts(stts_runs, ctts_runs, sample_count)`: each sample's presentation time, the decode duration and the duration in ticks.
pub fn build_pts(stts: &[(u64, u64)], ctts: &[(u64, i64)], sample_count: usize) -> R<(Vec<i64>, i64, i64)> {
    let mut pts = Vec::new();
    let mut dts = 0i64;
    let mut cidx = 0usize;
    let (mut cleft, mut coff) = ctts.first().map(|(n, v)| (*n as i64, *v)).unwrap_or((0, 0));
    for &(count, delta) in stts {
        for _ in 0..count {
            if pts.len() >= sample_count {
                break;
            }
            pts.push(dts + coff);
            dts += delta as i64;
            if !ctts.is_empty() {
                cleft -= 1;
                if cleft <= 0 {
                    cidx += 1;
                    if let Some((n, v)) = ctts.get(cidx) {
                        (cleft, coff) = (*n as i64, *v);
                    }
                }
            }
        }
    }
    if pts.len() != sample_count {
        return Err(Mp4Error::runtime(format!("stts sample count mismatch ({}/{sample_count})", pts.len())));
    }
    let ticks = pts.iter().max().map(|m| m + 1).unwrap_or(dts);
    Ok((pts, dts, ticks))
}

/// The supported codecs (`_SMART_SUPPORTED_CODECS`).
pub const SUPPORTED_CODECS: [&[u8; 4]; 4] = [b"avc1", b"avc3", b"hvc1", b"hev1"];

/// The first video track's sample index (`_parse_visual_config`'s dict).
#[derive(Debug, Clone, PartialEq)]
pub struct Index {
    pub codec: [u8; 4],
    pub width: u64,
    pub height: u64,
    pub config: Vec<u8>,
    pub nal_length_size: usize,
    pub timescale: u64,
    pub sizes: Vec<u64>,
    pub offsets: Vec<u64>,
    pub pts: Vec<i64>,
    pub sync: Vec<usize>,
    pub duration: f64,
}

impl Index {
    fn is_avc(&self) -> bool {
        &self.codec == b"avc1" || &self.codec == b"avc3"
    }

    /// `"h264"` or `"hevc"` (`codec_name` and `raw_format`).
    pub fn codec_name(&self) -> &'static str {
        if self.is_avc() {
            "h264"
        } else {
            "hevc"
        }
    }

    /// Python's dict, its byte strings as Latin-1 text (`codec`) and hex (`config`).
    pub fn to_json(&self) -> Value {
        json!({
            "codec": self.codec.iter().map(|&b| char::from(b)).collect::<String>(), "codec_name": self.codec_name(), "raw_format": self.codec_name(),
            "width": self.width, "height": self.height, "config": hex(&self.config), "nal_length_size": self.nal_length_size,
            "timescale": self.timescale, "sizes": self.sizes, "offsets": self.offsets, "pts": self.pts, "sync": self.sync,
            "duration": self.duration, "sample_count": self.sizes.len(),
        })
    }
}

/// Bytes as lower-case hex.
pub fn hex(data: &[u8]) -> String {
    data.iter().map(|b| format!("{b:02x}")).collect()
}

/// `_parse_visual_config(moov)`: the first video track's index and codec configuration, `None` when the file has no supported video
/// track (a track that is not H.264 or H.265, or whose configuration is missing).
pub fn parse_visual_config(moov: &[u8]) -> R<Option<Index>> {
    let Some(moov_box) = boxes(moov, 0, None).into_iter().next() else { return Ok(None) };
    if &moov_box.0 != b"moov" {
        return Ok(None);
    }
    for trak in boxes(moov, moov_box.3, Some(moov_box.2)) {
        if &trak.0 != b"trak" {
            continue;
        }
        let mdia = child(moov, Some(trak), b"mdia");
        let Some(hdlr) = child(moov, mdia, b"hdlr") else { continue };
        let hp = payload(moov, hdlr);
        if hp.len() < 12 || &hp[8..12] != b"vide" {
            continue;
        }
        let minf = child(moov, mdia, b"minf");
        let stbl = child(moov, minf, b"stbl");
        let Some(stsd) = child(moov, stbl, b"stsd") else { continue };
        let sp = payload(moov, stsd);
        if sp.len() < 8 {
            continue;
        }
        if u32_at(sp, 4)? == 0 {
            continue;
        }
        let Some(first) = boxes(sp, 8, Some(sp.len())).into_iter().next() else { return Ok(None) };
        if !SUPPORTED_CODECS.contains(&&first.0) {
            return Ok(None);
        }
        let codec = first.0;
        let width = unpack(sp, first.1 + 32, 2)?;
        let height = unpack(sp, first.1 + 34, 2)?;
        let Some(cfg) = find_box_signature(sp, first, &[b"avcC", b"hvcC"]) else { return Ok(None) };
        let config = sp[cfg.3..cfg.2].to_vec();
        let avc = &codec == b"avc1" || &codec == b"avc3";
        let nal_length_size = if avc {
            if config.len() < 7 {
                return Ok(None);
            }
            usize::from(config[4] & 3) + 1
        } else {
            if config.len() < 23 {
                return Ok(None);
            }
            usize::from(config[21] & 3) + 1
        };
        let stts = parse_stts(moov, stbl)?;
        let ctts = parse_ctts(moov, stbl);
        let sizes = parse_sample_sizes(moov, stbl)?;
        let (stsc, chunk_offsets) = parse_chunk_map(moov, stbl)?;
        let offsets = build_sample_offsets(&sizes, &stsc, &chunk_offsets)?;
        let (pts, decode_duration, _ticks) = build_pts(&stts, &ctts, sizes.len())?;
        let sync = parse_sync_samples(moov, stbl, sizes.len());
        let timescale = parse_mdhd_timescale(moov, mdia)?;
        if timescale == 0 || offsets.is_empty() {
            return Ok(None);
        }
        return Ok(Some(Index {
            codec,
            width,
            height,
            config,
            nal_length_size,
            timescale,
            sizes,
            offsets,
            pts,
            sync,
            duration: decode_duration as f64 / timescale as f64,
        }));
    }
    Ok(None)
}

/// One length-prefixed run (`>H` length, then the bytes) at `off`, `None` when it does not fit.
fn run_at(config: &[u8], off: &mut usize) -> Option<Vec<u8>> {
    if *off + 2 > config.len() {
        return None;
    }
    let n = unpack(config, *off, 2).ok()? as usize;
    *off += 2;
    if *off + n > config.len() {
        return None;
    }
    let out = config[*off..*off + n].to_vec();
    *off += n;
    Some(out)
}

/// `_avcc_parameter_sets(config)`: an H.264 configuration's SPS and PPS units.
pub fn avcc_parameter_sets(config: &[u8]) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    if config.len() < 7 {
        return out;
    }
    let count = config[5] & 0x1F;
    let mut off = 6;
    for _ in 0..count {
        match run_at(config, &mut off) {
            Some(unit) => out.push(unit),
            None => break,
        }
    }
    if off < config.len() {
        let pps = config[off];
        off += 1;
        for _ in 0..pps {
            match run_at(config, &mut off) {
                Some(unit) => out.push(unit),
                None => break,
            }
        }
    }
    out
}

/// `_hvcc_parameter_sets(config)`: an H.265 configuration's VPS, SPS and PPS units.
pub fn hvcc_parameter_sets(config: &[u8]) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    if config.len() < 23 {
        return out;
    }
    let count = config[22];
    let mut off = 23;
    for _ in 0..count {
        if off + 3 > config.len() {
            break;
        }
        off += 1; // completeness, reserved, the unit type
        let nals = unpack(config, off, 2).expect("checked");
        off += 2;
        for _ in 0..nals {
            match run_at(config, &mut off) {
                Some(unit) => out.push(unit),
                None => break,
            }
        }
    }
    out
}

/// `_sample_to_annexb(sample, nal_length_size)`: a sample's length-prefixed units with start codes instead.
pub fn sample_to_annexb(sample: &[u8], nal_length_size: usize) -> R<Vec<u8>> {
    let mut out = Vec::new();
    let mut pos = 0;
    let nls = nal_length_size;
    while pos + nls <= sample.len() {
        let n = sample[pos..pos + nls].iter().fold(0u128, |acc, b| (acc << 8) | u128::from(*b));
        pos += nls;
        if n == 0 || pos as u128 + n > sample.len() as u128 {
            return Err(Mp4Error::runtime("Invalid MP4 NAL length"));
        }
        let n = n as usize;
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(&sample[pos..pos + n]);
        pos += n;
    }
    if pos != sample.len() {
        return Err(Mp4Error::runtime("Invalid MP4 NAL tail"));
    }
    Ok(out)
}

/// `_make_annexb_stream(index, blob, start_sample, end_sample)`: the parameter sets and samples `start..=end` (read as one run of bytes
/// from the first sample's offset) as one stream.
pub fn make_annexb_stream(index: &Index, blob: &[u8], start: usize, end: usize) -> R<Vec<u8>> {
    let params = if index.is_avc() { avcc_parameter_sets(&index.config) } else { hvcc_parameter_sets(&index.config) };
    let mut out = Vec::new();
    for nal in params {
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(&nal);
    }
    let list = |i: usize, v: &[u64]| v.get(i).copied().ok_or_else(|| Mp4Error::new("IndexError", "list index out of range"));
    let base = list(start, &index.offsets)? as i128;
    for i in start..=end {
        let a = list(i, &index.offsets)? as i128 - base;
        let b = a + list(i, &index.sizes)? as i128;
        if a < 0 || b > blob.len() as i128 {
            return Err(Mp4Error::runtime("Fetched GOP range does not contain all requested samples"));
        }
        out.extend(sample_to_annexb(&blob[a as usize..b as usize], index.nal_length_size)?);
    }
    Ok(out)
}

/// What a snapshot at one time decodes (`_smart_plan_target`'s answer): the sample nearest the time, the samples read (from a key
/// frame), the target's place among them in presentation order, and the bytes to fetch.
#[derive(Debug, Clone, PartialEq)]
pub struct Plan {
    pub target: usize,
    pub start: usize,
    pub end: usize,
    pub rank: usize,
    pub start_byte: u64,
    pub end_byte: u64,
}

/// `_smart_plan_target(index, target_seconds, keyframe_only=)`: with `keyframe_only`, the key frame nearest the time alone; otherwise
/// from the key frame before the sample nearest the time to eight samples past it.
pub fn plan_target(index: &Index, target_seconds: f64, keyframe_only: bool) -> R<Plan> {
    let times = &index.pts;
    let target_ticks = (target_seconds.max(0.0) * index.timescale as f64) as i64;
    let count = index.sizes.len();
    let mut order: Vec<usize> = (0..count).collect();
    order.sort_by_key(|&i| times[i]);
    let sorted: Vec<i64> = order.iter().map(|&i| times[i]).collect();
    let k = sorted.partition_point(|&t| t < target_ticks);
    let list_err = || Mp4Error::new("IndexError", "list index out of range");
    let target = if k == 0 {
        *order.first().ok_or_else(list_err)?
    } else if k >= order.len() {
        *order.last().ok_or_else(list_err)?
    } else {
        let (a, b) = (order[k - 1], order[k]);
        if (times[a] - target_ticks).abs() <= (times[b] - target_ticks).abs() {
            a
        } else {
            b
        }
    };
    let sync = &index.sync;
    if sync.is_empty() {
        return Err(Mp4Error::runtime("MP4 has no sync-sample table"));
    }
    let time_of = |i: usize| times.get(i).copied().ok_or_else(list_err);
    let (start, end, rank) = if keyframe_only {
        let mut best = sync[0];
        let mut best_gap = (time_of(best)? - target_ticks).abs();
        for &s in &sync[1..] {
            let gap = (time_of(s)? - target_ticks).abs();
            if gap < best_gap {
                (best, best_gap) = (s, gap);
            }
        }
        (best, best, 0)
    } else {
        let sk = bisect_right(sync, target) as i64 - 1;
        let start = sync[sk.max(0) as usize];
        let end = (count - 1).min(target + 8);
        let mut selected: Vec<usize> = (start..=end).collect();
        for &i in &selected {
            time_of(i)?;
        }
        selected.sort_by_key(|&i| times[i]);
        let rank = selected.iter().position(|&i| i == target).ok_or_else(|| Mp4Error::new("ValueError", format!("{target} is not in list")))?;
        (start, end, rank)
    };
    let list = |i: usize, v: &[u64]| v.get(i).copied().ok_or_else(list_err);
    let start_byte = list(start, &index.offsets)?;
    let end_byte = list(end, &index.offsets)? + list(end, &index.sizes)?;
    Ok(Plan { target, start, end, rank, start_byte, end_byte })
}

/// `bisect.bisect_right(a, x)`, probing as Python probes (the key frames are in file order, which a damaged file need not keep sorted).
fn bisect_right(a: &[usize], x: usize) -> usize {
    let (mut lo, mut hi) = (0, a.len());
    while lo < hi {
        let mid = (lo + hi) / 2;
        if x < a[mid] {
            hi = mid;
        } else {
            lo = mid + 1;
        }
    }
    lo
}

/// The contact sheet's grid (`ROWS`, `COLS`), and the sheet's width and padding.
pub const ROWS: usize = 6;
pub const COLS: usize = 6;
pub const COUNT: usize = ROWS * COLS;
pub const OUT_WIDTH: i64 = 1536;
pub const PADDING: i64 = 5;

/// `target_times(duration)`: the 36 snapshot times, from 2 % to 98 %.
pub fn target_times(duration: f64) -> Vec<f64> {
    if duration > 0.0 {
        (0..COUNT).map(|i| duration * (0.02 + 0.96 * i as f64 / (COUNT - 1) as f64)).collect()
    } else {
        Vec::new()
    }
}

/// `target_size(width, height, frame_width)`: a snapshot's size, a contact-sheet cell's width without `frame_width`, else that width (or
/// the video's own when narrower), the height in proportion.
pub fn target_size(width: i64, height: i64, frame_width: Option<i64>) -> (i64, i64) {
    let tw = match frame_width {
        None => (((OUT_WIDTH - PADDING * (COLS as i64 - 1)) as f64 / COLS as f64) as i64).max(1),
        Some(fw) => fw.max(1).min(width.max(1)),
    };
    let th = (((i128::from(tw) * i128::from(height)) as f64 / width.max(1) as f64) as i64).max(1);
    (tw, th)
}
