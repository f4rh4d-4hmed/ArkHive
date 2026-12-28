//! RAR5: header-block indexing.

use crc32fast::Hasher;

use crate::{bytes::le_u32, error::{ArkError, Result}, http_range::{ArchiveSource, Probe}, index::ArchiveEntry, naming::clean_entry_path, progress::IndexTracker};

pub const RAR5_SIGNATURE: &[u8] = b"Rar!\x1a\x07\x01\x00";
pub const RAR4_SIGNATURE: &[u8] = b"Rar!\x1a\x07\x00";
const MAX_HEADER: usize = 2 * 1024 * 1024;

pub fn read_vint(bytes: &[u8], at: &mut usize) -> Result<u64> {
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

pub struct RarBlock { kind: u64, data_size: u64, total_header: u64, entry: Option<ArchiveEntry>, archive_flags: Option<u64> }

pub fn parse_rar_block(data: &[u8], offset: u64) -> Result<RarBlock> {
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
            header_size: total as u64, data_offset: offset + total as u64, encrypted, crc32, ..Default::default()
        });
    }
    Ok(RarBlock { kind, data_size, total_header: total as u64, entry, archive_flags })
}

pub struct RarCache {
    pub start: u64,
    pub data: Vec<u8>,
}

pub async fn read_rar_block_cached(source: &ArchiveSource, offset: u64, total: u64, cache: &mut RarCache, tracker: Option<&IndexTracker>) -> Result<RarBlock> {
    if offset >= cache.start && offset < cache.start + cache.data.len() as u64 {
        let rel = (offset - cache.start) as usize;
        if let Ok(block) = parse_rar_block(&cache.data[rel..], offset) {
            return Ok(block);
        }
    }
    let remaining = total - offset;
    for cap in [2048u64, 64 * 1024, MAX_HEADER as u64 + 16] {
        let len = remaining.min(cap) as usize;
        let buf = source.read_range_with_retry(offset, len, tracker, Some("indexing")).await?;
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

pub async fn index_rar5(source: &ArchiveSource, probe: &Probe, tracker: Option<&IndexTracker>) -> Result<(Vec<ArchiveEntry>, String, Option<String>, bool, u64)> {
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
            Err(e) if e.is_network() && main_end.is_none() => return Err(e),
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
    let extra = if solid { Some("Solid RAR detected: only files stored without compression can be extracted.".into()) } else { warning };
    Ok((entries, "RAR5".into(), extra, solid, main_end.ok_or_else(|| ArkError::Message("RAR5 main header is missing".into()))?))
}
