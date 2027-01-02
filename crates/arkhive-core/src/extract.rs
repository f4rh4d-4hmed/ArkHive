//! Writing selected entries to disk, fetching only the bytes each one needs.

use std::{
    io::{Read, Write},
    path::{Component, Path, PathBuf},
    time::{Duration, Instant},
};

use crc32fast::Hasher;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use crate::cancel::CancellationToken;
use uuid::Uuid;

use crate::{
    error::{ArkError, Result},
    http_range::ArchiveSource,
    index::{ArchiveEntry, ArchiveSession},
    naming::clean_entry_path,
    rar5::RAR5_SIGNATURE,
    sevenz::Workspace,
    tools::command_7zz,
    zip::{resolve_zip_data_offset, ZIP64_EOCD, ZIP64_LOCATOR, ZIP_CENTRAL, ZIP_EOCD, ZIP_LOCAL},
};

pub const WORK_DIR: &str = ".arkhive-fragments";

/// ZIP methods without a built-in decoder, which the bundled 7-Zip can decode
/// from a one-file fragment instead.
const TOOL_ZIP_METHODS: [u16; 6] = [9, 12, 14, 93, 95, 98];

pub struct ExtractOptions {
    pub root: PathBuf,
    pub chunk: usize,
    pub speed_mbps: u32,
}

impl ExtractOptions {
    pub fn new(root: PathBuf) -> Self {
        Self { root, chunk: 4 * 1024 * 1024, speed_mbps: 0 }
    }
}

/// Keeps one 7z mirror between entries, so files sharing a solid block are fetched once.
#[derive(Default)]
pub struct Extractor {
    sevenz: Option<(String, Workspace)>,
}

impl Extractor {
    /// Bytes of archive data still to be fetched for a 7z entry (0 if its block is already local).
    pub fn pending_fetch(&self, session: &ArchiveSession, entry: &ArchiveEntry) -> u64 {
        let (Some(layout), Some(block)) = (&session.sevenz, entry.block) else { return 0 };
        if matches!(&self.sevenz, Some((id, ws)) if *id == session.info.id && ws.has_block(block)) { return 0; }
        layout.blocks.get(block as usize).map_or(0, |b| b.1)
    }

    /// Extracts one entry and returns where it was written. `progress` receives bytes fetched.
    /// `cancel` stops the download between chunks, inside waits and inside a running
    /// 7-Zip decode; a stopped download leaves no partial files behind.
    pub async fn extract(
        &mut self,
        session: &ArchiveSession,
        source: &ArchiveSource,
        entry: &ArchiveEntry,
        options: &ExtractOptions,
        cancel: Option<&CancellationToken>,
        mut progress: impl FnMut(u64) + Send,
    ) -> Result<PathBuf> {
        if entry.encrypted { return Err(ArkError::msg("encrypted entries need a password workflow, which is not available yet")); }
        if entry.kind != "file" { return Err(ArkError::msg("only files can be extracted")); }
        let source = source.with_client()?;
        let output = unique_output_path(output_path(&options.root, &session.info.name, &entry.path)?);
        let parent = output.parent().ok_or_else(|| ArkError::msg("unsafe output path"))?.to_path_buf();
        tokio::fs::create_dir_all(&parent).await?;
        match session.info.format.as_str() {
            "ZIP" if entry.method_code == 0 || entry.method_code == 8 || TOOL_ZIP_METHODS.contains(&entry.method_code) => {
                let offset = resolve_zip_data_offset(&source, entry).await?;
                if entry.method_code == 0 {
                    copy_stored(&source, offset, entry, &output, options, cancel, progress).await?;
                } else if entry.method_code == 8 {
                    let packed = temp_sibling(&output, "arkpacked");
                    fetch_range_to_temp(&source, offset, entry.packed_size, &packed, options.chunk, options.speed_mbps, cancel, progress).await?;
                    inflate_deflate(packed, output.clone(), entry.size, entry.crc32).await?;
                } else {
                    extract_zip_via_tool(&source, entry, offset, &output, options, cancel, progress).await?;
                }
            }
            "ZIP" => {
                return Err(ArkError::Message(format!("ZIP method '{}' is indexed but extraction is not built in", entry.method)));
            }
            "RAR5" if entry.method_code == 0 => copy_stored(&source, entry.data_offset, entry, &output, options, cancel, progress).await?,
            "RAR5" => extract_rar(&source, entry, &output, options, session.is_solid_rar, cancel, progress).await?,
            "7z" => {
                self.prepare_sevenz(session, &source, entry, options, cancel, &mut progress).await?;
                if entry.block.is_none() {
                    tokio::fs::File::create(&output).await?; // empty file: there is nothing to decode
                } else {
                    let (_, workspace) = self.sevenz.as_ref().ok_or_else(|| ArkError::msg("7z workspace is missing"))?;
                    let name = entry.raw_path.as_deref().unwrap_or(&entry.path);
                    let mut command = command_7zz()?;
                    command.args(["e", "-so", "-spd", "-p", "--"]).arg(&workspace.mirror_path).arg(name);
                    write_tool_output(command, &output, entry, cancel).await?;
                }
            }
            other => return Err(ArkError::Message(format!("unsupported archive format '{other}'"))),
        }
        Ok(output)
    }

    async fn prepare_sevenz(&mut self, session: &ArchiveSession, source: &ArchiveSource, entry: &ArchiveEntry, options: &ExtractOptions, cancel: Option<&CancellationToken>, progress: &mut (impl FnMut(u64) + Send)) -> Result<()> {
        let Some(block) = entry.block else { return Ok(()) };
        let layout = session.sevenz.as_ref().ok_or_else(|| ArkError::msg("7z layout was not retained by the index"))?;
        let &(offset, len) = layout.blocks.get(block as usize).ok_or_else(|| ArkError::msg("7z block is out of range"))?;
        if !matches!(&self.sevenz, Some((id, _)) if *id == session.info.id) {
            self.sevenz = None;
            let parent = options.root.join(WORK_DIR);
            self.sevenz = Some((session.info.id.clone(), Workspace::open(source, layout, &parent).await?));
        }
        let (_, workspace) = self.sevenz.as_mut().ok_or_else(|| ArkError::msg("7z workspace is missing"))?;
        if workspace.has_block(block) { return Ok(()); }
        let started = Instant::now();
        let mut done = 0u64;
        while done < len {
            check_cancel(cancel)?;
            let take = (len - done).min(options.chunk as u64) as usize;
            let bytes = tokio::select! {
                bytes = source.read_range(offset + done, take) => bytes?,
                _ = cancelled(cancel) => return Err(ArkError::Cancelled),
            };
            workspace.mirror.write_range(offset + done, &bytes)?;
            done += take as u64;
            progress(done);
            throttle(done, options.speed_mbps, started, cancel).await?;
        }
        workspace.mark_block(block);
        Ok(())
    }
}

/// A cancellation check for the top of every fetch loop.
fn check_cancel(cancel: Option<&CancellationToken>) -> Result<()> {
    match cancel {
        Some(token) if token.is_cancelled() => Err(ArkError::Cancelled),
        _ => Ok(()),
    }
}

/// Resolves when the token fires; without a token it never resolves, so it can be
/// one arm of a `select!` that is simply never chosen.
async fn cancelled(cancel: Option<&CancellationToken>) {
    match cancel {
        Some(token) => token.cancelled().await,
        None => std::future::pending().await,
    }
}

async fn throttle(done: u64, speed_mbps: u32, started: Instant, cancel: Option<&CancellationToken>) -> Result<()> {
    if speed_mbps > 0 {
        let theoretical = Duration::from_secs_f64(done as f64 / (speed_mbps as f64 * 1024.0 * 1024.0));
        let elapsed = started.elapsed();
        if theoretical > elapsed {
            tokio::select! {
                _ = tokio::time::sleep(theoretical - elapsed) => {}
                _ = cancelled(cancel) => return Err(ArkError::Cancelled),
            }
        }
    }
    Ok(())
}

pub fn output_path(root: &Path, archive_name: &str, entry_path: &str) -> Result<PathBuf> {
    let archive_folder = clean_entry_path(archive_name).replace(['/', '\\'], "_");
    let mut output = root.join(archive_folder);
    for part in Path::new(entry_path).components() {
        if let Component::Normal(name) = part { output.push(name); }
    }
    if output == root { return Err(ArkError::msg("unsafe output path")); }
    Ok(output)
}

pub fn unique_output_path(path: PathBuf) -> PathBuf {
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

/// The temporary files an interrupted download of this entry may have left next to
/// its output, so a restart can begin from a clean slate. UUID-named work files
/// under WORK_DIR are swept at startup instead; they cannot be derived from a record.
pub fn stale_partials(root: &Path, archive_name: &str, entry_path: &str) -> Vec<PathBuf> {
    let Ok(output) = output_path(root, archive_name, entry_path) else { return vec![] };
    ["arkpart", "arkpacked", "arkinflate"].iter().map(|suffix| temp_sibling(&output, suffix)).collect()
}

pub async fn fetch_range_to_temp(source: &ArchiveSource, start: u64, len: u64, partial: &Path, chunk: usize, speed_mbps: u32, cancel: Option<&CancellationToken>, mut on_progress: impl FnMut(u64) + Send) -> Result<()> {
    if let Some(parent) = partial.parent() { tokio::fs::create_dir_all(parent).await?; }
    let result = async {
        let mut file = tokio::fs::File::create(partial).await?;
        let mut offset = 0u64;
        let started = Instant::now();
        while offset < len {
            check_cancel(cancel)?;
            let take = (len - offset).min(chunk as u64) as usize;
            let bytes = tokio::select! {
                bytes = source.read_range(start + offset, take) => bytes?,
                _ = cancelled(cancel) => return Err(ArkError::Cancelled),
            };
            file.write_all(&bytes).await?;
            offset += bytes.len() as u64;
            on_progress(offset);
            throttle(offset, speed_mbps, started, cancel).await?;
        }
        file.flush().await?;
        Ok(())
    }.await;
    if result.is_err() {
        let _ = tokio::fs::remove_file(partial).await;
    }
    result
}

/// Renames a finished temporary file into place, or removes it.
async fn finish(partial: &Path, output: &Path, checked: Result<()>) -> Result<()> {
    let result = match checked {
        Ok(()) => tokio::fs::rename(partial, output).await.map_err(ArkError::from),
        Err(error) => Err(error),
    };
    if result.is_err() { let _ = tokio::fs::remove_file(partial).await; }
    result
}

async fn copy_stored(source: &ArchiveSource, offset: u64, entry: &ArchiveEntry, output: &Path, options: &ExtractOptions, cancel: Option<&CancellationToken>, progress: impl FnMut(u64) + Send) -> Result<()> {
    let partial = temp_sibling(output, "arkpart");
    fetch_range_to_temp(source, offset, entry.packed_size, &partial, options.chunk, options.speed_mbps, cancel, progress).await?;
    let checked = verify_crc(partial.clone(), entry.crc32).await;
    finish(&partial, output, checked).await
}

async fn verify_crc(path: PathBuf, expected: Option<u32>) -> Result<()> {
    let Some(expected) = expected else { return Ok(()) };
    let actual = tokio::task::spawn_blocking(move || -> Result<u32> {
        let mut file = std::fs::File::open(path)?;
        let mut hasher = Hasher::new();
        let mut buffer = vec![0u8; 128 * 1024];
        loop { let n = file.read(&mut buffer)?; if n == 0 { break; } hasher.update(&buffer[..n]); }
        Ok(hasher.finalize())
    }).await.map_err(|e| ArkError::Message(e.to_string()))??;
    if actual != expected { return Err(ArkError::msg("CRC check failed; the downloaded entry is corrupt")); }
    Ok(())
}

pub async fn inflate_deflate(packed: PathBuf, output: PathBuf, expected_size: u64, expected_crc: Option<u32>) -> Result<()> {
    let temp = temp_sibling(&output, "arkinflate");
    let (input, target) = (packed.clone(), temp.clone());
    let decoded = tokio::task::spawn_blocking(move || -> Result<()> {
        use flate2::read::DeflateDecoder;
        // Stop one byte past the advertised size, so a decompression bomb cannot fill the disk.
        let mut decoder = DeflateDecoder::new(std::fs::File::open(input)?).take(expected_size.saturating_add(1));
        let mut file = std::fs::File::create(target)?;
        let mut hasher = Hasher::new();
        let mut total = 0u64;
        let mut buffer = vec![0u8; 128 * 1024];
        loop {
            let n = decoder.read(&mut buffer).map_err(|e| ArkError::Message(format!("deflate decode failed: {e}")))?;
            if n == 0 { break; }
            file.write_all(&buffer[..n])?;
            hasher.update(&buffer[..n]);
            total += n as u64;
        }
        file.flush()?;
        if total != expected_size { return Err(ArkError::Message(format!("decoded ZIP size mismatch ({total} vs {expected_size})"))); }
        if expected_crc.is_some_and(|crc| hasher.finalize() != crc) { return Err(ArkError::msg("CRC check failed after ZIP decompression")); }
        Ok(())
    }).await.map_err(|e| ArkError::Message(e.to_string())).and_then(|r| r);
    let _ = tokio::fs::remove_file(&packed).await;
    finish(&temp, &output, decoded).await
}

/// Streams 7-Zip's standard output into the destination while checking size and CRC.
/// The tool never chooses a path on disk, so archive names cannot escape the download folder.
/// A cancelled download kills the child and leaves nothing behind.
async fn write_tool_output(mut command: tokio::process::Command, output: &Path, entry: &ArchiveEntry, cancel: Option<&CancellationToken>) -> Result<()> {
    let partial = temp_sibling(output, "arkpart");
    command.stderr(std::process::Stdio::null());
    let checked: Result<()> = async {
        let mut child = command.spawn()?;
        let mut stdout = child.stdout.take().ok_or_else(|| ArkError::msg("7-Zip produced no output stream"))?;
        let mut file = tokio::fs::File::create(&partial).await?;
        let mut hasher = Hasher::new();
        let mut total = 0u64;
        let mut buffer = vec![0u8; 128 * 1024];
        loop {
            tokio::select! {
                read = stdout.read(&mut buffer) => {
                    let n = read?;
                    if n == 0 { break; }
                    total += n as u64;
                    if total > entry.size { return Err(ArkError::msg("7-Zip produced more data than the entry should contain")); }
                    hasher.update(&buffer[..n]);
                    file.write_all(&buffer[..n]).await?;
                }
                _ = cancelled(cancel) => {
                    let _ = child.kill().await;
                    return Err(ArkError::Cancelled);
                }
            }
        }
        file.flush().await?;
        let status = child.wait().await?;
        if !status.success() { return Err(ArkError::Message(format!("7-Zip could not decode this entry ({status}); the data may be damaged"))); }
        if total != entry.size { return Err(ArkError::Message(format!("decoded size mismatch ({total} vs {})", entry.size))); }
        if entry.crc32.is_some_and(|crc| hasher.finalize() != crc) { return Err(ArkError::msg("CRC check failed; the downloaded entry is corrupt")); }
        Ok(())
    }.await;
    finish(&partial, output, checked).await
}

// --- ZIP entries decoded by the bundled tool ----------------------------------

fn put16(out: &mut Vec<u8>, value: u16) { out.extend_from_slice(&value.to_le_bytes()); }
fn put32(out: &mut Vec<u8>, value: u32) { out.extend_from_slice(&value.to_le_bytes()); }
fn put64(out: &mut Vec<u8>, value: u64) { out.extend_from_slice(&value.to_le_bytes()); }

/// ZIP64 records are needed once a size cannot fit the classic header fields.
fn zip_fragment_needs_zip64(entry: &ArchiveEntry) -> bool {
    entry.size > u32::MAX as u64 || entry.packed_size > (u32::MAX as u64).saturating_sub(1024)
}

/// The local file header for the one entry the fragment holds. CRC and sizes
/// come from the central directory — the only place a ZIP reliably records the
/// real values — so no data descriptor is ever needed.
fn zip_fragment_local_header(entry: &ArchiveEntry, name: &str) -> Vec<u8> {
    let zip64 = zip_fragment_needs_zip64(entry);
    let mut out = Vec::with_capacity(30 + name.len() + 24);
    out.extend_from_slice(ZIP_LOCAL);
    put16(&mut out, if zip64 { 45 } else { 20 }); // version needed
    // UTF-8 name; LZMA streams carry an end-of-stream marker (bit 1), per the format.
    put16(&mut out, if entry.method_code == 14 { 0x0802 } else { 0x0800 });
    put16(&mut out, entry.method_code);
    put16(&mut out, 0); // time
    put16(&mut out, 0); // date
    put32(&mut out, entry.crc32.unwrap_or(0));
    put32(&mut out, u32::try_from(entry.packed_size).unwrap_or(u32::MAX));
    put32(&mut out, u32::try_from(entry.size).unwrap_or(u32::MAX));
    put16(&mut out, u16::try_from(name.len()).unwrap_or(u16::MAX));
    if zip64 {
        put16(&mut out, 20); // extra length: id + size + two u64 fields
        put16(&mut out, 0x0001);
        put16(&mut out, 16);
        put64(&mut out, entry.size);
        put64(&mut out, entry.packed_size);
    } else {
        put16(&mut out, 0);
    }
    out.extend_from_slice(name.as_bytes());
    out
}

/// The central-directory entry and end records that close the fragment; every
/// offset is fragment-relative, so nothing from the original archive leaks in.
fn zip_fragment_tail(entry: &ArchiveEntry, name: &str) -> Vec<u8> {
    let zip64 = zip_fragment_needs_zip64(entry);
    let header_len = zip_fragment_local_header(entry, name).len() as u64;
    let cd_offset = header_len + entry.packed_size;
    let mut cd = Vec::with_capacity(46 + name.len() + 28);
    cd.extend_from_slice(ZIP_CENTRAL);
    put16(&mut cd, if zip64 { 45 } else { 20 }); // version made by
    put16(&mut cd, if zip64 { 45 } else { 20 }); // version needed
    put16(&mut cd, if entry.method_code == 14 { 0x0802 } else { 0x0800 });
    put16(&mut cd, entry.method_code);
    put16(&mut cd, 0); // time
    put16(&mut cd, 0); // date
    put32(&mut cd, entry.crc32.unwrap_or(0));
    put32(&mut cd, u32::try_from(entry.packed_size).unwrap_or(u32::MAX));
    put32(&mut cd, u32::try_from(entry.size).unwrap_or(u32::MAX));
    put16(&mut cd, u16::try_from(name.len()).unwrap_or(u16::MAX));
    put16(&mut cd, if zip64 { 20 } else { 0 }); // extra length
    put16(&mut cd, 0); // comment length
    put16(&mut cd, 0); // disk number start
    put16(&mut cd, 0); // internal attributes
    put32(&mut cd, 0); // external attributes
    put32(&mut cd, 0); // local header offset: the fragment starts with it
    cd.extend_from_slice(name.as_bytes());
    if zip64 {
        put16(&mut cd, 0x0001);
        put16(&mut cd, 16);
        put64(&mut cd, entry.size);
        put64(&mut cd, entry.packed_size);
    }
    let cd_size = cd.len() as u64;
    let mut out = cd;
    if zip64 {
        out.extend_from_slice(ZIP64_EOCD);
        put64(&mut out, 44); // size of this record past the marker
        put16(&mut out, 45);
        put16(&mut out, 45);
        put32(&mut out, 0);
        put32(&mut out, 0);
        put64(&mut out, 1);
        put64(&mut out, 1);
        put64(&mut out, cd_size);
        put64(&mut out, cd_offset);
        out.extend_from_slice(ZIP64_LOCATOR);
        put32(&mut out, 0);
        put64(&mut out, cd_offset + cd_size);
        put32(&mut out, 1);
    }
    out.extend_from_slice(ZIP_EOCD);
    put16(&mut out, 0);
    put16(&mut out, 0);
    if zip64 {
        put16(&mut out, u16::MAX);
        put16(&mut out, u16::MAX);
        put32(&mut out, u32::MAX);
        put32(&mut out, u32::MAX);
    } else {
        put16(&mut out, 1);
        put16(&mut out, 1);
        put32(&mut out, u32::try_from(cd_size).unwrap_or(u32::MAX));
        put32(&mut out, u32::try_from(cd_offset).unwrap_or(u32::MAX));
    }
    put16(&mut out, 0);
    out
}

/// Builds a one-file ZIP from the entry's own packed bytes and lets 7-Zip decode
/// it — the same trick the RAR5 path uses. The packed stream is copied verbatim,
/// so whatever framing the original encoder used carries over unchanged.
async fn extract_zip_via_tool(
    source: &ArchiveSource,
    entry: &ArchiveEntry,
    offset: u64,
    output: &Path,
    options: &ExtractOptions,
    cancel: Option<&CancellationToken>,
    mut progress: impl FnMut(u64) + Send,
) -> Result<()> {
    let work = options.root.join(WORK_DIR);
    let fragment = work.join(format!("{}.zip", Uuid::new_v4()));
    let packed = temp_sibling(output, "arkpacked");
    let result: Result<()> = async {
        fetch_range_to_temp(source, offset, entry.packed_size, &packed, options.chunk, options.speed_mbps, cancel, &mut progress).await?;
        check_cancel(cancel)?; // do not spawn the decoder for a download that is already gone
        tokio::fs::create_dir_all(&work).await?;
        let name = &entry.path;
        let mut file = tokio::fs::File::create(&fragment).await?;
        file.write_all(&zip_fragment_local_header(entry, name)).await?;
        tokio::io::copy(&mut tokio::fs::File::open(&packed).await?, &mut file).await?;
        file.write_all(&zip_fragment_tail(entry, name)).await?;
        file.flush().await?;
        // Wait until the handle is really closed: 7-Zip on Windows cannot open a file held for writing.
        drop(file.into_std().await);
        let mut command = command_7zz()?;
        command.args(["e", "-so", "-spd", "-p", "--"]).arg(&fragment).arg(name);
        write_tool_output(command, output, entry, cancel).await
    }.await;
    let _ = tokio::fs::remove_file(&packed).await;
    let _ = tokio::fs::remove_file(&fragment).await;
    let _ = tokio::fs::remove_dir(&work).await;
    result
}

/// Builds a one-file RAR5 archive from the entry's own block and lets 7-Zip decode it.
async fn extract_rar(source: &ArchiveSource, entry: &ArchiveEntry, output: &Path, options: &ExtractOptions, solid: bool, cancel: Option<&CancellationToken>, mut progress: impl FnMut(u64) + Send) -> Result<()> {
    if solid { return Err(ArkError::msg("solid RAR extraction needs preceding archive data and is intentionally not fetched blindly; select a non-solid RAR or extract with a full archive tool")); }
    let work = options.root.join(WORK_DIR);
    let block_path = work.join(format!("{}.block", Uuid::new_v4()));
    let fragment = block_path.with_extension("rar");
    let result: Result<()> = async {
        fetch_range_to_temp(source, entry.header_offset, entry.header_size + entry.packed_size, &block_path, options.chunk, options.speed_mbps, cancel, &mut progress).await?;
        check_cancel(cancel)?; // do not spawn the decoder for a download that is already gone
        let mut file = tokio::fs::File::create(&fragment).await?;
        file.write_all(RAR5_SIGNATURE).await?;
        // A synthetic main header (size 3, type 1, no flags) so that offsets stored in the real one
        // cannot point past the end of this single-file fragment. The end block has type 5.
        write_block(&mut file, [3, 1, 0, 0]).await?;
        tokio::io::copy(&mut tokio::fs::File::open(&block_path).await?, &mut file).await?;
        write_block(&mut file, [3, 5, 0, 0]).await?;
        file.flush().await?;
        // Wait until the handle is really closed: 7-Zip on Windows cannot open a file held for writing.
        drop(file.into_std().await);
        let mut command = command_7zz()?;
        command.args(["e", "-so", "-p", "--"]).arg(&fragment);
        write_tool_output(command, output, entry, cancel).await
    }.await;
    let _ = tokio::fs::remove_file(&block_path).await;
    let _ = tokio::fs::remove_file(&fragment).await;
    let _ = tokio::fs::remove_dir(&work).await;
    result
}

async fn write_block(file: &mut tokio::fs::File, body: [u8; 4]) -> Result<()> {
    file.write_all(&crc32fast::hash(&body).to_le_bytes()).await?;
    file.write_all(&body).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bytes::{le_u16, le_u32, le_u64};

    /// A speed-limited download parks inside `throttle` for a long time; a cancel
    /// there must be honoured immediately instead of waiting the sleep out.
    #[tokio::test]
    async fn throttle_parks_only_until_the_token_fires() {
        let token = CancellationToken::new();
        let started = Instant::now();
        tokio::spawn({
            let token = token.clone();
            async move {
                tokio::time::sleep(Duration::from_millis(50)).await;
                token.cancel();
            }
        });
        // 8 MiB at 1 MB/s would sleep for 8 seconds.
        let result = throttle(8 * 1024 * 1024, 1, started, Some(&token)).await;
        assert!(matches!(result, Err(ArkError::Cancelled)));
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn zip_fragment_records_match_the_entry() {
        let entry = ArchiveEntry {
            path: "dir/a.bin".into(), kind: "file".into(), size: 99, packed_size: 42,
            method: "BZip2".into(), method_code: 12, crc32: Some(0x1234_5678), ..Default::default()
        };
        let name = "dir/a.bin";
        let header = zip_fragment_local_header(&entry, name);
        assert_eq!(&header[0..4], ZIP_LOCAL);
        assert_eq!(le_u16(&header, 4).unwrap(), 20); // version needed
        assert_eq!(le_u16(&header, 8).unwrap(), 12); // method
        assert_eq!(le_u32(&header, 14).unwrap(), 0x1234_5678); // crc
        assert_eq!(le_u32(&header, 18).unwrap(), 42); // packed
        assert_eq!(le_u32(&header, 22).unwrap(), 99); // unpacked
        assert_eq!(le_u16(&header, 26).unwrap(), name.len() as u16);
        assert_eq!(le_u16(&header, 28).unwrap(), 0); // no extra field

        let tail = zip_fragment_tail(&entry, name);
        let eocd = tail.len() - 22;
        assert_eq!(&tail[eocd..eocd + 4], ZIP_EOCD);
        assert_eq!(le_u16(&tail, eocd + 8).unwrap(), 1); // one entry on the disk and in total
        assert_eq!(le_u32(&tail, eocd + 12).unwrap() as usize, tail.len() - 22); // central directory size
        assert_eq!(le_u32(&tail, eocd + 16).unwrap() as usize, header.len() + 42); // where the directory starts
        assert_eq!(tail.windows(4).position(|w| w == ZIP64_EOCD), None, "small entries need no ZIP64 records");

        // The big variant moves the real sizes into ZIP64 fields.
        let big = ArchiveEntry { size: 5 << 32, packed_size: 4 << 32, ..entry.clone() };
        let header64 = zip_fragment_local_header(&big, name);
        assert_eq!(le_u16(&header64, 4).unwrap(), 45);
        assert_eq!(le_u32(&header64, 18).unwrap(), u32::MAX);
        assert_eq!(le_u32(&header64, 22).unwrap(), u32::MAX);
        assert_eq!(le_u64(&header64, 34).unwrap(), 5 << 32); // unpacked, in the extra field
        assert_eq!(le_u64(&header64, 42).unwrap(), 4 << 32); // packed
        let tail64 = zip_fragment_tail(&big, name);
        assert!(tail64.windows(4).any(|w| w == ZIP64_EOCD));
        assert!(tail64.windows(4).any(|w| w == ZIP64_LOCATOR));
        let eocd64 = tail64.len() - 22;
        assert_eq!(le_u16(&tail64, eocd64 + 8).unwrap(), u16::MAX); // counts overflowed into the ZIP64 record
    }
}
