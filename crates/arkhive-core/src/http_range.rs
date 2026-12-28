//! Random access over HTTP Range requests (or a local file).

use std::{path::PathBuf, time::Duration};

use reqwest::{header::{HeaderMap, HeaderName, HeaderValue, ACCEPT_ENCODING, CONTENT_RANGE, ETAG, LAST_MODIFIED, RANGE}, Client, StatusCode};
use tokio::io::{AsyncReadExt, AsyncSeekExt};

use crate::{error::{ArkError, Result}, naming::url_name, progress::IndexTracker};

#[derive(Clone)]
pub enum ArchiveSource {
    Http(HttpSource),
    Local(PathBuf),
}

/// Network behaviour that comes from the user's settings.
#[derive(Clone)]
pub struct NetOptions {
    /// Used only when the request has no User-Agent of its own.
    pub user_agent: String,
    pub timeout_secs: u64,
    pub connections: usize,
}

impl Default for NetOptions {
    fn default() -> Self {
        Self { user_agent: String::new(), timeout_secs: 90, connections: 8 }
    }
}

#[derive(Clone)]
pub struct HttpSource {
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub proxy: Option<String>,
    pub options: NetOptions,
    client: Option<Client>,
}

#[derive(Clone)]
pub struct Probe {
    pub size: u64,
    pub range_supported: bool,
    pub label: String,
    pub first_byte: Option<u8>,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
}

impl HttpSource {
    pub fn new(url: String, headers: Vec<(String, String)>, proxy: Option<String>) -> Self {
        Self { url, headers, proxy, options: NetOptions::default(), client: None }
    }

    pub fn client(&self) -> Result<Client> {
        if let Some(client) = &self.client {
            return Ok(client.clone());
        }
        let mut headers = HeaderMap::new();
        for (key, value) in &self.headers {
            let name = HeaderName::from_bytes(key.trim().as_bytes())
                .map_err(|_| ArkError::Message(format!("invalid request header name: {key}")))?;
            if name == RANGE || name == ACCEPT_ENCODING { continue; }
            let val = HeaderValue::from_str(value.trim())
                .map_err(|_| ArkError::Message(format!("invalid value for header: {key}")))?;
            headers.insert(name, val);
        }
        headers.insert(ACCEPT_ENCODING, HeaderValue::from_static("identity"));
        if !self.options.user_agent.trim().is_empty() && !headers.contains_key(reqwest::header::USER_AGENT) {
            let ua = HeaderValue::from_str(self.options.user_agent.trim()).map_err(|_| ArkError::msg("invalid User-Agent setting"))?;
            headers.insert(reqwest::header::USER_AGENT, ua);
        }
        let mut builder = Client::builder()
            .default_headers(headers)
            .pool_max_idle_per_host(self.options.connections * 2)
            .tcp_nodelay(true)
            .redirect(reqwest::redirect::Policy::limited(8))
            .connect_timeout(Duration::from_secs(15.min(self.options.timeout_secs.max(1))))
            .timeout(Duration::from_secs(self.options.timeout_secs.max(1)));
        if let Some(proxy) = &self.proxy {
            builder = builder.proxy(reqwest::Proxy::all(proxy)
                .map_err(|e| ArkError::Message(format!("invalid proxy URL: {e}")))?);
        }
        builder.build().map_err(ArkError::from)
    }
}

impl ArchiveSource {
    pub fn with_options(mut self, options: NetOptions) -> Self {
        if let Self::Http(http) = &mut self {
            http.options = options;
            http.client = None;
        }
        self
    }

    /// Reuses one connection pool for every following request.
    pub fn with_client(&self) -> Result<Self> {
        let mut source = self.clone();
        if let Self::Http(http) = &mut source {
            http.client = Some(http.client()?);
        }
        Ok(source)
    }

    pub fn with_proxy(&self, proxy: Option<String>) -> Self {
        match self {
            Self::Http(http) => {
                let effective = proxy.or_else(|| http.proxy.clone());
                let client = if effective == http.proxy { http.client.clone() } else { None };
                Self::Http(HttpSource { proxy: effective, client, ..http.clone() })
            }
            Self::Local(path) => Self::Local(path.clone()),
        }
    }

    /// The `bytes=0-0` verification request, retried on transient failures.
    pub async fn probe(&self, tracker: Option<&IndexTracker>) -> Result<Probe> {
        let mut attempt = 0;
        loop {
            match self.probe_once(tracker).await {
                Err(error) if error.is_retryable() && attempt < 2 => {
                    attempt += 1;
                    tokio::time::sleep(Duration::from_millis(200 * attempt)).await;
                }
                other => return other,
            }
        }
    }

    async fn probe_once(&self, tracker: Option<&IndexTracker>) -> Result<Probe> {
        match self {
            Self::Local(path) => {
                let meta = tokio::fs::metadata(path).await?;
                Ok(Probe {
                    size: meta.len(),
                    range_supported: true,
                    label: path.file_name().unwrap_or_default().to_string_lossy().to_string(),
                    first_byte: None,
                    etag: None,
                    last_modified: None,
                })
            }
            Self::Http(source) => {
                let client = source.client()?;
                let response = client.get(&source.url).header(RANGE, "bytes=0-0").send().await?;
                let status = response.status();
                if status != StatusCode::PARTIAL_CONTENT {
                    return Err(match status.as_u16() {
                        code @ (401 | 403 | 404 | 410) => ArkError::HttpStatus { status: code, message: format!("HTTP {status}: this link may be expired or access is denied") },
                        code @ (429 | 500..=599) => ArkError::HttpStatus { status: code, message: format!("server returned HTTP {status}; try again later") },
                        _ => ArkError::RangeUnsupported(format!("server returned HTTP {status} to a Range request; remote indexing needs byte-range support")),
                    });
                }
                let text = |name| response.headers().get(name).and_then(|v| v.to_str().ok()).map(str::to_string);
                let range = text(CONTENT_RANGE).ok_or_else(|| ArkError::RangeIgnored("server sent 206 but omitted Content-Range".into()))?;
                let (etag, last_modified) = (text(ETAG), text(LAST_MODIFIED));
                let (start, end, size) = parse_content_range(&range)?;
                if (start, end) != (0, 0) { return Err(ArkError::RangeIgnored("server returned a mismatched Content-Range".into())); }
                let body = response.bytes().await?;
                if let Some(t) = tracker {
                    t.add_bytes(body.len() as u64);
                }
                Ok(Probe { size, range_supported: true, label: url_name(&source.url), first_byte: body.first().copied(), etag, last_modified })
            }
        }
    }

    pub async fn read_range(&self, start: u64, len: usize) -> Result<Vec<u8>> {
        self.read_range_with_retry(start, len, None, None).await
    }

    async fn read_once(&self, start: u64, len: usize, tracker: Option<&IndexTracker>, phase: Option<&str>) -> Result<Vec<u8>> {
        if len == 0 { return Ok(vec![]); }
        match self {
            Self::Local(path) => {
                let mut file = tokio::fs::File::open(path).await?;
                file.seek(std::io::SeekFrom::Start(start)).await?;
                let mut bytes = vec![0; len];
                file.read_exact(&mut bytes).await.map_err(|error| if error.kind() == std::io::ErrorKind::UnexpectedEof { ArkError::msg("local archive ended before the requested range") } else { ArkError::from(error) })?;
                Ok(bytes)
            }
            Self::Http(source) => {
                let end = start.checked_add(len as u64 - 1).ok_or_else(|| ArkError::msg("range overflow"))?;
                let mut response = source.client()?.get(&source.url).header(RANGE, format!("bytes={start}-{end}")).send().await?;
                let status = response.status();
                if status != StatusCode::PARTIAL_CONTENT {
                    let message = format!("server returned HTTP {status} for byte range {start}-{end}");
                    return Err(if status == StatusCode::OK {
                        ArkError::RangeUnsupported(message)
                    } else {
                        ArkError::HttpStatus { status: status.as_u16(), message }
                    });
                }
                let actual = response.headers().get(CONTENT_RANGE).and_then(|v| v.to_str().ok())
                    .ok_or_else(|| ArkError::RangeIgnored("range response omitted Content-Range".into()))?;
                let (got_start, got_end, _) = parse_content_range(actual)?;
                if got_start != start || got_end != end { return Err(ArkError::RangeIgnored("server returned a mismatched Content-Range".into())); }
                let mut bytes = Vec::with_capacity(len.min(8 * 1024 * 1024));
                loop {
                    let chunk = match response.chunk().await {
                        Ok(Some(chunk)) => chunk,
                        Ok(None) => break,
                        Err(_) if bytes.len() < len => return Err(ArkError::Truncated { wanted: len, got: bytes.len() }),
                        Err(error) => return Err(error.into()),
                    };
                    if let Some(t) = tracker {
                        t.add_bytes(chunk.len() as u64);
                        if let Some(p) = phase {
                            t.emit_throttled_bytes(p, None);
                        }
                    }
                    bytes.extend_from_slice(&chunk);
                    if bytes.len() > len { return Err(ArkError::RangeIgnored("server sent more bytes than the requested range".into())); }
                }
                if bytes.len() != len { return Err(ArkError::Truncated { wanted: len, got: bytes.len() }); }
                Ok(bytes)
            }
        }
    }

    pub async fn read_range_with_retry(&self, start: u64, len: usize, tracker: Option<&IndexTracker>, phase: Option<&str>) -> Result<Vec<u8>> {
        let mut attempt = 0;
        loop {
            match self.read_once(start, len, tracker, phase).await {
                Err(error) if error.is_retryable() && attempt < 2 => {
                    attempt += 1;
                    tokio::time::sleep(Duration::from_millis(200 * attempt)).await;
                }
                other => return other,
            }
        }
    }
}

pub fn parse_content_range(value: &str) -> Result<(u64, u64, u64)> {
    let invalid = |what: &str| ArkError::RangeIgnored(format!("{what} Content-Range"));
    let value = value.trim().strip_prefix("bytes ").ok_or_else(|| invalid("invalid"))?;
    let (span, total) = value.split_once('/').ok_or_else(|| invalid("invalid"))?;
    let (start, end) = span.split_once('-').ok_or_else(|| invalid("invalid"))?;
    let start: u64 = start.parse().map_err(|_| invalid("invalid"))?;
    let end: u64 = end.parse().map_err(|_| invalid("invalid"))?;
    let total: u64 = total.parse().map_err(|_| ArkError::RangeIgnored("server did not reveal archive size".into()))?;
    if end < start || total <= end { return Err(invalid("impossible")); }
    Ok((start, end, total))
}
