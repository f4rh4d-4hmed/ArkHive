mod support;

use arkhive_core::{build_index, extract::Extractor};
use support::*;

const ALL: [&str; 7] = ["alpha.txt", "sub/beta.bin", "sub/gamma.txt", "sub/odd [1] (v2) #3.txt", "-dash @at.txt", "ünï cødé.txt", "empty.txt"];

#[tokio::test]
async fn lists_and_extracts_every_layout_over_http() {
    for name in ["plain.7z", "solid.7z", "default.7z", "blocks.7z"] {
        let (_server, session) = open(name).await;
        assert_eq!(session.info.format, "7z", "{name}");
        let mut files: Vec<_> = session.info.entries.iter().filter(|e| e.kind == "file").map(|e| e.path.as_str()).collect();
        let mut expected = ALL.to_vec();
        files.sort_unstable();
        expected.sort_unstable();
        assert_eq!(files, expected, "{name}");
        let dir = TempDir::new();
        let mut extractor = Extractor::default();
        for path in ALL {
            let entry = session.info.entries.iter().find(|e| e.path == path).unwrap();
            assert_eq!(entry.size, content(path).len() as u64);
            assert_eq!(extract_with(&mut extractor, &session, path, &dir).await.unwrap(), content(path), "{name} {path}");
        }
        drop(extractor);
        assert_eq!(files_under(&dir.0).len(), ALL.len(), "{name}: the sparse mirror must be removed");
    }
}

#[tokio::test]
async fn fetches_only_the_headers_and_the_covering_block() {
    for name in ["plain.7z", "blocks.7z", "solid.7z"] {
        let (server, session) = open(name).await;
        let layout = session.sevenz.clone().unwrap();
        server.reset_log();
        extract(&session, "sub/beta.bin", &TempDir::new()).await.unwrap();
        let entry = session.info.entries.iter().find(|e| e.path == "sub/beta.bin").unwrap();
        let (offset, len) = layout.blocks[entry.block.unwrap() as usize];
        let allowed: Vec<_> = layout.header_ranges.iter().copied().chain([(offset, len)]).map(|(o, l)| o..o + l).collect();
        for range in server.ranges().into_iter().filter(|r| r.end - r.start > 1) {
            assert!(allowed.iter().any(|a| a.start <= range.start && range.end <= a.end), "{name}: fetched {range:?}, allowed {allowed:?}");
        }
        let fetched: u64 = server.ranges().iter().map(|r| r.end - r.start).sum();
        let minimum: u64 = allowed.iter().map(|r| r.end - r.start).sum();
        assert!(fetched <= minimum + 1, "{name}: {fetched} > {minimum} (+1 probe byte)");
    }
}

#[tokio::test]
async fn entries_sharing_a_solid_block_fetch_it_once() {
    let (server, session) = open("solid.7z").await;
    let entry = |p: &str| session.info.entries.iter().find(|e| e.path == p).unwrap();
    let (offset, len) = session.sevenz.as_ref().unwrap().blocks[0];
    assert_eq!(entry("alpha.txt").block_size, len, "the UI needs the fetch cost");
    let mut extractor = Extractor::default();
    assert_eq!(extractor.pending_fetch(&session, entry("alpha.txt")), len);
    server.reset_log();
    let dir = TempDir::new();
    extract_with(&mut extractor, &session, "alpha.txt", &dir).await.unwrap();
    extract_with(&mut extractor, &session, "sub/gamma.txt", &dir).await.unwrap();
    assert_eq!(extractor.pending_fetch(&session, entry("sub/beta.bin")), 0);
    assert_eq!(server.ranges().iter().filter(|r| r.start == offset).count(), 1);
}

#[tokio::test]
async fn rejects_encryption() {
    let (_server, session) = open("encrypted-entries.7z").await;
    let error = extract(&session, "alpha.txt", &TempDir::new()).await.unwrap_err();
    assert!(error.to_string().contains("encrypted"), "{error}");

    let server = RangeServer::start(fixture("encrypted-header.7z"), Mode::Strict206);
    let error = build_index(&source(&server.url("a.7z")), None).await.err().unwrap();
    assert!(error.to_string().contains("encrypted 7z headers"), "{error}");
}

#[tokio::test]
async fn damaged_archives_are_errors() {
    let whole = fixture("plain.7z");
    let mut flipped = whole.clone();
    *flipped.last_mut().unwrap() ^= 1;
    for data in [whole[..whole.len() - 10].to_vec(), flipped, whole[..20].to_vec()] {
        assert!(index_bytes(&data, "t.7z").await.is_err());
    }
}

#[tokio::test]
async fn corrupted_block_fails_and_disconnect_during_fetch_recovers() {
    let (server, session) = open("default.7z").await;
    let (offset, len) = session.sevenz.as_ref().unwrap().blocks[0];
    server.state.lock().unwrap().corrupt = Some(offset + 8..offset + len);
    let dir = TempDir::new();
    assert!(extract(&session, "alpha.txt", &dir).await.is_err());
    assert!(files_under(&dir.0).is_empty(), "{:?}", files_under(&dir.0));

    let (server, session) = open("default.7z").await;
    server.state.lock().unwrap().mode = Mode::TruncateOnce(64);
    assert_eq!(extract(&session, "alpha.txt", &TempDir::new()).await.unwrap(), content("alpha.txt"));
}

/// `*` and `?` must be taken literally. Built at run time: Windows cannot hold such a file in a checkout.
#[cfg(unix)]
#[tokio::test]
async fn wildcard_characters_in_names_are_literal() {
    let work = TempDir::new();
    work.file("a*?.txt", b"literal");
    work.file("abc.txt", b"matched by the wildcard");
    let status = std::process::Command::new(arkhive_core::tools::find_7zz().unwrap())
        .current_dir(&work.0).args(["a", "-spd", "--", "w.7z", "a*?.txt", "abc.txt"])
        .stdout(std::process::Stdio::null()).status().unwrap();
    assert!(status.success());
    let server = RangeServer::start(std::fs::read(work.0.join("w.7z")).unwrap(), Mode::Strict206);
    let session = build_index(&source(&server.url("w.7z")), None).await.unwrap();
    assert_eq!(extract(&session, "a*?.txt", &TempDir::new()).await.unwrap(), b"literal");
}
