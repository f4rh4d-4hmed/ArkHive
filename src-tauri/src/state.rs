//! Application state and its persistence.

use std::{
    collections::{HashMap, VecDeque},
    path::PathBuf,
    sync::{atomic::{AtomicBool, AtomicUsize, Ordering}},
    time::Duration,
};

use arkhive_core::{cache::IndexCache, config::{load_json, save_json, Settings}, extract::WORK_DIR, library::Library, ArchiveSession, CancellationToken};
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Manager};
use tokio::sync::{Mutex, RwLock};

/// UI-only preferences the app should remember between launches: which library
/// folders the user expanded. Folders start collapsed; these keys opt them in.
#[derive(Clone, Serialize, Deserialize, Debug, PartialEq, Default)]
#[serde(rename_all = "camelCase", default)]
pub(crate) struct UiState {
    pub library_expanded: Vec<String>,
}

#[derive(Default)]
pub(crate) struct QueueState {
    pub(crate) items: VecDeque<String>,
    pub(crate) running: bool,
    /// While paused, no further files start; the one that is downloading finishes.
    pub(crate) paused: bool,
    /// The one download currently running (the queue is sequential) and its cancel token.
    pub(crate) current: Option<(String, CancellationToken)>,
}

pub(crate) struct AppState {
    pub(crate) archives: RwLock<HashMap<String, ArchiveSession>>,
    pub(crate) library: Mutex<Library>,
    pub(crate) queue: Mutex<QueueState>,
    pub(crate) settings: Mutex<Settings>,
    pub(crate) ui: Mutex<UiState>,
    pub(crate) proxy_turn: AtomicUsize,
    save_pending: AtomicBool,
}

pub(crate) fn config_dir() -> Option<PathBuf> {
    dirs_next::config_dir().map(|dir| dir.join("ArkHive"))
}

pub(crate) fn index_cache(settings: &Settings) -> Option<IndexCache> {
    if !settings.persist_library { return None; }
    dirs_next::cache_dir().map(|dir| IndexCache::new(dir.join("ArkHive").join("index")))
}

impl AppState {
    pub(crate) fn load() -> Self {
        let dir = config_dir();
        let settings: Settings = dir.as_ref().map(|d| load_json(&d.join("settings.json"))).unwrap_or_default();
        // A previous run may have died mid-download; its UUID-named work files are
        // unreachable now, so clear the work directory before the queue resumes.
        // Only the currently configured download root is swept — fragments left under
        // an abandoned location are harmless but stay until the user removes them.
        let work = settings.download_root().join(WORK_DIR);
        if work.is_dir() {
            if let Err(error) = std::fs::remove_dir_all(&work) {
                eprintln!("arkhive: could not clean {}: {error}", work.display());
            }
        }
        let mut library: Library = match &dir {
            Some(dir) if settings.persist_library => load_json(&dir.join("library.json")),
            _ => Library::default(),
        };
        let ui: UiState = match &dir {
            Some(dir) if settings.persist_library => load_json(&dir.join("ui.json")),
            _ => UiState::default(),
        };
        let queued = library.resume();
        Self {
            archives: RwLock::default(),
            library: Mutex::new(library),
            queue: Mutex::new(QueueState { items: queued.into(), running: false }),
            settings: Mutex::new(settings),
            ui: Mutex::new(ui),
            proxy_turn: AtomicUsize::new(0),
            save_pending: AtomicBool::new(false),
        }
    }
}

/// Writes the library (or removes it when the user has turned persistence off).
fn write_library(library: &mut Library, persist: bool) {
    let Some(path) = config_dir().map(|d| d.join("library.json")) else { return };
    let result = if persist {
        library.schema_version = 1;
        library.prune();
        save_json(&path, library)
    } else {
        match std::fs::remove_file(&path) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        }
    };
    if let Err(error) = result {
        eprintln!("arkhive: could not save the library: {error}");
    }
}

pub(crate) async fn save_library(state: &AppState) {
    let persist = state.settings.lock().await.persist_library;
    // The lock is held while writing, so an older snapshot can never overwrite a newer one.
    write_library(&mut *state.library.lock().await, persist);
}

/// Writes (or, with persistence off, removes) the UI-only preferences file.
pub(crate) async fn write_ui_state(state: &AppState) {
    let persist = state.settings.lock().await.persist_library;
    let Some(path) = config_dir().map(|dir| dir.join("ui.json")) else { return };
    let result = if persist {
        let ui = state.ui.lock().await.clone();
        save_json(&path, &ui)
    } else {
        match std::fs::remove_file(&path) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        }
    };
    if let Err(error) = result {
        eprintln!("arkhive: could not save the UI state: {error}");
    }
}

/// Saves at most once per 500 ms, however many changes arrive.
pub(crate) fn mark_dirty(app: &AppHandle) {
    if app.state::<AppState>().save_pending.swap(true, Ordering::SeqCst) { return; }
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(Duration::from_millis(500)).await;
        let state = app.state::<AppState>();
        state.save_pending.store(false, Ordering::SeqCst);
        save_library(&state).await;
    });
}
