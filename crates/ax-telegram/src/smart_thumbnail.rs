//! The thumbnail engine's direct MP4 snapshot run (`media_manager/mm_thumbnail_engine.py`: `_read_cached_moov_for_source`,
//! `_decode_gop_image`, `_smart_thumbnail_from_telegram_once`, `_smart_thumbnail_from_telegram`): the 36 snapshot frames of an MP4
//! read from Telegram sample by sample. The index comes from the permanent playback-index cache when an earlier scan saved it, else
//! from the video; each frame's key frame and the samples up to it are fetched and decoded in memory (FFmpeg reading the elementary
//! stream on its stdin, never seeking Telegram again), a frame several times wanted is decoded once, a failed one is tried once more,
//! and a set that collapsed to a few distinct frames is taken again from whole GOPs when that gives more.
//!
//! Python decodes with PyAV when it is loaded; the app never loads it into its own process, so FFmpeg's path is the one that runs, and
//! the only one here. The images, the JPEG files, the cache's reads and writes and the callbacks are the host's.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use ax_config::pyfmt::{is_py_space, py_int_str};
use serde_json::Value;

use crate::media_manager::human_size;
use crate::mp4_index::{load_moov, make_annexb_stream, parse_visual_config, plan_target, target_size, target_times, Index, Plan, RangeSource, COUNT};
use crate::thumbnail_capture::PyError;

/// `JPEG_QUALITY`: the frames' quality when none is asked.
pub const JPEG_QUALITY: i64 = 95;
/// The in-memory decode's time limit, in seconds.
pub const DECODE_TIMEOUT: u64 = 30;

/// A finished program: its exit code, stdout and stderr.
pub type Finished = (i32, Vec<u8>, Vec<u8>);

/// What a direct snapshot run asks of the app.
pub trait SmartHost: RangeSource + Sync {
    /// A decoded frame (Pillow's `Image`).
    type Image: Clone + Send;
    /// `source.archive_x_cache_key`: the channel and message the playback-index cache files the video under.
    fn cache_key(&self) -> Option<Vec<i64>>;
    /// `playback_index_cache.read_manifest(channel, message, size)` (`None` too for one that raised).
    fn read_manifest(&self, channel: i64, message: i64, size: i64) -> Option<Value>;
    /// `playback_index_cache.load_segment(channel, message, size, segment, segment_size)`
    fn load_segment(&self, channel: i64, message: i64, size: i64, segment: i64, segment_size: i64) -> Option<Vec<u8>>;
    /// `playback_index_cache.SEGMENT_SIZE`
    fn segment_size(&self) -> i64;
    /// `persist_index_segments(source, key, index, moov_bytes, moov_offset)` (its failure is ignored).
    fn persist_index(&self, index: &Index, moov: &[u8], moov_offset: u64);
    /// `find_app_ffmpeg()`
    fn ffmpeg(&self) -> Option<String>;
    /// `subprocess.run(cmd, input=, timeout=)`: the exit code, stdout and stderr, `Ok(None)` when it ran out of time.
    fn decode_run(&self, cmd: &[String], input: &[u8], timeout: u64) -> Result<Option<Finished>, PyError>;
    /// `Image.open(io.BytesIO(data)).convert("RGB").copy()`
    fn open_jpeg(&self, data: &[u8]) -> Result<Self::Image, PyError>;
    /// `image.save(path, "JPEG", quality=, optimize=False)`
    fn save_jpeg(&self, image: &Self::Image, path: &Path, quality: i64) -> Result<(), PyError>;
    /// `poster_callback(image.copy())`: `None` with no callback, else whether it took the frame (`published is not False`) or what it
    /// raised.
    fn poster(&self, image: &Self::Image) -> Option<Result<bool, PyError>>;
    /// `progress_callback(done, total)`, `None` with no callback (what it raises is ignored).
    fn progress(&self, done: usize, total: usize) -> Option<()>;
    /// `print(text, end=end)`
    fn write(&self, text: &str, end: &str);
    /// `time.perf_counter()`
    fn perf_counter(&self) -> f64;
    /// `source.bytes_received`
    fn bytes_received(&self) -> u64;
    /// `source.rpc_requests`
    fn rpc_requests(&self) -> u64;
    /// `_snapshot_frame_diversity(frames_dir)`: the frames and how many look distinct.
    fn diversity(&self, frames_dir: &Path) -> (usize, usize);
}

fn runtime(text: impl Into<String>) -> PyError {
    ("RuntimeError".into(), text.into())
}

/// `int(v)` as a cache manifest's number, `None` where Python's `int` raises.
fn int_of(v: Option<&Value>) -> Option<i64> {
    match v? {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().filter(|f| f.is_finite()).map(|f| f.trunc() as i64)),
        Value::Bool(b) => Some(i64::from(*b)),
        Value::String(s) => py_int_str(s).ok(),
        _ => None,
    }
}

/// `_read_cached_moov_for_source(source)`: the index an earlier scan saved, from the cache's manifest and byte segments, with where it
/// starts and its sample tables; `None` when any part is missing, partial or broken.
pub fn read_cached_moov<H: SmartHost>(host: &H) -> Option<(Vec<u8>, u64, Index)> {
    let key = host.cache_key()?;
    let size = host.size();
    if key.len() < 2 || size <= 0 {
        return None;
    }
    let (channel, message) = (key[0], key[1]);
    let manifest = host.read_manifest(channel, message, size)?;
    let manifest = manifest.as_object()?;
    let moov_offset = match manifest.get("moov_offset") {
        None => -1,
        some => int_of(some)?,
    };
    let moov_size = match manifest.get("moov_size") {
        None => 0,
        some => int_of(some)?,
    };
    if moov_offset < 0 || moov_size <= 8 || moov_offset + moov_size > size {
        return None;
    }
    let seg = host.segment_size();
    if seg == 0 {
        return None;
    }
    let first = moov_offset.div_euclid(seg);
    let last = (moov_offset + moov_size - 1).div_euclid(seg);
    let mut blob = Vec::new();
    for segment_no in first..=last {
        let segment = host.load_segment(channel, message, size, segment_no, seg)?;
        let segment_start = segment_no * seg;
        let begin = moov_offset.max(segment_start);
        let finish = (moov_offset + moov_size).min(segment_start + segment.len() as i64);
        if finish <= begin {
            return None;
        }
        blob.extend_from_slice(&segment[(begin - segment_start) as usize..(finish - segment_start) as usize]);
    }
    if blob.len() as i64 != moov_size {
        return None;
    }
    let parsed = parse_visual_config(&blob).ok()??;
    if parsed.sync.is_empty() || parsed.offsets.is_empty() || parsed.sizes.is_empty() {
        return None;
    }
    Some((blob, moov_offset as u64, parsed))
}

/// `_decode_gop_image`'s FFmpeg command: the elementary stream on stdin, the frame of the given rank out as one JPEG.
pub fn gop_decode_command(ffmpeg: &str, raw_format: &str, rank: usize, tw: i64, th: i64) -> Vec<String> {
    [
        ffmpeg,
        "-hide_banner",
        "-loglevel",
        "error",
        "-f",
        raw_format,
        "-i",
        "pipe:0",
        "-vf",
        &format!("select=eq(n\\,{rank}),scale={tw}:{th}:flags=lanczos"),
        "-frames:v",
        "1",
        "-f",
        "image2pipe",
        "-vcodec",
        "mjpeg",
        "-q:v",
        "5",
        "-threads",
        "1",
        "pipe:1",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect()
}

/// `_decode_gop_image(index, annexb, target_rank, tw, th)` (FFmpeg's path): the frame of `rank` among those the samples decode to.
pub fn decode_gop<H: SmartHost>(host: &H, index: &Index, annexb: &[u8], rank: usize, tw: i64, th: i64) -> Result<H::Image, PyError> {
    let ffmpeg = host.ffmpeg().filter(|f| !f.is_empty()).ok_or_else(|| runtime("FFmpeg is required when PyAV is unavailable"))?;
    let raw_format = index.codec_name();
    let cmd = gop_decode_command(&ffmpeg, raw_format, rank, tw, th);
    let Some((code, stdout, stderr)) = host.decode_run(&cmd, annexb, DECODE_TIMEOUT)? else {
        return Err(runtime(format!("FFmpeg in-memory GOP decode timeout at frame {rank}")));
    };
    if code != 0 || stdout.is_empty() {
        let err = String::from_utf8_lossy(&stderr);
        let err = err.trim_matches(is_py_space);
        let count = err.chars().count();
        return Err(runtime(if err.is_empty() {
            format!("FFmpeg GOP decode exited with code {code}")
        } else {
            err.chars().skip(count.saturating_sub(1600)).collect()
        }));
    }
    host.open_jpeg(&stdout).map_err(|_| runtime("FFmpeg returned invalid JPEG for GOP frame"))
}

/// A run's options (`frames_dir=`, `keyframe_only=`, `worker_count=`, `frame_width=`, `frame_quality=`).
pub struct SmartOptions<'a> {
    pub output: &'a Path,
    pub frames_dir: Option<&'a Path>,
    pub keyframe_only: Option<bool>,
    pub worker_count: Option<i64>,
    pub frame_width: Option<i64>,
    pub frame_quality: Option<i64>,
}

type Job<I> = (usize, Option<I>, u64, u64, Option<String>);

fn class_text(e: crate::mp4_index::Mp4Error) -> PyError {
    (e.class, e.text)
}

fn os_error(e: std::io::Error) -> PyError {
    ("OSError".into(), e.to_string())
}

/// `_smart_thumbnail_from_telegram_once(...)`: `Ok(false)` when the video has no usable index (the caller then takes FFmpeg's path),
/// `Ok(true)` once all 36 frames and the representative one are saved. `prepared` is an index and its bytes the caller already has;
/// `quiet` leaves out the progress lines.
pub fn smart_thumbnail_once<H: SmartHost>(host: &H, opts: &SmartOptions<'_>, prepared: Option<(Index, Vec<u8>)>, quiet: bool) -> Result<bool, PyError> {
    let t0 = host.perf_counter();
    let (moov, moov_offset, index) = match prepared {
        Some((index, moov)) => (moov, 0, Some(index)),
        None => match read_cached_moov(host) {
            Some((moov, offset, index)) => (moov, offset, Some(index)),
            None => {
                let (moov, offset) = load_moov(host).map_err(class_text)?;
                let index = parse_visual_config(&moov).map_err(class_text)?;
                (moov, offset, index)
            }
        },
    };
    let Some(index) = index else { return Ok(false) };
    let (width, height, duration) = (index.width as i64, index.height as i64, index.duration);
    if width <= 0 || height <= 0 || duration <= 0.0 {
        return Ok(false);
    }
    if opts.keyframe_only == Some(true)
        && (index.sync.is_empty()
            || index.offsets.is_empty()
            || index.sizes.is_empty()
            || index.pts.is_empty()
            || index.offsets.len() != index.sizes.len()
            || index.pts.len() != index.sizes.len())
    {
        return Ok(false);
    }
    host.persist_index(&index, &moov, moov_offset);
    let quality = opts.frame_quality.map_or(JPEG_QUALITY, |q| q.clamp(50, 100));
    let targets = target_times(duration);
    if targets.len() != COUNT {
        return Err(runtime(format!("Snapshot target count is {}; expected {COUNT}", targets.len())));
    }
    let mut plans: Vec<Plan> = Vec::new();
    for (idx, &target) in targets.iter().enumerate() {
        match plan_target(&index, target, opts.keyframe_only.unwrap_or(false)) {
            Ok(plan) => plans.push(plan),
            Err(_) if opts.keyframe_only == Some(true) => return Ok(false),
            Err(e) => return Err(runtime(format!("Could not plan snapshot frame {}: {}", idx + 1, e.text))),
        }
    }
    let say = |text: &str| {
        if !quiet {
            host.write(text, "\n");
        }
    };
    say("Individual MP4 snapshot extraction enabled.");
    say("36 independent video-derived frames sampled across the full duration.");
    say("No Telegram preview images are used. No full video download is created.");
    say(&format!("Metadata: {} moov | {width}x{height} | {} | {:.2} min", human_size(moov.len() as f64), index.codec_name(), duration / 60.0));
    let workers = opts.worker_count.filter(|w| *w != 0).unwrap_or(2).clamp(1, 4) as usize;
    say(&format!("36 targets -> up to {workers} concurrent keyframe fetch/decode workers"));
    let (tw, th) = target_size(width, height, opts.frame_width);
    let cache: Mutex<HashMap<(usize, usize, usize), H::Image>> = Mutex::new(HashMap::new());
    // the samples of one frame fetched and decoded (`Err` with the exception's class and text)
    let fetch = |plan: &Plan| -> Result<(H::Image, u64), PyError> {
        let blob = host.get_range(plan.start_byte, plan.end_byte - plan.start_byte).map_err(|e| class_text(e.into()))?;
        let annexb = make_annexb_stream(&index, &blob, plan.start, plan.end).map_err(class_text)?;
        Ok((decode_gop(host, &index, &annexb, plan.rank, tw, th)?, blob.len() as u64))
    };
    let job = |idx: usize| -> Job<H::Image> {
        let plan = &plans[idx];
        let requested = plan.end_byte - plan.start_byte;
        let key = (plan.start, plan.end, plan.rank);
        if let Some(img) = cache.lock().unwrap().get(&key).cloned() {
            return (idx, Some(img), 0, 0, None);
        }
        match fetch(plan) {
            Ok((img, received)) => {
                cache.lock().unwrap().insert(key, img.clone());
                (idx, Some(img), received, requested, None)
            }
            Err((class, text)) => (idx, None, 0, requested, Some(format!("{class}: {text}"))),
        }
    };
    let finished: Vec<Job<H::Image>> = if workers <= 1 {
        (0..plans.len()).map(job).collect()
    } else {
        let (tx, rx) = std::sync::mpsc::channel();
        let next = std::sync::atomic::AtomicUsize::new(0);
        std::thread::scope(|scope| {
            for _ in 0..workers.min(COUNT) {
                let (tx, next, job, count) = (tx.clone(), &next, &job, plans.len());
                scope.spawn(move || loop {
                    let at = next.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    if at >= count {
                        break;
                    }
                    let _ = tx.send(job(at));
                });
            }
        });
        drop(tx);
        rx.into_iter().collect()
    };
    let mut results: Vec<Option<H::Image>> = vec![None; COUNT];
    let mut failures: Vec<(usize, Option<String>)> = Vec::new();
    let mut poster_published = false;
    let publish = |image: &H::Image, published: &mut bool| {
        if *published {
            return;
        }
        match host.poster(image) {
            None => {}
            Some(Ok(took)) => *published = took,
            Some(Err((class, text))) => say(&format!("Provisional poster publish failed: {class}: {text}")),
        }
    };
    let count_good = |results: &[Option<H::Image>]| results.iter().filter(|r| r.is_some()).count();
    let (mut done, mut total_payload) = (0usize, 0u64);
    for (idx, img, received, _requested, err) in finished {
        done += 1;
        total_payload += received;
        match img {
            Some(img) => {
                publish(&img, &mut poster_published);
                results[idx] = Some(img);
                let _ = host.progress(count_good(&results), COUNT);
            }
            None => failures.push((idx, err)),
        }
        if !quiet {
            host.write(
                &format!("\rFrames: {done:2}/{COUNT} | Telegram video data: {:>9} | Elapsed: {:5.1}s", human_size(total_payload as f64), host.perf_counter() - t0),
                "",
            );
        }
    }
    say("");
    if !failures.is_empty() {
        say(&format!("Snapshot decoder failures: {} frame(s). Retrying once...", failures.len()));
        for (idx, _) in &failures {
            let plan = &plans[*idx];
            let key = (plan.start, plan.end, plan.rank);
            if let Some(img) = cache.lock().unwrap().get(&key).cloned() {
                results[*idx] = Some(img);
                let _ = host.progress(count_good(&results), COUNT);
                continue;
            }
            match fetch(plan) {
                Ok((img, _)) => {
                    results[*idx] = Some(img.clone());
                    publish(&img, &mut poster_published);
                    let _ = host.progress(count_good(&results), COUNT);
                }
                Err((class, text)) => say(&format!("Frame {} retry failed: {class}: {text}", idx + 1)),
            }
        }
    }
    let good = count_good(&results);
    if good != COUNT {
        let missing: Vec<String> = results.iter().enumerate().filter(|(_, r)| r.is_none()).map(|(i, _)| (i + 1).to_string()).collect();
        let preview = format!("{}{}", missing.iter().take(8).cloned().collect::<Vec<_>>().join(", "), if missing.len() > 8 { "…" } else { "" });
        return Err(runtime(format!("Snapshot extraction incomplete: {good}/{COUNT} frames; missing frame indexes: {preview}")));
    }
    let rep = results[COUNT / 2].clone().ok_or_else(|| runtime("The representative snapshot frame could not be generated"))?;
    if let Some(dir) = opts.frames_dir {
        fs::create_dir_all(dir).map_err(os_error)?;
        for entry in fs::read_dir(dir).map_err(os_error)?.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with("frame_") && name.ends_with(".jpg") {
                let _ = fs::remove_file(entry.path());
            }
        }
        for (idx, img) in results.iter().enumerate() {
            let img = img.as_ref().ok_or_else(|| runtime(format!("Snapshot frame {} is unavailable", idx + 1)))?;
            host.save_jpeg(img, &dir.join(format!("frame_{:02}.jpg", idx + 1)), quality)?;
        }
    }
    if let Some(parent) = opts.output.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent).map_err(os_error)?;
    }
    host.save_jpeg(&rep, opts.output, quality)?;
    let elapsed = host.perf_counter() - t0;
    say(&format!("Individual snapshots captured: {good}/{COUNT} frames"));
    say(&format!("Telegram video data received: {}", human_size(host.bytes_received() as f64)));
    say(&format!("Telegram range RPCs: {}", host.rpc_requests()));
    say(&format!("Snapshot capture time: {elapsed:.2}s"));
    say(&format!("Representative snapshot saved: {}", opts.output.display()));
    Ok(true)
}

/// `path.with_name(path.name + suffix)`
fn with_suffix_name(path: &Path, add: &str) -> PathBuf {
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    path.with_file_name(format!("{name}{add}"))
}

/// `_smart_thumbnail_from_telegram(...)`: one run, and when its frames collapsed to a quarter or fewer distinct ones (of eight or more),
/// a second from whole GOPs in folders of its own, kept only when it gives as many frames and more distinct ones.
pub fn smart_thumbnail<H: SmartHost>(host: &H, opts: &SmartOptions<'_>) -> Result<bool, PyError> {
    let initial = smart_thumbnail_once(host, opts, None, false)?;
    if !initial || opts.keyframe_only == Some(true) {
        return Ok(initial);
    }
    let Some(frames) = opts.frames_dir else { return Ok(initial) };
    let (frame_count, unique) = host.diversity(frames);
    let threshold = 4.max((frame_count as f64 * 0.25) as usize);
    if frame_count < 8 || unique > threshold {
        return Ok(initial);
    }
    let retry_frames = with_suffix_name(frames, ".gop-retry");
    let out_name = opts.output.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let (stem, suffix) = ax_core::split_names::stem_suffix(&out_name);
    let retry_output = opts.output.with_file_name(format!("{stem}.gop-retry{suffix}"));
    let _ = fs::remove_dir_all(&retry_frames);
    let _ = fs::remove_file(&retry_output);
    let retry_opts = SmartOptions { output: &retry_output, frames_dir: Some(&retry_frames), keyframe_only: Some(false), ..*opts };
    let outcome = (|| -> Result<bool, PyError> {
        let retried = smart_thumbnail_once(host, &retry_opts, None, false)?;
        let (retry_count, retry_unique) = host.diversity(&retry_frames);
        if retried && retry_count >= frame_count && retry_unique > unique {
            let _ = fs::remove_dir_all(frames);
            fs::rename(&retry_frames, frames).map_err(os_error)?;
            fs::rename(&retry_output, opts.output).map_err(os_error)?;
            host.write(&format!("Preview frame diversity recovered: {unique}/{frame_count} -> {retry_unique}/{retry_count} distinct frames"), "\n");
            return Ok(true);
        }
        host.write(
            &format!("Preview GOP fallback did not improve diversity ({unique}/{frame_count} -> {retry_unique}/{retry_count}); retaining first usable snapshot set"),
            "\n",
        );
        Ok(initial)
    })();
    let answer = outcome.unwrap_or_else(|(class, text)| {
        host.write(&format!("Preview GOP fallback failed; retaining first usable snapshot set: {class}: {text}"), "\n");
        initial
    });
    let _ = fs::remove_dir_all(&retry_frames);
    let _ = fs::remove_file(&retry_output);
    Ok(answer)
}
