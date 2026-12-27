//! The thumbnail engine's range bridge (`media_manager/mm_thumbnail_engine.py`: `RangeHandler`, `TelegramHTTPServer`,
//! `start_temp_http_server`): a server on 127.0.0.1 that serves one Telegram video to FFmpeg as a seekable file. It advertises
//! `Accept-Ranges: bytes`, answers a seek with 206 and `Content-Range` (at most 16 MiB a response), and streams the whole video
//! in order at `/stream`.
//!
//! [`respond`] answers one request, byte for byte as Python's `http.server` (HTTP/1.0, one request a connection), including its
//! error pages and its replies to a broken request. [`Bridge`] runs it on a port of its own until it is stopped.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::SystemTime;

use ax_config::pyfmt::{is_py_space, py_repr_str};

/// `RangeHandler.MAX_RESPONSE`: the most one response carries.
pub const MAX_RESPONSE: i64 = 16 * 1024 * 1024;
/// `server_version`
pub const SERVER_VERSION: &str = "TelegramVLCBridge/1.0";
/// The longest request or header line `http.server` reads.
const MAX_LINE: usize = 65536;
/// The most header lines `http.client.parse_headers` takes.
const MAX_HEADERS: usize = 100;

/// A Python exception: its class and text.
pub type PyError = (String, String);

/// The video the bridge serves (`DirectTelegramRangeSource`'s side of it).
pub trait BridgeSource: Send + Sync + 'static {
    /// `source.size`
    fn size(&self) -> i64;
    /// `source.mime`
    fn mime(&self) -> String;
    /// `source.CHUNK`
    fn chunk(&self) -> i64;
    /// `source.get_range_sync(start, length)`
    fn get_range(&self, start: i64, length: i64) -> Result<Vec<u8>, PyError>;
    /// `source._get_chunk_sync(index)`
    fn get_chunk(&self, index: i64) -> Result<Vec<u8>, PyError>;
    /// `print(line, flush=True)`
    fn print(&self, line: &str);
}

/// `http.HTTPStatus`'s phrase and explanation of a code the bridge sends.
fn status_text(code: u16) -> (&'static str, &'static str) {
    match code {
        200 => ("OK", "Request fulfilled, document follows"),
        206 => ("Partial Content", "Partial content follows"),
        400 => ("Bad Request", "Bad request syntax or unsupported method"),
        404 => ("Not Found", "Nothing matches the given URI"),
        414 => ("URI Too Long", "URI is too long"),
        416 => ("Range Not Satisfiable", "Cannot satisfy request range"),
        431 => ("Request Header Fields Too Large", "The server is unwilling to process the request because its header fields are too large"),
        501 => ("Not Implemented", "Server does not support this operation"),
        502 => ("Bad Gateway", "Invalid responses from another server/proxy"),
        505 => ("HTTP Version Not Supported", "Cannot fulfill request"),
        _ => ("", ""),
    }
}

/// `html.escape(text, quote=False)`
fn escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

/// Latin-1 text as bytes (every character of the bridge's texts is in it: they come from a request read as Latin-1).
fn latin1(text: &str) -> Vec<u8> {
    text.chars().map(|c| u32::from(c).min(255) as u8).collect()
}

/// One response as `BaseHTTPRequestHandler` writes it: a status line and headers, except to an HTTP/0.9 request, which gets none.
struct Reply {
    head: Vec<u8>,
    plain: bool,
}

impl Reply {
    fn new(plain: bool) -> Self {
        Reply { head: Vec::new(), plain }
    }

    /// `send_response(code, message)`: the status line, `Server` and `Date`.
    fn status(&mut self, code: u16, message: Option<&str>) {
        if self.plain {
            return;
        }
        let message = message.unwrap_or(status_text(code).0);
        self.head.extend(latin1(&format!("HTTP/1.0 {code} {message}\r\n")));
        self.header("Server", &format!("{SERVER_VERSION} Python"));
        self.header("Date", &httpdate::fmt_http_date(SystemTime::now()));
    }

    fn header(&mut self, name: &str, value: &str) {
        if !self.plain {
            self.head.extend(latin1(&format!("{name}: {value}\r\n")));
        }
    }

    /// `end_headers()`: the headers written.
    fn end(mut self, out: &mut impl Write) {
        if !self.plain {
            self.head.extend(b"\r\n");
        }
        let _ = out.write_all(&self.head);
        let _ = out.flush();
    }
}

/// `send_error(code, message, explain)`: the error page (not to a `HEAD`).
fn send_error(out: &mut impl Write, plain: bool, head_request: bool, code: u16, message: Option<&str>, explain: Option<&str>) {
    let (short, long) = status_text(code);
    let message = message.unwrap_or(short);
    let explain = explain.unwrap_or(long);
    let mut reply = Reply::new(plain);
    reply.status(code, Some(message));
    reply.header("Connection", "close");
    let body = format!(
        "<!DOCTYPE HTML>\n<html lang=\"en\">\n    <head>\n        <meta charset=\"utf-8\">\n        <title>Error response</title>\n    </head>\n    <body>\n        <h1>Error response</h1>\n        <p>Error code: {code}</p>\n        <p>Message: {}.</p>\n        <p>Error code explanation: {code} - {}.</p>\n    </body>\n</html>\n",
        escape(message),
        escape(explain)
    );
    reply.header("Content-Type", "text/html;charset=utf-8");
    reply.header("Content-Length", &body.len().to_string());
    reply.end(out);
    if !head_request {
        let _ = out.write_all(body.as_bytes());
        let _ = out.flush();
    }
}

/// `readline(65537)` read as Latin-1: a line with its ending, at most that many bytes.
fn read_line(input: &mut impl BufRead) -> Vec<u8> {
    let mut line = Vec::new();
    let _ = input.by_ref().take(MAX_LINE as u64 + 1).read_until(b'\n', &mut line);
    line
}

fn text(bytes: &[u8]) -> String {
    bytes.iter().map(|&b| char::from(b)).collect()
}

/// `email`'s header block as `http.client.parse_headers` reads it: the value of the first `Range` header (`""` when none), or the
/// 431 a line too long or too many headers bring.
fn read_range_header(input: &mut impl BufRead) -> Result<String, (&'static str, String)> {
    let mut lines = Vec::new();
    let mut count = 0;
    loop {
        let line = read_line(input);
        if line.len() > MAX_LINE {
            return Err(("Line too long", format!("got more than {MAX_LINE} bytes when reading header line")));
        }
        // the blank line that ends them counts too
        count += 1;
        if count > MAX_HEADERS {
            return Err(("Too many headers", format!("got more than {MAX_HEADERS} headers")));
        }
        if line.is_empty() || line == b"\r\n" || line == b"\n" {
            break;
        }
        lines.push(text(&line));
    }
    // `email`'s parser: `Name: value` lines, a line starting with a space or tab continuing the one before, and the first line of
    // neither kind ending the headers
    let mut headers: Vec<(String, String)> = Vec::new();
    for line in lines {
        if line.starts_with([' ', '\t']) {
            match headers.last_mut() {
                Some(last) => last.1.push_str(&line),
                None => break,
            }
            continue;
        }
        let Some(colon) = line.find(':') else { break };
        let name = &line[..colon];
        if !name.chars().all(|c| ('\x21'..='\x7e').contains(&c)) {
            break;
        }
        headers.push((name.to_string(), line[colon + 1..].trim_start_matches([' ', '\t']).to_string()));
    }
    Ok(headers
        .into_iter()
        .find(|(n, _)| n.eq_ignore_ascii_case("range"))
        .map(|(_, v)| v.trim_end_matches(['\r', '\n']).to_string())
        .unwrap_or_default())
}

/// The request line as `parse_request` reads it: the method, the path and whether it is HTTP/0.9, or the error it answers. (Python
/// 3.13's reading: an error always has its status line and headers, and an HTTP/0.9 request no headers to read; 3.12 still sent a
/// broken request's error bare and read HTTP/0.9's headers.)
enum Request {
    Ok { command: String, path: String, plain: bool },
    Error { code: u16, message: String },
    Nothing,
}

fn parse_request_line(raw: &[u8]) -> Request {
    let line = text(raw);
    let line = line.trim_end_matches(['\r', '\n']);
    let words: Vec<&str> = line.split(is_py_space).filter(|w| !w.is_empty()).collect();
    if words.is_empty() {
        return Request::Nothing;
    }
    if words.len() >= 3 {
        let version = words[words.len() - 1];
        let number = version.strip_prefix("HTTP/").and_then(|base| {
            let parts: Vec<&str> = base.split('.').collect();
            // `str.isdigit` also takes a superscript, which `int` then refuses: both a bad version
            let ok = parts.len() == 2 && parts.iter().all(|p| !p.is_empty() && p.len() <= 10 && p.bytes().all(|b| b.is_ascii_digit()));
            ok.then(|| (parts[0].parse::<u64>().unwrap_or(0), parts[1].parse::<u64>().unwrap_or(0), base))
        });
        let Some((major, _, base)) = number else {
            return Request::Error { code: 400, message: format!("Bad request version ({})", py_repr_str(version)) };
        };
        if major >= 2 {
            return Request::Error { code: 505, message: format!("Invalid HTTP version ({base})") };
        }
    }
    if !(2..=3).contains(&words.len()) {
        return Request::Error { code: 400, message: format!("Bad request syntax ({})", py_repr_str(line)) };
    }
    let (command, mut path) = (words[0].to_string(), words[1].to_string());
    if words.len() == 2 && command != "GET" {
        return Request::Error { code: 400, message: format!("Bad HTTP/0.9 request type ({})", py_repr_str(&command)) };
    }
    if path.starts_with("//") {
        path = format!("/{}", path.trim_start_matches('/'));
    }
    Request::Ok { command, path, plain: words.len() == 2 }
}

/// `int(digits)` of a `Range` number, held at `i64::MAX` (any larger start is past the end, any larger end is the last byte).
fn number(digits: &str) -> i64 {
    digits.bytes().fold(0i64, |n, d| n.saturating_mul(10).saturating_add(i64::from(d - b'0')))
}

/// `bytes=START-[END]`, as `^bytes=(\d+)-(\d*)$` reads it.
fn parse_range(value: &str) -> Option<(i64, Option<i64>)> {
    let rest = value.strip_prefix("bytes=")?;
    let (a, b) = rest.split_once('-')?;
    if a.is_empty() || !a.bytes().all(|c| c.is_ascii_digit()) || !b.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    Some((number(a), (!b.is_empty()).then(|| number(b))))
}

/// The most one response carries: the server's own limit (stored as `max(1024, int(max_response))`), else the handler's.
fn effective_max(max_response: Option<i64>) -> i64 {
    max_response.map_or(MAX_RESPONSE, |m| m.max(1024))
}

/// `_send_range(start, end, status)`: 416 outside the video; else the bytes from `start` (at most `max_response`), or the exception
/// the fetch raised (nothing written then).
fn send_range<S: BridgeSource + ?Sized>(src: &S, out: &mut impl Write, plain: bool, start: i64, end: i64, max_response: i64) -> Result<(), PyError> {
    let size = src.size();
    if start < 0 || start >= size || end < start {
        let mut reply = Reply::new(plain);
        reply.status(416, None);
        reply.header("Content-Range", &format!("bytes */{size}"));
        reply.header("Connection", "close");
        reply.end(out);
        return Ok(());
    }
    let end = end.min(size - 1).min(start.saturating_add(max_response - 1));
    let payload = src.get_range(start, end - start + 1)?;
    if payload.is_empty() {
        return Err(("RuntimeError".into(), format!("empty Telegram range {start}-{end}")));
    }
    let end = start + payload.len() as i64 - 1;
    let mut reply = Reply::new(plain);
    reply.status(206, None);
    reply.header("Accept-Ranges", "bytes");
    reply.header("Content-Type", &src.mime());
    reply.header("Content-Length", &payload.len().to_string());
    reply.header("Content-Range", &format!("bytes {start}-{end}/{size}"));
    reply.header("Connection", "close");
    reply.end(out);
    let _ = out.write_all(&payload);
    let _ = out.flush();
    Ok(())
}

/// The classes Python's `except (BrokenPipeError, ConnectionResetError, ConnectionAbortedError, OSError)` takes.
fn is_os_error(class: &str) -> bool {
    matches!(
        class,
        "OSError"
            | "IOError"
            | "BrokenPipeError"
            | "ConnectionError"
            | "ConnectionResetError"
            | "ConnectionAbortedError"
            | "ConnectionRefusedError"
            | "TimeoutError"
            | "FileNotFoundError"
            | "PermissionError"
            | "BlockingIOError"
            | "InterruptedError"
    )
}

/// Answer one request read from `input`, as `RangeHandler` under `http.server` does, writing to `out`. `max_response` is the server's
/// own limit (`start_temp_http_server(max_response=)`), `None` for the handler's.
pub fn respond<S: BridgeSource + ?Sized>(src: &S, max_response: Option<i64>, input: &mut impl BufRead, out: &mut impl Write) {
    let raw = read_line(input);
    if raw.len() > MAX_LINE {
        send_error(out, false, false, 414, None, None);
        return;
    }
    let (command, path, plain) = match parse_request_line(&raw) {
        Request::Nothing => return,
        Request::Error { code, message } => {
            send_error(out, false, false, code, Some(&message), None);
            return;
        }
        Request::Ok { command, path, plain } => (command, path, plain),
    };
    let range = if plain {
        String::new()
    } else {
        match read_range_header(input) {
            Ok(range) => range,
            Err((message, explain)) => {
                send_error(out, plain, command == "HEAD", 431, Some(message), Some(&explain));
                return;
            }
        }
    };
    let head = command == "HEAD";
    if command != "GET" && !head {
        send_error(out, plain, false, 501, Some(&format!("Unsupported method ({})", py_repr_str(&command))), None);
        return;
    }
    let size = src.size();
    if size <= 0 {
        send_error(out, plain, head, 404, None, None);
        return;
    }
    if head {
        let mut reply = Reply::new(plain);
        reply.status(200, None);
        reply.header("Accept-Ranges", "bytes");
        reply.header("Content-Type", &src.mime());
        reply.header("Content-Length", &size.to_string());
        reply.header("Connection", "close");
        reply.end(out);
        return;
    }
    let max = effective_max(max_response);
    if range.is_empty() {
        if path.trim_end_matches('/').ends_with("/stream") {
            let mut reply = Reply::new(plain);
            reply.status(200, None);
            reply.header("Accept-Ranges", "none");
            reply.header("Content-Type", &src.mime());
            reply.header("Content-Length", &size.to_string());
            reply.header("Connection", "close");
            reply.end(out);
            let chunk = src.chunk();
            let total = (size + chunk - 1).div_euclid(chunk);
            for index in 0..total {
                match src.get_chunk(index) {
                    Ok(data) if data.is_empty() => break,
                    Ok(data) => {
                        if out.write_all(&data).and_then(|_| out.flush()).is_err() {
                            return;
                        }
                    }
                    Err((class, _)) if is_os_error(&class) => return,
                    Err((class, text)) => {
                        src.print(&format!("HTTP STREAM ERROR: {class}: {text}"));
                        return;
                    }
                }
            }
            return;
        }
        if send_range(src, out, plain, 0, (size - 1).min(max - 1), max).is_err() {
            send_error(out, plain, false, 502, Some("Telegram range backend failed"), None);
        }
        return;
    }
    let Some((start, requested_end)) = parse_range(range.trim_matches(is_py_space)) else {
        let mut reply = Reply::new(plain);
        reply.status(416, None);
        reply.header("Content-Range", &format!("bytes */{size}"));
        reply.header("Connection", "close");
        reply.end(out);
        return;
    };
    let end = requested_end.unwrap_or(size - 1).min(size - 1);
    if let Err((class, text)) = send_range(src, out, plain, start, end, max) {
        src.print(&format!("HTTP RANGE ERROR {start}-{end}: {class}: {text}"));
        send_error(out, plain, false, 502, Some("Telegram range backend failed"), None);
    }
}

/// `start_temp_http_server(source, max_response=)`: the bridge on a port of its own on 127.0.0.1, each connection served on a thread
/// of its own, until [`Bridge::stop`].
pub struct Bridge {
    url: String,
    port: u16,
    stopping: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Bridge {
    pub fn start<S: BridgeSource>(source: Arc<S>, max_response: Option<i64>) -> std::io::Result<Bridge> {
        let listener = TcpListener::bind(("127.0.0.1", 0))?;
        let port = listener.local_addr()?.port();
        let stopping = Arc::new(AtomicBool::new(false));
        let flag = stopping.clone();
        let thread = std::thread::Builder::new().name("TelegramThumbHTTP".into()).spawn(move || {
            for stream in listener.incoming() {
                if flag.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(stream) = stream else { continue };
                let source = source.clone();
                let _ = std::thread::Builder::new().name("TelegramThumbHTTP-request".into()).spawn(move || serve(&*source, max_response, stream));
            }
        })?;
        Ok(Bridge { url: format!("http://127.0.0.1:{port}/video"), port, stopping, thread: Some(thread) })
    }

    /// The video's address (`http://127.0.0.1:<port>/video`).
    pub fn url(&self) -> &str {
        &self.url
    }

    /// `server.shutdown()` and `server_close()`: no more connections (those being served finish on their own).
    pub fn stop(&mut self) {
        if self.stopping.swap(true, Ordering::SeqCst) {
            return;
        }
        let _ = TcpStream::connect(("127.0.0.1", self.port));
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for Bridge {
    fn drop(&mut self) {
        self.stop();
    }
}

fn serve<S: BridgeSource + ?Sized>(source: &S, max_response: Option<i64>, stream: TcpStream) {
    let Ok(read_half) = stream.try_clone() else { return };
    let mut input = BufReader::new(read_half);
    let mut out = stream;
    respond(source, max_response, &mut input, &mut out);
    let _ = out.shutdown(std::net::Shutdown::Both);
}
