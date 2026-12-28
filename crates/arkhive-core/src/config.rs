//! Settings and crash-safe JSON files.

use std::{
    io::Write,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{de::DeserializeOwned, Deserialize, Serialize};

use crate::{error::{ArkError, Result}, http_range::NetOptions};

#[derive(Clone, Serialize, Deserialize, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ProxySpec {
    pub id: String,
    pub url: String,
    pub enabled: bool,
}

/// Missing fields take their defaults and unknown ones are ignored, so old and new files both load.
#[derive(Clone, Serialize, Deserialize, Debug, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct Settings {
    pub schema_version: u32,
    pub chunk_mib: u32,
    pub speed_limit_mbps: u32,
    pub theme: String,
    pub proxies: Vec<ProxySpec>,
    pub persist_library: bool,
    /// `None` means the user's Downloads folder.
    pub download_root: Option<PathBuf>,
    pub user_agent: String,
    pub timeout_secs: u64,
    pub max_concurrent_ranges: usize,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            schema_version: 1, chunk_mib: 4, speed_limit_mbps: 0, theme: "dark".into(), proxies: vec![],
            persist_library: true, download_root: None, user_agent: String::new(), timeout_secs: 90, max_concurrent_ranges: 8,
        }
    }
}

impl Settings {
    pub fn validate(&self) -> Result<()> {
        if !(1..=64).contains(&self.chunk_mib) { return Err(ArkError::msg("chunk size must be between 1 and 64 MiB")); }
        if !(1..=32).contains(&self.max_concurrent_ranges) { return Err(ArkError::msg("concurrent ranges must be between 1 and 32")); }
        if self.timeout_secs == 0 { return Err(ArkError::msg("timeout must be at least 1 second")); }
        for proxy in &self.proxies {
            if proxy.enabled && !["http://", "https://", "socks5://"].iter().any(|p| proxy.url.starts_with(p)) {
                return Err(ArkError::msg(format!("proxy '{}' must begin with http://, https://, or socks5://", proxy.url)));
            }
        }
        Ok(())
    }

    pub fn net_options(&self) -> NetOptions {
        NetOptions { user_agent: self.user_agent.clone(), timeout_secs: self.timeout_secs, connections: self.max_concurrent_ranges }
    }

    pub fn download_root(&self) -> PathBuf {
        self.download_root.clone().unwrap_or_else(|| {
            dirs_next::home_dir().unwrap_or_else(|| PathBuf::from(".")).join("Downloads")
        })
    }
}

/// Writes through a temporary sibling and a rename, so readers never see half a file.
pub fn atomic_write(path: &Path, data: &[u8]) -> std::io::Result<()> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    if let Some(parent) = path.parent() { std::fs::create_dir_all(parent)?; }
    let tmp = path.with_extension(format!("{}-{}.tmp", std::process::id(), COUNTER.fetch_add(1, Ordering::Relaxed)));
    let result = (|| {
        let mut options = std::fs::File::options();
        options.write(true).create_new(true);
        // These files hold download URLs, which can carry access tokens.
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options.open(&tmp)?;
        file.write_all(data)?;
        file.sync_all()?;
        std::fs::rename(&tmp, path)
    })();
    if result.is_err() { let _ = std::fs::remove_file(&tmp); }
    result
}

pub fn save_json<T: Serialize>(path: &Path, value: &T) -> std::io::Result<()> {
    atomic_write(path, &serde_json::to_vec_pretty(value)?)
}

/// Loads a JSON file. A damaged file is renamed aside and defaults are returned; this never fails.
pub fn load_json<T: DeserializeOwned + Default>(path: &Path) -> T {
    let Ok(raw) = std::fs::read(path) else { return T::default(); };
    match serde_json::from_slice(&raw) {
        Ok(value) => value,
        Err(error) => {
            let stamp = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
            let mut backup = path.as_os_str().to_owned();
            backup.push(format!(".corrupt-{stamp}"));
            eprintln!("arkhive: {} is damaged ({error}); keeping a copy and starting fresh", path.display());
            let _ = std::fs::rename(path, backup);
            T::default()
        }
    }
}
