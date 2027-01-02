//! ZIP / ZIP64: central-directory indexing and data-offset resolution.

use std::collections::HashMap;

use tokio::task::JoinSet;

use crate::{bytes::{le_u16, le_u32, le_u64}, error::{ArkError, Result}, http_range::{ArchiveSource, Probe}, index::ArchiveEntry, naming::clean_entry_path, progress::IndexTracker};

pub const ZIP_EOCD: &[u8] = b"PK\x05\x06";
pub const ZIP64_LOCATOR: &[u8] = b"PK\x06\x07";
pub const ZIP64_EOCD: &[u8] = b"PK\x06\x06";
pub const ZIP_CENTRAL: &[u8] = b"PK\x01\x02";
pub const ZIP_LOCAL: &[u8] = b"PK\x03\x04";
const PARALLEL_CD_THRESHOLD: u64 = 256 * 1024;
const ZIP_TAIL_FAST: u64 = 65_558;
const ZIP_TAIL_FALLBACK: u64 = 131_072;
const INDEX_ENTRY_BATCH: usize = 160;

pub fn zip_method_name(method: u16) -> &'static str {
    match method { 0 => "Stored", 8 => "Deflate", 9 => "Deflate64", 12 => "BZip2", 14 => "LZMA", 93 => "Zstandard", 95 => "xz", 98 => "PPMd", 99 => "AES", _ => "Other" }
}

pub fn parse_zip_cd_entry(cd: &[u8], pos: usize, shift: u64) -> Result<Option<(ArchiveEntry, usize)>> {
    if pos + 46 > cd.len() {
        return Ok(None);
    }
    if &cd[pos..pos + 4] != ZIP_CENTRAL {
        return Err(ArkError::Message("invalid ZIP central directory entry".into()));
    }
    let flags = le_u16(cd, pos + 8)?;
    let method = le_u16(cd, pos + 10)?;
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
            ..Default::default()
        },
        entry_len,
    )))
}

pub fn find_zip_eocd(tail: &[u8]) -> Result<Option<usize>> {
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

pub async fn index_zip(source: &ArchiveSource, probe: &Probe, tracker: Option<&IndexTracker>) -> Result<(Vec<ArchiveEntry>, String, Option<String>)> {
    if probe.size < 22 { return Err(ArkError::Message("archive is too small to be a ZIP file".into())); }
    if let Some(t) = tracker {
        t.emit("header", None, Some("ZIP".into()), None, None, vec![], None);
    }
    let first_len = probe.size.min(ZIP_TAIL_FAST) as usize;
    let mut tail_offset = probe.size - first_len as u64;
    let mut tail = source.read_range_with_retry(tail_offset, first_len, tracker, Some("header")).await?;
    let mut eocd = find_zip_eocd(&tail)?;
    if eocd.is_none() && probe.size > ZIP_TAIL_FAST {
        let fallback_len = probe.size.min(ZIP_TAIL_FALLBACK) as usize;
        tail_offset = probe.size - fallback_len as u64;
        tail = source.read_range_with_retry(tail_offset, fallback_len, tracker, Some("header")).await?;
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
        let z = source.read_range_with_retry(z64_offset, 56, tracker, Some("header")).await?;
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
    let connections = match source { ArchiveSource::Http(http) => http.options.connections.clamp(1, 32), _ => 1 };
    let use_parallel = matches!(source, ArchiveSource::Http(_)) && cd_size > PARALLEL_CD_THRESHOLD;

    if use_parallel {
        let chunk_size = (cd_size / connections as u64).clamp(256 * 1024, 2 * 1024 * 1024);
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

        while next_to_spawn < ranges.len() && join_set.len() < connections {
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

            while next_to_spawn < ranges.len() && join_set.len() < connections {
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
        let cd = source.read_range_with_retry(cd_start, cd_size as usize, tracker, Some("indexing")).await?;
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

pub async fn resolve_zip_data_offset(source: &ArchiveSource, entry: &ArchiveEntry) -> Result<u64> {
    if entry.data_offset != 0 { return Ok(entry.data_offset); }
    let header = source.read_range(entry.header_offset, 30).await?;
    if header.len() < 30 || &header[0..4] != ZIP_LOCAL {
        return Err(ArkError::Message(format!("local header is missing for '{}'", entry.path)));
    }
    let local_name_len = le_u16(&header, 26)? as u64;
    let local_extra_len = le_u16(&header, 28)? as u64;
    Ok(entry.header_offset + 30 + local_name_len + local_extra_len)
}

#[cfg(test)]
mod tests {
    use super::*;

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
