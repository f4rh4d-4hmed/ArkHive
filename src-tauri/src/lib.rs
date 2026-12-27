use std::{
    collections::{HashMap, VecDeque},
    io::{Read, Write},
    path::{Component, Path, PathBuf},
    sync::{atomic::{AtomicU64, AtomicUsize, Ordering}, Arc},
    time::{Duration, Instant},
};

use crc32fast::Hasher;
use reqwest::{header::{HeaderMap, HeaderName, HeaderValue, ACCEPT_ENCODING, RANGE}, Client, StatusCode};
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager, State};
use thiserror::Error;
use tokio::{io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt}, sync::{Mutex, RwLock}, task::JoinSet};
use uuid::Uuid;

const RAR5_SIGNATURE: &[u8] = b"Rar!\x1a\x07\x01\x00";
const RAR4_SIGNATURE: &[u8] = b"Rar!\x1a\x07\x00";
const ZIP_EOCD: &[u8] = b"PK\x05\x06";
const ZIP64_LOCATOR: &[u8] = b"PK\x06\x07";
const ZIP64_EOCD: &[u8] = b"PK\x06\x06";
const ZIP_CENTRAL: &[u8] = b"PK\x01\x02";
const ZIP_LOCAL: &[u8] = b"PK\x03\x04";
const MAX_HEADER: usize = 2 * 1024 * 1024;
const INDEX_CONNECTIONS: usize = 8;
const PARALLEL_CD_THRESHOLD: u64 = 256 * 1024;
const ZIP_TAIL_FAST: u64 = 65_558;
const ZIP_TAIL_FALLBACK: u64 = 131_072;
const INDEX_EMIT_INTERVAL_MS: u64 = 110;
const INDEX_ENTRY_BATCH: usize = 160;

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
    bytes_used: u64,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct IndexProgressEvent {
    request_id: String,
    phase: String,
    name: Option<String>,
    format: Option<String>,
    version: Option<String>,
    total_size: u64,
    bytes_used: u64,
    progress: Option<f64>,
    entries_found: u64,
    new_entries: Vec<ArchiveEntry>,
    warning: Option<String>,
}

#[derive(Clone)]
struct IndexTracker {
    request_id: String,
    app: AppHandle,
    bytes_used: Arc<AtomicU64>,
    total_size: Arc<AtomicU64>,
    entries_found: Arc<AtomicU64>,
    last_emit_ms: Arc<AtomicU64>,
    started: Instant,
}

impl IndexTracker {
    fn new(request_id: String, app: AppHandle) -> Self {
        Self {
            request_id,
            app,
            bytes_used: Arc::new(AtomicU64::new(0)),
            total_size: Arc::new(AtomicU64::new(0)),
            entries_found: Arc::new(AtomicU64::new(0)),
            last_emit_ms: Arc::new(AtomicU64::new(0)),
            started: Instant::now(),
        }
    }

    fn bytes_used(&self) -> u64 {
        self.bytes_used.load(Ordering::Relaxed)
    }

    fn add_bytes(&self, n: u64) {
        self.bytes_used.fetch_add(n, Ordering::Relaxed);
    }

    fn set_total_size(&self, size: u64) {
        self.total_size.store(size, Ordering::Relaxed);
    }

    fn add_entries(&self, count: u64) -> u64 {
        self.entries_found.fetch_add(count, Ordering::Relaxed) + count
    }

    fn should_emit_now(&self) -> bool {
        let now = self.started.elapsed().as_millis() as u64;
        let last = self.last_emit_ms.load(Ordering::Relaxed);
        if now.saturating_sub(last) >= INDEX_EMIT_INTERVAL_MS {
            self.last_emit_ms.store(now, Ordering::Relaxed);
            true
        } else {
            false
        }
    }

    fn emit(&self, phase: &str, name: Option<String>, format: Option<String>, version: Option<String>, progress: Option<f64>, new_entries: Vec<ArchiveEntry>, warning: Option<String>) {
        let now = self.started.elapsed().as_millis() as u64;
        self.last_emit_ms.store(now, Ordering::Relaxed);
        let event = IndexProgressEvent {
            request_id: self.request_id.clone(),
            phase: phase.to_string(),
            name,
            format,
            version,
            total_size: self.total_size.load(Ordering::Relaxed),
            bytes_used: self.bytes_used.load(Ordering::Relaxed),
            progress,
            entries_found: self.entries_found.load(Ordering::Relaxed),
            new_entries,
            warning,
        };
        let _ = self.app.emit("index-progress", event);
    }

    fn emit_throttled_bytes(&self, phase: &str, progress: Option<f64>) {
        if self.should_emit_now() {
            self.emit(phase, None, None, None, progress, vec![], None);
        }
    }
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
    first_byte: Option<u8>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ImportRequest {
    input: String,
    headers: String,
    #[serde(default)]
    request_id: Option<String>,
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
            .pool_max_idle_per_host(INDEX_CONNECTIONS * 2)
            .tcp_nodelay(true)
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
    async fn probe(&self, tracker: Option<&IndexTracker>) -> Result<Probe> {
        match self {
            Self::Local(path) => {
                let meta = tokio::fs::metadata(path).await?;
                Ok(Probe {
                    size: meta.len(),
                    range_supported: true,
                    label: path.file_name().unwrap_or_default().to_string_lossy().to_string(),
                    first_byte: None,
                })
            }
            Self::Http(source) => {
                let client = source.client()?;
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
                let body = response.bytes().await?;
                if let Some(t) = tracker {
                    t.add_bytes(body.len() as u64);
                }
                Ok(Probe {
                    size: found_size,
                    range_supported: true,
                    label: url_name(&source.url),
                    first_byte: body.first().copied(),
                })
            }
        }
    }

    async fn read_range(&self, start: u64, len: usize) -> Result<Vec<u8>> {
        self.read_range_tracked(start, len, None, None).await
    }

    async fn read_range_tracked(&self, start: u64, len: usize, tracker: Option<&IndexTracker>, phase: Option<&str>) -> Result<Vec<u8>> {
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
                let mut response = source.client()?.get(&source.url).header(RANGE, format!("bytes={start}-{end}")).send().await?;
                if response.status() != StatusCode::PARTIAL_CONTENT {
                    return Err(ArkError::Message(format!("server returned HTTP {} for byte range {start}-{end}", response.status())));
                }
                let actual = response.headers().get("content-range").and_then(|v| v.to_str().ok())
                    .ok_or_else(|| ArkError::Message("range response omitted Content-Range".into()))?;
                let (got_start, _, _) = parse_content_range(actual)?;
                if got_start != start { return Err(ArkError::Message("server returned a mismatched Content-Range".into())); }
                let mut bytes = Vec::with_capacity(len);
                while let Some(chunk) = response.chunk().await? {
                    let n = chunk.len() as u64;
                    if let Some(t) = tracker {
                        t.add_bytes(n);
                        if let Some(p) = phase {
                            t.emit_throttled_bytes(p, None);
                        }
                    }
                    bytes.extend_from_slice(&chunk);
                }
                if bytes.len() != len { return Err(ArkError::Message(format!("truncated range response (wanted {len} bytes, got {})", bytes.len()))); }
                Ok(bytes)
            }
        }
    }

    async fn read_range_with_retry(&self, start: u64, len: usize, tracker: Option<&IndexTracker>, phase: Option<&str>) -> Result<Vec<u8>> {
        let mut last_err = None;
        for attempt in 0..3 {
            match self.read_range_tracked(start, len, tracker, phase).await {
                Ok(data) => return Ok(data),
                Err(err) => {
                    let msg = err.to_string();
                    let retryable = matches!(err, ArkError::Http(_))
                        || msg.contains("HTTP 429")
                        || msg.contains("HTTP 500")
                        || msg.contains("HTTP 502")
                        || msg.contains("HTTP 503")
                        || msg.contains("HTTP 504")
                        || msg.contains("truncated range response");
                    last_err = Some(err);
                    if !retryable || attempt == 2 {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(200 * (attempt as u64 + 1))).await;
                }
            }
        }
        Err(last_err.unwrap_or_else(|| ArkError::Message("range request failed".into())))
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

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16);
            let lo = (bytes[i + 2] as char).to_digit(16);
            if let (Some(h), Some(l)) = (hi, lo) {
                let b = ((h << 4) | l) as u8;
                if b >= 0x20 && b != 0x7f {
                    out.push(b);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| input.to_string())
}

fn url_name(url: &str) -> String {
    let clean = url.split('#').next().unwrap_or(url).split('?').next().unwrap_or(url);
    let last = clean.rsplit('/').next().filter(|s| !s.is_empty()).unwrap_or("remote-archive");
    let decoded = percent_decode(last);
    if decoded.trim().is_empty() { last.to_string() } else { decoded }
}

fn strip_archive_ext(name: &str) -> (&str, bool) {
    let lower = name.to_ascii_lowercase();
    for ext in [".tar.gz", ".zip", ".rar", ".7z", ".z01", ".tgz"] {
        if lower.ends_with(ext) && name.len() > ext.len() {
            return (&name[..name.len() - ext.len()], true);
        }
    }
    (name, false)
}

fn strip_file_ext(name: &str) -> &str {
    if let Some(dot) = name.rfind('.') {
        if dot > 0 && dot < name.len() - 1 {
            let ext_len = name.len() - dot - 1;
            if ext_len <= 10 && name[dot + 1..].chars().all(|c| c.is_ascii_alphanumeric()) {
                return &name[..dot];
            }
        }
    }
    name
}

fn is_garbage_archive_name(name: &str) -> bool {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return true;
    }
    let (stem, has_ext) = strip_archive_ext(trimmed);
    let stem = stem.trim();
    if stem.is_empty() {
        return true;
    }
    let lower = stem.to_ascii_lowercase();

    const ALWAYS_GENERIC: &[&str] = &[
        "download", "dl", "file", "get", "blob", "attachment", "remote-archive", "stream", "fetch",
    ];
    if ALWAYS_GENERIC.contains(&lower.as_str()) {
        return true;
    }
    if !has_ext && matches!(lower.as_str(), "archive" | "content" | "data" | "raw" | "index" | "export" | "temp" | "tmp" | "bin") {
        return true;
    }

    // UUID: 8-4-4-4-12 hex
    let parts: Vec<&str> = stem.split('-').collect();
    if parts.len() == 5
        && parts[0].len() == 8 && parts[1].len() == 4 && parts[2].len() == 4
        && parts[3].len() == 4 && parts[4].len() == 12
        && parts.iter().all(|p| p.chars().all(|c| c.is_ascii_hexdigit()))
    {
        return true;
    }

    // Keep non-ASCII filenames as-is.
    if stem.chars().any(|c| !c.is_ascii()) {
        return false;
    }

    let has_sep = stem.chars().any(|c| matches!(c, ' ' | '_' | '-' | '.'));
    let alnum: Vec<char> = stem.chars().filter(|c| c.is_ascii_alphanumeric()).collect();
    if alnum.is_empty() {
        return true;
    }
    if has_sep {
        return stem.chars().all(|c| c.is_ascii_digit() || matches!(c, ' ' | '_' | '-' | '.'));
    }

    let len = stem.len();
    let digits = alnum.iter().filter(|c| c.is_ascii_digit()).count();
    let uppers = alnum.iter().filter(|c| c.is_ascii_uppercase()).count();
    let lowers = alnum.iter().filter(|c| c.is_ascii_lowercase()).count();
    let letters = uppers + lowers;

    if letters == 0 {
        return len >= 4 || !has_ext;
    }

    let all_hex = alnum.iter().all(|c| c.is_ascii_hexdigit());
    if all_hex && digits > 0 && ((has_ext && len >= 12) || (!has_ext && len >= 6)) {
        return true;
    }

    let chars: Vec<char> = stem.chars().collect();
    let mut case_transitions = 0usize;
    let mut class_transitions = 0usize;
    let mut cur_upper_run = 0usize;
    let mut has_upper_cluster_before_lower = false;

    for (idx, &c) in chars.iter().enumerate() {
        if c.is_ascii_uppercase() {
            cur_upper_run += 1;
        } else {
            if c.is_ascii_lowercase() && cur_upper_run >= 2 && idx >= cur_upper_run {
                let run_start = idx - cur_upper_run;
                if run_start > 0 {
                    has_upper_cluster_before_lower = true;
                }
            }
            cur_upper_run = 0;
        }
        if idx > 0 {
            let prev = chars[idx - 1];
            if (prev.is_ascii_lowercase() && c.is_ascii_uppercase())
                || (prev.is_ascii_uppercase() && c.is_ascii_lowercase())
            {
                case_transitions += 1;
            }
            if prev.is_ascii_alphabetic() != c.is_ascii_alphabetic() {
                class_transitions += 1;
            }
        }
    }

    // Internal uppercase cluster inside lowercase word, e.g. "iwIGuufwu".
    if has_upper_cluster_before_lower {
        return true;
    }

    // Interleaved letters and digits, e.g. "xK9pQm2R", "dQw4w9WgXcQ", "a1b2c3d4".
    if class_transitions >= 2 && len >= 6 {
        return true;
    }

    // Random mixed-case switching.
    if case_transitions >= 4 && uppers >= 2 && lowers >= 2 {
        return true;
    }

    // Extensionless random base62-like IDs starting lowercase with mixed case or digits.
    if !has_ext && chars[0].is_ascii_lowercase() && case_transitions >= 2 && len >= 6 {
        return true;
    }
    if !has_ext && uppers > 0 && lowers > 0 && digits > 0 && len >= 5 {
        return true;
    }
    if !has_ext && chars[0].is_ascii_lowercase() && uppers >= 2 {
        return true;
    }

    // Vowel ratio check for random consonant strings (skip short all-caps acronyms).
    let vowels = chars
        .iter()
        .filter(|c| matches!(c.to_ascii_lowercase(), 'a' | 'e' | 'i' | 'o' | 'u' | 'y'))
        .count();
    let is_all_upper = lowers == 0;
    if !is_all_upper || len >= 8 {
        if vowels == 0 && letters >= 5 {
            return true;
        }
        if letters >= 9 && (vowels as f64 / letters as f64) < 0.16 {
            return true;
        }
    }

    false
}

fn infer_name_from_entries(entries: &[ArchiveEntry]) -> Option<String> {
    let mut folder_sizes: HashMap<String, u64> = HashMap::new();
    let mut folder_counts: HashMap<String, u64> = HashMap::new();
    let mut top_files: Vec<(String, u64)> = Vec::new();

    for entry in entries {
        if entry.kind != "file" {
            continue;
        }
        let parts: Vec<&str> = entry.path.split('/').filter(|p| !p.is_empty()).collect();
        if parts.is_empty() {
            continue;
        }
        let first = parts[0];
        let lower_first = first.to_ascii_lowercase();
        if matches!(lower_first.as_str(), "__macosx" | ".ds_store" | "thumbs.db" | "desktop.ini") {
            continue;
        }
        if parts.len() > 1 {
            *folder_sizes.entry(first.to_string()).or_insert(0) += entry.size;
            *folder_counts.entry(first.to_string()).or_insert(0) += 1;
        } else {
            top_files.push((first.to_string(), entry.size));
        }
    }

    let best_folder = folder_sizes
        .iter()
        .max_by_key(|(name, size)| {
            let count = folder_counts.get(*name).copied().unwrap_or(0);
            (**size, count)
        })
        .map(|(name, size)| (name.clone(), *size, folder_counts.get(name).copied().unwrap_or(0)));

    let best_file = top_files
        .iter()
        .max_by_key(|(_, size)| *size)
        .map(|(name, size)| (name.clone(), *size));

    let chosen = match (best_folder, best_file) {
        (Some((folder_name, f_size, f_count)), Some((file_name, file_size))) => {
            if f_size >= file_size || (f_size == 0 && file_size == 0 && f_count >= 1) {
                folder_name
            } else {
                strip_file_ext(&file_name).to_string()
            }
        }
        (Some((folder_name, _, _)), None) => folder_name,
        (None, Some((file_name, _))) => strip_file_ext(&file_name).to_string(),
        (None, None) => return None,
    };

    let cleaned = chosen.trim().to_string();
    if cleaned.is_empty() { None } else { Some(cleaned) }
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

fn parse_zip_cd_entry(cd: &[u8], pos: usize, shift: u64) -> Result<Option<(ArchiveEntry, usize)>> {
    if pos + 46 > cd.len() {
        return Ok(None);
    }
    if &cd[pos..pos + 4] != ZIP_CENTRAL {
        return Err(ArkError::Message("invalid ZIP central directory entry".into()));
    }
    let flags = le_u16(cd, pos + 8)?;
    let mut method = le_u16(cd, pos + 10)?;
    let crc = le_u32(cd, pos + 16)?;
    let mut packed = le_u32(cd, pos + 20)? as u64;
    let mut unpacked = le_u32(cd, pos + 24)? as u64;
    let name_len = le_u16(cd, pos + 28)? as usize;
    let extra_len = le_u16(cd, pos + 30)? as usize;
    let comment_len = le_u16(cd, pos + 32)? as usize;
    let disk_start = le_u16(cd, pos + 34)?;
    let mut local_offset = le_u32(cd, pos + 42)? as u64;
    let entry_len = 46 + name_len + extra_len + comment_len;
    if pos + entry_len > cd.len() {
        return Ok(None);
    }
    if disk_start != 0 {
        return Err(ArkError::Message("split ZIP entries are not supported".into()));
    }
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
        } else if id == 0x7075 && n > 5 && data[0] == 1 {
            name = String::from_utf8_lossy(&data[5..]).to_string();
        }
        p += n;
    }
    let path = clean_entry_path(&name);
    let kind = if name.ends_with('/') { "folder" } else { "file" };
    let encrypted = flags & 1 != 0;
    if method == 99 { method = 99; }
    // Defer reading each entry's local file header until download time so
    // remote indexing does not issue one HTTP request per entry.
    Ok(Some((
        ArchiveEntry {
            path,
            kind: kind.into(),
            size: unpacked,
            packed_size: packed,
            method: zip_method_name(method).into(),
            method_code: method,
            header_offset: local_offset + shift,
            header_size: 0,
            data_offset: 0,
            encrypted,
            crc32: Some(crc),
        },
        entry_len,
    )))
}

fn find_zip_eocd(tail: &[u8]) -> Result<Option<usize>> {
    if tail.len() < 22 { return Ok(None); }
    for i in (0..=tail.len() - 22).rev() {
        if &tail[i..i + 4] == ZIP_EOCD {
            let comment_len = le_u16(tail, i + 20)? as usize;
            if i + 22 + comment_len <= tail.len() {
                return Ok(Some(i));
            }
        }
    }
    Ok(None)
}

async fn index_zip(source: &ArchiveSource, probe: &Probe, tracker: Option<&IndexTracker>) -> Result<(Vec<ArchiveEntry>, String, Option<String>)> {
    if probe.size < 22 { return Err(ArkError::Message("archive is too small to be a ZIP file".into())); }
    if let Some(t) = tracker {
        t.emit("header", None, Some("ZIP".into()), None, None, vec![], None);
    }
    let first_len = probe.size.min(ZIP_TAIL_FAST) as usize;
    let mut tail_offset = probe.size - first_len as u64;
    let mut tail = source.read_range_tracked(tail_offset, first_len, tracker, Some("header")).await?;
    let mut eocd = find_zip_eocd(&tail)?;
    if eocd.is_none() && probe.size > ZIP_TAIL_FAST {
        let fallback_len = probe.size.min(ZIP_TAIL_FALLBACK) as usize;
        tail_offset = probe.size - fallback_len as u64;
        tail = source.read_range_tracked(tail_offset, fallback_len, tracker, Some("header")).await?;
        eocd = find_zip_eocd(&tail)?;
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
        let z = source.read_range_tracked(z64_offset, 56, tracker, Some("header")).await?;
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

    if let Some(t) = tracker {
        t.emit("indexing", None, Some("ZIP".into()), Some(version.clone()), Some(0.0), vec![], None);
    }

    let mut entries = Vec::with_capacity(entries_count.min(200_000) as usize);
    let use_parallel = matches!(source, ArchiveSource::Http(_)) && cd_size > PARALLEL_CD_THRESHOLD;

    if use_parallel {
        let chunk_size = (cd_size / INDEX_CONNECTIONS as u64).clamp(256 * 1024, 2 * 1024 * 1024);
        let mut ranges: Vec<(usize, u64, usize)> = Vec::new();
        let mut off = 0u64;
        let mut idx = 0usize;
        while off < cd_size {
            let len = (cd_size - off).min(chunk_size) as usize;
            ranges.push((idx, cd_start + off, len));
            off += len as u64;
            idx += 1;
        }
        let mut next_to_spawn = 0usize;
        let mut join_set: JoinSet<Result<(usize, Vec<u8>)>> = JoinSet::new();
        let mut completed: HashMap<usize, Vec<u8>> = HashMap::new();
        let mut next_to_parse = 0usize;
        let mut bytes_parsed = 0u64;
        let mut pending = Vec::<u8>::new();
        let mut pos = 0usize;
        let mut batch = Vec::<ArchiveEntry>::new();

        let spawn_one = |js: &mut JoinSet<Result<(usize, Vec<u8>)>>, r: (usize, u64, usize), src: ArchiveSource, tr: Option<IndexTracker>| {
            js.spawn(async move {
                let data = src.read_range_with_retry(r.1, r.2, tr.as_ref(), Some("indexing")).await?;
                Ok((r.0, data))
            });
        };

        while next_to_spawn < ranges.len() && join_set.len() < INDEX_CONNECTIONS {
            spawn_one(&mut join_set, ranges[next_to_spawn], source.clone(), tracker.cloned());
            next_to_spawn += 1;
        }

        while let Some(res) = join_set.join_next().await {
            let (chunk_idx, chunk_bytes) = match res {
                Ok(Ok(pair)) => pair,
                Ok(Err(err)) => {
                    join_set.abort_all();
                    return Err(err);
                }
                Err(err) => {
                    join_set.abort_all();
                    return Err(ArkError::Message(format!("index task failed: {err}")));
                }
            };
            completed.insert(chunk_idx, chunk_bytes);

            while next_to_spawn < ranges.len() && join_set.len() < INDEX_CONNECTIONS {
                spawn_one(&mut join_set, ranges[next_to_spawn], source.clone(), tracker.cloned());
                next_to_spawn += 1;
            }

            while let Some(chunk) = completed.remove(&next_to_parse) {
                bytes_parsed += chunk.len() as u64;
                next_to_parse += 1;
                pending.extend_from_slice(&chunk);

                while entries.len() < entries_count as usize {
                    match parse_zip_cd_entry(&pending, pos, shift) {
                        Ok(Some((entry, consumed))) => {
                            pos += consumed;
                            if tracker.is_some() {
                                batch.push(entry.clone());
                            }
                            entries.push(entry);
                            if batch.len() >= INDEX_ENTRY_BATCH {
                                if let Some(t) = tracker {
                                    t.add_entries(batch.len() as u64);
                                    let pct = ((bytes_parsed as f64 / cd_size as f64) * 100.0).clamp(0.0, 99.0);
                                    t.emit("indexing", None, Some("ZIP".into()), Some(version.clone()), Some(pct), std::mem::take(&mut batch), None);
                                }
                            }
                        }
                        Ok(None) => break,
                        Err(err) => {
                            join_set.abort_all();
                            return Err(err);
                        }
                    }
                }

                if pos > 0 {
                    if pos == pending.len() {
                        pending.clear();
                        pos = 0;
                    } else if pos >= 256 * 1024 {
                        pending.drain(..pos);
                        pos = 0;
                    }
                }
            }

            if let Some(t) = tracker {
                if !batch.is_empty() {
                    t.add_entries(batch.len() as u64);
                    let pct = ((bytes_parsed as f64 / cd_size as f64) * 100.0).clamp(0.0, 99.0);
                    t.emit("indexing", None, Some("ZIP".into()), Some(version.clone()), Some(pct), std::mem::take(&mut batch), None);
                }
            }
        }

        if entries.len() < entries_count as usize && pos < pending.len() {
            return Err(ArkError::Message("truncated ZIP central directory entry".into()));
        }
    } else {
        let cd = source.read_range_tracked(cd_start, cd_size as usize, tracker, Some("indexing")).await?;
        let mut pos = 0usize;
        let mut batch = Vec::<ArchiveEntry>::new();
        while pos + 46 <= cd.len() && entries.len() < entries_count as usize {
            let Some((entry, consumed)) = parse_zip_cd_entry(&cd, pos, shift)? else {
                return Err(ArkError::Message("truncated ZIP central directory entry".into()));
            };
            pos += consumed;
            if tracker.is_some() {
                batch.push(entry.clone());
            }
            entries.push(entry);
            if batch.len() >= INDEX_ENTRY_BATCH {
                if let Some(t) = tracker {
                    t.add_entries(batch.len() as u64);
                    let pct = ((pos as f64 / cd.len().max(1) as f64) * 100.0).clamp(0.0, 99.0);
                    t.emit("indexing", None, Some("ZIP".into()), Some(version.clone()), Some(pct), std::mem::take(&mut batch), None);
                }
            }
        }
        if let Some(t) = tracker {
            if !batch.is_empty() {
                t.add_entries(batch.len() as u64);
                t.emit("indexing", None, Some("ZIP".into()), Some(version.clone()), Some(99.0), batch, None);
            }
        }
    }

    let warning = if entries.len() as u64 != entries_count {
        Some(format!("central directory advertises {entries_count} entries, but {} were readable", entries.len()))
    } else {
        None
    };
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

struct RarCache {
    start: u64,
    data: Vec<u8>,
}

async fn read_rar_block_cached(source: &ArchiveSource, offset: u64, total: u64, cache: &mut RarCache, tracker: Option<&IndexTracker>) -> Result<RarBlock> {
    if offset >= cache.start && offset < cache.start + cache.data.len() as u64 {
        let rel = (offset - cache.start) as usize;
        if let Ok(block) = parse_rar_block(&cache.data[rel..], offset) {
            return Ok(block);
        }
    }
    let remaining = total - offset;
    for cap in [2048u64, 64 * 1024, MAX_HEADER as u64 + 16] {
        let len = remaining.min(cap) as usize;
        let buf = source.read_range_tracked(offset, len, tracker, Some("indexing")).await?;
        let parsed = parse_rar_block(&buf, offset);
        match parsed {
            Ok(block) => {
                cache.start = offset;
                cache.data = buf;
                return Ok(block);
            }
            Err(error) if error.to_string().contains("truncated") && (len as u64) < remaining && cap < MAX_HEADER as u64 + 16 => continue,
            Err(error) => return Err(error),
        }
    }
    Err(ArkError::Message("truncated RAR5 header block".into()))
}

async fn index_rar5(source: &ArchiveSource, probe: &Probe, tracker: Option<&IndexTracker>) -> Result<(Vec<ArchiveEntry>, String, Option<String>, bool, u64)> {
    let mut offset = RAR5_SIGNATURE.len() as u64;
    let mut entries = Vec::new();
    let mut batch = Vec::new();
    let mut solid = false;
    let mut warning = None;
    let mut main_end = None;
    let mut cache = RarCache { start: 0, data: Vec::new() };
    if let Some(t) = tracker {
        t.emit("indexing", None, Some("RAR5".into()), Some("RAR5".into()), Some(0.0), vec![], None);
    }
    while offset < probe.size {
        let block = match read_rar_block_cached(source, offset, probe.size, &mut cache, tracker).await {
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
            if entry.kind != "service" {
                if tracker.is_some() {
                    batch.push(entry.clone());
                }
                entries.push(entry);
            }
        }
        let next = offset.checked_add(block.total_header).and_then(|v| v.checked_add(block.data_size));
        if let Some(next) = next { offset = next; } else { return Err(ArkError::Message("RAR5 offset overflow".into())); }
        if let Some(t) = tracker {
            if batch.len() >= 25 || (!batch.is_empty() && t.should_emit_now()) {
                t.add_entries(batch.len() as u64);
                let pct = ((offset as f64 / probe.size.max(1) as f64) * 100.0).clamp(0.0, 99.0);
                t.emit("indexing", None, Some("RAR5".into()), Some("RAR5".into()), Some(pct), std::mem::take(&mut batch), None);
            }
        }
        if block.kind == 5 { break; }
    }
    if let Some(t) = tracker {
        if !batch.is_empty() {
            t.add_entries(batch.len() as u64);
            t.emit("indexing", None, Some("RAR5".into()), Some("RAR5".into()), Some(99.0), batch, None);
        }
    }
    let extra = if solid { Some("Solid RAR detected: selected files are extracted in source order when the local unrar tool is available.".into()) } else { warning };
    Ok((entries, "RAR5".into(), extra, solid, main_end.ok_or_else(|| ArkError::Message("RAR5 main header is missing".into()))?))
}

async fn build_index(source: &ArchiveSource, tracker: Option<&IndexTracker>) -> Result<ArchiveSession> {
    let source = source.with_client()?;
    if let Some(t) = tracker {
        t.emit("connecting", None, None, None, None, vec![], None);
    }
    let probe = source.probe(tracker).await?;
    if let Some(t) = tracker {
        t.set_total_size(probe.size);
        t.emit("header", None, None, None, None, vec![], None);
    }
    if probe.size < 8 { return Err(ArkError::Message("archive is too small".into())); }
    // Only fetch the leading 8 bytes when the first byte hints at a RAR signature,
    // saving a full RTT and 4 KiB on ZIP archives.
    let maybe_rar = match probe.first_byte {
        Some(b) => b == b'R',
        None => true,
    };
    let (format, version, entries, warning, solid, rar_main_end): (String, String, Vec<ArchiveEntry>, Option<String>, bool, Option<u64>) = if maybe_rar {
        let head = source.read_range_tracked(0, probe.size.min(8) as usize, tracker, Some("header")).await?;
        if head.starts_with(RAR5_SIGNATURE) {
            let (entries, version, warning, solid, main_end) = index_rar5(&source, &probe, tracker).await?;
            ("RAR5".into(), version, entries, warning, solid, Some(main_end))
        } else if head.starts_with(RAR4_SIGNATURE) {
            return Err(ArkError::Message("RAR4 and older archives are not supported; ArkHive requires RAR5".into()));
        } else {
            let (entries, version, warning) = index_zip(&source, &probe, tracker).await?;
            ("ZIP".into(), version, entries, warning, false, None)
        }
    } else {
        let (entries, version, warning) = index_zip(&source, &probe, tracker).await?;
        ("ZIP".into(), version, entries, warning, false, None)
    };
    let (mut name, source_type) = match &source {
        ArchiveSource::Http(http) => (url_name(&http.url), "remote".to_string()),
        ArchiveSource::Local(path) => (path.file_name().unwrap_or_default().to_string_lossy().to_string(), "local".to_string()),
    };
    if source_type == "remote" && is_garbage_archive_name(&name) {
        if let Some(inferred) = infer_name_from_entries(&entries) {
            name = inferred;
        }
    }
    let bytes_used = tracker.map(|t| t.bytes_used()).unwrap_or(0);
    if let Some(t) = tracker {
        t.emit("done", Some(name.clone()), Some(format.clone()), Some(version.clone()), Some(100.0), vec![], warning.clone());
    }
    let info = ArchiveInfo { id: Uuid::new_v4().to_string(), name, source_label: probe.label, source_type, format, version, total_size: probe.size, range_supported: probe.range_supported, entries, warning, bytes_used };
    Ok(ArchiveSession { info, source, is_solid_rar: solid, rar_main_end })
}

#[tauri::command]
async fn import_archive(request: ImportRequest, app: AppHandle, state: State<'_, AppState>) -> std::result::Result<ArchiveInfo, String> {
    let source = parse_import(&request.input, &request.headers).map_err(|e| e.to_string())?;
    let tracker = request.request_id.map(|request_id| IndexTracker::new(request_id, app));
    let session = build_index(&source, tracker.as_ref()).await.map_err(|e| e.to_string())?;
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
    let session = build_index(&source, None).await.map_err(|e| e.to_string())?;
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
    Ok(base)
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

async fn extract_rar_with_unrar(source: &ArchiveSource, entry: &ArchiveEntry, archive_name: &str, output: &Path, _settings: &Settings, solid: bool, _main_end: u64, progress: impl Fn(u64)) -> Result<()> {
    if solid { return Err(ArkError::Message("solid RAR extraction needs preceding archive data and is intentionally not fetched blindly; select a non-solid RAR or extract with a full archive tool".into())); }
    let run_id = Uuid::new_v4();
    let fragment_dir = output.parent().unwrap_or_else(|| Path::new(".")).join(".arkhive-fragments");
    tokio::fs::create_dir_all(&fragment_dir).await?;
    let fragment = fragment_dir.join(format!("{run_id}-{archive_name}.rar"));
    let extract_dir = fragment_dir.join(format!("{run_id}-out"));
    let result: Result<()> = async {
        let file_block = source.read_range(entry.header_offset, (entry.header_size + entry.packed_size) as usize).await?;
        let mut output_file = tokio::fs::File::create(&fragment).await?;
        output_file.write_all(RAR5_SIGNATURE).await?;
        // Write a minimal synthetic RAR5 main header (size=3, type=1, header_flags=0, archive_flags=0)
        // so locator extra records (Quick Open / Recovery Record offsets) from the full archive do not
        // point past the end of this single-file fragment.
        let main_body = [3u8, 1, 0, 0];
        let mut main_hasher = Hasher::new();
        main_hasher.update(&main_body);
        output_file.write_all(&main_hasher.finalize().to_le_bytes()).await?;
        output_file.write_all(&main_body).await?;
        output_file.write_all(&file_block).await?;
        // Valid RAR5 end block: CRC32 of size/type/flags/end-flags + block body.
        let end_body = [3u8, 5, 0, 0]; let mut hasher = Hasher::new(); hasher.update(&end_body); output_file.write_all(&hasher.finalize().to_le_bytes()).await?; output_file.write_all(&end_body).await?;
        output_file.flush().await?; drop(output_file);
        progress(entry.packed_size);
        // Extract into a unique temporary folder so `unrar x` keeps internal
        // paths without overwriting an existing file at `output`.
        tokio::fs::create_dir_all(&extract_dir).await?;
        let mut command = tokio::process::Command::new("unrar");
        command.arg("x").arg("-o+").arg("-idq").arg(&fragment).arg(&extract_dir);
        // Stop a console window flashing up when unrar runs from the windowed app.
        #[cfg(windows)]
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        let status = command.output().await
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

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_file(path: &str, size: u64) -> ArchiveEntry {
        ArchiveEntry {
            path: path.into(),
            kind: "file".into(),
            size,
            packed_size: size,
            method: "Stored".into(),
            method_code: 0,
            header_offset: 0,
            header_size: 0,
            data_offset: 0,
            encrypted: false,
            crc32: None,
        }
    }

    #[test]
    fn detects_garbage_names() {
        for bad in [
            "iwIGuufwu",
            "iwIGuufwu.zip",
            "xK9pQm2R",
            "xK9pQm2R.zip",
            "dQw4w9WgXcQ",
            "AbCdEfGh",
            "uTbKxWzQp.zip",
            "a1b2c3d4",
            "kjsdhf83k",
            "qwrtypzxc",
            "f7c2a1b4-3d9e-4f1a-8b2c-1d3e5f7a9b0c",
            "f7c2a1b4-3d9e-4f1a-8b2c-1d3e5f7a9b0c.zip",
            "5f8b3c2a1d9e4b7c",
            "5f8b3c2a1d9e4b7c.zip",
            "d4e5f6a7",
            "123456789",
            "download",
            "download.zip",
            "file",
            "dl",
            "raw",
            "remote-archive",
            "aBcDeF",
            "kX9fG",
        ] {
            assert!(is_garbage_archive_name(bad), "expected garbage: {bad}");
        }
    }

    #[test]
    fn preserves_meaningful_names() {
        for good in [
            "Blender-4.2-Windows.zip",
            "Photos_2025.zip",
            "GameAssets.zip",
            "MyGame.zip",
            "myProject.zip",
            "PDFReader.zip",
            "Photos2025.zip",
            "Windows11.zip",
            "GTA5.zip",
            "ubuntu-24.04-desktop.zip",
            "Season 1 Complete.zip",
            "Minecraft.zip",
            "ARKHIVE.zip",
            "SDK.zip",
            "iPhone15.zip",
            "notes.zip",
            "日本語アーカイブ.zip",
        ] {
            assert!(!is_garbage_archive_name(good), "expected meaningful: {good}");
        }
    }

    #[test]
    fn infers_name_from_single_folder() {
        let entries = vec![
            fake_file("Cool Game/bin/game.exe", 50_000_000),
            fake_file("Cool Game/data/pack.bin", 120_000_000),
            fake_file("Cool Game/README.txt", 1_000),
        ];
        assert_eq!(infer_name_from_entries(&entries).as_deref(), Some("Cool Game"));
    }

    #[test]
    fn infers_name_from_biggest_folder_ignoring_small_root_files() {
        let entries = vec![
            fake_file("README.txt", 1_500),
            fake_file("SmallDocs/guide.pdf", 200_000),
            fake_file("MainAssets/tex1.png", 40_000_000),
            fake_file("MainAssets/tex2.png", 50_000_000),
            fake_file("__MACOSX/._README.txt", 999_999_999),
        ];
        assert_eq!(infer_name_from_entries(&entries).as_deref(), Some("MainAssets"));
    }

    #[test]
    fn infers_name_from_biggest_file_when_larger_than_folders() {
        let entries = vec![
            fake_file("Movie.2025.1080p.mkv", 4_000_000_000),
            fake_file("Subs/english.srt", 50_000),
        ];
        assert_eq!(infer_name_from_entries(&entries).as_deref(), Some("Movie.2025.1080p"));
    }

    #[test]
    fn infers_name_from_largest_top_file() {
        let entries = vec![
            fake_file("tiny.txt", 100),
            fake_file("SetupInstaller.exe", 120_000_000),
        ];
        assert_eq!(infer_name_from_entries(&entries).as_deref(), Some("SetupInstaller"));
    }

    #[test]
    fn parses_url_name_with_percent_decoding() {
        assert_eq!(url_name("https://example.com/files/My%20Game.zip?token=abc#top"), "My Game.zip");
        assert_eq!(url_name("https://pixeldrain.com/api/file/iwIGuufwu"), "iwIGuufwu");
    }

    #[test]
    fn parses_zip_cd_entry_across_partial_buffer() {
        let name = b"folder/hello.txt";
        let mut cd = Vec::new();
        cd.extend_from_slice(ZIP_CENTRAL);
        cd.extend_from_slice(&20u16.to_le_bytes()); // version made by
        cd.extend_from_slice(&20u16.to_le_bytes()); // version needed
        cd.extend_from_slice(&0u16.to_le_bytes());  // flags
        cd.extend_from_slice(&8u16.to_le_bytes());  // method deflate
        cd.extend_from_slice(&0u16.to_le_bytes());  // mod time
        cd.extend_from_slice(&0u16.to_le_bytes());  // mod date
        cd.extend_from_slice(&0x12345678u32.to_le_bytes()); // crc
        cd.extend_from_slice(&42u32.to_le_bytes()); // packed
        cd.extend_from_slice(&99u32.to_le_bytes()); // unpacked
        cd.extend_from_slice(&(name.len() as u16).to_le_bytes()); // name len
        cd.extend_from_slice(&0u16.to_le_bytes());  // extra len
        cd.extend_from_slice(&0u16.to_le_bytes());  // comment len
        cd.extend_from_slice(&0u16.to_le_bytes());  // disk start
        cd.extend_from_slice(&0u16.to_le_bytes());  // int attrs
        cd.extend_from_slice(&0u32.to_le_bytes());  // ext attrs
        cd.extend_from_slice(&128u32.to_le_bytes()); // local header offset
        cd.extend_from_slice(name);

        // Truncated buffer returns Ok(None) cleanly so streaming can wait for next chunk
        assert!(parse_zip_cd_entry(&cd[..cd.len() - 3], 0, 0).unwrap().is_none());
        let (entry, consumed) = parse_zip_cd_entry(&cd, 0, 10).unwrap().unwrap();
        assert_eq!(consumed, cd.len());
        assert_eq!(entry.path, "folder/hello.txt");
        assert_eq!(entry.size, 99);
        assert_eq!(entry.packed_size, 42);
        assert_eq!(entry.header_offset, 138);
    }
}

#[cfg(test)]
mod regression_tests;
