//! Desktop shell: Tauri commands and state. All archive logic lives in `arkhive-core`.

mod state;

use std::{
    path::{Path, PathBuf},
    sync::{atomic::Ordering, Arc},
};

use arkhive_core::{
    build_index_cached,
    config::{save_json, Settings},
    extract::{output_path, stale_partials, ExtractOptions, Extractor},
    import::parse_import,
    library::{CancelOutcome, DownloadRecord, SavedSource, MAX_AUTO_RESTARTS},
    progress::IndexTracker,
    ArchiveInfo, ArchiveSession, ArchiveSource, ArkError, CancellationToken,
};
use serde::{Deserialize, Serialize};
use state::{config_dir, index_cache, mark_dirty, save_library, write_ui_state, AppState, QueueState};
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
        if let Some(dir) = config_dir() { let _ = std::fs::remove_file(dir.join("ui.json")); }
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
    if queue.running || queue.paused || queue.items.is_empty() { return; }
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
            if library.records.iter().any(|r| r.archive_id == session.info.id && r.path == entry.path && !matches!(r.status.as_str(), "failed" | "cancelled")) { continue; }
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

// --- Reopening archives from saved download info ---------------------------

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReopenRequest {
    archive_id: String,
}

/// Re-opens an archive whose download info is in the library. The index comes
/// from the on-disk cache while size, ETag and Last-Modified are unchanged, so
/// this normally costs no bandwidth and lands in the same library group again.
#[tauri::command]
async fn reopen_archive(request: ReopenRequest, state: State<'_, AppState>) -> std::result::Result<ArchiveInfo, String> {
    session_for(&state, &request.archive_id).await.map(|session| session.info.clone())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RemoveRequest {
    ids: Vec<String>,
}

/// Forgets the listed downloads and, once no record refers to it, the saved
/// source. A file that is being written right now stops at its next chunk
/// boundary; its partial output is removed by the extract error path.
#[tauri::command]
async fn remove_library_records(request: RemoveRequest, app: AppHandle, state: State<'_, AppState>) -> std::result::Result<Vec<DownloadRecord>, String> {
    let in_flight_token = {
        let mut library = state.library.lock().await;
        let removed: std::collections::HashSet<&str> = request.ids.iter().map(String::as_str).collect();
        library.records.retain(|record| !removed.contains(record.id.as_str()));
        library.prune();
        let mut queue = state.queue.lock().await;
        queue.items.retain(|id| !removed.contains(id.as_str()));
        queue.current.as_ref().filter(|(id, _)| removed.contains(id.as_str())).map(|(_, token)| token.clone())
    };
    if let Some(token) = in_flight_token { token.cancel(); }
    save_library(&state).await;
    let _ = app.emit("library-changed", ());
    Ok(state.library.lock().await.records.clone())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CancelRequest {
    ids: Vec<String>,
}

/// Cancels downloads: queued ones are dropped from the queue and the one that
/// is downloading stops at its next chunk boundary — whatever it fetched so far
/// is removed. Finished, failed and unknown records are left alone.
#[tauri::command]
async fn cancel_downloads(request: CancelRequest, app: AppHandle, state: State<'_, AppState>) -> std::result::Result<Vec<DownloadRecord>, String> {
    let mut in_flight = vec![];
    {
        let mut library = state.library.lock().await;
        let mut queue = state.queue.lock().await;
        for id in &request.ids {
            match library.cancel(id) {
                CancelOutcome::Removed => { queue.items.retain(|queued| queued != id); }
                CancelOutcome::InFlight => in_flight.push(id.clone()),
                CancelOutcome::Unchanged => {}
            }
        }
    }
    for id in &in_flight {
        let mut queue = state.queue.lock().await;
        if let Some((current, token)) = queue.current.as_ref() {
            if current == id { token.cancel(); }
        }
    }
    save_library(&state).await;
    let _ = app.emit("library-changed", ());
    Ok(state.library.lock().await.records.clone())
}

/// Re-queues failed and cancelled downloads from the beginning.
#[tauri::command]
async fn retry_downloads(request: RemoveRequest, app: AppHandle, state: State<'_, AppState>) -> std::result::Result<Vec<DownloadRecord>, String> {
    {
        let mut library = state.library.lock().await;
        let requeued = library.retry(&request.ids);
        if !requeued.is_empty() {
            let mut queue = state.queue.lock().await;
            for id in &requeued { queue.items.push_back(id.clone()); }
            start_queue(&app, &mut queue);
        }
    }
    mark_dirty(&app);
    let _ = app.emit("library-changed", ());
    Ok(state.library.lock().await.records.clone())
}

/// Pauses the queue: no further files start until it is resumed, while the one
/// that is downloading finishes. A restart resumes where it left off.
#[tauri::command]
async fn pause_queue(state: State<'_, AppState>) -> std::result::Result<bool, String> {
    state.queue.lock().await.paused = true;
    Ok(true)
}

#[tauri::command]
async fn resume_queue(app: AppHandle, state: State<'_, AppState>) -> std::result::Result<bool, String> {
    {
        let mut queue = state.queue.lock().await;
        if !queue.paused { return Ok(false); }
        queue.paused = false;
        start_queue(&app, &mut queue);
    }
    let _ = app.emit("library-changed", ());
    Ok(false)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct QueueSnapshot {
    paused: bool,
}

#[tauri::command]
async fn get_queue_state(state: State<'_, AppState>) -> std::result::Result<QueueSnapshot, String> {
    Ok(QueueSnapshot { paused: state.queue.lock().await.paused })
}

// --- Opening downloads in the system file manager and default apps ----------

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RecordRequest {
    record_id: String,
}

/// Where a library record was (or will be) written, derived from the download
/// root — the webview never gets to pick a path for us to open.
async fn record_output_path(state: &AppState, record_id: &str) -> std::result::Result<PathBuf, String> {
    let record = state.library.lock().await.records.iter().find(|record| record.id == record_id).cloned()
        .ok_or_else(|| "this file is no longer in the library".to_string())?;
    let root = state.settings.lock().await.download_root();
    output_path(&root, &record.archive_name, &record.path).map_err(|e| e.to_string())
}

/// Hands a path to the OS: folders open in the file manager, files open with
/// their default application, and `reveal` asks the file manager to show the
/// item in its folder with it selected where the platform allows that.
fn system_open(path: &Path, reveal: bool) -> std::result::Result<(), String> {
    #[allow(unused_mut)]
    let mut command = {
        #[cfg(target_os = "windows")]
        {
            // `explorer <folder>` opens a window on that folder; `/select,` reveals a file.
            let mut command = std::process::Command::new("explorer");
            if reveal { command.arg(format!("/select,{}", path.display())); } else { command.arg(path); }
            command
        }
        #[cfg(target_os = "macos")]
        {
            let mut command = std::process::Command::new("open");
            if reveal { command.arg("-R"); }
            command.arg(path);
            command
        }
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            // Desktop Linux has no portable "select this file"; revealing opens the folder.
            let mut command = std::process::Command::new("xdg-open");
            command.arg(if reveal { path.parent().unwrap_or(path) } else { path });
            command
        }
    };
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW, same as the 7-Zip spawn
    }
    command.spawn().map(|_| ()).map_err(|error| format!("could not open '{}' with the system handler: {error}", path.display()))
}

fn open_folder(folder: &Path) -> std::result::Result<(), String> {
    if !folder.is_dir() {
        return Err(format!("'{}' does not exist on disk yet — download something into it first", folder.display()));
    }
    system_open(folder, false)
}

/// Opens a downloaded file with the application the system associates with it.
#[tauri::command]
async fn open_library_file(request: RecordRequest, state: State<'_, AppState>) -> std::result::Result<(), String> {
    let path = record_output_path(&state, &request.record_id).await?;
    if !path.is_file() {
        return Err(format!("'{}' is not on disk — it may have been moved, renamed, or never downloaded", path.display()));
    }
    system_open(&path, false)
}

/// Reveals a downloaded file in its folder, with the file selected.
#[tauri::command]
async fn reveal_library_file(request: RecordRequest, state: State<'_, AppState>) -> std::result::Result<(), String> {
    let path = record_output_path(&state, &request.record_id).await?;
    if !path.exists() {
        return Err(format!("'{}' is not on disk — it may have been moved, renamed, or never downloaded", path.display()));
    }
    system_open(&path, true)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct FolderRequest {
    group: String,
    path: String,
}

/// Opens a library folder — the archive's own folder when `path` is empty — in
/// the system file manager.
#[tauri::command]
async fn open_library_folder(request: FolderRequest, state: State<'_, AppState>) -> std::result::Result<(), String> {
    let root = state.settings.lock().await.download_root();
    let folder = output_path(&root, &request.group, &request.path).map_err(|e| e.to_string())?;
    open_folder(&folder)
}

/// Opens the download root itself in the system file manager.
#[tauri::command]
async fn open_downloads_folder(state: State<'_, AppState>) -> std::result::Result<(), String> {
    let root = state.settings.lock().await.download_root();
    open_folder(&root)
}

/// Native folder picker for the download location; `None` when cancelled.
#[tauri::command]
async fn select_download_folder() -> std::result::Result<Option<String>, String> {
    tokio::task::spawn_blocking(|| rfd::FileDialog::new().pick_folder())
        .await.map_err(|e| e.to_string())
        .map(|choice| choice.map(|path| path.to_string_lossy().to_string()))
}

// --- UI-only preferences ----------------------------------------------------

#[tauri::command]
async fn get_ui_state(state: State<'_, AppState>) -> std::result::Result<state::UiState, String> {
    Ok(state.ui.lock().await.clone())
}

#[tauri::command]
async fn save_ui_state(ui: state::UiState, state: State<'_, AppState>) -> std::result::Result<(), String> {
    *state.ui.lock().await = ui;
    write_ui_state(&state).await;
    Ok(())
}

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
async fn session_for(state: &AppState, archive_id: &str) -> arkhive_core::Result<ArchiveSession> {
    if let Some(session) = state.archives.read().await.get(archive_id) { return Ok(session.clone()); }
    let saved = state.library.lock().await.sources.get(archive_id).cloned()
        .ok_or_else(|| ArkError::msg("archive session expired"))?;
    let source = saved.source().ok_or_else(|| ArkError::msg("this link used custom headers or a proxy, which are not saved; import it again, then re-queue the file"))?;
    let settings = state.settings.lock().await.clone();
    let source = source.with_options(settings.net_options());
    let mut session = build_index_cached(&source, None, index_cache(&settings).as_ref()).await?;
    session.info.id = archive_id.to_string();
    state.archives.write().await.insert(archive_id.to_string(), session.clone());
    Ok(session)
}

async fn download(app: &AppHandle, state: &AppState, extractor: &mut Extractor, record: &DownloadRecord, token: &CancellationToken) -> arkhive_core::Result<()> {
    let session = session_for(state, &record.archive_id).await?;
    let entry = session.info.entries.iter().find(|entry| entry.path == record.path)
        .ok_or_else(|| ArkError::msg("this file is no longer in the archive"))?;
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
    extractor.extract(&session, &source, entry, &options, Some(token), progress).await.map(|_| ())
}

async fn process_queue(app: AppHandle) {
    let mut extractor = Extractor::default();
    loop {
        let state = app.state::<AppState>();
        let id = {
            let mut queue = state.queue.lock().await;
            if queue.paused { queue.running = false; return; }
            match queue.items.pop_front() {
                Some(id) => id,
                None => { queue.running = false; return; }
            }
        };
        let record = state.library.lock().await.records.iter().find(|record| record.id == id).cloned();
        let Some(record) = record else { continue; };
        update_record(&app, &state, &id, |record| { record.status = "downloading".into(); record.error = None; }).await;
        let token = CancellationToken::new();
        state.queue.lock().await.current = Some((id.clone(), token.clone()));
        let outcome = download(&app, &state, &mut extractor, &record, &token).await;
        {
            let mut queue = state.queue.lock().await;
            if queue.current.as_ref().is_some_and(|(current, _)| current == &id) { queue.current = None; }
        }
        // A command may have rewritten the record while the download ran, so no
        // outcome below may clobber a decision that was already made.
        match outcome {
            Ok(()) => update_record(&app, &state, &id, |r| if r.status == "downloading" { r.status = "complete".into(); r.downloaded = r.size; }).await,
            Err(error) if error.is_cancelled() => {
                update_record(&app, &state, &id, |r| if r.status == "downloading" { r.status = "cancelled".into(); r.downloaded = 0; }).await;
            }
            Err(error) if error.is_retryable() => {
                let restart = {
                    let library = state.library.lock().await;
                    match library.records.iter().find(|r| r.id == id) {
                        Some(record) if record.status == "downloading" => record.attempts < MAX_AUTO_RESTARTS - 1,
                        _ => false,
                    }
                };
                if restart {
                    // A restart begins from byte zero, so clear the stale partials first.
                    let settings = state.settings.lock().await.clone();
                    for partial in stale_partials(&settings.download_root(), &record.archive_name, &record.path) {
                        let _ = tokio::fs::remove_file(partial).await;
                    }
                    update_record(&app, &state, &id, |r| if r.status == "downloading" { r.status = "queued".into(); r.downloaded = 0; r.attempts += 1; }).await;
                    state.queue.lock().await.items.push_back(id.clone());
                } else {
                    update_record(&app, &state, &id, |r| if r.status == "downloading" { r.status = "failed".into(); r.attempts = MAX_AUTO_RESTARTS; r.error = Some(format!("failed after {MAX_AUTO_RESTARTS} attempts: {error}")); }).await;
                }
            }
            Err(error) => update_record(&app, &state, &id, |r| if r.status == "downloading" { r.status = "failed".into(); r.error = Some(error.to_string()); }).await,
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
        .invoke_handler(tauri::generate_handler![
            import_archive, select_local_archive, import_local_archive,
            get_settings, save_settings, clear_library,
            queue_downloads, get_library,
            reopen_archive, remove_library_records,
            cancel_downloads, retry_downloads,
            pause_queue, resume_queue, get_queue_state,
            open_library_file, reveal_library_file, open_library_folder, open_downloads_folder,
            select_download_folder,
            get_ui_state, save_ui_state
        ])
        .build(tauri::generate_context!())
        .expect("error while running ArkHive")
        .run(|app, event| {
            if let tauri::RunEvent::Exit = event {
                tauri::async_runtime::block_on(save_library(&app.state::<AppState>()));
            }
        });
}
