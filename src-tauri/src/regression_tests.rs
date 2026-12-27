//! Regression tests for archive indexing, request parsing and file safety.
//! Archives are built in memory, so no `zip`, `rar` or `unrar` tool is needed.

use super::*;
use std::net::TcpListener;

// ---------- helpers ----------

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("arkhive-test-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
    fn file(&self, name: &str, data: &[u8]) -> PathBuf {
        let path = self.0.join(name);
        std::fs::write(&path, data).unwrap();
        path
    }
    fn names(&self) -> Vec<String> {
        std::fs::read_dir(&self.0).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().to_string()).collect()
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn crc(data: &[u8]) -> u32 {
    let mut hasher = Hasher::new();
    hasher.update(data);
    hasher.finalize()
}

fn p16(out: &mut Vec<u8>, v: u16) { out.extend_from_slice(&v.to_le_bytes()); }
fn p32(out: &mut Vec<u8>, v: u32) { out.extend_from_slice(&v.to_le_bytes()); }
fn p64(out: &mut Vec<u8>, v: u64) { out.extend_from_slice(&v.to_le_bytes()); }

/// A ZIP with stored entries, optionally ending in ZIP64 records.
fn make_zip(files: &[(&str, &[u8])], zip64: bool) -> Vec<u8> {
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

fn vint(out: &mut Vec<u8>, mut v: u64) {
    loop {
        let byte = (v & 0x7f) as u8;
        v >>= 7;
        out.push(if v != 0 { byte | 0x80 } else { byte });
        if v == 0 { break; }
    }
}

fn rar_block(body: &[u8]) -> Vec<u8> {
    let mut sized = Vec::new();
    vint(&mut sized, body.len() as u64);
    sized.extend_from_slice(body);
    let mut out = crc(&sized).to_le_bytes().to_vec();
    out.extend(sized);
    out
}

/// A stored RAR5 file block followed by its data.
fn rar_file(name: &str, data: &[u8], extra: &[u8], split_flags: u64) -> Vec<u8> {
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

fn make_rar(archive_flags: u8, blocks: &[Vec<u8>]) -> Vec<u8> {
    let mut out = RAR5_SIGNATURE.to_vec();
    out.extend(rar_block(&[1, 0, archive_flags]));
    for block in blocks { out.extend_from_slice(block); }
    out.extend(rar_block(&[5, 0, 0]));
    out
}

async fn index_bytes(data: &[u8], name: &str) -> Result<ArchiveSession> {
    let dir = TempDir::new();
    let path = dir.file(name, data);
    build_index(&ArchiveSource::Local(path), None).await
}

fn http_source(input: &str) -> HttpSource {
    match parse_import(input, "").unwrap() {
        ArchiveSource::Http(http) => http,
        ArchiveSource::Local(_) => panic!("expected an HTTP source"),
    }
}

fn header<'a>(source: &'a HttpSource, name: &str) -> Option<&'a str> {
    source.headers.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
}

/// Minimal range-capable HTTP server for one in-memory file.
fn serve(data: Vec<u8>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut request = Vec::new();
            let mut byte = [0u8; 1];
            while !request.ends_with(b"\r\n\r\n") {
                if stream.read(&mut byte).unwrap_or(0) == 0 { break; }
                request.push(byte[0]);
            }
            let request = String::from_utf8_lossy(&request).to_ascii_lowercase();
            let Some(range) = request.lines().find_map(|l| l.strip_prefix("range: bytes=")) else { continue };
            let (start, end) = range.trim().split_once('-').unwrap();
            let start: usize = start.parse().unwrap();
            let end: usize = end.parse::<usize>().unwrap().min(data.len() - 1);
            let head = format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                data.len(),
                end - start + 1
            );
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(&data[start..=end]);
        }
    });
    format!("http://{address}/files/test.zip")
}

// ---------- ZIP ----------

#[tokio::test]
async fn indexes_zip_and_zip64() {
    for zip64 in [false, true] {
        let zip = make_zip(&[("dir/a.txt", b"hello"), ("b.txt", b"world!")], zip64);
        let session = index_bytes(&zip, "t.zip").await.unwrap();
        assert_eq!(session.info.version, if zip64 { "ZIP64" } else { "ZIP" });
        let paths: Vec<_> = session.info.entries.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(paths, ["dir/a.txt", "b.txt"]);
        assert_eq!(session.info.entries[1].size, 6);
    }
}

#[tokio::test]
async fn resolves_zip_data_offset() {
    let zip = make_zip(&[("a.txt", b"hello")], false);
    let dir = TempDir::new();
    let source = ArchiveSource::Local(dir.file("t.zip", &zip));
    let session = build_index(&source, None).await.unwrap();
    let offset = resolve_zip_data_offset(&source, &session.info.entries[0]).await.unwrap();
    assert_eq!(source.read_range(offset, 5).await.unwrap(), b"hello");
}

#[tokio::test]
async fn indexes_zip_over_http() {
    let url = serve(make_zip(&[("a.txt", b"hello")], false));
    let source = parse_import(&url, "").unwrap();
    let session = build_index(&source, None).await.unwrap();
    assert_eq!(session.info.entries[0].path, "a.txt");
}

// ---------- local reads ----------

#[tokio::test]
async fn reads_local_ranges_larger_than_2_mib() {
    let data: Vec<u8> = (0..5 * 1024 * 1024).map(|i| (i % 251) as u8).collect();
    let dir = TempDir::new();
    let source = ArchiveSource::Local(dir.file("big.bin", &data));
    let got = source.read_range(7, 4 * 1024 * 1024).await.unwrap();
    assert!(got == data[7..7 + 4 * 1024 * 1024]);
    assert!(source.read_range(0, data.len() + 1).await.is_err());
}

// ---------- RAR5 ----------

#[tokio::test]
async fn indexes_stored_rar5() {
    let rar = make_rar(0, &[rar_file("dir/a.txt", b"hello", &[], 0)]);
    let session = index_bytes(&rar, "t.rar").await.unwrap();
    let entry = &session.info.entries[0];
    assert_eq!((entry.path.as_str(), entry.size, entry.encrypted), ("dir/a.txt", 5, false));
    assert_eq!(entry.crc32, Some(crc(b"hello")));
}

#[tokio::test]
async fn detects_encrypted_rar5_entries() {
    // Records are: size, type, payload. Type 1 is encryption, type 2 is a hash.
    for (extra, expected) in [
        (vec![3, 1, 0, 0], true),
        (vec![3, 2, 0, 0], false),
        (vec![3, 2, 0, 0, 3, 1, 0, 0], true),
    ] {
        let rar = make_rar(0, &[rar_file("a.txt", b"hello", &extra, 0)]);
        let session = index_bytes(&rar, "t.rar").await.unwrap();
        assert_eq!(session.info.entries[0].encrypted, expected, "extra area {extra:?}");
    }
}

#[tokio::test]
async fn rejects_split_rar5_volumes() {
    let rar = make_rar(1, &[rar_file("a.txt", b"hello", &[], 0)]);
    let error = index_bytes(&rar, "t.rar").await.err().expect("volume must be rejected");
    assert!(error.to_string().contains("split RAR5"));
}

#[test]
fn rejects_split_rar5_file_data() {
    for flag in [0x08, 0x10] {
        assert!(parse_rar_block(&rar_file("a.txt", b"hello", &[], flag), 8).is_err());
    }
}

#[test]
fn damaged_headers_are_errors_not_panics() {
    let mut block = rar_file("a.txt", b"hello", &[], 0);
    block[8] ^= 0xff;
    assert!(parse_rar_block(&block, 8).is_err());
    assert!(parse_rar_block(&[0; 4], 8).is_err());
}

// ---------- cURL import ----------

#[test]
fn parses_curl_options() {
    let source = http_source("curl -A 'Mozilla/5.0' -b 'sid=1' -e https://r.example/ -u me:pw -o out.zip https://e.com/f.zip");
    assert_eq!(source.url, "https://e.com/f.zip");
    assert_eq!(header(&source, "user-agent"), Some("Mozilla/5.0"));
    assert_eq!(header(&source, "cookie"), Some("sid=1"));
    assert_eq!(header(&source, "referer"), Some("https://r.example/"));
    assert_eq!(header(&source, "authorization"), Some("Basic bWU6cHc="));
}

#[test]
fn treats_curl_like_host_as_url() {
    assert_eq!(http_source("curl.haxx.se/a.zip").url, "curl.haxx.se/a.zip");
}

#[test]
fn keeps_curl_proxy_when_settings_have_none() {
    let source = ArchiveSource::Http(http_source("curl -x http://proxy:8080 https://e.com/f.zip"));
    let proxy_of = |s: ArchiveSource| match s {
        ArchiveSource::Http(http) => http.proxy,
        ArchiveSource::Local(_) => None,
    };
    assert_eq!(proxy_of(source.with_proxy(None)).as_deref(), Some("http://proxy:8080"));
    assert_eq!(proxy_of(source.with_proxy(Some("http://other:1".into()))).as_deref(), Some("http://other:1"));
}

#[test]
fn rejects_impossible_content_range() {
    assert_eq!(parse_content_range("bytes 0-0/10").unwrap(), (0, 0, 10));
    for bad in ["bytes 5-4/10", "bytes 0-10/10", "items 0-0/1", "bytes 0-0/*"] {
        assert!(parse_content_range(bad).is_err(), "{bad}");
    }
}

// ---------- file safety ----------

#[test]
fn entry_paths_cannot_escape_the_download_folder() {
    assert_eq!(clean_entry_path("../../etc/passwd"), "etc/passwd");
    assert_eq!(clean_entry_path("\\..\\a\\.\\b"), "a/b");
    let root = Path::new("downloads");
    let out = output_path(root, "a.zip", "../../x.txt").unwrap();
    assert!(out.starts_with(root.join("a.zip")));
    assert!(out.components().all(|c| c != Component::ParentDir));
}

#[test]
fn never_reuses_an_existing_file_name() {
    let dir = TempDir::new();
    let first = dir.file("a.txt", b"1");
    let second = unique_output_path(first.clone());
    assert_eq!(second, dir.0.join("a (1).txt"));
    std::fs::write(&second, b"2").unwrap();
    assert_eq!(unique_output_path(first), dir.0.join("a (2).txt"));
}

#[tokio::test]
async fn removes_partial_file_after_failed_download() {
    let dir = TempDir::new();
    let source = ArchiveSource::Local(dir.file("src.bin", b"short"));
    let partial = dir.0.join("out.bin.arkpart");
    assert!(fetch_range_to_temp(&source, 0, 100, &partial, 4, 0, |_| {}).await.is_err());
    assert!(!partial.exists());
}

#[tokio::test]
async fn failed_decompression_leaves_nothing_behind() {
    use flate2::{write::DeflateEncoder, Compression};
    let dir = TempDir::new();
    let mut encoder = DeflateEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(b"hello").unwrap();
    let packed = dir.file("a.txt.arkpacked", &encoder.finish().unwrap());
    let output = dir.0.join("a.txt");
    assert!(inflate_deflate(packed, output, 5, Some(crc(b"other"))).await.is_err());
    assert!(dir.names().is_empty(), "left behind: {:?}", dir.names());
}
