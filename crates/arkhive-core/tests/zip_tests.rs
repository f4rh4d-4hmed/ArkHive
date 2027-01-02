mod support;

use arkhive_core::{build_index, import::parse_import, zip::{resolve_zip_data_offset, ZIP_CENTRAL}, ArchiveSource};
use support::*;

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
    let url = RangeServer::start(make_zip(&[("a.txt", b"hello")], false), Mode::Strict206);
    let source = parse_import(&url.url("test.zip"), "").unwrap();
    let session = build_index(&source, None).await.unwrap();
    assert_eq!(session.info.entries[0].path, "a.txt");
}


// ---------- fixtures over HTTP ----------

#[tokio::test]
async fn extracts_stored_deflate_and_zip64_entries() {
    for name in ["stored.zip", "deflate.zip", "zip64.zip"] {
        let (_server, session) = open(name).await;
        assert_eq!(session.info.version, if name == "zip64.zip" { "ZIP64" } else { "ZIP" });
        let dir = TempDir::new();
        for path in ["alpha.txt", "sub/beta.bin", "sub/gamma.txt"] {
            assert_eq!(extract(&session, path, &dir).await.unwrap(), content(path), "{name} {path}");
        }
    }
}

#[tokio::test]
async fn extracts_entries_the_tool_decodes() {
    // BZip2 from Python's zipfile; the rest built by the sidecar at test time.
    let mut cases = vec![("BZip2", fixture("bzip2.zip"))];
    for method in ["LZMA", "xz", "Deflate64", "PPMd"] {
        cases.push((method, make_tool_zip(method).await));
    }
    for (method, bytes) in cases {
        let server = RangeServer::start(bytes, Mode::Strict206);
        let session = build_index(&source(&server.url("made.zip")), None).await.unwrap();
        assert_eq!(session.info.entries[0].method, method);
        let dir = TempDir::new();
        for path in ["alpha.txt", "sub/beta.bin", "sub/gamma.txt"] {
            assert_eq!(extract(&session, path, &dir).await.unwrap(), content(path), "{method} {path}");
        }
        assert_eq!(files_under(&dir.0).len(), 3, "{method}: work files must be removed");
    }
}

#[tokio::test]
async fn extracting_one_entry_fetches_only_that_entry() {
    let (server, session) = open("stored.zip").await;
    server.reset_log();
    let entry = session.info.entries.iter().find(|e| e.path == "sub/beta.bin").unwrap();
    extract(&session, "sub/beta.bin", &TempDir::new()).await.unwrap();
    let fetched: u64 = server.ranges().iter().map(|r| r.end - r.start).sum();
    assert_eq!(fetched, 30 + entry.packed_size, "local header plus data, nothing else");
}

#[tokio::test]
async fn finds_the_central_directory_behind_prepended_data() {
    let mut data = vec![0xAA; 5000];
    data.extend(fixture("stored.zip"));
    let server = RangeServer::start(data, Mode::Strict206);
    let session = build_index(&source(&server.url("sfx.zip")), None).await.unwrap();
    assert_eq!(extract(&session, "alpha.txt", &TempDir::new()).await.unwrap(), content("alpha.txt"));
}

#[tokio::test]
async fn unsupported_method_fails_that_entry_without_downloading_it() {
    // Method 19 (LZ77) has no decoder anywhere in ArkHive.
    let mut zip = make_zip(&[("a.txt", b"hello")], false);
    zip[8..10].copy_from_slice(&19u16.to_le_bytes()); // local header: method
    let cd = zip.windows(4).position(|w| w == ZIP_CENTRAL).unwrap();
    zip[cd + 10..cd + 12].copy_from_slice(&19u16.to_le_bytes()); // central directory: method
    let server = RangeServer::start(zip, Mode::Strict206);
    let session = build_index(&source(&server.url("m19.zip")), None).await.unwrap();
    server.reset_log();
    let dir = TempDir::new();
    let error = extract(&session, "a.txt", &dir).await.unwrap_err();
    assert!(error.to_string().contains("not built in"), "{error}");
    assert_eq!(server.request_count(), 0);
    assert!(files_under(&dir.0).is_empty());
}

#[tokio::test]
async fn corrupted_bytes_fail_the_crc_check_and_leave_nothing() {
    for name in ["stored.zip", "deflate.zip", "bzip2.zip"] {
        let (server, session) = open(name).await;
        let entry = session.info.entries.iter().find(|e| e.path == "sub/beta.bin").unwrap();
        let data = resolve_zip_data_offset(&session.source, entry).await.unwrap();
        server.state.lock().unwrap().corrupt = Some(data + 100..data + 101);
        let dir = TempDir::new();
        assert!(extract(&session, "sub/beta.bin", &dir).await.is_err(), "{name}");
        assert!(files_under(&dir.0).is_empty(), "{name}: {:?}", files_under(&dir.0));
    }
}
