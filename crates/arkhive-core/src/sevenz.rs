//! 7z support without an LZMA decoder of our own.
//!
//! The headers are fetched with range requests and written into a sparse "mirror" file of the
//! archive's full size, which 7-Zip can then list. To extract an entry, only the compressed block
//! that holds it is added to the mirror.

use std::{collections::HashSet, io::{Seek, SeekFrom, Write}, path::{Path, PathBuf}};

use serde::{Deserialize, Serialize};

use crate::{
    bytes::{le_u32, le_u64},
    error::{ArkError, Result},
    http_range::{ArchiveSource, Probe},
    index::ArchiveEntry,
    naming::clean_entry_path,
    progress::IndexTracker,
    tools::command_7zz,
};

pub const SEVENZ_SIGNATURE: &[u8] = b"7z\xbc\xaf\x27\x1c";
const START_HEADER: u64 = 32;
const MAX_METADATA: u64 = 128 * 1024 * 1024;
const AES_CODER: &[u8] = &[0x06, 0xf1, 0x07, 0x01];

/// Byte ranges as `(offset, length)`.
#[derive(Clone, Serialize, Deserialize, Debug, Default, PartialEq)]
pub struct SevenZipLayout {
    pub total_size: u64,
    pub header_ranges: Vec<(u64, u64)>,
    /// Compressed blocks, indexed by the block number 7-Zip reports.
    pub blocks: Vec<(u64, u64)>,
}

/// A local file as large as the archive, in which only the fetched ranges occupy disk space.
/// No handle stays open between writes: on Windows 7-Zip cannot open a file that is held for writing.
pub struct SparseMirror {
    path: PathBuf,
}

impl SparseMirror {
    pub fn create(path: &Path, total_len: u64) -> std::io::Result<Self> {
        let file = std::fs::File::options().write(true).create_new(true).open(path)?;
        #[cfg(windows)]
        mark_sparse(&file);
        file.set_len(total_len)?;
        Ok(Self { path: path.into() })
    }

    pub fn write_range(&mut self, offset: u64, data: &[u8]) -> std::io::Result<()> {
        let mut file = std::fs::File::options().write(true).open(&self.path)?;
        file.seek(SeekFrom::Start(offset))?;
        file.write_all(data)?;
        file.flush()
    }
}

/// NTFS allocates the whole length unless the file is marked sparse. Failure only costs disk space.
#[cfg(windows)]
fn mark_sparse(file: &std::fs::File) {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::{Ioctl::FSCTL_SET_SPARSE, IO::DeviceIoControl};
    let mut returned = 0u32;
    // SAFETY: the handle is open for writing and this control code takes no buffers.
    let ok = unsafe {
        DeviceIoControl(file.as_raw_handle() as _, FSCTL_SET_SPARSE, std::ptr::null(), 0, std::ptr::null_mut(), 0, &mut returned, std::ptr::null_mut())
    };
    if ok == 0 {
        eprintln!("arkhive: this volume has no sparse files; 7z work files will use the full archive size on disk");
    }
}

/// A directory holding one mirror, removed when dropped.
pub struct Workspace {
    dir: PathBuf,
    pub mirror_path: PathBuf,
    pub mirror: SparseMirror,
    pub layout: SevenZipLayout,
    fetched: HashSet<u32>,
}

impl Workspace {
    /// Creates the mirror under `parent` and fills in the archive headers.
    pub async fn open(source: &ArchiveSource, layout: &SevenZipLayout, parent: &Path) -> Result<Self> {
        let dir = parent.join(format!("7z-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir)?;
        let mirror_path = dir.join("mirror.7z");
        let mirror = SparseMirror::create(&mirror_path, layout.total_size);
        let mirror = match mirror {
            Ok(mirror) => mirror,
            Err(error) => {
                let _ = std::fs::remove_dir_all(&dir);
                return Err(error.into());
            }
        };
        let mut workspace = Self { dir, mirror_path, mirror, layout: layout.clone(), fetched: HashSet::new() };
        for &(offset, len) in &layout.header_ranges {
            let data = source.read_range(offset, len as usize).await?;
            workspace.mirror.write_range(offset, &data)?;
        }
        Ok(workspace)
    }

    pub fn has_block(&self, block: u32) -> bool {
        self.fetched.contains(&block)
    }

    pub fn mark_block(&mut self, block: u32) {
        self.fetched.insert(block);
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
        // Also tidy the shared parent once it is empty.
        if let Some(parent) = self.dir.parent() {
            let _ = std::fs::remove_dir(parent);
        }
    }
}

/// 7z variable-length integer: leading one-bits of the first byte count the extra bytes.
fn number(data: &[u8], at: &mut usize) -> Result<u64> {
    let truncated = || ArkError::msg("truncated 7z header");
    let first = *data.get(*at).ok_or_else(truncated)?;
    *at += 1;
    let mut mask = 0x80u8;
    let mut value = 0u64;
    for i in 0..8 {
        if first & mask == 0 {
            return Ok(value | (u64::from(first & (mask.wrapping_sub(1))) << (8 * i)));
        }
        let byte = *data.get(*at).ok_or_else(truncated)?;
        *at += 1;
        value |= u64::from(byte) << (8 * i);
        mask >>= 1;
    }
    Ok(value)
}

struct EncodedHeader {
    pack_pos: u64,
    pack_size: u64,
    encrypted: bool,
}

/// Reads just enough of an encoded (compressed) header to know which bytes it lives in.
fn parse_encoded_header(data: &[u8]) -> Result<EncodedHeader> {
    let bad = || ArkError::msg("unsupported 7z header layout");
    let mut at = 1;
    let expect = |at: &mut usize, id: u64| -> Result<()> { if number(data, at)? == id { Ok(()) } else { Err(bad()) } };
    expect(&mut at, 0x06)?; // PackInfo
    let pack_pos = number(data, &mut at)?;
    let streams = number(data, &mut at)?;
    if streams == 0 || streams > 16 { return Err(bad()); }
    expect(&mut at, 0x09)?; // Size
    let mut pack_size = 0u64;
    for _ in 0..streams {
        pack_size = pack_size.checked_add(number(data, &mut at)?).ok_or_else(bad)?;
    }
    let mut id = number(data, &mut at)?;
    if id == 0x0a { // CRC
        let all = *data.get(at).ok_or_else(bad)?;
        if all != 1 { return Err(bad()); }
        at += 1 + 4 * streams as usize;
        id = number(data, &mut at)?;
    }
    if id != 0x00 { return Err(bad()); }
    expect(&mut at, 0x07)?; // UnPackInfo
    expect(&mut at, 0x0b)?; // Folder
    let _folders = number(data, &mut at)?;
    if number(data, &mut at)? != 0 { return Err(bad()); } // external
    let coders = number(data, &mut at)?;
    if coders == 0 || coders > 16 { return Err(bad()); }
    let mut encrypted = false;
    for _ in 0..coders {
        let flags = *data.get(at).ok_or_else(bad)?;
        at += 1;
        let id_len = usize::from(flags & 0x0f);
        encrypted |= data.get(at..at + id_len).ok_or_else(bad)? == AES_CODER;
        at += id_len;
        if flags & 0x10 != 0 { number(data, &mut at)?; number(data, &mut at)?; }
        if flags & 0x20 != 0 {
            let len = number(data, &mut at)?;
            at = at.checked_add(usize::try_from(len).map_err(|_| bad())?).ok_or_else(bad)?;
        }
    }
    Ok(EncodedHeader { pack_pos, pack_size, encrypted })
}

pub async fn index_sevenz(source: &ArchiveSource, probe: &Probe, tracker: Option<&IndexTracker>) -> Result<(Vec<ArchiveEntry>, SevenZipLayout)> {
    if let Some(t) = tracker {
        t.emit("indexing", None, Some("7z".into()), Some("7Z".into()), None, vec![], None);
    }
    if probe.size < START_HEADER { return Err(ArkError::msg("archive is too small to be a 7z file")); }
    let start = source.read_range_with_retry(0, START_HEADER as usize, tracker, Some("header")).await?;
    if !start.starts_with(SEVENZ_SIGNATURE) || crc32fast::hash(&start[12..32]) != le_u32(&start, 8)? {
        return Err(ArkError::msg("7z start header is damaged"));
    }
    let (offset, size, crc) = (le_u64(&start, 12)?, le_u64(&start, 20)?, le_u32(&start, 28)?);
    let mut layout = SevenZipLayout { total_size: probe.size, header_ranges: vec![(0, START_HEADER)], blocks: vec![] };
    if size == 0 { return Ok((vec![], layout)); }
    let header_pos = START_HEADER.checked_add(offset).filter(|p| p.checked_add(size).is_some_and(|end| end <= probe.size))
        .ok_or_else(|| ArkError::msg("7z header points outside the archive (truncated file or split volume)"))?;
    if size > MAX_METADATA { return Err(ArkError::msg("7z header is unusually large; refusing unsafe metadata allocation")); }
    let header = source.read_range_with_retry(header_pos, size as usize, tracker, Some("header")).await?;
    if crc32fast::hash(&header) != crc { return Err(ArkError::msg("7z header CRC mismatch")); }

    // Compressed blocks run from byte 32 up to the packed header, or up to the plain header.
    let mut data_end = header_pos;
    match header.first() {
        Some(0x01) => {}
        Some(0x17) => {
            let encoded = parse_encoded_header(&header)?;
            if encoded.encrypted { return Err(ArkError::msg("encrypted 7z headers are not supported")); }
            data_end = START_HEADER.checked_add(encoded.pack_pos)
                .filter(|p| p.checked_add(encoded.pack_size).is_some_and(|end| end <= header_pos))
                .ok_or_else(|| ArkError::msg("unsupported 7z header layout"))?;
            if encoded.pack_size > MAX_METADATA { return Err(ArkError::msg("7z header is unusually large; refusing unsafe metadata allocation")); }
        }
        _ => return Err(ArkError::msg("unsupported 7z header layout")),
    }
    layout.header_ranges.push((data_end, header_pos + size - data_end));

    let mut workspace = Workspace::open(source, &SevenZipLayout { header_ranges: vec![(0, START_HEADER)], ..layout.clone() }, &std::env::temp_dir().join("arkhive-7z-index")).await?;
    if data_end < header_pos {
        let packed = source.read_range_with_retry(data_end, (header_pos - data_end) as usize, tracker, Some("header")).await?;
        workspace.mirror.write_range(data_end, &packed)?;
    }
    workspace.mirror.write_range(header_pos, &header)?;

    let output = command_7zz()?.args(["l", "-slt", "-sccUTF-8", "-p", "--"]).arg(&workspace.mirror_path).output().await?;
    if !output.status.success() {
        return Err(ArkError::Message(format!("7-Zip could not list this archive: {}", String::from_utf8_lossy(&output.stderr).trim())));
    }
    let (entries, blocks) = parse_listing(&String::from_utf8_lossy(&output.stdout), data_end)?;
    layout.blocks = blocks;
    if let Some(t) = tracker {
        t.add_entries(entries.len() as u64);
        t.emit("indexing", None, Some("7z".into()), Some("7Z".into()), Some(99.0), entries.clone(), None);
    }
    Ok((entries, layout))
}

/// Turns `7zz l -slt` output into entries and block ranges.
pub fn parse_listing(listing: &str, data_end: u64) -> Result<(Vec<ArchiveEntry>, Vec<(u64, u64)>)> {
    let listing = listing.replace("\r\n", "\n");
    let body = listing.split_once("\n----------\n").map(|(_, body)| body).unwrap_or("");
    let mut entries = Vec::new();
    let mut packed: Vec<Option<u64>> = Vec::new();
    let mut files_in_block: Vec<u32> = Vec::new();
    for record in body.split("\n\n").filter(|r| !r.trim().is_empty()) {
        let field = |name: &str| record.lines().find_map(|line| line.strip_prefix(name)?.strip_prefix(" =")).map(|v| v.strip_prefix(' ').unwrap_or(v));
        let Some(raw) = field("Path") else { continue };
        let folder = field("Folder") == Some("+") || field("Attributes").is_some_and(|a| a.starts_with('D'));
        let block = field("Block").and_then(|v| v.parse::<u32>().ok());
        let pack = field("Packed Size").and_then(|v| v.parse::<u64>().ok());
        if let Some(block) = block {
            let index = block as usize;
            if index > 1_000_000 { return Err(ArkError::msg("7z archive has too many blocks")); }
            if packed.len() <= index {
                packed.resize(index + 1, None);
                files_in_block.resize(index + 1, 0);
            }
            if packed[index].is_none() { packed[index] = pack; }
            files_in_block[index] += 1;
        }
        entries.push(ArchiveEntry {
            path: clean_entry_path(raw),
            kind: if folder { "folder" } else { "file" }.into(),
            size: field("Size").and_then(|v| v.parse().ok()).unwrap_or(0),
            packed_size: pack.unwrap_or(0),
            method: field("Method").filter(|m| !m.is_empty()).unwrap_or("Empty").into(),
            encrypted: field("Encrypted") == Some("+"),
            crc32: field("CRC").and_then(|v| u32::from_str_radix(v, 16).ok()),
            block,
            raw_path: Some(raw.to_string()),
            ..Default::default()
        });
    }
    let mut blocks = Vec::with_capacity(packed.len());
    let mut offset = START_HEADER;
    for size in packed {
        let size = size.ok_or_else(|| ArkError::msg("could not determine 7z block sizes"))?;
        blocks.push((offset, size));
        offset = offset.checked_add(size).ok_or_else(|| ArkError::msg("7z block sizes overflow"))?;
    }
    // If the blocks do not add up exactly, their offsets are unknown: refuse instead of guessing.
    if offset != data_end { return Err(ArkError::msg("unsupported 7z layout: block ranges cannot be located")); }
    for entry in &mut entries {
        if let Some(block) = entry.block {
            if files_in_block[block as usize] > 1 {
                entry.block_size = blocks[block as usize].1;
            }
        }
    }
    Ok((entries, blocks))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_7z_numbers() {
        for (bytes, value) in [(&[0x05][..], 5), (&[0x80, 0xff], 255), (&[0x81, 0x00], 256), (&[0xc0, 0x34, 0x12], 0x1234), (&[0xff, 1, 0, 0, 0, 0, 0, 0, 0], 1)] {
            assert_eq!(number(bytes, &mut 0).unwrap(), value, "{bytes:?}");
        }
        assert!(number(&[0x80], &mut 0).is_err());
    }

    fn listing(sizes: &[(u32, &str)]) -> String {
        let records: Vec<String> = sizes.iter().enumerate()
            .map(|(i, (block, pack))| format!("Path = f{i}\nSize = 10\nPacked Size = {pack}\nAttributes = A\nBlock = {block}\n"))
            .collect();
        format!("header\n----------\n{}", records.join("\n"))
    }

    #[test]
    fn plans_block_ranges_from_packed_sizes() {
        let (entries, blocks) = parse_listing(&listing(&[(0, "100"), (0, ""), (1, "50")]), 182).unwrap();
        assert_eq!(blocks, [(32, 100), (132, 50)]);
        assert_eq!(entries.iter().map(|e| e.block_size).collect::<Vec<_>>(), [100, 100, 0]);
    }

    #[test]
    fn refuses_blocks_that_do_not_add_up() {
        assert!(parse_listing(&listing(&[(0, "100")]), 500).is_err());
    }
}
