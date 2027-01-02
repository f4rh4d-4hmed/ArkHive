//! Shared helpers for the integration tests.
#![allow(dead_code)]

pub mod range_server;

use std::path::{Path, PathBuf};

use arkhive_core::{
    build_index,
    extract::{ExtractOptions, Extractor},
    import::parse_import,
    rar5::RAR5_SIGNATURE,
    zip::{ZIP64_EOCD, ZIP64_LOCATOR, ZIP_CENTRAL, ZIP_EOCD, ZIP_LOCAL},
    ArchiveSession, ArchiveSource, Result,
};

pub use range_server::{Mode, RangeServer};

pub struct TempDir(pub PathBuf);

impl TempDir {
    pub fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("arkhive-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
    pub fn file(&self, name: &str, data: &[u8]) -> PathBuf {
        let path = self.0.join(name);
        std::fs::write(&path, data).unwrap();
        path
    }
    pub fn names(&self) -> Vec<String> {
        std::fs::read_dir(&self.0).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().to_string()).collect()
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub fn fixture(name: &str) -> Vec<u8> {
    std::fs::read(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(name)).unwrap()
}

/// A ZIP whose entries use a compression method only the bundled tool decodes,
/// built from the checked-in content files at test time — running these tests
/// needs the sidecar anyway, and no binary fixture has to be checked in.
pub async fn make_tool_zip(method: &str) -> Vec<u8> {
    let dir = TempDir::new();
    let archive = dir.0.join("made.zip");
    let content = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/content");
    let mut command = arkhive_core::tools::command_7zz().unwrap();
    command.current_dir(&content).arg("a").arg("-spd").arg("-tzip").arg(format!("-m0={method}")).arg(&archive).arg("alpha.txt").arg("sub/beta.bin").arg("sub/gamma.txt");
    let output = command.output().await.unwrap();
    assert!(output.status.success(), "the sidecar could not build a {method} ZIP: {}",
        String::from_utf8_lossy(&output.stderr).trim());
    std::fs::read(&archive).unwrap()
}

pub fn content(name: &str) -> Vec<u8> {
    fixture(&format!("content/{name}"))
}

pub fn source(url: &str) -> ArchiveSource {
    parse_import(url, "").unwrap()
}

/// Serves a fixture and indexes it.
pub async fn open(name: &str) -> (RangeServer, ArchiveSession) {
    let server = RangeServer::start(fixture(name), Mode::Strict206);
    let session = build_index(&source(&server.url(name)), None).await.unwrap();
    (server, session)
}

pub async fn extract_with(extractor: &mut Extractor, session: &ArchiveSession, path: &str, dir: &TempDir) -> Result<Vec<u8>> {
    let entry = session.info.entries.iter().find(|e| e.path == path).unwrap_or_else(|| panic!("no entry {path}"));
    let out = extractor.extract(session, &session.source, entry, &ExtractOptions::new(dir.0.clone()), None, |_| {}).await?;
    Ok(std::fs::read(out).unwrap())
}

pub async fn extract(session: &ArchiveSession, path: &str, dir: &TempDir) -> Result<Vec<u8>> {
    extract_with(&mut Extractor::default(), session, path, dir).await
}

/// Every regular file below `dir`: used to prove failures leave nothing behind.
pub fn files_under(dir: &Path) -> Vec<PathBuf> {
    let Ok(items) = std::fs::read_dir(dir) else { return vec![] };
    items.flatten().flat_map(|item| if item.path().is_dir() { files_under(&item.path()) } else { vec![item.path()] }).collect()
}

fn p16(out: &mut Vec<u8>, v: u16) { out.extend_from_slice(&v.to_le_bytes()); }
fn p32(out: &mut Vec<u8>, v: u32) { out.extend_from_slice(&v.to_le_bytes()); }
fn p64(out: &mut Vec<u8>, v: u64) { out.extend_from_slice(&v.to_le_bytes()); }
pub fn crc(data: &[u8]) -> u32 { crc32fast::hash(data) }

/// A ZIP with stored entries, optionally ending in ZIP64 records.
pub fn make_zip(files: &[(&str, &[u8])], zip64: bool) -> Vec<u8> {
    let mut out = Vec::new();
    let mut cd = Vec::new();
    for (name, data) in files {
        let offset = out.len() as u32;
        out.extend_from_slice(ZIP_LOCAL);
        for v in [20, 0, 0, 0, 0] { p16(&mut out, v); }
        for v in [crc(data), data.len() as u32, data.len() as u32] { p32(&mut out, v); }
        p16(&mut out, name.len() as u16);
        p16(&mut out, 0);
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(data);

        cd.extend_from_slice(ZIP_CENTRAL);
        for v in [20, 20, 0, 0, 0, 0] { p16(&mut cd, v); }
        for v in [crc(data), data.len() as u32, data.len() as u32] { p32(&mut cd, v); }
        for v in [name.len() as u16, 0, 0, 0, 0] { p16(&mut cd, v); }
        p32(&mut cd, 0);
        p32(&mut cd, offset);
        cd.extend_from_slice(name.as_bytes());
    }
    let cd_offset = out.len() as u64;
    let cd_size = cd.len() as u64;
    let count = files.len() as u64;
    out.extend_from_slice(&cd);
    if zip64 {
        let record_offset = out.len() as u64;
        out.extend_from_slice(ZIP64_EOCD);
        p64(&mut out, 44);
        p16(&mut out, 45);
        p16(&mut out, 45);
        p32(&mut out, 0);
        p32(&mut out, 0);
        for v in [count, count, cd_size, cd_offset] { p64(&mut out, v); }
        out.extend_from_slice(ZIP64_LOCATOR);
        p32(&mut out, 0);
        p64(&mut out, record_offset);
        p32(&mut out, 1);
    }
    out.extend_from_slice(ZIP_EOCD);
    p16(&mut out, 0);
    p16(&mut out, 0);
    p16(&mut out, if zip64 { 0xffff } else { count as u16 });
    p16(&mut out, if zip64 { 0xffff } else { count as u16 });
    p32(&mut out, if zip64 { u32::MAX } else { cd_size as u32 });
    p32(&mut out, if zip64 { u32::MAX } else { cd_offset as u32 });
    p16(&mut out, 0);
    out
}

pub fn vint(out: &mut Vec<u8>, mut v: u64) {
    loop {
        let byte = (v & 0x7f) as u8;
        v >>= 7;
        out.push(if v != 0 { byte | 0x80 } else { byte });
        if v == 0 { break; }
    }
}

pub fn rar_block(body: &[u8]) -> Vec<u8> {
    let mut sized = Vec::new();
    vint(&mut sized, body.len() as u64);
    sized.extend_from_slice(body);
    let mut out = crc(&sized).to_le_bytes().to_vec();
    out.extend(sized);
    out
}

/// A stored RAR5 file block followed by its data.
pub fn rar_file(name: &str, data: &[u8], extra: &[u8], split_flags: u64) -> Vec<u8> {
    let mut body = Vec::new();
    vint(&mut body, 2); // file header
    vint(&mut body, 2 | split_flags | u64::from(!extra.is_empty()));
    if !extra.is_empty() { vint(&mut body, extra.len() as u64); }
    vint(&mut body, data.len() as u64);
    vint(&mut body, 4); // file flags: CRC32 present
    vint(&mut body, data.len() as u64);
    vint(&mut body, 0); // attributes
    body.extend_from_slice(&crc(data).to_le_bytes());
    vint(&mut body, 0); // stored
    vint(&mut body, 1); // host OS
    vint(&mut body, name.len() as u64);
    body.extend_from_slice(name.as_bytes());
    body.extend_from_slice(extra);
    let mut out = rar_block(&body);
    out.extend_from_slice(data);
    out
}

pub fn make_rar(archive_flags: u8, blocks: &[Vec<u8>]) -> Vec<u8> {
    let mut out = RAR5_SIGNATURE.to_vec();
    out.extend(rar_block(&[1, 0, archive_flags]));
    for block in blocks { out.extend_from_slice(block); }
    out.extend(rar_block(&[5, 0, 0]));
    out
}

pub async fn index_bytes(data: &[u8], name: &str) -> Result<ArchiveSession> {
    let dir = TempDir::new();
    let path = dir.file(name, data);
    build_index(&ArchiveSource::Local(path), None).await
}
