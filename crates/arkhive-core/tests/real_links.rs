//! Real hosts, run nightly: `cargo test -p arkhive-core --test real_links -- --ignored`.
//! Point a test elsewhere with ARKHIVE_REAL_ZIP or ARKHIVE_REAL_7Z when a host rots
//! (the replacement must contain the same entry).

mod support;

use arkhive_core::build_index;
use support::*;

struct Pinned {
    env: &'static str,
    url: &'static str,
    files: usize,
    entry: &'static str,
    crc32: u32,
}

async fn check(pinned: Pinned) {
    let url = std::env::var(pinned.env).unwrap_or_else(|_| pinned.url.to_string());
    let target = source(&url);
    target.probe(None).await.expect("verify");
    let session = build_index(&target, None).await.expect("index");
    assert_eq!(session.info.entries.iter().filter(|e| e.kind == "file").count(), pinned.files);
    let data = extract(&session, pinned.entry, &TempDir::new()).await.expect("extract");
    assert_eq!(crc(&data), pinned.crc32, "content of {}", pinned.entry);
}

#[tokio::test]
#[ignore]
async fn github_release_zip() {
    check(Pinned {
        env: "ARKHIVE_REAL_ZIP",
        url: "https://github.com/BurntSushi/ripgrep/releases/download/14.1.1/ripgrep-14.1.1-x86_64-pc-windows-msvc.zip",
        files: 13,
        entry: "ripgrep-14.1.1-x86_64-pc-windows-msvc/README.md",
        crc32: 0xb231b9fc,
    }).await;
}

#[tokio::test]
#[ignore]
async fn github_release_7z() {
    check(Pinned {
        env: "ARKHIVE_REAL_7Z",
        url: "https://github.com/ip7z/7zip/releases/download/26.06/7z2606-extra.7z",
        files: 23,
        entry: "License.txt",
        crc32: 0x32092320,
    }).await;
}
