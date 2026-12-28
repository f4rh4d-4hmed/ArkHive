//! Locating and running the bundled 7-Zip sidecar (used for 7z and compressed RAR5).

use std::{path::{Path, PathBuf}, process::Stdio, sync::OnceLock};

use crate::error::{ArkError, Result};

/// The sidecar has its own name so a Linux package never collides with the system's `7zz`.
pub const SIDECAR: &str = "arkhive-7zz";

pub fn find_7zz() -> Result<PathBuf> {
    static FOUND: OnceLock<Option<(PathBuf, &'static str)>> = OnceLock::new();
    FOUND
        .get_or_init(|| {
            let found = locate();
            if let Some((path, step)) = &found {
                if cfg!(debug_assertions) || *step != "next to the executable" {
                    eprintln!("arkhive: using 7-Zip {} ({step})", path.display());
                }
            }
            found
        })
        .as_ref()
        .map(|(path, _)| path.clone())
        .ok_or_else(|| ArkError::msg("the bundled 7-Zip tool is missing; reinstall ArkHive (developers: run `npm run sidecars`)"))
}

fn locate() -> Option<(PathBuf, &'static str)> {
    let exe = std::env::consts::EXE_SUFFIX;
    if let Some(path) = std::env::var_os("ARKHIVE_7ZZ").map(PathBuf::from).filter(|p| p.is_file()) {
        return Some((path, "ARKHIVE_7ZZ"));
    }
    if let Some(path) = std::env::current_exe().ok().and_then(|e| e.parent().map(|d| d.join(format!("{SIDECAR}{exe}")))).filter(|p| p.is_file()) {
        return Some((path, "next to the executable"));
    }
    // Development-only fallbacks: release builds must use the sidecar that was shipped with them.
    if cfg!(debug_assertions) {
        let dev = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../src-tauri/binaries").join(format!("{SIDECAR}-{}{exe}", env!("ARKHIVE_TARGET")));
        if dev.is_file() {
            return Some((dev, "development binaries folder"));
        }
        for dir in std::env::var_os("PATH").iter().flat_map(std::env::split_paths) {
            let path = dir.join(format!("7zz{exe}"));
            if path.is_file() {
                return Some((path, "WARNING: found on PATH, development builds only"));
            }
        }
    }
    None
}

/// A 7-Zip command with no shell, no password prompt and no console window.
pub fn command_7zz() -> Result<tokio::process::Command> {
    let mut command = tokio::process::Command::new(find_7zz()?);
    command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    Ok(command)
}
