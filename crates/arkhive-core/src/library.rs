//! The download library and what is needed to resume its queue after a restart.

use std::{collections::{HashMap, HashSet}, path::PathBuf};

use serde::{Deserialize, Serialize};

use crate::{http_range::{ArchiveSource, HttpSource}, index::ArchiveSession};

#[derive(Clone, Serialize, Deserialize, Debug, PartialEq, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct DownloadRecord {
    pub id: String,
    pub archive_id: String,
    pub archive_name: String,
    pub format: String,
    pub path: String,
    pub size: u64,
    pub downloaded: u64,
    pub status: String,
    pub error: Option<String>,
}

/// Where an archive came from. Request headers and proxy credentials are deliberately not stored.
#[derive(Clone, Serialize, Deserialize, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SavedSource {
    pub local: bool,
    pub location: String,
    pub needs_headers: bool,
}

impl SavedSource {
    pub fn of(session: &ArchiveSession) -> Self {
        match &session.source {
            ArchiveSource::Local(path) => Self { local: true, location: path.to_string_lossy().into(), needs_headers: false },
            ArchiveSource::Http(http) => Self { local: false, location: http.url.clone(), needs_headers: !http.headers.is_empty() || http.proxy.is_some() },
        }
    }

    pub fn source(&self) -> Option<ArchiveSource> {
        if self.needs_headers { return None; }
        Some(if self.local {
            ArchiveSource::Local(PathBuf::from(&self.location))
        } else {
            ArchiveSource::Http(HttpSource::new(self.location.clone(), vec![], None))
        })
    }
}

#[derive(Clone, Serialize, Deserialize, Debug, PartialEq, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct Library {
    pub schema_version: u32,
    pub records: Vec<DownloadRecord>,
    pub sources: HashMap<String, SavedSource>,
}

impl Library {
    /// Interrupted downloads go back to the queue; returns the queued ids in order.
    pub fn resume(&mut self) -> Vec<String> {
        for record in &mut self.records {
            if record.status == "downloading" {
                record.status = "queued".into();
                record.downloaded = 0;
            }
        }
        self.records.iter().filter(|r| r.status == "queued").map(|r| r.id.clone()).collect()
    }

    /// Forgets sources that no record refers to any more.
    pub fn prune(&mut self) {
        let used: HashSet<&str> = self.records.iter().map(|r| r.archive_id.as_str()).collect();
        self.sources.retain(|id, _| used.contains(id.as_str()));
    }
}
