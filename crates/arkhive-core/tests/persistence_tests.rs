mod support;

use arkhive_core::{
    build_index_cached,
    cache::IndexCache,
    config::{load_json, save_json, Settings},
    import::parse_import,
    library::{CancelOutcome, DownloadRecord, Library, SavedSource, MAX_AUTO_RESTARTS},
    ArchiveSession,
};
use support::*;

#[test]
fn settings_round_trip_and_tolerate_old_and_new_files() {
    let dir = TempDir::new();
    let path = dir.0.join("settings.json");
    let settings = Settings { chunk_mib: 8, persist_library: false, ..Settings::default() };
    save_json(&path, &settings).unwrap();
    assert_eq!(load_json::<Settings>(&path), settings);
    assert_eq!(dir.names(), ["settings.json"], "no temporary file is left");
    // The file written by the previous release, plus a field from a future one.
    std::fs::write(&path, r#"{"chunkMib":2,"speedLimitMbps":5,"theme":"light","proxies":[],"future":1}"#).unwrap();
    let old: Settings = load_json(&path);
    assert_eq!((old.chunk_mib, old.theme.as_str(), old.persist_library), (2, "light", true));
}

#[test]
fn damaged_file_is_backed_up_and_defaults_are_used() {
    let dir = TempDir::new();
    let path = dir.file("config.json", b"{ not json");
    assert_eq!(load_json::<Settings>(&path), Settings::default());
    assert!(!path.exists());
    assert!(dir.names()[0].starts_with("config.json.corrupt-"), "{:?}", dir.names());
}

#[test]
fn library_resumes_interrupted_downloads() {
    let record = |id: &str, status: &str| DownloadRecord { id: id.into(), archive_id: "a".into(), status: status.into(), downloaded: 5, ..Default::default() };
    let mut library = Library { records: vec![record("1", "complete"), record("2", "downloading"), record("3", "queued")], ..Default::default() };
    library.sources.insert("gone".into(), SavedSource { local: false, location: "u".into(), needs_headers: false });
    assert_eq!(library.resume(), ["2", "3"]);
    assert_eq!((library.records[0].downloaded, library.records[1].downloaded), (5, 0));
    library.prune();
    assert!(library.sources.is_empty());
}

#[test]
fn cancelled_downloads_survive_a_restart_but_stay_cancelled() {
    let record = |id: &str, status: &str| DownloadRecord { id: id.into(), archive_id: "a".into(), status: status.into(), ..Default::default() };
    let mut library = Library { records: vec![record("1", "cancelled"), record("2", "queued")], ..Default::default() };
    assert_eq!(library.resume(), ["2"]);
    assert_eq!(library.records[0].status, "cancelled", "only \"downloading\" goes back to the queue");
}

#[test]
fn cancel_moves_each_status_where_it_belongs() {
    let record = |id: &str, status: &str| DownloadRecord { id: id.into(), archive_id: "a".into(), status: status.into(), downloaded: 5, ..Default::default() };
    let mut library = Library {
        records: vec![record("1", "complete"), record("2", "queued"), record("3", "downloading"), record("4", "failed"), record("5", "cancelled")],
        ..Default::default()
    };
    assert_eq!(library.cancel("1"), CancelOutcome::Unchanged);
    assert_eq!(library.cancel("nope"), CancelOutcome::Unchanged);
    assert_eq!(library.cancel("4"), CancelOutcome::Unchanged);
    assert_eq!(library.cancel("5"), CancelOutcome::Unchanged);
    assert_eq!(library.cancel("2"), CancelOutcome::Removed);
    assert_eq!((library.records[1].status.as_str(), library.records[1].downloaded), ("cancelled", 0));
    assert_eq!(library.cancel("3"), CancelOutcome::InFlight);
    assert_eq!(library.records[2].status, "downloading", "the queue loop decides the in-flight record via its token");
}

#[test]
fn retry_requeues_failed_and_cancelled_downloads_only() {
    let record = |id: &str, status: &str| DownloadRecord { id: id.into(), archive_id: "a".into(), status: status.into(), downloaded: 5, error: Some("boom".into()), attempts: 2, ..Default::default() };
    let mut library = Library {
        records: vec![record("1", "complete"), record("2", "failed"), record("3", "cancelled"), record("4", "queued")],
        ..Default::default()
    };
    assert_eq!(library.retry(&["1".into(), "2".into(), "3".into(), "nope".into()]), ["2", "3"]);
    for index in [1, 2] {
        assert_eq!((library.records[index].status.as_str(), library.records[index].downloaded, library.records[index].attempts), ("queued", 0, 0));
        assert!(library.records[index].error.is_none());
    }
}

#[test]
fn interrupted_attempts_round_trip_and_default_to_zero_in_old_files() {
    let record = DownloadRecord { id: "1".into(), archive_id: "a".into(), status: "queued".into(), attempts: MAX_AUTO_RESTARTS - 1, ..Default::default() };
    let dir = TempDir::new();
    let path = dir.0.join("library.json");
    save_json(&path, &Library { records: vec![record], ..Default::default() }).unwrap();
    assert_eq!(load_json::<Library>(&path).records[0].attempts, 2);
    // A library written before this release has no "attempts" field at all.
    let old = r#"{ "schemaVersion": 1, "records": [ { "id": "2", "archiveId": "a", "archiveName": "n", "format": "ZIP", "path": "p", "size": 1, "downloaded": 0, "status": "queued", "error": null } ], "sources": {} }"#;
    assert_eq!(serde_json::from_str::<Library>(old).unwrap().records[0].attempts, 0);
}

async fn index(server: &RangeServer, cache: &IndexCache) -> ArchiveSession {
    server.reset_log();
    build_index_cached(&source(&server.url("a.zip")), None, Some(cache)).await.unwrap()
}

#[tokio::test]
async fn unchanged_archive_costs_one_request_the_second_time() {
    for name in ["stored.zip", "compressed.rar", "default.7z"] {
        let dir = TempDir::new();
        let cache = IndexCache::new(dir.0.clone());
        let server = RangeServer::start(fixture(name), Mode::Strict206);
        let first = index(&server, &cache).await;
        assert!(server.request_count() > 1 && !first.from_cache);
        let second = index(&server, &cache).await;
        assert!(second.from_cache);
        assert_eq!(server.request_count(), 1, "{name}: only the verification probe");
        assert_ne!(first.info.id, second.info.id);
        let out = TempDir::new();
        assert_eq!(extract(&second, "alpha.txt", &out).await.unwrap(), content("alpha.txt"), "{name}: offsets survive the cache");
    }
}

#[tokio::test]
async fn any_validator_change_is_a_miss() {
    let dir = TempDir::new();
    let cache = IndexCache::new(dir.0.clone());
    let server = RangeServer::start(fixture("stored.zip"), Mode::Strict206);
    index(&server, &cache).await;
    server.state.lock().unwrap().etag = Some("\"v2\"".into());
    assert!(!index(&server, &cache).await.from_cache);
    server.state.lock().unwrap().blob = fixture("deflate.zip");
    let changed = index(&server, &cache).await;
    assert!(!changed.from_cache);
    assert_eq!(changed.info.entries[0].method, "Deflate");
}

#[tokio::test]
async fn evicts_the_least_recently_used_index() {
    let dir = TempDir::new();
    let cache = IndexCache { max_entries: 2, ..IndexCache::new(dir.0.clone()) };
    let server = RangeServer::start(fixture("stored.zip"), Mode::Strict206);
    for name in ["1", "2", "3"] {
        build_index_cached(&source(&server.url(name)), None, Some(&cache)).await.unwrap();
        std::thread::sleep(std::time::Duration::from_millis(30));
    }
    assert_eq!(dir.names().len(), 2);
    assert!(!build_index_cached(&source(&server.url("1")), None, Some(&cache)).await.unwrap().from_cache);
}

#[tokio::test]
async fn request_headers_are_never_written_to_disk() {
    let server = RangeServer::start(fixture("stored.zip"), Mode::Strict206);
    let dir = TempDir::new();
    let cache = IndexCache::new(dir.0.clone());
    let secret = parse_import(&server.url("a.zip"), "Authorization: Bearer hunter2").unwrap();
    let session = build_index_cached(&secret, None, Some(&cache)).await.unwrap();
    let saved = SavedSource::of(&session);
    assert!(saved.needs_headers && saved.source().is_none());
    let mut library = Library::default();
    library.sources.insert(session.info.id.clone(), saved);
    save_json(&dir.0.join("library.json"), &library).unwrap();
    for file in files_under(&dir.0) {
        assert!(!std::fs::read_to_string(file).unwrap().contains("hunter2"));
    }
}
