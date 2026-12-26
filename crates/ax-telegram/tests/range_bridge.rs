//! The range bridge replays what Python's did (`tools/parity/gen_range_bridge_vectors.py`).

use std::io::{BufReader, Cursor, Read, Write};
use std::net::TcpStream;
use std::sync::{Arc, Mutex};

use ax_telegram::range_bridge::*;
use serde_json::{json, Value};

fn cases() -> Value {
    serde_json::from_str(include_str!("range_bridge_cases.json")).unwrap()
}

fn latin1(text: &str) -> Vec<u8> {
    text.chars().map(|c| c as u32 as u8).collect()
}

fn unhex(t: &str) -> Vec<u8> {
    (0..t.len()).step_by(2).map(|i| u8::from_str_radix(&t[i..i + 2], 16).unwrap()).collect()
}

struct Source {
    data: Vec<u8>,
    spec: Value,
    calls: Mutex<Vec<Value>>,
    printed: Mutex<Vec<String>>,
}

impl Source {
    fn new(data: Vec<u8>, spec: &Value) -> Self {
        Source { data, spec: spec.clone(), calls: Mutex::new(Vec::new()), printed: Mutex::new(Vec::new()) }
    }
}

fn fault(spec: &str) -> PyError {
    let (class, text) = spec.split_once(':').unwrap();
    (class.into(), text.into())
}

impl BridgeSource for Source {
    fn size(&self) -> i64 {
        self.spec.get("size").and_then(Value::as_i64).unwrap_or(self.data.len() as i64)
    }
    fn mime(&self) -> String {
        self.spec.get("mime").and_then(Value::as_str).unwrap_or("video/mp4").into()
    }
    fn chunk(&self) -> i64 {
        self.spec.get("chunk").and_then(Value::as_i64).unwrap_or(1024)
    }
    fn get_range(&self, start: i64, length: i64) -> Result<Vec<u8>, PyError> {
        self.calls.lock().unwrap().push(json!(["range", start, length]));
        match self.spec.get("range_fault").and_then(Value::as_str) {
            Some("empty") => return Ok(Vec::new()),
            Some(f) => return Err(fault(f)),
            None => {}
        }
        let a = (start as usize).min(self.data.len());
        let b = ((start + length) as usize).min(self.data.len());
        let mut data = self.data[a..b].to_vec();
        if let Some(n) = self.spec.get("short").and_then(Value::as_u64) {
            data.truncate(n as usize);
        }
        Ok(data)
    }
    fn get_chunk(&self, index: i64) -> Result<Vec<u8>, PyError> {
        self.calls.lock().unwrap().push(json!(["chunk", index]));
        if let Some(f) = self.spec.get("chunk_fault") {
            if f[0].as_i64() == Some(index) {
                return match f[1].as_str().unwrap() {
                    "empty" => Ok(Vec::new()),
                    other => Err(fault(other)),
                };
            }
        }
        let c = self.chunk() as usize;
        let a = (index as usize * c).min(self.data.len());
        let b = ((index as usize + 1) * c).min(self.data.len());
        Ok(self.data[a..b].to_vec())
    }
    fn print(&self, line: &str) {
        self.printed.lock().unwrap().push(line.into());
    }
}

/// The `Server` and `Date` values replaced, as the cases write them.
fn normalize(response: &[u8]) -> String {
    let text: String = response.iter().map(|&b| char::from(b)).collect();
    let mut out = String::new();
    let mut rest = text.as_str();
    for name in ["\r\nServer: ", "\r\nDate: "] {
        if let Some(at) = rest.find(name) {
            let end = rest[at + name.len()..].find('\r').map(|e| at + name.len() + e).unwrap_or(rest.len());
            out.push_str(&rest[..at + name.len()]);
            out.push_str(if name.contains("Server") { "<server>" } else { "<date>" });
            rest = &rest[end..];
        }
    }
    out.push_str(rest);
    out
}

fn answer(source: &Source, request: &[u8], max_response: Option<i64>) -> String {
    let mut out = Vec::new();
    respond(source, max_response, &mut BufReader::new(Cursor::new(request.to_vec())), &mut out);
    normalize(&out)
}

#[test]
fn every_request_is_answered_as_python_answers_it() {
    let c = cases();
    assert_eq!(c["max_response"].as_i64(), Some(MAX_RESPONSE));
    let data = unhex(c["data"].as_str().unwrap());
    for k in c["cases"].as_array().unwrap() {
        let source = Source::new(data.clone(), &k["spec"]);
        let got = answer(&source, &latin1(k["request"].as_str().unwrap()), k["spec"].get("max_response").and_then(Value::as_i64));
        assert_eq!(got, k["response"].as_str().unwrap(), "{}", k["label"]);
        assert_eq!(Value::Array(source.calls.into_inner().unwrap()), k["calls"], "{}", k["label"]);
        assert_eq!(json!(source.printed.into_inner().unwrap()), k["printed"], "{}", k["label"]);
    }
}

#[test]
fn broken_request_lines_are_answered_as_python_3_13_answers_them() {
    let c = cases();
    let data = unhex(c["data"].as_str().unwrap());
    let py313: Value = serde_json::from_str(include_str!("range_bridge_py313.json")).unwrap();
    for k in py313.as_array().unwrap() {
        let source = Source::new(data.clone(), &json!({}));
        let got = answer(&source, &latin1(k["request"].as_str().unwrap()), None);
        assert_eq!(got, k["response"].as_str().unwrap(), "{}", k["label"]);
        assert_eq!(Value::Array(source.calls.into_inner().unwrap()), k["calls"], "{}", k["label"]);
    }
}

#[test]
fn the_bridge_serves_over_a_socket_until_stopped() {
    let c = cases();
    let data = unhex(c["data"].as_str().unwrap());
    let source = Arc::new(Source::new(data.clone(), &json!({})));
    let mut bridge = Bridge::start(source.clone(), Some(10)).unwrap();
    let url = bridge.url().to_string();
    let port: u16 = url.trim_start_matches("http://127.0.0.1:").trim_end_matches("/video").parse().unwrap();
    assert_eq!(url, format!("http://127.0.0.1:{port}/video"));
    for (request, want) in [
        (&b"GET /video HTTP/1.1\r\nRange: bytes=10-\r\n\r\n"[..], format!("bytes 10-1033/{}", data.len())),
        (&b"GET /video HTTP/1.1\r\n\r\n"[..], format!("bytes 0-1023/{}", data.len())),
    ] {
        let mut sock = TcpStream::connect(("127.0.0.1", port)).unwrap();
        sock.write_all(request).unwrap();
        let mut response = Vec::new();
        sock.read_to_end(&mut response).unwrap();
        let text = normalize(&response);
        assert!(text.starts_with("HTTP/1.0 206 Partial Content\r\nServer: <server>\r\nDate: <date>\r\n"), "{text}");
        assert!(text.contains(&format!("Content-Range: {want}\r\n")), "{text}");
        assert!(response.ends_with(&data[if want.starts_with("bytes 10") { 10..1034 } else { 0..1024 }]));
    }
    bridge.stop();
    bridge.stop();
    assert!(TcpStream::connect(("127.0.0.1", port)).is_err());
}
