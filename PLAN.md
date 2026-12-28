# ArkHive — Implementation Plan

**Version:** 1.0 · **Date:** 2026-12-28 · **Scope:** the five agreed features only
**Order:** CLI/core-split first (confirmed) · **Format:** task-level spec with snippets and per-task estimates

This document covers, in order:

1. **Phase 1 — Workspace split + CLI** (foundation, unlocks testing)
2. **Phase 2 — Offline test harness + nightly real-link CI**
3. **Phase 3 — Persistence (config + index cache)**
4. **Phase 4 — Sidecar binaries (unrar / 7zz bundled, no PATH dependency)**
5. **Phase 5 — 7z read-only support**

Out of scope (tracked separately): LICENSE, CSP hardening, release workflow, README rewrite.

### Where the implementation differs from the text below

- **One sidecar.** 7-Zip handles RAR5 as well as 7z on every platform, so no unrar is shipped. It is named `arkhive-7zz` so a Linux package cannot collide with the system's `7zz`.
- **Fetch script** is `scripts/fetch-sidecars.mjs` (Node is already required), run by Tauri's before-dev and before-build hooks.
- **7z block ranges** come from `7zz l -slt` packed sizes, checked to add up exactly to the header position. Only a minimal encoded-header reader is written in Rust.
- **CLI** is `arkhive-cli`, because the desktop binary is already called `arkhive`.
- **Settings** stay in the existing `ArkHive/settings.json`; the download folder stays `~/Downloads`; concurrent ranges default to 8 (the previous behaviour).
- **Custom headers and proxies are never saved**, so queued files from such links need a re-import after a restart.
- A cached re-open still shows the progress card briefly while the probe runs. Open archive tabs are not restored.
- The real-link suite covers ZIP and 7z, not RAR5.

---

## 0. How to use this plan

- Every task has **Where** (files), **How** (approach + snippet where it matters), **Done when** (acceptance criteria), and **Est** (rough solo-dev estimate).
- Tick progress in the tracker below; committed to the repo, the file doubles as a tracking doc.
- Estimates assume a solo developer already familiar with the codebase. Rollups per phase are at the end of each phase section.
- Dependency graph — Phase 3 can run in parallel with Phase 2 if you want:

```mermaid
flowchart LR
    P1["P1 Workspace split + CLI"] --> P2["P2 Test harness + nightly CI"]
    P1 --> P3["P3 Persistence"]
    P1 --> P4["P4 Sidecar binaries"]
    P2 --> P5["P5 7z support"]
    P4 --> P5
```

**Total estimate: 17–22 solo dev-days (~3–4 weeks part-time).**

### Progress tracker

**Phase 1**
- [x] 1.1 Workspace skeleton (0.5 d)
- [x] 1.2 Split `lib.rs` into core modules (1.5–2 d)
- [x] 1.3 CLI binary (1–1.5 d)
- [ ] 1.4 CI wiring (0.5 d): written, not yet run on GitHub

**Phase 2**
- [x] 2.1 Range test server (1–1.5 d)
- [x] 2.2 Offline regression suite + fixtures (1.5–2 d)
- [x] 2.3 Real-link ignored tests (0.5–1 d)
- [ ] 2.4 Nightly workflow (0.5 d): written, not yet run on GitHub

**Phase 3**
- [x] 3.1 Config module (0.5 d)
- [x] 3.2 Atomic writes + debounce (0.5 d)
- [x] 3.3 Index cache with validators (1 d)
- [x] 3.4 Wire persistence into app (0.5–1 d)
- [x] 3.5 Persistence tests (0.5 d)

**Phase 4**
- [x] 4.1 Matrix decision + lock file (0.5 d)
- [x] 4.2 Fetch script (0.5–1 d)
- [x] 4.3 externalBin + runtime resolution (0.5 d)
- [ ] 4.4 CI integration (0.5 d): written, not yet run on GitHub
- [ ] 4.5 Manual verification pass (0.5 d): Linux .deb only; Windows and macOS still to do

**Phase 5**
- [x] 5.1 7z header reader (1.5–2 d)
- [x] 5.2 Sparse mirror + block ranges (1 d)
- [x] 5.3 Extraction via 7zz (1–1.5 d)
- [x] 5.4 Fixtures + tests (0.5–1 d)
- [x] 5.5 UI wiring (0.5 d)

---

## Phase 1 — Workspace split + CLI (3.5–4.5 days)

**Goal:** extract everything that is not Tauri into a dependency-free `arkhive-core` crate, and add an `arkhive-cli` binary that calls the same public API. Every later phase tests through this CLI, so it goes first.

### 1.1 Create the Cargo workspace skeleton — Est: 0.5 d

**Where:** new root `Cargo.toml`, new `crates/arkhive-core/`, new `crates/arkhive-cli/`; `src-tauri/` unchanged except joining the workspace.

**How:**

```toml
# Cargo.toml (repo root, new file)
[workspace]
resolver = "2"
members = ["crates/arkhive-core", "crates/arkhive-cli", "src-tauri"]

[workspace.dependencies]
serde = { version = "1", features = ["derive"] }
serde_json = "1"
```

- `crates/arkhive-core` must compile with **no Tauri types anywhere** — it is pure Rust + std + serde.
- `crates/arkhive-cli` depends only on `arkhive-core`.
- `src-tauri/Cargo.toml` gains `arkhive-core = { path = "../crates/arkhive-core" }`.
- Check that `src-tauri/Cargo.toml` does not define its own `[workspace]` table (it does not today).

**Done when:** `cargo test --workspace` passes from the repo root, and the existing `npm.cmd run dev` flow is untouched.

### 1.2 Split `lib.rs` (79 KB) into core modules — Est: 1.5–2 d

**Where:** `src-tauri/src/lib.rs` → `crates/arkhive-core/src/{http_range,zip,rar5,index,error}.rs`; tests from `src-tauri/src/regression_tests.rs` move with their modules.

**How — mechanical, one module per commit, in this order:**

1. `error.rs` first (error taxonomy: `RangeUnsupported`, `RangeIgnored`, `IndexFailed`, `ExtractFailed { entry, reason }`, `NetworkError`, ...). Everything else returns `Result<_, ArkError>`.
2. `http_range.rs` — the `bytes=0-0` verification probe, `Content-Range` parsing, 206/416 handling, the random-access reader trait.
3. `zip.rs` — central-directory indexing, ZIP64, stored/deflate extraction, CRC32.
4. `rar5.rs` — header-block indexing, fragment construction, unrar invocation.
5. `index.rs` — `ArchiveIndex`, tree model, entry metadata (shared by zip/rar5 now, 7z later).

Keep `src-tauri/src/lib.rs` as a thin shell: command handlers + Tauri state only, with `pub use arkhive_core::*;` at the top so `app.js` needs **zero changes** — the invoked command names and payloads stay identical.

**Done when:**

- `grep -r "tauri::" crates/arkhive-core/src` returns nothing.
- `src-tauri/src/lib.rs` is under ~300 lines (commands + state only).
- All existing tests pass after each individual move (run them between commits).

### 1.3 CLI binary — Est: 1–1.5 d

**Where:** `crates/arkhive-cli/src/main.rs` (+ `src/cmd.rs`).

**How:** hand-rolled subcommand parser (matches your no-dependency stance; clap is fine too if you prefer). Four subcommands, `--json` for machine output, documented exit codes for scripts and CI:

```rust
// crates/arkhive-cli/src/main.rs
fn main() { std::process::exit(run()); }

fn run() -> i32 {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("verify")  => cmd::verify(&args[1..]),   // arkhive verify <url>
        Some("list")    => cmd::list(&args[1..]),     // arkhive list <url> [--json]
        Some("index")   => cmd::index(&args[1..]),    // arkhive index <url> [--json] -o out.json
        Some("extract") => cmd::extract(&args[1..]),  // arkhive extract <url> --file <entry> [-o dir]
        Some(_h if _h == "--help" || _h == "-h") | None => { print_usage(); 0 }
        _ => { eprintln!("unknown subcommand"); print_usage(); 1 }
    }
}
```

| Exit code | Meaning |
|---|---|
| 0 | success |
| 1 | usage error |
| 2 | range verification failed (server has no Range support) |
| 3 | indexing failed |
| 4 | extraction failed (per-file error included in message/JSON) |
| 5 | network error |

Global flags: `--timeout <secs>`, `--output-dir <dir>`, `--user-agent <ua>`.

**Done when:** `verify`, `list`, `index`, `extract` all work against a real hosted archive URL (e.g. a `.zip` served by `raw.githubusercontent.com`) and against a local test server; `--json` output parses with `python -m json.tool`; exit codes behave as documented.

### 1.4 CI wiring for the workspace — Est: 0.5 d

**Where:** `.github/workflows/build.yml`.

**How:** change the test step from `cargo test --locked --manifest-path src-tauri/Cargo.toml` to `cargo test --workspace --locked`; point `swatinem/rust-cache` at `workspaces: "."`; add a step that uploads the built CLI binary per target alongside the app bundles.

**Done when:** CI on all 4 matrix legs runs workspace tests and publishes CLI artifacts.

**Phase 1 rollup: 3.5–4.5 days.**

---

## Phase 2 — Offline test harness + nightly real-link CI (3.5–5 days)

**Goal:** PR CI becomes fully deterministic (zero network), and real servers get exercised nightly with retry + reporting, so a flaky CDN never blocks a PR.

### 2.1 In-crate Range test server — Est: 1–1.5 d

**Where:** `crates/arkhive-core/tests/support/range_server.rs` (compiled only under `cfg(test)`).

**How:** a minimal HTTP/1.1 server on `std::net::TcpListener` (thread per connection, ~120 lines, no deps). Modes simulate the real-world server behaviors your reader must survive:

```rust
pub enum Mode {
    Strict206,                    // correct Range handling: 206 + Content-Range
    IgnoreRange,                  // returns 200 + full body (server ignores Range)
    WrongContentRange,            // 206 but Content-Range does not match request
    TruncateAfter(usize),         // closes mid-body after N bytes (disconnect test)
    Redirect(&'static str),       // 302 to another path; Range must be preserved
}
pub struct RangeServer { /* addr, JoinHandle, blob: Arc<Vec<u8>> */ }
impl RangeServer {
    pub fn start(blob: Arc<Vec<u8>>, mode: Mode) -> std::io::Result<Self> { /* bind 127.0.0.1:0 */ }
    pub fn url(&self, path: &str) -> String { format!("http://{}{}", self.addr, path) }
}
```

Handler contract: parse `Range: bytes=a-b` → 206 with `Content-Range: bytes a-b/total`; malformed or out-of-bounds → 416; no header → 200 full body. A `corrupt: Option<Range<u64>>` field lets a test flip bytes inside a served range — this is how you test the CRC-failure path without crafting broken archives.

**Done when:** the server passes a self-test suite (206, 416, Content-Range correctness, 200 fallback) run as an ordinary unit test.

### 2.2 Offline regression suite + fixtures — Est: 1.5–2 d

**Where:** `crates/arkhive-core/tests/{range,zip,rar5}_tests.rs`; `scripts/gen_fixtures.py`; `tests/fixtures/` with a `MANIFEST.md`.

**How:**

- Fixtures are small and checked in. `gen_fixtures.py` (dev-time tool, Python is fine) generates: tiny ZIP stored-only, ZIP deflate mix, forced-ZIP64 (`zipfile` with `force_zip64=True`), ZIP with unsupported method (bzip2) for the rejection path, and 7z variants for Phase 5 (`-mhc=on/off`, solid/non-solid via 7zz). RAR5 samples cannot be generated without WinRAR — check in two tiny hand-made RAR5 fixtures (stored entry, compressed entry) with origin documented in `MANIFEST.md` + SHA256 of every fixture.
- Test matrix: Range parse table (open/closed/suffix/multi ranges), 200-fallback behavior, 416 handling, `Content-Range` mismatch → `RangeIgnored`, mid-body disconnect + resume, ZIP central directory at unusual offsets, ZIP64 paths, unsupported-method per-file error, CRC failure via corrupting server, RAR5 index + fragment construction, error taxonomy mapping.

**Done when:** `cargo test --workspace` covers every rejection path the README promises ("clear per-file error rather than silently downloading the entire archive") and all pass offline.

### 2.3 Real-link integration tests (ignored by default) — Est: 0.5–1 d

**Where:** `crates/arkhive-core/tests/real_links.rs`, all marked `#[ignore]`.

**How:** pick 2–3 ultra-stable hosts and pin exact URLs + expected SHA256s in a `const` manifest, e.g. an archive served by `raw.githubusercontent.com` (sends ETag + Content-Length, honors Range) and one from `kernel.org` or `archive.org`. Each test asserts: `verify` passes → `index` matches a known entry count → `extract` of one entry matches its pinned SHA256. Read hosts from an env var (`ARKHIVE_REAL_HOSTS`) so you can point them elsewhere when a host rots.

**Done when:** `cargo test -p arkhive-core --test real_links -- --ignored` passes locally against the pinned URLs.

### 2.4 Nightly workflow — Est: 0.5 d

**Where:** `.github/workflows/nightly.yml` (new).

```yaml
name: Nightly real-link tests
on:
  schedule: [{ cron: "0 3 * * *" }]
  workflow_dispatch:

jobs:
  real-links:
    strategy:
      fail-fast: false
      matrix: { os: [ubuntu-24.04, windows-latest, macos-latest] }
    runs-on: ${{ matrix.os }}
    steps:
      - uses: actions/checkout@v7
      - uses: dtolnay/rust-toolchain@stable
      - uses: swatinem/rust-cache@v2
        with: { workspaces: "." }
      - run: npm ci && npx vite build
      - name: Run ignored (real-link) tests, retry once
        shell: bash
        run: |
          cargo test --workspace --locked -- --ignored && exit 0
          echo "::warning::retrying real-link tests after failure"
          sleep 30
          cargo test --workspace --locked -- --ignored
      - uses: actions/upload-artifact@v7
        if: always()
        with:
          name: nightly-logs-${{ matrix.os }}
          path: target/debug/deps/  # or capture stdout to a file and upload that
          if-no-files-found: ignore
```

**Done when:** a PR push triggers **no** network access in CI (verify in the Actions log), and a manual `workflow_dispatch` of nightly runs the real-link suite and reports green — or clearly names the flaky host in the warning.

**Phase 2 rollup: 3.5–5 days.**

---

## Phase 3 — Persistence: config + index cache (3–3.5 days)

**Goal:** library/queue/history survive restarts; a re-opened archive skips re-indexing when the remote file is unchanged. Two JSON files, no database, no new deps.

### 3.1 Config module — Est: 0.5 d

**Where:** `crates/arkhive-core/src/config.rs`; files live in the Tauri `app_config_dir` (`%APPDATA%` / `~/.config` / `~/Library/Application Support`, under `com.arkhive.desktop`).

**How:** two files, both versioned and load-tolerant:

```rust
#[derive(Serialize, Deserialize)]
pub struct Config {
    pub schema_version: u32,          // 1
    pub download_root: PathBuf,       // default: ~/Downloads/ArkHive
    pub user_agent: String,
    pub timeout_secs: u64,
    pub max_concurrent_ranges: usize, // default 4
    pub persist_library: bool,        // default true — flips the old session-only behavior
}
```

- On parse failure: rename the broken file to `<name>.corrupt-<timestamp>`, log, start fresh. Never crash the app over a bad config.
- Unknown fields are ignored (forward compatibility).

**Done when:** a hand-corrupted `config.json` results in a backup file + defaults, not a panic.

### 3.2 Atomic writes + debounced save — Est: 0.5 d

**Where:** `config.rs` helper + the Tauri state wrapper in `src-tauri`.

```rust
pub fn atomic_write(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let tmp = path.with_extension("tmp");
    { let mut f = std::fs::File::create(&tmp)?; f.write_all(data)?; f.sync_all()?; }
    std::fs::rename(&tmp, path)
}
```

Save on a 500 ms debounce after the last mutation, plus one final save on app close. Never write on every keystroke.

**Done when:** killing the app mid-session never leaves a half-written file (verified by a test that interleaves writes and reads the `.tmp` contract).

### 3.3 Index cache with validator keys — Est: 1 d

**Where:** `crates/arkhive-core/src/index.rs` (cache types) + integration in the index path.

**How:** the cache key uses HTTP validators you already receive from the verification probe (`bytes=0-0` response headers):

```rust
#[derive(Serialize, Deserialize, PartialEq, Eq, Hash)]
pub struct CacheKey {
    pub url: String,
    pub content_length: Option<u64>,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
}
```

- On `index(url)`: build the key from probe headers → hit? deserialize stored `ArchiveIndex`, skip indexing entirely → miss? index, then store.
- Size guard: LRU cap (e.g. 50 entries / 100 MB serialized) with eviction logging; oversized indexes may be stored on disk per-entry rather than in one giant JSON if needed later — start simple, measure.
- Hosts that send no validators (rare) fall back to `url + content_length`, re-verified by the probe each session — which you already do anyway.

**Done when:** an offline test using `RangeServer` asserts: second `index()` call issues exactly **one** HTTP request (the probe) instead of the full indexing sequence — count requests via a request counter in the test server.

### 3.4 Wire persistence into the app — Est: 0.5–1 d

**Where:** `src-tauri/src/lib.rs` (state init loads `library.json`; mutations mark dirty; settings panel gains `persist_library` toggle and a "Clear library data" button).

**Done when:** restart restores queue/history/tree state; with `persist_library: false` the app behaves exactly as today (session-only); the settings toggle takes effect without restart.

### 3.5 Persistence tests — Est: 0.5 d

**Where:** `crates/arkhive-core/tests/persistence.rs` — round-trip save/load equality, corruption recovery, cache hit/miss on `Content-Length` change, LRU eviction.

**Done when:** all pass offline; behavior change is visible: re-open a previously indexed archive after restart and the indexing progress card never appears.

**Phase 3 rollup: 3–3.5 days.**

---

## Phase 4 — Sidecar binaries: unrar + 7zz (2.5–3 days)

**Goal:** RAR5 extraction works on a clean machine with nothing on `PATH`; binaries are fetched in CI from pinned sources with checksum verification — never committed to the repo.

### 4.1 Decide the per-platform matrix + lock file — Est: 0.5 d

**Where:** `sidecars.lock.json` (repo root, checked in).

**Recommendation (Option A, lowest risk):**

| Target | RAR5 | 7z (Phase 5) | Source |
|---|---|---|---|
| `x86_64-pc-windows-msvc` | UnRAR.exe | 7za.exe | rarlab + 7-zip.org binaries |
| `x86_64-apple-darwin` / `aarch64-apple-darwin` | 7zz (covers RAR5 too) or rarlab unrarosx | 7zz | official binaries |
| `x86_64-unknown-linux-gnu` | 7zz (covers RAR5 too) | 7zz | official binaries |

Note: rarlab ships Linux unrar as **source only** — so either compile it in CI (recommended: compiles in seconds, fully auditable, license permits) or let 7zz handle RAR on Linux. 7zz's RAR5 decoder is complete for extraction; keep unrar on Windows where the current fragment pipeline is already proven against it. Verify exact current artifact names/URLs on 7-zip.org and rarlab when filling the lock file.

```json
{
  "unrar": { "version": "7.1.6", "source_url": "https://www.rarlab.com/rar/unrarsrc-7.1.6.tar.gz", "sha256": "<fill at implementation>" },
  "7zz": {
    "x86_64-unknown-linux-gnu": { "url": "https://www.7-zip.org/a/<current-console-linux>.tar.xz", "sha256": "<fill>" },
    "x86_64-apple-darwin":      { "url": "https://www.7-zip.org/a/<current-console-mac>.tar.xz", "sha256": "<fill>" },
    "aarch64-apple-darwin":     { "url": "https://www.7-zip.org/a/<current-console-mac>.tar.xz", "sha256": "<fill>" },
    "x86_64-pc-windows-msvc":   { "url": "https://www.7-zip.org/a/<current-extra-console>.zip", "sha256": "<fill>" }
  }
}
```

**Done when:** the lock file lists every `(tool, target)` pair the build matrix needs, with pinned versions and SHA256s, plus a `NOTICES.md` entry (unrar license: free use for RAR handling, forbids re-creating the compressor; 7-Zip: LGPL + unRAR exception).

### 4.2 Fetch script — Est: 0.5–1 d

**Where:** `scripts/fetch_sidecars.py`.

**How:** downloads each pinned artifact (retry ×3), verifies SHA256, and writes binaries into `src-tauri/binaries/` with Tauri's sidecar naming — `<name>-<target-triple>`:

```
src-tauri/binaries/unrar-x86_64-pc-windows-msvc.exe
src-tauri/binaries/unrar-x86_64-unknown-linux-gnu      # if compiling from source: make -C unrar -j2, then copy
src-tauri/binaries/7zz-x86_64-unknown-linux-gnu
src-tauri/binaries/7zz-aarch64-apple-darwin
...
```

`--target <triple>` selects one leg (CI calls it per matrix job); `--check` mode verifies existing files only (used as a CI integrity gate). Add `src-tauri/binaries/` to `.gitignore`.

**Done when:** `python scripts/fetch_sidecars.py --target x86_64-unknown-linux-gnu` produces a working, executable `7zz` on a clean checkout, and a deliberately wrong SHA256 fails with a clear error.

### 4.3 Tauri externalBin + runtime resolution — Est: 0.5 d

**Where:** `src-tauri/tauri.conf.json`, `crates/arkhive-core/src/tools.rs`.

```json
"bundle": { "externalBin": ["binaries/unrar", "binaries/7zz"] }
```

Runtime resolution order (replaces PATH-first lookup; PATH becomes last-resort for dev only, logged loudly):

1. next to `current_exe()` (packaged builds — Tauri puts sidecars there),
2. `src-tauri/binaries/<name>-<triple>` (dev mode fallback),
3. `PATH` (dev convenience only).

Keep the Windows console-hiding flag (`CREATE_NO_WINDOW`) on every spawned sidecar. Spawn with argument lists only — never a shell string.

**Done when:** the packaged app extracts a RAR5 archive with `PATH=` (empty), using the sidecar; a debug log line names which resolution step matched.

### 4.4 CI integration — Est: 0.5 d

**Where:** `.github/workflows/build.yml` — add a `Fetch sidecars` step (runs `scripts/fetch_sidecars.py --target <leg-triple>` after checkout, cached by lock-file hash) before the build step on every matrix leg.

**Done when:** a fresh CI run on all 4 legs produces installers that contain the sidecars; flipping one byte in `sidecars.lock.json` makes CI fail red.

### 4.5 Manual verification pass — Est: 0.5 d

Run the installers on a clean VM/container per OS (no unrar installed) through: ZIP happy path, RAR5 stored, RAR5 compressed non-solid, RAR5 solid → expect the documented per-file rejection message, encrypted RAR → clean rejection.

**Done when:** all four paths behave identically on Windows/macOS/Linux with an empty PATH.

**Phase 4 rollup: 2.5–3 days.**

---

## Phase 5 — 7z read-only support (4.5–6 days)

**Goal:** browse and selectively extract 7z archives over Range requests, including solid ones (solid is the 7z default — rejecting it would make most real 7z files useless). Encrypted headers/entries stay rejected.

**Approach — "sparse mirror + 7zz" (no LZMA decoder in Rust, no new deps):**

1. **Index.** Fetch the archive tail via ranges (the 7z start header + next header live at the end). Write those bytes into a local **sparse file** at their absolute offsets and `set_len(archive_size)` — unwritten gaps cost no disk on ext4/APFS. Hand this file to `7zz l -slt`: 7-Zip seeks around, decompresses a compressed header locally if needed, lists everything, and never touches the missing pack data.
2. **Map blocks.** To know which byte ranges cover a requested entry, read the header structure yourself (property-ID parser, no decompression needed for uncompressed headers; for compressed headers, extract the encoded-header stream and decompress it via `7zz e -tlzma` on a synthesized `.lzma` temp file — props + size are in the coder info you already parsed). This yields `packInfo` + `subStreamsInfo`: which pack ranges belong to which file/block. (Fallback if header parsing stalls: derive ranges from `7zz l -slt` fields — verify exact field names on your 7zz version first.)
3. **Extract.** Write the covering block's pack ranges into the sparse mirror, then `7zz e -so <mirror> <entry>` (stdout → your CRC-checked writer, same pipeline as ZIP). The UI shows the fetch cost for solid blocks — e.g. "entry sits in a 180 MB solid block, will fetch X MB" — before starting.

```rust
// crates/arkhive-core/src/sevenz.rs (core helper)
pub struct SparseMirror { file: std::fs::File }
impl SparseMirror {
    pub fn create(path: &Path, total_len: u64) -> std::io::Result<Self> {
        let f = std::fs::File::create(path)?;
        f.set_len(total_len)?;          // holes stay sparse on ext4/APFS
        Ok(Self { file: f })
    }
    pub fn write_range(&mut self, offset: u64, data: &[u8]) -> std::io::Result<()> {
        use std::io::{Seek, Write};
        self.file.seek(std::io::SeekFrom::Start(offset))?;
        self.file.write_all(data)
    }
}
// Windows: issue FSCTL_SET_SPARSE once after create (windows-sys, target-gated dep),
// otherwise NTFS will physically allocate the full size.
```

### 5.1 Header reader — Est: 1.5–2 d

**Where:** `crates/arkhive-core/src/sevenz.rs`.

Signature header (32 bytes: magic `37 7A BC AF 27 1C`, version, CRC, NextHeaderOffset/Size/CRC) → next-header property-ID parser → `packInfo`/`folderInfo`/`subStreamsInfo`. Encrypted header → immediate `Unsupported` with the standard per-file error.

**Done when:** the parser round-trips real archives produced by `7zz a` with default settings and with `-mhc=off`, matching `7zz l -slt` output for paths, sizes, CRCs, and block membership.

### 5.2 Sparse mirror + block-range computation — Est: 1 d

**Where:** `sevenz.rs` (mirror + range planner) — plan unit-tested against a mock header with known offsets. Windows sparse ioctl included here.

**Done when:** for a synthetic archive, the planner's required byte ranges union is ≤ the theoretical minimum (header tail + covering blocks) — asserted in a test.

### 5.3 Extraction via 7zz — Est: 1–1.5 d

**Where:** `sevenz.rs` extraction path + `tools.rs` (7zz invocation, already a sidecar from Phase 4).

**Done when:** `arkhive extract <7z-url> --file <entry>` matches the entry's CRC, and a solid-entry extraction reports its block fetch size before starting; encrypted entries exit with code 4 and a clear message.

### 5.4 Fixtures + tests — Est: 0.5–1 d

Extend `gen_fixtures.py`: 7z non-solid `-mhc=off`, solid `-ms=on`, compressed header `-mhc=on`, encrypted-header sample (for the rejection test). Offline tests ride the Phase-2 RangeServer (including the TruncateAfter disconnect mode); one real-link 7z test joins the nightly suite.

**Done when:** the full 7z matrix passes offline; nightly covers one real hosted 7z file.

### 5.5 UI wiring — Est: 0.5 d

**Where:** `src/app.js`, `src/styles.css` — format badge in the library, per-entry fetch-size hint for solid entries, new error strings. Keep changes small; `app.js` is already showing rendering fragility.

**Done when:** a 7z archive browses, previews metadata, and extracts single files exactly like a ZIP does in the current UI, with the solid-cost hint visible.

**Phase 5 rollup: 4.5–6 days.**

---

## 6. Cross-cutting risks

| Risk | Mitigation |
|---|---|
| The 79 KB `lib.rs` split regresses behavior | One module per commit, tests green between moves, `pub use` keeps frontend commands untouched |
| 7zz/unrar artifact URLs or versions drift | `sidecars.lock.json` + CI checksum gate; `NOTICES.md` for licenses |
| Real hosts rot or throttle the nightly job | Retry once → skip-with-warning; hosts overridable via `ARKHIVE_REAL_HOSTS`; nightly never blocks PRs |
| Sparse files behave differently on NTFS | FSCTL_SET_SPARSE via windows-sys; fallback documented (physical allocation, disk-cost warning) |
| Solid 7z blocks make "range" promise feel broken | Cost surfaced in UI before fetch; documented in README later (out of scope here) |
| Scope creep into a pure-Rust LZMA/7z decoder | Explicitly deferred — 7zz handles all codecs |
| `app.js` fragility while adding 7z UI bits | Keep 5.5 minimal; if rendering breaks, extract affected render fns first (~0.5 d, optional) |

## 7. Definition of done (whole plan)

- [ ] `cargo test --workspace` green offline on all 4 CI targets; PR CI touches no network.
- [ ] Nightly real-link job green (or explicitly listing flaky hosts) for 3 consecutive nights.
- [ ] App restart restores library; repeat-index skips network work (request-count proven).
- [ ] Fresh installers on all 4 platforms extract RAR5 with an empty `PATH`.
- [ ] 7z archive browses and extracts selectively, including solid blocks with a visible cost hint.
- [ ] `arkhive` CLI documented in the repo (one short section is enough) and its exit codes stable.

## 8. New files created by this plan

```
Cargo.toml                          # workspace root (new)
crates/arkhive-core/                # no Tauri deps
  src/{lib,http_range,zip,rar5,sevenz,index,error,config,tools}.rs
  tests/{range,zip,rar5,persistence}_tests.rs
  tests/real_links.rs               # #[ignore] — nightly only
  tests/support/range_server.rs
crates/arkhive-cli/
  src/{main,cmd}.rs
scripts/gen_fixtures.py             # dev-time fixture generator
scripts/fetch_sidecars.py           # CI: pinned download + SHA256 + sidecar naming
sidecars.lock.json                  # pinned URLs/versions/checksums
.github/workflows/nightly.yml
src-tauri/binaries/                 # CI-generated, gitignored
tests/fixtures/ + MANIFEST.md       # small checked-in archives + provenance
```
