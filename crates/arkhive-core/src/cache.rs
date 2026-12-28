//! On-disk index cache: one JSON file per archive URL, evicted least-recently-used.

use std::{fs, path::PathBuf, time::SystemTime};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    config::atomic_write,
    http_range::{ArchiveSource, Probe},
    index::{ArchiveEntry, ArchiveInfo, ArchiveSession},
    sevenz::SevenZipLayout,
};

const SCHEMA: u32 = 1;

/// The HTTP validators of a remote file. Any change means the stored index is stale.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq, Debug)]
pub struct CacheKey {
    pub url: String,
    pub content_length: u64,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
}

impl CacheKey {
    pub fn new(url: &str, probe: &Probe) -> Self {
        Self { url: url.into(), content_length: probe.size, etag: probe.etag.clone(), last_modified: probe.last_modified.clone() }
    }
}

/// `ArchiveEntry` hides its offsets from the UI, so the cache has its own complete form.
#[derive(Serialize, Deserialize)]
struct Row(String, String, u64, u64, String, u16, u64, u64, u64, bool, Option<u32>, Option<u32>, u64, Option<String>);

impl From<&ArchiveEntry> for Row {
    fn from(e: &ArchiveEntry) -> Self {
        Row(e.path.clone(), e.kind.clone(), e.size, e.packed_size, e.method.clone(), e.method_code, e.header_offset,
            e.header_size, e.data_offset, e.encrypted, e.crc32, e.block, e.block_size, e.raw_path.clone())
    }
}

impl From<Row> for ArchiveEntry {
    fn from(r: Row) -> Self {
        ArchiveEntry { path: r.0, kind: r.1, size: r.2, packed_size: r.3, method: r.4, method_code: r.5, header_offset: r.6,
            header_size: r.7, data_offset: r.8, encrypted: r.9, crc32: r.10, block: r.11, block_size: r.12, raw_path: r.13 }
    }
}

#[derive(Serialize, Deserialize)]
pub struct CachedIndex {
    schema_version: u32,
    pub key: CacheKey,
    info: ArchiveInfo,
    entries: Vec<Row>,
    solid: bool,
    rar_main_end: Option<u64>,
    sevenz: Option<SevenZipLayout>,
}

impl CachedIndex {
    pub fn new(key: CacheKey, session: &ArchiveSession) -> Self {
        let mut info = session.info.clone();
        info.entries = Vec::new();
        Self { schema_version: SCHEMA, key, info, entries: session.info.entries.iter().map(Row::from).collect(),
            solid: session.is_solid_rar, rar_main_end: session.rar_main_end, sevenz: session.sevenz.clone() }
    }

    pub fn into_session(self, source: ArchiveSource, bytes_used: u64) -> ArchiveSession {
        let mut info = self.info;
        info.id = Uuid::new_v4().to_string();
        info.bytes_used = bytes_used;
        info.entries = self.entries.into_iter().map(ArchiveEntry::from).collect();
        ArchiveSession { info, source, is_solid_rar: self.solid, rar_main_end: self.rar_main_end, sevenz: self.sevenz, from_cache: true }
    }
}

#[derive(Clone)]
pub struct IndexCache {
    pub dir: PathBuf,
    pub max_entries: usize,
    pub max_bytes: u64,
}

impl IndexCache {
    pub fn new(dir: PathBuf) -> Self {
        Self { dir, max_entries: 50, max_bytes: 100 * 1024 * 1024 }
    }

    fn path_for(&self, url: &str) -> PathBuf {
        // FNV-1a: stable across runs and Rust versions. Collisions are caught by comparing the key.
        let hash = url.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |h, b| (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3));
        self.dir.join(format!("{hash:016x}.json"))
    }

    pub fn get(&self, key: &CacheKey) -> Option<CachedIndex> {
        let path = self.path_for(&key.url);
        let raw = fs::read(&path).ok()?;
        let cached: CachedIndex = match serde_json::from_slice(&raw) {
            Ok(cached) => cached,
            Err(error) => {
                eprintln!("arkhive: dropping unreadable index cache file {}: {error}", path.display());
                let _ = fs::remove_file(&path);
                return None;
            }
        };
        if cached.schema_version != SCHEMA || cached.key != *key { return None; }
        if let Ok(file) = fs::File::options().write(true).open(&path) {
            let _ = file.set_modified(SystemTime::now());
        }
        Some(cached)
    }

    pub fn put(&self, index: &CachedIndex) -> std::io::Result<()> {
        let data = serde_json::to_vec(index)?;
        if data.len() as u64 > self.max_bytes { return Ok(()); }
        fs::create_dir_all(&self.dir)?;
        atomic_write(&self.path_for(&index.key.url), &data)?;
        self.evict()
    }

    fn evict(&self) -> std::io::Result<()> {
        let mut files: Vec<(SystemTime, u64, PathBuf)> = fs::read_dir(&self.dir)?
            .filter_map(|item| item.ok())
            .filter(|item| item.path().extension().is_some_and(|ext| ext == "json"))
            .filter_map(|item| {
                let meta = item.metadata().ok()?;
                Some((meta.modified().ok()?, meta.len(), item.path()))
            })
            .collect();
        files.sort_by(|a, b| b.0.cmp(&a.0));
        let (mut count, mut bytes) = (0usize, 0u64);
        for (_, size, path) in files {
            count += 1;
            bytes += size;
            if count > self.max_entries || bytes > self.max_bytes {
                eprintln!("arkhive: evicting cached index {}", path.display());
                fs::remove_file(path)?;
            }
        }
        Ok(())
    }

    pub fn clear(&self) -> std::io::Result<()> {
        match fs::remove_dir_all(&self.dir) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        }
    }
}
