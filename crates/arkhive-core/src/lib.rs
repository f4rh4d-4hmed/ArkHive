//! ArkHive core: browse and selectively extract remote archives over HTTP Range requests.
//! Nothing in this crate depends on Tauri; the desktop app and the CLI are both thin shells over it.

pub mod bytes;
pub mod cancel;
pub mod cache;
pub mod config;
pub mod error;
pub mod extract;
pub mod http_range;
pub mod import;
pub mod index;
pub mod library;
pub mod naming;
pub mod progress;
pub mod rar5;
pub mod sevenz;
pub mod tools;
pub mod zip;

pub use cancel::CancellationToken;
pub use error::{ArkError, Result};
pub use http_range::{ArchiveSource, HttpSource, NetOptions};
pub use index::{build_index, build_index_cached, ArchiveEntry, ArchiveInfo, ArchiveSession};
