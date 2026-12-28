//! Indexing progress, reported through a callback so the core stays UI-agnostic.

use std::{sync::{atomic::{AtomicU64, Ordering}, Arc}, time::Instant};

use serde::Serialize;

use crate::index::ArchiveEntry;

const INDEX_EMIT_INTERVAL_MS: u64 = 110;

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IndexProgressEvent {
    pub request_id: String,
    pub phase: String,
    pub name: Option<String>,
    pub format: Option<String>,
    pub version: Option<String>,
    pub total_size: u64,
    pub bytes_used: u64,
    pub progress: Option<f64>,
    pub entries_found: u64,
    pub new_entries: Vec<ArchiveEntry>,
    pub warning: Option<String>,
}

pub type ProgressSink = Arc<dyn Fn(IndexProgressEvent) + Send + Sync>;

#[derive(Clone)]
pub struct IndexTracker {
    request_id: String,
    sink: ProgressSink,
    bytes_used: Arc<AtomicU64>,
    total_size: Arc<AtomicU64>,
    entries_found: Arc<AtomicU64>,
    last_emit_ms: Arc<AtomicU64>,
    started: Instant,
}

impl IndexTracker {
    pub fn new(request_id: String, sink: ProgressSink) -> Self {
        Self {
            request_id,
            sink,
            bytes_used: Arc::default(),
            total_size: Arc::default(),
            entries_found: Arc::default(),
            last_emit_ms: Arc::default(),
            started: Instant::now(),
        }
    }

    pub fn bytes_used(&self) -> u64 {
        self.bytes_used.load(Ordering::Relaxed)
    }

    pub fn add_bytes(&self, n: u64) {
        self.bytes_used.fetch_add(n, Ordering::Relaxed);
    }

    pub fn set_total_size(&self, size: u64) {
        self.total_size.store(size, Ordering::Relaxed);
    }

    pub fn add_entries(&self, count: u64) -> u64 {
        self.entries_found.fetch_add(count, Ordering::Relaxed) + count
    }

    pub fn should_emit_now(&self) -> bool {
        let now = self.started.elapsed().as_millis() as u64;
        let last = self.last_emit_ms.load(Ordering::Relaxed);
        if now.saturating_sub(last) >= INDEX_EMIT_INTERVAL_MS {
            self.last_emit_ms.store(now, Ordering::Relaxed);
            true
        } else {
            false
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn emit(&self, phase: &str, name: Option<String>, format: Option<String>, version: Option<String>, progress: Option<f64>, new_entries: Vec<ArchiveEntry>, warning: Option<String>) {
        let now = self.started.elapsed().as_millis() as u64;
        self.last_emit_ms.store(now, Ordering::Relaxed);
        (self.sink)(IndexProgressEvent {
            request_id: self.request_id.clone(),
            phase: phase.to_string(),
            name,
            format,
            version,
            total_size: self.total_size.load(Ordering::Relaxed),
            bytes_used: self.bytes_used(),
            progress,
            entries_found: self.entries_found.load(Ordering::Relaxed),
            new_entries,
            warning,
        });
    }

    pub fn emit_throttled_bytes(&self, phase: &str, progress: Option<f64>) {
        if self.should_emit_now() {
            self.emit(phase, None, None, None, progress, vec![], None);
        }
    }
}
