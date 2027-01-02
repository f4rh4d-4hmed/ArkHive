//! Cancelling downloads: every fetch path must notice a cancelled token between
//! chunks and inside waits, and leave no partial files behind.

mod support;

use std::sync::{Arc, Mutex};

use arkhive_core::{
    extract::{ExtractOptions, Extractor},
    ArkError,
};
use support::*;
use arkhive_core::cancel::CancellationToken;

/// Cancels `token` after `after` calls to the returned progress closure.
fn canceller(after: u64) -> (Arc<Mutex<u64>>, impl FnMut(u64), CancellationToken) {
    let token = CancellationToken::new();
    let seen = Arc::new(Mutex::new(0u64));
    let trigger = {
        let seen = seen.clone();
        let token = token.clone();
        move |_fetched: u64| {
            let mut count = seen.lock().unwrap();
            *count += 1;
            if *count == after { token.cancel(); }
        }
    };
    (seen, trigger, token)
}

fn options(dir: &TempDir, chunk: usize) -> ExtractOptions {
    ExtractOptions { root: dir.0.clone(), chunk, speed_mbps: 0 }
}

#[tokio::test]
async fn a_cancelled_token_stops_a_stored_download_before_any_request() {
    let (_server, session) = open("stored.rar").await;
    let entry = session.info.entries.iter().find(|e| e.path == "alpha.txt").unwrap();
    let token = CancellationToken::new();
    token.cancel();
    let dir = TempDir::new();
    let error = Extractor::default()
        .extract(&session, &session.source, entry, &options(&dir, 4096), Some(&token), |_| {})
        .await
        .unwrap_err();
    assert!(error.is_cancelled(), "{error}");
    assert!(files_under(&dir.0).is_empty(), "{:?}", files_under(&dir.0));
}

#[tokio::test]
async fn cancelling_between_chunks_stops_a_download_and_removes_partials() {
    for (name, path) in [("stored.zip", "sub/beta.bin"), ("compressed.rar", "sub/beta.bin"), ("default.7z", "sub/beta.bin")] {
        let (server, session) = open(name).await;
        server.reset_log();
        let entry = session.info.entries.iter().find(|e| e.path == path).unwrap();
        let (_seen, progress, token) = canceller(2);
        let dir = TempDir::new();
        let error = Extractor::default()
            .extract(&session, &session.source, entry, &options(&dir, 512), Some(&token), progress)
            .await
            .unwrap_err();
        assert!(error.is_cancelled(), "{name}: {error}");
        assert!(server.request_count() > 0, "{name}: the download had started");
        assert!(files_under(&dir.0).is_empty(), "{name}: {:?}", files_under(&dir.0));
    }
}

#[tokio::test]
async fn a_deflate_zip_download_can_be_cancelled_mid_fetch() {
    let (_server, session) = open("deflate.zip").await;
    let entry = session.info.entries.iter().find(|e| e.path == "sub/beta.bin").unwrap();
    let (_seen, progress, token) = canceller(1);
    let dir = TempDir::new();
    let error = Extractor::default()
        .extract(&session, &session.source, entry, &options(&dir, 512), Some(&token), progress)
        .await
        .unwrap_err();
    assert!(error.is_cancelled(), "{error}");
    assert!(files_under(&dir.0).is_empty(), "{:?}", files_under(&dir.0));
}

#[test]
fn cancelled_is_never_confused_with_network_trouble() {
    assert!(!ArkError::Cancelled.is_retryable());
    assert!(!ArkError::Cancelled.is_network());
    assert_eq!(ArkError::Cancelled.to_string(), "download cancelled");
}
