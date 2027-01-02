mod support;

use std::{io::{Read, Write}, path::{Component, Path}};


use arkhive_core::{
    build_index,
    extract::{fetch_range_to_temp, inflate_deflate, output_path, unique_output_path},
    http_range::parse_content_range,
    import::parse_import,
    naming::clean_entry_path,
    ArchiveSource, ArkError, HttpSource,
};
use support::*;

fn http_source(input: &str) -> HttpSource {
    match parse_import(input, "").unwrap() {
        ArchiveSource::Http(http) => http,
        ArchiveSource::Local(_) => panic!("expected an HTTP source"),
    }
}

fn header<'a>(source: &'a HttpSource, name: &str) -> Option<&'a str> {
    source.headers.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
}

// ---------- the test server itself ----------

#[test]
fn test_server_speaks_range() {
    let server = RangeServer::start((0..100).collect(), Mode::Strict206);
    let get = |range: &str| {
        let url = server.url("x");
        let (host, path) = url.strip_prefix("http://").unwrap().split_once('/').unwrap();
        let mut stream = std::net::TcpStream::connect(host).unwrap();
        write!(stream, "GET /{path} HTTP/1.1\r\nHost: {host}\r\n{range}\r\n").unwrap();
        let mut out = Vec::new();
        stream.read_to_end(&mut out).unwrap();
        String::from_utf8_lossy(&out).to_string()
    };
    let partial = get("Range: bytes=2-4\r\n");
    assert!(partial.starts_with("HTTP/1.1 206") && partial.contains("Content-Range: bytes 2-4/100"));
    assert!(get("Range: bytes=100-101\r\n").starts_with("HTTP/1.1 416"));
    assert!(get("Range: bytes=abc\r\n").starts_with("HTTP/1.1 416"));
    assert!(get("").starts_with("HTTP/1.1 200"));
    assert!(get("Range: bytes=90-\r\n").contains("Content-Range: bytes 90-99/100"));
}

// ---------- hostile and flaky servers ----------

async fn failure(mode: Mode) -> (ArkError, usize) {
    let server = RangeServer::start(fixture("stored.zip"), mode);
    let error = build_index(&source(&server.url("a.zip")), None).await.err().expect("must fail");
    (error, server.request_count())
}

#[tokio::test]
async fn classifies_server_failures() {
    let (error, requests) = failure(Mode::IgnoreRange).await;
    assert!(matches!(error, ArkError::RangeUnsupported(_)) && requests == 1, "{error}");
    let (error, _) = failure(Mode::WrongContentRange).await;
    assert!(matches!(error, ArkError::RangeIgnored(_)), "{error}");
    let (error, requests) = failure(Mode::Status(404)).await;
    assert!(error.is_network() && requests == 1, "a dead link is not retried: {error}");
    let (error, requests) = failure(Mode::Status(503)).await;
    assert!(error.is_network() && requests == 3, "{error} after {requests}");
    let (error, _) = failure(Mode::Status(416)).await;
    assert!(matches!(error, ArkError::RangeUnsupported(_)), "{error}");
    let (error, _) = failure(Mode::TruncateAfter(3)).await;
    assert!(matches!(error, ArkError::Truncated { .. }), "{error}");
}

#[tokio::test]
async fn retries_a_dropped_connection() {
    let server = RangeServer::start(fixture("stored.zip"), Mode::TruncateOnce(100));
    let session = build_index(&source(&server.url("a.zip")), None).await.unwrap();
    assert_eq!(extract(&session, "alpha.txt", &TempDir::new()).await.unwrap(), content("alpha.txt"));
}

#[tokio::test]
async fn keeps_the_range_across_redirects() {
    let server = RangeServer::start(fixture("deflate.zip"), Mode::Redirect);
    let session = build_index(&source(&server.url("a.zip")), None).await.unwrap();
    assert_eq!(extract(&session, "sub/gamma.txt", &TempDir::new()).await.unwrap(), content("sub/gamma.txt"));
    assert!(server.ranges().len() >= 2);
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
    assert!(fetch_range_to_temp(&source, 0, 100, &partial, 4, 0, None, |_| {}).await.is_err());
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
