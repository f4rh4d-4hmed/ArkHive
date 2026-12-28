//! Format detection and the shared archive model.

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    cache::{CacheKey, CachedIndex, IndexCache},
    error::{ArkError, Result},
    http_range::{ArchiveSource, Probe},
    naming::{infer_name_from_entries, is_garbage_archive_name, url_name},
    progress::IndexTracker,
    rar5::{index_rar5, RAR4_SIGNATURE, RAR5_SIGNATURE},
    sevenz::{index_sevenz, SevenZipLayout, SEVENZ_SIGNATURE},
    zip::index_zip,
};

#[derive(Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ArchiveEntry {
    pub path: String,
    pub kind: String,
    pub size: u64,
    pub packed_size: u64,
    pub method: String,
    #[serde(skip_serializing)]
    pub method_code: u16,
    #[serde(skip_serializing)]
    pub header_offset: u64,
    #[serde(skip_serializing)]
    pub header_size: u64,
    #[serde(skip_serializing)]
    pub data_offset: u64,
    pub encrypted: bool,
    #[serde(skip_serializing)]
    pub crc32: Option<u32>,
    /// 7z only: compressed block (folder) that holds this entry.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub block: Option<u32>,
    /// 7z only: bytes that must be fetched to extract this entry, when its block is shared.
    #[serde(skip_serializing_if = "is_zero")]
    pub block_size: u64,
    /// 7z only: the name exactly as stored, needed to ask 7zz for this entry.
    #[serde(skip_serializing)]
    pub raw_path: Option<String>,
}

fn is_zero(value: &u64) -> bool {
    *value == 0
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArchiveInfo {
    pub id: String,
    pub name: String,
    pub source_label: String,
    pub source_type: String,
    pub format: String,
    pub version: String,
    pub total_size: u64,
    pub range_supported: bool,
    #[serde(skip_deserializing)]
    pub entries: Vec<ArchiveEntry>,
    pub warning: Option<String>,
    pub bytes_used: u64,
}

#[derive(Clone)]
pub struct ArchiveSession {
    pub info: ArchiveInfo,
    pub source: ArchiveSource,
    pub is_solid_rar: bool,
    pub rar_main_end: Option<u64>,
    pub sevenz: Option<SevenZipLayout>,
    pub from_cache: bool,
}

struct Listing {
    format: String,
    version: String,
    entries: Vec<ArchiveEntry>,
    warning: Option<String>,
    solid: bool,
    rar_main_end: Option<u64>,
    sevenz: Option<SevenZipLayout>,
}

pub async fn build_index(source: &ArchiveSource, tracker: Option<&IndexTracker>) -> Result<ArchiveSession> {
    build_index_cached(source, tracker, None).await
}

/// Indexes an archive. With a cache, an unchanged remote file costs only the verification probe.
pub async fn build_index_cached(source: &ArchiveSource, tracker: Option<&IndexTracker>, cache: Option<&IndexCache>) -> Result<ArchiveSession> {
    let source = source.with_client()?;
    if let Some(t) = tracker {
        t.emit("connecting", None, None, None, None, vec![], None);
    }
    let probe = source.probe(tracker).await?;
    if let Some(t) = tracker {
        t.set_total_size(probe.size);
    }
    let key = match &source {
        ArchiveSource::Http(http) => Some(CacheKey::new(&http.url, &probe)),
        ArchiveSource::Local(_) => None,
    };
    if let (Some(cache), Some(key)) = (cache, &key) {
        if let Some(hit) = cache.get(key) {
            let bytes_used = tracker.map(|t| t.bytes_used()).unwrap_or(0);
            return Ok(hit.into_session(source, bytes_used));
        }
    }
    if let Some(t) = tracker {
        t.emit("header", None, None, None, None, vec![], None);
    }
    if probe.size < 8 { return Err(ArkError::msg("archive is too small")); }
    let listing = read_listing(&source, &probe, tracker).await?;

    let (mut name, source_type) = match &source {
        ArchiveSource::Http(http) => (url_name(&http.url), "remote"),
        ArchiveSource::Local(path) => (path.file_name().unwrap_or_default().to_string_lossy().to_string(), "local"),
    };
    if source_type == "remote" && is_garbage_archive_name(&name) {
        if let Some(inferred) = infer_name_from_entries(&listing.entries) {
            name = inferred;
        }
    }
    let bytes_used = tracker.map(|t| t.bytes_used()).unwrap_or(0);
    if let Some(t) = tracker {
        t.emit("done", Some(name.clone()), Some(listing.format.clone()), Some(listing.version.clone()), Some(100.0), vec![], listing.warning.clone());
    }
    let info = ArchiveInfo {
        id: Uuid::new_v4().to_string(), name, source_label: probe.label.clone(), source_type: source_type.into(),
        format: listing.format, version: listing.version, total_size: probe.size, range_supported: probe.range_supported,
        entries: listing.entries, warning: listing.warning, bytes_used,
    };
    let session = ArchiveSession { info, source, is_solid_rar: listing.solid, rar_main_end: listing.rar_main_end, sevenz: listing.sevenz, from_cache: false };
    // A listing that stopped early (damaged data or a dropped connection) must not be remembered.
    let partial = session.info.warning.as_deref().is_some_and(|w| w.starts_with("index stops"));
    if let (Some(cache), Some(key), false) = (cache, key, partial) {
        if let Err(error) = cache.put(&CachedIndex::new(key, &session)) {
            eprintln!("arkhive: could not cache the index: {error}");
        }
    }
    Ok(session)
}

async fn read_listing(source: &ArchiveSource, probe: &Probe, tracker: Option<&IndexTracker>) -> Result<Listing> {
    // Only fetch the leading 8 bytes when the first byte hints at a RAR or 7z signature,
    // saving a full round trip on ZIP archives.
    let needs_head = match probe.first_byte {
        Some(b) => b == b'R' || b == b'7',
        None => true,
    };
    if needs_head {
        let head = source.read_range_with_retry(0, probe.size.min(8) as usize, tracker, Some("header")).await?;
        if head.starts_with(RAR5_SIGNATURE) {
            let (entries, version, warning, solid, main_end) = index_rar5(source, probe, tracker).await?;
            return Ok(Listing { format: "RAR5".into(), version, entries, warning, solid, rar_main_end: Some(main_end), sevenz: None });
        }
        if head.starts_with(RAR4_SIGNATURE) {
            return Err(ArkError::msg("RAR4 and older archives are not supported; ArkHive requires RAR5"));
        }
        if head.starts_with(SEVENZ_SIGNATURE) {
            let (entries, layout) = index_sevenz(source, probe, tracker).await?;
            return Ok(Listing { format: "7z".into(), version: "7Z".into(), entries, warning: None, solid: false, rar_main_end: None, sevenz: Some(layout) });
        }
    }
    let (entries, version, warning) = index_zip(source, probe, tracker).await?;
    Ok(Listing { format: "ZIP".into(), version, entries, warning, solid: false, rar_main_end: None, sevenz: None })
}
