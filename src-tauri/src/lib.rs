//! Desktop shell: Tauri commands and state. All archive logic lives in `arkhive-core`.

mod state;

use std::{
    path::PathBuf,
    sync::{atomic::Ordering, Arc},
};

use arkhive_core::{
    build_index_cached,
    config::{save_json, Settings},
    extract::{ExtractOptions, Extractor},
    import::parse_import,
    library::{DownloadRecord, SavedSource},
    progress::IndexTracker,
    ArchiveInfo, ArchiveSession, ArchiveSource,
};
use serde::Deserialize;
use state::{config_dir, index_cache, mark_dirty, save_library, AppState, QueueState};
use tauri::{AppHandle, Emitter, Manager, State};
use uuid::Uuid;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ImportRequest {
    input: String,
    headers: String,
    #[serde(default)]
    request_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct QueueRequest {
    archive_id: String,
    paths: Vec<String>,
}

async fn open_archive(source: ArchiveSource, tracker: Option<IndexTracker>, state: &AppState) -> arkhive_core::Result<ArchiveInfo> {
    let settings = state.settings.lock().await.clone();
    let source = source.with_options(settings.net_options());
    let session = build_index_cached(&source, tracker.as_ref(), index_cache(&settings).as_ref()).await?;
    let info = session.info.clone();
    state.archives.write().await.insert(info.id.clone(), session);
    Ok(info)
}

#[tauri::command]
async fn import_archive(request: ImportRequest, app: AppHandle, state: State<'_, AppState>) -> std::result::Result<ArchiveInfo, String> {
    let source = parse_import(&request.input, &request.headers).map_err(|e| e.to_string())?;
    let tracker = request.request_id.map(|request_id| {
        IndexTracker::new(request_id, Arc::new(move |event| { let _ = app.emit("index-progress", event); }))
    });
    open_archive(source, tracker, &state).await.map_err(|e| e.to_string())
}

#[tauri::command]
async fn select_local_archive() -> std::result::Result<Option<String>, String> {
    tokio::task::spawn_blocking(|| rfd::FileDialog::new().add_filter("Archives", &["zip", "rar", "7z"]).pick_file())
        .await.map_err(|e| e.to_string())
        .map(|choice| choice.map(|path| path.to_string_lossy().to_string()))
}

#[tauri::command]
async fn import_local_archive(path: String, state: State<'_, AppState>) -> std::result::Result<ArchiveInfo, String> {
    open_archive(ArchiveSource::Local(PathBuf::from(path)), None, &state).await.map_err(|e| e.to_string())
}

#[tauri::command]
async fn get_settings(state: State<'_, AppState>) -> std::result::Result<Settings, String> { Ok(state.settings.lock().await.clone()) }

#[tauri::command]
async fn save_settings(settings: Settings, app: AppHandle, state: State<'_, AppState>) -> std::result::Result<Settings, String> {
    settings.validate().map_err(|e| e.to_string())?;
    if let Some(dir) = config_dir() {
        save_json(&dir.join("settings.json"), &settings).map_err(|e| e.to_string())?;
    }
    let previous = std::mem::replace(&mut *state.settings.lock().await, settings.clone());
    if previous.persist_library && !settings.persist_library {
        if let Some(cache) = index_cache(&previous) { cache.clear().map_err(|e| e.to_string())?; }
    }
    mark_dirty(&app);
    Ok(settings)
}

/// Forgets finished and failed downloads and every cached index. Active downloads stay.
#[tauri::command]
async fn clear_library(app: AppHandle, state: State<'_, AppState>) -> std::result::Result<Vec<DownloadRecord>, String> {
    let records = {
        let mut library = state.library.lock().await;
        library.records.retain(|r| r.status == "queued" || r.status == "downloading");
        library.prune();
        library.records.clone()
    };
    let settings = state.settings.lock().await.clone();
    if let Some(cache) = index_cache(&settings) { cache.clear().map_err(|e| e.to_string())?; }
    save_library(&state).await;
    let _ = app.emit("library-changed", ());
    Ok(records)
}

async fn selected_proxy(state: &AppState) -> Option<String> {
    let settings = state.settings.lock().await;
    let active: Vec<_> = settings.proxies.iter().filter(|p| p.enabled).collect();
    if active.is_empty() { return None; }
    let turn = state.proxy_turn.fetch_add(1, Ordering::Relaxed);
    Some(active[turn % active.len()].url.clone())
}

fn start_queue(app: &AppHandle, queue: &mut QueueState) {
    if queue.running || queue.items.is_empty() { return; }
    queue.running = true;
    let app = app.clone();
    tauri::async_runtime::spawn(async move { process_queue(app).await; });
}

#[tauri::command]
async fn queue_downloads(request: QueueRequest, app: AppHandle, state: State<'_, AppState>) -> std::result::Result<Vec<DownloadRecord>, String> {
    let session = state.archives.read().await.get(&request.archive_id).cloned().ok_or_else(|| "archive session is no longer available".to_string())?;
    let wanted: std::collections::HashSet<_> = request.paths.into_iter().collect();
    let mut created = vec![];
    {
        let mut library = state.library.lock().await;
        let mut queue = state.queue.lock().await;
        library.sources.insert(session.info.id.clone(), SavedSource::of(&session));
        for entry in session.info.entries.iter().filter(|entry| entry.kind == "file" && wanted.contains(&entry.path)) {
            if library.records.iter().any(|r| r.archive_id == session.info.id && r.path == entry.path && r.status != "failed") { continue; }
            let record = DownloadRecord { id: Uuid::new_v4().to_string(), archive_id: session.info.id.clone(), archive_name: session.info.name.clone(), format: session.info.format.clone(), path: entry.path.clone(), size: entry.size, downloaded: 0, status: "queued".into(), error: None };
            queue.items.push_back(record.id.clone());
            created.push(record.clone());
            library.records.push(record);
        }
        start_queue(&app, &mut queue);
    }
    mark_dirty(&app);
    let _ = app.emit("library-changed", ());
    Ok(created)
}

#[tauri::command]
async fn get_library(state: State<'_, AppState>) -> std::result::Result<Vec<DownloadRecord>, String> { Ok(state.library.lock().await.records.clone()) }

async fn update_record(app: &AppHandle, state: &AppState, id: &str, action: impl FnOnce(&mut DownloadRecord)) {
    let record = {
        let mut library = state.library.lock().await;
        let Some(record) = library.records.iter_mut().find(|record| record.id == id) else { return; };
        action(record); record.clone()
    };
    mark_dirty(app);
    let _ = app.emit("download-progress", record);
    let _ = app.emit("library-changed", ());
}

/// The live session for a record, re-indexing from the saved link after a restart.
async fn session_for(state: &AppState, archive_id: &str) -> std::result::Result<ArchiveSession, String> {
    if let Some(session) = state.archives.read().await.get(archive_id) { return Ok(session.clone()); }
    let saved = state.library.lock().await.sources.get(archive_id).cloned().ok_or("archive session expired")?;
    let source = saved.source().ok_or("this link used custom headers or a proxy, which are not saved; import it again, then re-queue the file")?;
    let settings = state.settings.lock().await.clone();
    let source = source.with_options(settings.net_options());
    let mut session = build_index_cached(&source, None, index_cache(&settings).as_ref()).await.map_err(|e| e.to_string())?;
    session.info.id = archive_id.to_string();
    state.archives.write().await.insert(archive_id.to_string(), session.clone());
    Ok(session)
}

async fn download(app: &AppHandle, state: &AppState, extractor: &mut Extractor, record: &DownloadRecord) -> std::result::Result<(), String> {
    let session = session_for(state, &record.archive_id).await?;
    let entry = session.info.entries.iter().find(|entry| entry.path == record.path).ok_or("this file is no longer in the archive")?;
    let source = session.source.with_proxy(selected_proxy(state).await);
    let settings = state.settings.lock().await.clone();
    let options = ExtractOptions { root: settings.download_root(), chunk: settings.chunk_mib.clamp(1, 64) as usize * 1024 * 1024, speed_mbps: settings.speed_limit_mbps };
    // Progress counts fetched bytes, which for a 7z block can exceed the file itself.
    let total = extractor.pending_fetch(&session, entry).max(entry.packed_size).max(1);
    let size = entry.size;
    let progress = |fetched: u64| {
        let (app, id) = (app.clone(), record.id.clone());
        let downloaded = (fetched.min(total) as u128 * size as u128 / total as u128) as u64;
        tauri::async_runtime::spawn(async move {
            let state = app.state::<AppState>();
            update_record(&app, &state, &id, |r| if r.status == "downloading" { r.downloaded = downloaded }).await;
        });
    };
    extractor.extract(&session, &source, entry, &options, progress).await.map(|_| ()).map_err(|e| e.to_string())
}

async fn process_queue(app: AppHandle) {
    let mut extractor = Extractor::default();
    loop {
        let state = app.state::<AppState>();
        let id = {
            let mut queue = state.queue.lock().await;
            match queue.items.pop_front() {
                Some(id) => id,
                None => { queue.running = false; return; }
            }
        };
        let record = state.library.lock().await.records.iter().find(|record| record.id == id).cloned();
        let Some(record) = record else { continue; };
        update_record(&app, &state, &id, |record| { record.status = "downloading".into(); record.error = None; }).await;
        match download(&app, &state, &mut extractor, &record).await {
            Ok(()) => update_record(&app, &state, &id, |record| { record.status = "complete".into(); record.downloaded = record.size; }).await,
            Err(error) => update_record(&app, &state, &id, |record| { record.status = "failed".into(); record.error = Some(error); }).await,
        }
    }
}

pub fn run() {
    tauri::Builder::default()
        .manage(AppState::load())
        .setup(|app| {
            // Downloads that were waiting when the app closed carry on.
            let handle = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                let state = handle.state::<AppState>();
                start_queue(&handle, &mut *state.queue.lock().await);
            });
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![import_archive, select_local_archive, import_local_archive, get_settings, save_settings, clear_library, queue_downloads, get_library])
        .build(tauri::generate_context!())
        .expect("error while running ArkHive")
        .run(|app, event| {
            if let tauri::RunEvent::Exit = event {
                tauri::async_runtime::block_on(save_library(&app.state::<AppState>()));
            }
        });
}
