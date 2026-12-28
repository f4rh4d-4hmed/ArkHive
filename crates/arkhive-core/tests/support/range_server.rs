//! A tiny HTTP/1.1 server that behaves like the good and bad hosts the reader has to survive.
#![allow(dead_code)]

use std::{
    io::{Read, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    ops::Range,
    sync::{Arc, Mutex},
};

#[derive(Clone, Copy, PartialEq)]
pub enum Mode {
    /// Correct Range handling: 206 with Content-Range.
    Strict206,
    /// 200 with the full body, as if Range did not exist.
    IgnoreRange,
    /// 206, but for bytes other than the ones requested.
    WrongContentRange,
    /// Closes the connection after at most N body bytes.
    TruncateAfter(usize),
    /// Like `TruncateAfter`, but only for the first request that is longer than N.
    TruncateOnce(usize),
    /// 302 from any path to `/moved/...`, which then serves ranges.
    Redirect,
    /// Every request gets this status.
    Status(u16),
}

pub struct State {
    pub blob: Vec<u8>,
    pub mode: Mode,
    /// Bytes inside this span are flipped before sending.
    pub corrupt: Option<Range<u64>>,
    pub etag: Option<String>,
    /// The Range header of every request received, in order ("" when absent).
    pub requests: Vec<String>,
    truncated_once: bool,
}

pub struct RangeServer {
    addr: SocketAddr,
    pub state: Arc<Mutex<State>>,
}

impl RangeServer {
    pub fn start(blob: Vec<u8>, mode: Mode) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let state = Arc::new(Mutex::new(State { blob, mode, corrupt: None, etag: Some("\"v1\"".into()), requests: vec![], truncated_once: false }));
        let shared = state.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let shared = shared.clone();
                std::thread::spawn(move || handle(stream, &shared));
            }
        });
        Self { addr, state }
    }

    pub fn url(&self, name: &str) -> String {
        format!("http://{}/files/{name}", self.addr)
    }

    pub fn request_count(&self) -> usize {
        self.state.lock().unwrap().requests.len()
    }

    pub fn reset_log(&self) {
        self.state.lock().unwrap().requests.clear();
    }

    /// Every `bytes=a-b` requested so far, as half-open ranges.
    pub fn ranges(&self) -> Vec<Range<u64>> {
        self.state.lock().unwrap().requests.iter().filter_map(|r| {
            let (a, b) = r.strip_prefix("bytes=")?.split_once('-')?;
            Some(a.parse().ok()?..b.parse::<u64>().ok()? + 1)
        }).collect()
    }
}

fn handle(mut stream: TcpStream, state: &Mutex<State>) {
    let mut request = Vec::new();
    let mut byte = [0u8; 1];
    while !request.ends_with(b"\r\n\r\n") {
        if stream.read(&mut byte).unwrap_or(0) == 0 { return; }
        request.push(byte[0]);
    }
    let request = String::from_utf8_lossy(&request).to_ascii_lowercase();
    let range = request.lines().find_map(|l| l.strip_prefix("range:")).map(str::trim).unwrap_or("").to_string();
    let path = request.split_whitespace().nth(1).unwrap_or("/").to_string();
    let response = respond(&mut state.lock().unwrap(), &path, &range);
    let _ = stream.write_all(&response);
}

fn message(status: &str, headers: &[String], length: usize, body: &[u8]) -> Vec<u8> {
    let mut out = format!("HTTP/1.1 {status}\r\nContent-Length: {length}\r\nConnection: close\r\n").into_bytes();
    for header in headers {
        out.extend(format!("{header}\r\n").bytes());
    }
    out.extend(b"\r\n");
    out.extend(body);
    out
}

fn respond(state: &mut State, path: &str, range: &str) -> Vec<u8> {
    state.requests.push(range.to_string());
    let total = state.blob.len();
    match state.mode {
        Mode::Status(code) => return message(&format!("{code} Nope"), &[], 0, b""),
        Mode::Redirect if !path.starts_with("/moved/") => return message("302 Found", &[format!("Location: /moved{path}")], 0, b""),
        _ => {}
    }
    let etag: Vec<String> = state.etag.iter().map(|tag| format!("ETag: {tag}")).collect();
    if range.is_empty() || state.mode == Mode::IgnoreRange {
        return message("200 OK", &etag, total, &state.blob);
    }
    let parsed = range.strip_prefix("bytes=").and_then(|r| r.split_once('-')).and_then(|(a, b)| {
        let start: usize = a.parse().ok()?;
        let end: usize = if b.is_empty() { total.checked_sub(1)? } else { b.parse().ok()? };
        (start <= end && start < total).then_some((start, end.min(total - 1)))
    });
    let Some((start, end)) = parsed else {
        return message("416 Range Not Satisfiable", &[format!("Content-Range: bytes */{total}")], 0, b"");
    };
    let mut body = state.blob[start..=end].to_vec();
    if let Some(bad) = &state.corrupt {
        for (i, byte) in body.iter_mut().enumerate() {
            if bad.contains(&((start + i) as u64)) { *byte ^= 0x55; }
        }
    }
    let shown = if state.mode == Mode::WrongContentRange { start + 1 } else { start };
    let mut headers = etag;
    headers.push(format!("Content-Range: bytes {shown}-{}/{total}", end.max(shown)));
    let length = body.len();
    match state.mode {
        Mode::TruncateAfter(n) => body.truncate(n),
        Mode::TruncateOnce(n) if !state.truncated_once && length > n => {
            state.truncated_once = true;
            body.truncate(n);
        }
        _ => {}
    }
    message("206 Partial Content", &headers, length, &body)
}
