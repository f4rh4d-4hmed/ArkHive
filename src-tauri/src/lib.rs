use std::{
    collections::{HashMap, VecDeque},
    io::{Read, Write},
    path::{Component, Path, PathBuf},
    sync::atomic::{AtomicUsize, Ordering},
    time::{Duration, Instant},
};

use crc32fast::Hasher;
use reqwest::{header::{HeaderMap, HeaderName, HeaderValue, ACCEPT_ENCODING, RANGE}, Client, StatusCode};
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager, State};
use thiserror::Error;
use tokio::{io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt}, sync::{Mutex, RwLock}};
use uuid::Uuid;

const RAR5_SIGNATURE: &[u8] = b"Rar!\x1a\x07\x01\x00";
const RAR4_SIGNATURE: &[u8] = b"Rar!\x1a\x07\x00";
const ZIP_EOCD: &[u8] = b"PK\x05\x06";
const ZIP64_LOCATOR: &[u8] = b"PK\x06\x07";
const ZIP64_EOCD: &[u8] = b"PK\x06\x06";
const ZIP_CENTRAL: &[u8] = b"PK\x01\x02";
const ZIP_LOCAL: &[u8] = b"PK\x03\x04";
const MAX_HEADER: usize = 2 * 1024 * 1024;

type Result<T> = std::result::Result<T, ArkError>;

#[derive(Debug, Error)]
enum ArkError {
    #[error("{0}")]
    Message(String),
    #[error("network error: {0}")]
    Http(#[from] reqwest::Error),
    #[error("file error: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ArchiveEntry {
    path: String,
    kind: String,
    size: u64,
    packed_size: u64,
    method: String,
    #[serde(skip_serializing)]
    method_code: u16,
    #[serde(skip_serializing)]
    header_offset: u64,
    #[serde(skip_serializing)]
    header_size: u64,
    #[serde(skip_serializing)]
    data_offset: u64,
    encrypted: bool,
    #[serde(skip_serializing)]
    crc32: Option<u32>,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct ArchiveInfo {
    id: String,
    name: String,
    source_label: String,
    source_type: String,
    format: String,
    version: String,
    total_size: u64,
    range_supported: bool,
    entries: Vec<ArchiveEntry>,
    warning: Option<String>,
}

#[derive(Clone)]
struct ArchiveSession {
    info: ArchiveInfo,
    source: ArchiveSource,
    is_solid_rar: bool,
    rar_main_end: Option<u64>,
}

#[derive(Clone)]
enum ArchiveSource {
    Http(HttpSource),
    Local(PathBuf),
}

#[derive(Clone)]
struct HttpSource {
    url: String,
    headers: Vec<(String, String)>,
    proxy: Option<String>,
    client: Option<Client>,
}

#[derive(Clone)]
struct Probe {
    size: u64,
    range_supported: bool,
    label: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ImportRequest {
    input: String,
    headers: String,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProxySpec {
    id: String,
    url: String,
    enabled: bool,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Settings {
    chunk_mib: u32,
    speed_limit_mbps: u32,
    theme: String,
    proxies: Vec<ProxySpec>,
}

impl Default for Settings {
    fn default() -> Self {
        Self { chunk_mib: 4, speed_limit_mbps: 0, theme: "dark".into(), proxies: vec![] }
    }
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct DownloadRecord {
    id: String,
    archive_id: String,
    archive_name: String,
    path: String,
    size: u64,
    downloaded: u64,
    status: String,
    error: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct QueueRequest {
    archive_id: String,
    paths: Vec<String>,
}

#[derive(Default)]
struct QueueState {
    items: VecDeque<String>,
    running: bool,
}

struct AppState {
    archives: RwLock<HashMap<String, ArchiveSession>>,
    downloads: Mutex<Vec<DownloadRecord>>,
    queue: Mutex<QueueState>,
    settings: Mutex<Settings>,
    proxy_turn: AtomicUsize,
}

impl Default for AppState {
    fn default() -> Self {
        Self {
            archives: RwLock::new(HashMap::new()),
            downloads: Mutex::new(vec![]),
            queue: Mutex::new(QueueState::default()),
            settings: Mutex::new(Settings::default()),
            proxy_turn: AtomicUsize::new(0),
        }
    }
}

impl AppState {
    fn load() -> Self {
        Self {
            settings: Mutex::new(load_settings()),
            ..Self::default()
        }
    }
}

fn settings_path() -> Option<PathBuf> {
    dirs_next::config_dir().map(|dir| dir.join("ArkHive").join("settings.json"))
}

fn load_settings() -> Settings {
    let Some(path) = settings_path() else { return Settings::default(); };
    let Ok(raw) = std::fs::read_to_string(path) else { return Settings::default(); };
    serde_json::from_str(&raw).unwrap_or_default()
}

fn persist_settings(settings: &Settings) -> Result<()> {
    let Some(path) = settings_path() else { return Ok(()); };
    if let Some(parent) = path.parent() { std::fs::create_dir_all(parent)?; }
    let json = serde_json::to_string_pretty(settings)
        .map_err(|e| ArkError::Message(format!("could not serialize settings: {e}")))?;
    std::fs::write(path, json)?;
    Ok(())
}

impl HttpSource {
    fn client(&self) -> Result<Client> {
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
        let mut builder = Client::builder()
            .default_headers(headers)
            .redirect(reqwest::redirect::Policy::limited(8))
            .connect_timeout(Duration::from_secs(15))
            .timeout(Duration::from_secs(90));
        if let Some(proxy) = &self.proxy {
            builder = builder.proxy(reqwest::Proxy::all(proxy)
                .map_err(|e| ArkError::Message(format!("invalid proxy URL: {e}")))?);
        }
        builder.build().map_err(ArkError::from)
    }

    fn with_cached_client(&self) -> Result<Self> {
        let client = self.client()?;
        Ok(Self { client: Some(client), ..self.clone() })
    }
}

impl ArchiveSource {
    async fn probe(&self) -> Result<Probe> {
        match self {
            Self::Local(path) => {
                let meta = tokio::fs::metadata(path).await?;
                Ok(Probe { size: meta.len(), range_supported: true, label: path.file_name().unwrap_or_default().to_string_lossy().to_string() })
            }
            Self::Http(source) => {
                let client = source.client()?;
                let mut size = 0;
                if let Ok(head) = client.head(&source.url).send().await {
                    if head.status().is_success() {
                        size = head.content_length().unwrap_or(0);
                    }
                }
                let response = client.get(&source.url).header(RANGE, "bytes=0-0").send().await?;
                if response.status() != StatusCode::PARTIAL_CONTENT {
                    let status = response.status();
                    return Err(ArkError::Message(match status.as_u16() {
                        401 | 403 | 404 | 410 => format!("HTTP {status}: this link may be expired or access is denied"),
                        _ => format!("server returned HTTP {status} to a Range request; remote indexing needs byte-range support"),
                    }));
                }
                let range = response.headers().get("content-range").and_then(|v| v.to_str().ok())
                    .ok_or_else(|| ArkError::Message("server sent 206 but omitted Content-Range".into()))?;
                let (_, _, found_size) = parse_content_range(range)?;
                if found_size == 0 { return Err(ArkError::Message("server did not reveal archive size".into())); }
                if size != 0 && size != found_size { return Err(ArkError::Message("archive size changed between HEAD and range probe".into())); }
                Ok(Probe {
                    size: found_size,
                    range_supported: true,
                    label: url_name(&source.url),
                })
            }
        }
    }

    async fn read_range(&self, start: u64, len: usize) -> Result<Vec<u8>> {
        if len == 0 { return Ok(vec![]); }
        match self {
            Self::Local(path) => {
                let mut file = tokio::fs::File::open(path).await?;
                file.seek(std::io::SeekFrom::Start(start)).await?;
                let mut bytes = vec![0; len];
                file.read_exact(&mut bytes).await.map_err(|error| if error.kind() == std::io::ErrorKind::UnexpectedEof { ArkError::Message("local archive ended before the requested range".into()) } else { ArkError::from(error) })?;
                Ok(bytes)
            }
            Self::Http(source) => {
                let end = start.checked_add(len as u64 - 1).ok_or_else(|| ArkError::Message("range overflow".into()))?;
                let response = source.client()?.get(&source.url).header(RANGE, format!("bytes={start}-{end}")).send().await?;
                if response.status() != StatusCode::PARTIAL_CONTENT {
                    return Err(ArkError::Message(format!("server returned HTTP {} for byte range {start}-{end}", response.status())));
                }
                let actual = response.headers().get("content-range").and_then(|v| v.to_str().ok())
                    .ok_or_else(|| ArkError::Message("range response omitted Content-Range".into()))?;
                let (got_start, _, _) = parse_content_range(actual)?;
                if got_start != start { return Err(ArkError::Message("server returned a mismatched Content-Range".into())); }
                let bytes = response.bytes().await?.to_vec();
                if bytes.len() != len { return Err(ArkError::Message(format!("truncated range response (wanted {len} bytes, got {})", bytes.len()))); }
                Ok(bytes)
            }
        }
    }

    fn with_client(&self) -> Result<Self> {
        match self {
            Self::Http(http) => Ok(Self::Http(http.with_cached_client()?)),
            Self::Local(path) => Ok(Self::Local(path.clone())),
        }
    }

    fn with_proxy(&self, proxy: Option<String>) -> Self {
        match self {
            Self::Http(http) => {
                let effective = proxy.or_else(|| http.proxy.clone());
                let client = if effective == http.proxy { http.client.clone() } else { None };
                Self::Http(HttpSource { proxy: effective, client, ..http.clone() })
            }
            Self::Local(path) => Self::Local(path.clone()),
        }
    }
}

fn parse_content_range(value: &str) -> Result<(u64, u64, u64)> {
    let value = value.trim().strip_prefix("bytes ").ok_or_else(|| ArkError::Message("invalid Content-Range".into()))?;
    let (span, total) = value.split_once('/').ok_or_else(|| ArkError::Message("invalid Content-Range".into()))?;
    let (start, end) = span.split_once('-').ok_or_else(|| ArkError::Message("invalid Content-Range".into()))?;
    let start = start.parse().map_err(|_| ArkError::Message("invalid Content-Range start".into()))?;
    let end = end.parse().map_err(|_| ArkError::Message("invalid Content-Range end".into()))?;
    let total = total.parse().map_err(|_| ArkError::Message("invalid Content-Range size".into()))?;
    if end < start || total <= end { return Err(ArkError::Message("impossible Content-Range values".into())); }
    Ok((start, end, total))
}

fn url_name(url: &str) -> String {
    url.split('?').next().unwrap_or(url).rsplit('/').next().filter(|s| !s.is_empty())
        .unwrap_or("remote-archive").to_string()
}

fn parse_headers(text: &str) -> Result<Vec<(String, String)>> {
    let mut out = Vec::new();
    for line in text.lines().map(str::trim).filter(|line| !line.is_empty()) {
        let (name, value) = line.split_once(':').ok_or_else(|| ArkError::Message(format!("header must use Name: value — found '{line}'")))?;
        if name.eq_ignore_ascii_case("range") { continue; }
        out.push((name.trim().to_string(), value.trim().to_string()));
    }
    Ok(out)
}

fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 { TABLE[((n >> 6) & 63) as usize] as char } else { '=' });
        out.push(if chunk.len() > 2 { TABLE[(n & 63) as usize] as char } else { '=' });
    }
    out
}

fn curl_option_takes_value(flag: &str) -> bool {
    matches!(
        flag,
        "-X" | "--request"
            | "-d" | "--data" | "--data-raw" | "--data-binary" | "--data-urlencode" | "--data-ascii" | "--json"
            | "-o" | "--output"
            | "-c" | "--cookie-jar"
            | "-m" | "--max-time"
            | "--connect-timeout"
            | "--retry" | "--retry-delay" | "--retry-max-time"
            | "-w" | "--write-out"
            | "-F" | "--form" | "--form-string"
            | "-T" | "--upload-file"
            | "-U" | "--proxy-user"
            | "-E" | "--cert" | "--key" | "--cacert" | "--capath" | "--pass"
            | "--resolve" | "--connect-to" | "--interface" | "--limit-rate"
            | "-r" | "--range"
            | "-D" | "--dump-header"
            | "-K" | "--config"
            | "-C" | "--continue-at"
            | "--max-redirs" | "--proto" | "--proto-redir" | "--oauth2-bearer"
    )
}

fn parse_import(input: &str, manual_headers: &str) -> Result<ArchiveSource> {
    let input = input.trim();
    if input.is_empty() { return Err(ArkError::Message("paste an archive URL or a cURL command first".into())); }
    let first_word = input.split_whitespace().next().unwrap_or("");
    if !first_word.eq_ignore_ascii_case("curl") && !first_word.eq_ignore_ascii_case("curl.exe") {
        return Ok(ArchiveSource::Http(HttpSource { url: input.to_string(), headers: parse_headers(manual_headers)?, proxy: None, client: None }));
    }
    let tokens = shell_words::split(input).map_err(|_| ArkError::Message("could not parse that cURL command; check its quotes".into()))?;
    let mut headers = parse_headers(manual_headers)?;
    let mut url = None;
    let mut proxy = None;
    let mut end_of_options = false;
    let mut i = 1;
    while i < tokens.len() {
        let token = &tokens[i];
        let take = |i: &mut usize| -> Option<String> { *i += 1; tokens.get(*i).cloned() };
        if end_of_options {
            if url.is_none() { url = Some(token.clone()); }
        } else if token == "--" {
            end_of_options = true;
        } else if token == "-H" || token == "--header" {
            let header = take(&mut i).ok_or_else(|| ArkError::Message("cURL -H is missing a value".into()))?;
            headers.extend(parse_headers(&header)?);
        } else if let Some(header) = token.strip_prefix("--header=") {
            headers.extend(parse_headers(header)?);
        } else if token == "-A" || token == "--user-agent" {
            let ua = take(&mut i).ok_or_else(|| ArkError::Message("cURL -A is missing a value".into()))?;
            headers.push(("User-Agent".into(), ua));
        } else if let Some(ua) = token.strip_prefix("--user-agent=") {
            headers.push(("User-Agent".into(), ua.to_string()));
        } else if token == "-b" || token == "--cookie" {
            let cookie = take(&mut i).ok_or_else(|| ArkError::Message("cURL -b is missing a value".into()))?;
            headers.push(("Cookie".into(), cookie));
        } else if let Some(cookie) = token.strip_prefix("--cookie=") {
            headers.push(("Cookie".into(), cookie.to_string()));
        } else if token == "-e" || token == "--referer" {
            let referer = take(&mut i).ok_or_else(|| ArkError::Message("cURL -e is missing a value".into()))?;
            headers.push(("Referer".into(), referer));
        } else if let Some(referer) = token.strip_prefix("--referer=") {
            headers.push(("Referer".into(), referer.to_string()));
        } else if token == "-u" || token == "--user" {
            let user = take(&mut i).ok_or_else(|| ArkError::Message("cURL -u is missing a value".into()))?;
            headers.push(("Authorization".into(), format!("Basic {}", base64_encode(user.as_bytes()))));
        } else if let Some(user) = token.strip_prefix("--user=") {
            headers.push(("Authorization".into(), format!("Basic {}", base64_encode(user.as_bytes()))));
        } else if token == "-x" || token == "--proxy" {
            proxy = take(&mut i);
        } else if let Some(value) = token.strip_prefix("--proxy=") {
            proxy = Some(value.to_string());
        } else if token == "--url" {
            url = take(&mut i);
        } else if let Some(value) = token.strip_prefix("--url=") {
            url = Some(value.to_string());
        } else if curl_option_takes_value(token) {
            let _ = take(&mut i);
        } else if !token.starts_with('-') && url.is_none() {
            url = Some(token.clone());
        }
        i += 1;
    }
    let url = url.ok_or_else(|| ArkError::Message("no URL was found in the cURL command".into()))?;
    Ok(ArchiveSource::Http(HttpSource { url, headers, proxy, client: None }))
}

fn le_u16(buf: &[u8], at: usize) -> Result<u16> {
    buf.get(at..at + 2).and_then(|b| b.try_into().ok()).map(u16::from_le_bytes)
        .ok_or_else(|| ArkError::Message("truncated archive header".into()))
}
fn le_u32(buf: &[u8], at: usize) -> Result<u32> {
    buf.get(at..at + 4).and_then(|b| b.try_into().ok()).map(u32::from_le_bytes)
        .ok_or_else(|| ArkError::Message("truncated archive header".into()))
}
fn le_u64(buf: &[u8], at: usize) -> Result<u64> {
    buf.get(at..at + 8).and_then(|b| b.try_into().ok()).map(u64::from_le_bytes)
        .ok_or_else(|| ArkError::Message("truncated archive header".into()))
}

fn clean_entry_path(path: &str) -> String {
    path.replace('\\', "/").trim_start_matches('/').split('/').filter(|part| !part.is_empty() && *part != "." && *part != "..")
        .collect::<Vec<_>>().join("/")
}

fn zip_method_name(method: u16) -> &'static str {
    match method { 0 => "Stored", 8 => "Deflate", 12 => "BZip2", 14 => "LZMA", 93 => "Zstandard", 99 => "AES", _ => "Other" }
}

async fn index_zip(source: &ArchiveSource, probe: &Probe) -> Result<(Vec<ArchiveEntry>, String, Option<String>)> {
    let tail_len = probe.size.min(131_072) as usize;
    if tail_len < 22 { return Err(ArkError::Message("archive is too small to be a ZIP file".into())); }
    let tail_offset = probe.size - tail_len as u64;
    let tail = source.read_range(tail_offset, tail_len).await?;
    let mut eocd = None;
    for i in (0..=tail.len() - 22).rev() {
        if &tail[i..i + 4] == ZIP_EOCD {
            let comment_len = le_u16(&tail, i + 20)? as usize;
            if i + 22 + comment_len <= tail.len() { eocd = Some(i); break; }
        }
    }
    let i = eocd.ok_or_else(|| ArkError::Message("ZIP end-of-central-directory is missing or damaged".into()))?;
    let disk = le_u16(&tail, i + 4)?;
    let central_disk = le_u16(&tail, i + 6)?;
    let mut entries_count = le_u16(&tail, i + 10)? as u64;
    let mut cd_size = le_u32(&tail, i + 12)? as u64;
    let mut cd_offset = le_u32(&tail, i + 16)? as u64;
    let mut version = "ZIP".to_string();
    let mut anchor = tail_offset + i as u64;
    if disk != 0 || central_disk != 0 { return Err(ArkError::Message("split ZIP archives are not supported".into())); }
    if (&tail[i.saturating_sub(20)..i]).starts_with(ZIP64_LOCATOR) || entries_count == 0xffff || cd_size == 0xffff_ffff || cd_offset == 0xffff_ffff {
        if i < 20 || &tail[i - 20..i - 16] != ZIP64_LOCATOR { return Err(ArkError::Message("ZIP64 locator is missing".into())); }
        let z64_offset = le_u64(&tail, i - 12)?;
        let z = source.read_range(z64_offset, 56).await?;
        if z.len() < 56 || &z[0..4] != ZIP64_EOCD { return Err(ArkError::Message("ZIP64 end record is missing or damaged".into())); }
        if le_u32(&z, 16)? != 0 || le_u32(&z, 20)? != 0 { return Err(ArkError::Message("split ZIP64 archives are not supported".into())); }
        entries_count = le_u64(&z, 32)?;
        cd_size = le_u64(&z, 40)?;
        cd_offset = le_u64(&z, 48)?;
        version = "ZIP64".into();
        anchor = z64_offset;
    }
    if cd_size == 0 { return Ok((vec![], version, None)); }
    if cd_size > 256 * 1024 * 1024 { return Err(ArkError::Message("central directory is unusually large (>256 MiB); refusing unsafe metadata allocation".into())); }
    let shift = anchor.checked_sub(cd_size).and_then(|v| v.checked_sub(cd_offset)).unwrap_or(0);
    let cd_start = cd_offset.checked_add(shift).ok_or_else(|| ArkError::Message("ZIP central-directory offset overflow".into()))?;
    if cd_start + cd_size > probe.size { return Err(ArkError::Message("ZIP central directory points outside the archive".into())); }
    let cd = source.read_range(cd_start, cd_size as usize).await?;
    let mut pos = 0usize;
    let mut entries = Vec::new();
    while pos + 46 <= cd.len() && entries.len() < entries_count as usize {
        if &cd[pos..pos + 4] != ZIP_CENTRAL { return Err(ArkError::Message("invalid ZIP central directory entry".into())); }
        let flags = le_u16(&cd, pos + 8)?;
        let mut method = le_u16(&cd, pos + 10)?;
        let crc = le_u32(&cd, pos + 16)?;
        let mut packed = le_u32(&cd, pos + 20)? as u64;
        let mut unpacked = le_u32(&cd, pos + 24)? as u64;
        let name_len = le_u16(&cd, pos + 28)? as usize;
        let extra_len = le_u16(&cd, pos + 30)? as usize;
        let comment_len = le_u16(&cd, pos + 32)? as usize;
        let disk_start = le_u16(&cd, pos + 34)?;
        let mut local_offset = le_u32(&cd, pos + 42)? as u64;
        let end = pos + 46 + name_len + extra_len + comment_len;
        if end > cd.len() { return Err(ArkError::Message("truncated ZIP central directory entry".into())); }
        if disk_start != 0 { return Err(ArkError::Message("split ZIP entries are not supported".into())); }
        let raw_name = &cd[pos + 46..pos + 46 + name_len];
        let mut name = String::from_utf8_lossy(raw_name).to_string();
        let extra = &cd[pos + 46 + name_len..pos + 46 + name_len + extra_len];
        let mut p = 0usize;
        while p + 4 <= extra.len() {
            let id = le_u16(extra, p)?;
            let n = le_u16(extra, p + 2)? as usize;
            p += 4;
            if p + n > extra.len() { break; }
            let data = &extra[p..p + n];
            if id == 1 {
                let mut q = 0usize;
                if unpacked == u32::MAX as u64 && q + 8 <= data.len() { unpacked = le_u64(data, q)?; q += 8; }
                if packed == u32::MAX as u64 && q + 8 <= data.len() { packed = le_u64(data, q)?; q += 8; }
                if local_offset == u32::MAX as u64 && q + 8 <= data.len() { local_offset = le_u64(data, q)?; }
            } else if id == 0x7075 && n > 5 && data[0] == 1 { name = String::from_utf8_lossy(&data[5..]).to_string(); }
            p += n;
        }
        let path = clean_entry_path(&name);
        let kind = if name.ends_with('/') { "folder" } else { "file" };
        let encrypted = flags & 1 != 0;
        if method == 99 { method = 99; }
        // Defer reading each entry's local file header until download time so
        // remote indexing does not issue one HTTP request per entry.
        entries.push(ArchiveEntry { path, kind: kind.into(), size: unpacked, packed_size: packed, method: zip_method_name(method).into(), method_code: method, header_offset: local_offset + shift, header_size: 0, data_offset: 0, encrypted, crc32: Some(crc) });
        pos = end;
    }
    let warning = if entries.len() as u64 != entries_count { Some(format!("central directory advertises {entries_count} entries, but {} were readable", entries.len())) } else { None };
    Ok((entries, version, warning))
}

fn read_vint(bytes: &[u8], at: &mut usize) -> Result<u64> {
    let mut result = 0u64;
    let mut shift = 0;
    while *at < bytes.len() && shift < 64 {
        let byte = bytes[*at]; *at += 1;
        result |= ((byte & 0x7f) as u64) << shift;
        if byte & 0x80 == 0 { return Ok(result); }
        shift += 7;
    }
    Err(ArkError::Message("truncated RAR5 variable integer".into()))
}

struct RarBlock { kind: u64, data_size: u64, total_header: u64, entry: Option<ArchiveEntry>, archive_flags: Option<u64> }

fn parse_rar_block(data: &[u8], offset: u64) -> Result<RarBlock> {
    if data.len() < 8 { return Err(ArkError::Message("truncated RAR5 header".into())); }
    let expected = le_u32(data, 0)?;
    let mut at = 4;
    let header_size = read_vint(data, &mut at)? as usize;
    if header_size < 3 || header_size > MAX_HEADER { return Err(ArkError::Message("implausible RAR5 header size".into())); }
    let total = at + header_size;
    if total > data.len() { return Err(ArkError::Message("truncated RAR5 header block".into())); }
    let mut crc = Hasher::new(); crc.update(&data[4..total]);
    if crc.finalize() != expected { return Err(ArkError::Message("RAR5 header CRC mismatch".into())); }
    let body = &data[at..total];
    let mut p = 0;
    let kind = read_vint(body, &mut p)?;
    let flags = read_vint(body, &mut p)?;
    // Split-volume file data: general header flags 0x10 = data continues in next volume, 0x08 = data starts in previous volume.
    if flags & (0x08 | 0x10) != 0 { return Err(ArkError::Message("split RAR5 volumes are not supported".into())); }
    let extra_size = if flags & 1 != 0 { read_vint(body, &mut p)? as usize } else { 0 };
    let data_size = if flags & 2 != 0 { read_vint(body, &mut p)? } else { 0 };
    let mut archive_flags = None;
    let mut entry = None;
    if kind == 1 {
        archive_flags = Some(read_vint(body, &mut p)?);
    } else if kind == 2 || kind == 3 {
        let file_flags = read_vint(body, &mut p)?;
        let unpacked = read_vint(body, &mut p)?;
        let _attrs = read_vint(body, &mut p)?;
        let mut crc32 = None;
        if file_flags & 2 != 0 { p += 4; }
        if file_flags & 4 != 0 { crc32 = Some(le_u32(body, p)?); p += 4; }
        let compression = read_vint(body, &mut p)?;
        let _host_os = read_vint(body, &mut p)?;
        let name_len = read_vint(body, &mut p)? as usize;
        if p + name_len > body.len() { return Err(ArkError::Message("truncated RAR5 filename".into())); }
        let path = clean_entry_path(&String::from_utf8_lossy(&body[p..p + name_len]));
        let extras = if extra_size != 0 && extra_size <= body.len() { &body[body.len() - extra_size..] } else { &[] };
        // Scan the extra area for a file-encryption record (type 1). Each record
        // starts with a variable-length size, then a variable-length type.
        let mut encrypted = false;
        let mut extra_pos = 0usize;
        while extra_pos < extras.len() {
            let size = read_vint(extras, &mut extra_pos)? as usize;
            if size == 0 || size > extras.len() - extra_pos { break; }
            let mut q = extra_pos;
            if read_vint(extras, &mut q)? == 1 { encrypted = true; }
            extra_pos += size;
        }
        let kind_name = if kind == 3 { "service" } else if file_flags & 1 != 0 { "folder" } else { "file" };
        entry = Some(ArchiveEntry {
            path, kind: kind_name.into(), size: if file_flags & 8 != 0 { 0 } else { unpacked }, packed_size: data_size,
            method: if (compression >> 7) & 7 == 0 { "Stored".into() } else { format!("RAR{}", (compression >> 7) & 7) },
            method_code: ((compression >> 7) & 7) as u16, header_offset: offset,
            header_size: total as u64, data_offset: offset + total as u64, encrypted, crc32,
        });
    }
    Ok(RarBlock { kind, data_size, total_header: total as u64, entry, archive_flags })
}

async fn read_rar_block(source: &ArchiveSource, offset: u64, total: u64) -> Result<RarBlock> {
    let remaining = total - offset;
    for cap in [512u64, 64 * 1024, MAX_HEADER as u64 + 16] {
        let len = remaining.min(cap) as usize;
        let buf = source.read_range(offset, len).await?;
        match parse_rar_block(&buf, offset) {
            Ok(block) => return Ok(block),
            Err(error) if error.to_string().contains("truncated") && (len as u64) < remaining && cap < MAX_HEADER as u64 + 16 => continue,
            Err(error) => return Err(error),
        }
    }
    Err(ArkError::Message("truncated RAR5 header block".into()))
}

async fn index_rar5(source: &ArchiveSource, probe: &Probe) -> Result<(Vec<ArchiveEntry>, String, Option<String>, bool, u64)> {
    let mut offset = RAR5_SIGNATURE.len() as u64;
    let mut entries = Vec::new();
    let mut solid = false;
    let mut warning = None;
    let mut main_end = None;
    while offset < probe.size {
        let block = match read_rar_block(source, offset, probe.size).await {
            Ok(block) => block,
            Err(e) => { warning = Some(format!("index stops at byte {offset}: {e}")); break; }
        };
        if block.kind == 1 {
            let flags = block.archive_flags.unwrap_or(0);
            if flags & 1 != 0 { return Err(ArkError::Message("split RAR5 volumes are not supported".into())); }
            solid = flags & 4 != 0;
            main_end = Some(offset + block.total_header);
        }
        if block.kind == 4 { return Err(ArkError::Message("encrypted RAR5 archives are not supported".into())); }
        if let Some(entry) = block.entry {
            if entry.kind != "service" { entries.push(entry); }
        }
        let next = offset.checked_add(block.total_header).and_then(|v| v.checked_add(block.data_size));
        if let Some(next) = next { offset = next; } else { return Err(ArkError::Message("RAR5 offset overflow".into())); }
        if block.kind == 5 { break; }
    }
    let extra = if solid { Some("Solid RAR detected: selected files are extracted in source order when the local unrar tool is available.".into()) } else { warning };
    Ok((entries, "RAR5".into(), extra, solid, main_end.ok_or_else(|| ArkError::Message("RAR5 main header is missing".into()))?))
}

async fn build_index(source: &ArchiveSource) -> Result<ArchiveSession> {
    let source = source.with_client()?;
    let probe = source.probe().await?;
    if probe.size < 8 { return Err(ArkError::Message("archive is too small".into())); }
    let head = source.read_range(0, probe.size.min(4096) as usize).await?;
    let (format, version, entries, warning, solid, rar_main_end) = if head.starts_with(RAR5_SIGNATURE) {
        let (entries, version, warning, solid, main_end) = index_rar5(&source, &probe).await?;
        ("RAR5".into(), version, entries, warning, solid, Some(main_end))
    } else if head.starts_with(RAR4_SIGNATURE) {
        return Err(ArkError::Message("RAR4 and older archives are not supported; ArkHive requires RAR5".into()));
    } else {
        let (entries, version, warning) = index_zip(&source, &probe).await?;
        ("ZIP".into(), version, entries, warning, false, None)
    };
    let (name, source_type) = match &source {
        ArchiveSource::Http(http) => (url_name(&http.url), "remote".to_string()),
        ArchiveSource::Local(path) => (path.file_name().unwrap_or_default().to_string_lossy().to_string(), "local".to_string()),
    };
    let info = ArchiveInfo { id: Uuid::new_v4().to_string(), name, source_label: probe.label, source_type, format, version, total_size: probe.size, range_supported: probe.range_supported, entries, warning };
    Ok(ArchiveSession { info, source, is_solid_rar: solid, rar_main_end })
}

#[tauri::command]
async fn import_archive(request: ImportRequest, state: State<'_, AppState>) -> std::result::Result<ArchiveInfo, String> {
    let source = parse_import(&request.input, &request.headers).map_err(|e| e.to_string())?;
    let session = build_index(&source).await.map_err(|e| e.to_string())?;
    let info = session.info.clone();
    state.archives.write().await.insert(info.id.clone(), session);
    Ok(info)
}

#[tauri::command]
async fn select_local_archive() -> std::result::Result<Option<String>, String> {
    tokio::task::spawn_blocking(|| rfd::FileDialog::new().add_filter("Archives", &["zip", "rar"]).pick_file())
        .await.map_err(|e| e.to_string())
        .map(|choice| choice.map(|path| path.to_string_lossy().to_string()))
}

#[tauri::command]
async fn import_local_archive(path: String, state: State<'_, AppState>) -> std::result::Result<ArchiveInfo, String> {
    let source = ArchiveSource::Local(PathBuf::from(path));
    let session = build_index(&source).await.map_err(|e| e.to_string())?;
    let info = session.info.clone();
    state.archives.write().await.insert(info.id.clone(), session);
    Ok(info)
}

#[tauri::command]
async fn get_settings(state: State<'_, AppState>) -> std::result::Result<Settings, String> { Ok(state.settings.lock().await.clone()) }

#[tauri::command]
async fn save_settings(settings: Settings, state: State<'_, AppState>) -> std::result::Result<Settings, String> {
    if !(1..=64).contains(&settings.chunk_mib) { return Err("chunk size must be between 1 and 64 MiB".into()); }
    for proxy in &settings.proxies {
        if proxy.enabled && !proxy.url.starts_with("http://") && !proxy.url.starts_with("https://") && !proxy.url.starts_with("socks5://") {
            return Err(format!("proxy '{}' must begin with http://, https://, or socks5://", proxy.url));
        }
    }
    persist_settings(&settings).map_err(|e| e.to_string())?;
    *state.settings.lock().await = settings.clone();
    Ok(settings)
}

async fn selected_proxy(state: &AppState) -> Option<String> {
    let settings = state.settings.lock().await;
    let active: Vec<_> = settings.proxies.iter().filter(|p| p.enabled).collect();
    if active.is_empty() { return None; }
    let turn = state.proxy_turn.fetch_add(1, Ordering::Relaxed);
    Some(active[turn % active.len()].url.clone())
}

#[tauri::command]
async fn queue_downloads(request: QueueRequest, app: AppHandle, state: State<'_, AppState>) -> std::result::Result<Vec<DownloadRecord>, String> {
    let session = state.archives.read().await.get(&request.archive_id).cloned().ok_or_else(|| "archive session is no longer available".to_string())?;
    let wanted: std::collections::HashSet<_> = request.paths.into_iter().collect();
    let mut created = vec![];
    let mut records = state.downloads.lock().await;
    let mut queue = state.queue.lock().await;
    for entry in session.info.entries.iter().filter(|entry| entry.kind == "file" && wanted.contains(&entry.path)) {
        if records.iter().any(|record| record.archive_id == session.info.id && record.path == entry.path && record.status != "failed") { continue; }
        let record = DownloadRecord { id: Uuid::new_v4().to_string(), archive_id: session.info.id.clone(), archive_name: session.info.name.clone(), path: entry.path.clone(), size: entry.size, downloaded: 0, status: "queued".into(), error: None };
        queue.items.push_back(record.id.clone());
        created.push(record.clone());
        records.push(record);
    }
    let should_start = !created.is_empty() && !queue.running;
    if should_start { queue.running = true; }
    drop(queue);
    drop(records);
    let _ = app.emit("library-changed", ());
    if should_start {
        let app_clone = app.clone();
        tauri::async_runtime::spawn(async move { process_queue(app_clone).await; });
    }
    Ok(created)
}

#[tauri::command]
async fn get_library(state: State<'_, AppState>) -> std::result::Result<Vec<DownloadRecord>, String> { Ok(state.downloads.lock().await.clone()) }

async fn update_record(app: &AppHandle, state: &AppState, id: &str, action: impl FnOnce(&mut DownloadRecord)) {
    let record = {
        let mut records = state.downloads.lock().await;
        let Some(record) = records.iter_mut().find(|record| record.id == id) else { return; };
        action(record); record.clone()
    };
    let _ = app.emit("download-progress", record);
    let _ = app.emit("library-changed", ());
}

async fn process_queue(app: AppHandle) {
    loop {
        let state = app.state::<AppState>();
        let id = {
            let mut queue = state.queue.lock().await;
            match queue.items.pop_front() {
                Some(id) => id,
                None => { queue.running = false; return; }
            }
        };
        let record = { state.downloads.lock().await.iter().find(|record| record.id == id).cloned() };
        let Some(record) = record else { continue; };
        let session = { state.archives.read().await.get(&record.archive_id).cloned() };
        let Some(session) = session else { update_record(&app, &state, &id, |record| { record.status = "failed".into(); record.error = Some("archive session expired".into()); }).await; continue; };
        let entry = session.info.entries.iter().find(|entry| entry.path == record.path).cloned();
        let Some(entry) = entry else { continue; };
        update_record(&app, &state, &id, |record| { record.status = "downloading".into(); record.error = None; }).await;
        let source = session.source.with_proxy(selected_proxy(&state).await);
        let settings = state.settings.lock().await.clone();
        let result = download_entry(&app, &id, &session, &source, &entry, &settings).await;
        match result {
            Ok(()) => update_record(&app, &state, &id, |record| { record.status = "complete".into(); record.downloaded = record.size; }).await,
            Err(error) => update_record(&app, &state, &id, |record| { record.status = "failed".into(); record.error = Some(error.to_string()); }).await,
        }
    }
}

fn downloads_root() -> Result<PathBuf> {
    let base = dirs_next::home_dir().map(|path| path.join("Downloads"))
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")).join("Downloads"));
    Ok(base.join("ArkHive"))
}

fn output_path(root: &Path, archive_name: &str, entry_path: &str) -> Result<PathBuf> {
    let archive_folder = clean_entry_path(archive_name).replace(['/', '\\'], "_");
    let mut output = root.join(archive_folder);
    for part in Path::new(entry_path).components() {
        if let Component::Normal(name) = part { output.push(name); }
    }
    if output == root { return Err(ArkError::Message("unsafe output path".into())); }
    Ok(output)
}

fn unique_output_path(path: PathBuf) -> PathBuf {
    if !path.exists() { return path; }
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("file");
    let ext = path.extension().and_then(|e| e.to_str());
    for n in 1.. {
        let name = match ext {
            Some(ext) if !ext.is_empty() => format!("{stem} ({n}).{ext}"),
            _ => format!("{stem} ({n})"),
        };
        let candidate = parent.join(name);
        if !candidate.exists() { return candidate; }
    }
    unreachable!()
}

fn temp_sibling(path: &Path, suffix: &str) -> PathBuf {
    let ext = path.extension().and_then(|v| v.to_str()).unwrap_or("part");
    path.with_extension(format!("{ext}.{suffix}"))
}

async fn fetch_range_to_temp<F>(source: &ArchiveSource, start: u64, len: u64, partial: &Path, chunk: usize, speed_mbps: u32, mut on_progress: F) -> Result<()>
where F: FnMut(u64) + Send {
    if let Some(parent) = partial.parent() { tokio::fs::create_dir_all(parent).await?; }
    let result = async {
        let mut file = tokio::fs::File::create(partial).await?;
        let mut offset = 0u64;
        let started = Instant::now();
        while offset < len {
            let take = (len - offset).min(chunk as u64) as usize;
            let bytes = source.read_range(start + offset, take).await?;
            file.write_all(&bytes).await?;
            offset += bytes.len() as u64;
            on_progress(offset);
            if speed_mbps > 0 {
                let theoretical = Duration::from_secs_f64(offset as f64 / (speed_mbps as f64 * 1024.0 * 1024.0));
                if theoretical > started.elapsed() { tokio::time::sleep(theoretical - started.elapsed()).await; }
            }
        }
        file.flush().await?;
        Ok(())
    }.await;
    if result.is_err() {
        let _ = tokio::fs::remove_file(partial).await;
    }
    result
}

async fn verify_crc(path: PathBuf, expected: Option<u32>) -> Result<()> {
    if let Some(expected) = expected {
        let actual = tokio::task::spawn_blocking(move || -> Result<u32> {
            let mut file = std::fs::File::open(path)?; let mut hasher = Hasher::new(); let mut buffer = [0u8; 128 * 1024];
            loop { let n = file.read(&mut buffer)?; if n == 0 { break; } hasher.update(&buffer[..n]); }
            Ok(hasher.finalize())
        }).await.map_err(|e| ArkError::Message(e.to_string()))??;
        if actual != expected { return Err(ArkError::Message("CRC check failed; the downloaded entry is corrupt".into())); }
    }
    Ok(())
}

async fn inflate_deflate(packed: PathBuf, output: PathBuf, expected_size: u64, expected_crc: Option<u32>) -> Result<()> {
    let temp = temp_sibling(&output, "arkinflate");
    let packed_for_decode = packed.clone();
    let temp_for_decode = temp.clone();
    let decode_result = tokio::task::spawn_blocking(move || -> Result<()> {
        use flate2::read::DeflateDecoder;
        let input = std::fs::File::open(&packed_for_decode)?;
        let mut decoder = DeflateDecoder::new(input);
        let mut file = std::fs::File::create(&temp_for_decode)?;
        let mut hasher = Hasher::new(); let mut total = 0u64; let mut buffer = [0u8; 128 * 1024];
        loop { let n = decoder.read(&mut buffer).map_err(|e| ArkError::Message(format!("deflate decode failed: {e}")))?; if n == 0 { break; } file.write_all(&buffer[..n])?; hasher.update(&buffer[..n]); total += n as u64; }
        file.flush()?;
        if total != expected_size { return Err(ArkError::Message(format!("decoded ZIP size mismatch ({total} vs {expected_size})"))); }
        if let Some(crc) = expected_crc { if hasher.finalize() != crc { return Err(ArkError::Message("CRC check failed after ZIP decompression".into())); } }
        Ok(())
    }).await.map_err(|e| ArkError::Message(e.to_string())).and_then(|r| r);
    let _ = tokio::fs::remove_file(&packed).await;
    if let Err(err) = decode_result {
        let _ = tokio::fs::remove_file(&temp).await;
        return Err(err);
    }
    if let Err(err) = tokio::fs::rename(&temp, &output).await {
        let _ = tokio::fs::remove_file(&temp).await;
        return Err(err.into());
    }
    Ok(())
}

async fn extract_rar_with_unrar(source: &ArchiveSource, entry: &ArchiveEntry, archive_name: &str, output: &Path, _settings: &Settings, solid: bool, main_end: u64, progress: impl Fn(u64)) -> Result<()> {
    if solid { return Err(ArkError::Message("solid RAR extraction needs preceding archive data and is intentionally not fetched blindly; select a non-solid RAR or extract with a full archive tool".into())); }
    let run_id = Uuid::new_v4();
    let fragment_dir = output.parent().unwrap_or_else(|| Path::new(".")).join(".arkhive-fragments");
    tokio::fs::create_dir_all(&fragment_dir).await?;
    let fragment = fragment_dir.join(format!("{run_id}-{archive_name}.rar"));
    let extract_dir = fragment_dir.join(format!("{run_id}-out"));
    let result: Result<()> = async {
        let main = source.read_range(0, main_end as usize).await?;
        let file_block = source.read_range(entry.header_offset, (entry.header_size + entry.packed_size) as usize).await?;
        let mut output_file = tokio::fs::File::create(&fragment).await?;
        output_file.write_all(RAR5_SIGNATURE).await?;
        output_file.write_all(&main[RAR5_SIGNATURE.len()..]).await?;
        output_file.write_all(&file_block).await?;
        // Valid RAR5 end block: CRC32 of size/type/flags/end-flags + block body.
        let end_body = [3u8, 5, 0, 0]; let mut hasher = Hasher::new(); hasher.update(&end_body); output_file.write_all(&hasher.finalize().to_le_bytes()).await?; output_file.write_all(&end_body).await?;
        output_file.flush().await?; drop(output_file);
        progress(entry.packed_size);
        // Extract into a unique temporary folder so `unrar x` keeps internal
        // paths without overwriting an existing file at `output`.
        tokio::fs::create_dir_all(&extract_dir).await?;
        let status = tokio::process::Command::new("unrar").arg("x").arg("-o+").arg("-idq").arg(&fragment).arg(&extract_dir).output().await
            .map_err(|_| ArkError::Message("compressed RAR5 extraction requires the `unrar` executable on PATH; stored RAR files work without it".into()))?;
        if !status.status.success() {
            return Err(ArkError::Message(format!("unrar failed: {}", String::from_utf8_lossy(&status.stderr).trim())));
        }
        let mut produced = extract_dir.clone();
        for part in Path::new(&entry.path).components() {
            if let Component::Normal(name) = part { produced.push(name); }
        }
        if !tokio::fs::try_exists(&produced).await.unwrap_or(false) {
            return Err(ArkError::Message(format!("unrar reported success but did not produce the expected file '{}'", produced.display())));
        }
        if let Some(parent) = output.parent() { tokio::fs::create_dir_all(parent).await?; }
        tokio::fs::rename(&produced, output).await?;
        Ok(())
    }.await;
    let _ = tokio::fs::remove_file(&fragment).await;
    let _ = tokio::fs::remove_dir_all(&extract_dir).await;
    result
}

async fn resolve_zip_data_offset(source: &ArchiveSource, entry: &ArchiveEntry) -> Result<u64> {
    if entry.data_offset != 0 { return Ok(entry.data_offset); }
    let header = source.read_range(entry.header_offset, 30).await?;
    if header.len() < 30 || &header[0..4] != ZIP_LOCAL {
        return Err(ArkError::Message(format!("local header is missing for '{}'", entry.path)));
    }
    let local_name_len = le_u16(&header, 26)? as u64;
    let local_extra_len = le_u16(&header, 28)? as u64;
    Ok(entry.header_offset + 30 + local_name_len + local_extra_len)
}

async fn download_entry(app: &AppHandle, id: &str, session: &ArchiveSession, source: &ArchiveSource, entry: &ArchiveEntry, settings: &Settings) -> Result<()> {
    if entry.encrypted { return Err(ArkError::Message("encrypted entries need a password workflow, which is not available yet".into())); }
    let source = source.with_client()?;
    let root = downloads_root()?;
    let output = unique_output_path(output_path(&root, &session.info.name, &entry.path)?);
    let chunk = (settings.chunk_mib.clamp(1, 64) as usize) * 1024 * 1024;
    let progress = |downloaded: u64| {
        let app = app.clone(); let id = id.to_string();
        tauri::async_runtime::spawn(async move {
            let state = app.state::<AppState>();
            update_record(&app, &state, &id, |record| record.downloaded = downloaded).await;
        });
    };
    if session.info.format == "ZIP" {
        let data_offset = resolve_zip_data_offset(&source, entry).await?;
        match entry.method_code {
            0 => {
                let partial = temp_sibling(&output, "arkpart");
                fetch_range_to_temp(&source, data_offset, entry.packed_size, &partial, chunk, settings.speed_limit_mbps, progress).await?;
                if let Err(err) = verify_crc(partial.clone(), entry.crc32).await {
                    let _ = tokio::fs::remove_file(&partial).await;
                    return Err(err);
                }
                if let Err(err) = tokio::fs::rename(&partial, &output).await {
                    let _ = tokio::fs::remove_file(&partial).await;
                    return Err(err.into());
                }
            }
            8 => {
                let packed = temp_sibling(&output, "arkpacked");
                fetch_range_to_temp(&source, data_offset, entry.packed_size, &packed, chunk, settings.speed_limit_mbps, progress).await?;
                if let Some(parent) = output.parent() { tokio::fs::create_dir_all(parent).await?; }
                inflate_deflate(packed, output, entry.size, entry.crc32).await?;
            }
            _ => return Err(ArkError::Message(format!("ZIP method '{}' is indexed but extraction is not yet built in", entry.method))),
        }
    } else if entry.method_code == 0 {
        let partial = temp_sibling(&output, "arkpart");
        fetch_range_to_temp(&source, entry.data_offset, entry.packed_size, &partial, chunk, settings.speed_limit_mbps, progress).await?;
        if let Err(err) = verify_crc(partial.clone(), entry.crc32).await {
            let _ = tokio::fs::remove_file(&partial).await;
            return Err(err);
        }
        if let Err(err) = tokio::fs::rename(&partial, &output).await {
            let _ = tokio::fs::remove_file(&partial).await;
            return Err(err.into());
        }
    } else {
        let main_end = session.rar_main_end.ok_or_else(|| ArkError::Message("RAR5 main header was not retained by the index".into()))?;
        extract_rar_with_unrar(&source, entry, &session.info.name, &output, settings, session.is_solid_rar, main_end, progress).await?;
    }
    Ok(())
}

pub fn run() {
    tauri::Builder::default()
        .manage(AppState::load())
        .invoke_handler(tauri::generate_handler![import_archive, select_local_archive, import_local_archive, get_settings, save_settings, queue_downloads, get_library])
        .run(tauri::generate_context!())
        .expect("error while running ArkHive");
}
