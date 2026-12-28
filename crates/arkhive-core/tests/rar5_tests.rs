mod support;

use arkhive_core::rar5::parse_rar_block;
use support::*;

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

// ---------- real archives made by `rar` ----------

#[tokio::test]
async fn extracts_stored_and_compressed_entries_over_http() {
    for name in ["stored.rar", "compressed.rar"] {
        let (_server, session) = open(name).await;
        assert_eq!(session.info.format, "RAR5");
        let dir = TempDir::new();
        for path in ["alpha.txt", "sub/beta.bin", "sub/gamma.txt"] {
            assert_eq!(extract(&session, path, &dir).await.unwrap(), content(path), "{name} {path}");
        }
        assert_eq!(files_under(&dir.0).len(), 3, "work files must be removed");
    }
}

#[tokio::test]
async fn solid_and_encrypted_archives_are_rejected_clearly() {
    let (_server, solid) = open("solid.rar").await;
    let error = extract(&solid, "sub/gamma.txt", &TempDir::new()).await.unwrap_err();
    assert!(error.to_string().contains("solid RAR"), "{error}");

    let (_server, locked) = open("encrypted-entries.rar").await;
    let error = extract(&locked, "alpha.txt", &TempDir::new()).await.unwrap_err();
    assert!(error.to_string().contains("encrypted"), "{error}");

    let error = index_bytes(&fixture("encrypted-header.rar"), "t.rar").await.err().unwrap();
    assert!(error.to_string().contains("encrypted RAR5"), "{error}");
}

#[tokio::test]
async fn corrupted_compressed_data_is_an_error_and_leaves_nothing() {
    let (server, session) = open("compressed.rar").await;
    let entry = session.info.entries.iter().find(|e| e.path == "alpha.txt").unwrap();
    server.state.lock().unwrap().corrupt = Some(entry.data_offset + 50..entry.data_offset + 60);
    let dir = TempDir::new();
    assert!(extract(&session, "alpha.txt", &dir).await.is_err());
    assert!(files_under(&dir.0).is_empty(), "{:?}", files_under(&dir.0));
}
