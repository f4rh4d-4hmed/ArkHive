# ArkHive

ArkHive is a Tauri 2 desktop browser for range-addressable archive links. It verifies `Range` support with a real `bytes=0-0` request, builds file trees from archive metadata, and streams selected files only inside the Rust backend.

## Run

```powershell
npm.cmd install
npm.cmd run dev
```

`npm run dev` and `npm run build` first fetch the pinned 7-Zip sidecar (checksum verified). Before running
`cargo test --workspace` or `cargo build` on a fresh clone, fetch it once with `npm run sidecars`
(on Linux and macOS, `npm test` runs the UI tests).

Downloads are placed in `~/Downloads/<archive name or the name of biggest folder in the archive>/` by default.
Pick another destination — any drive, including external storage — from the three-dot menu ("Downloads location…")
or Settings; everything ArkHive writes, temporary fragments included, lands inside that folder.

Right-clicking replaces the webview's browser menu with ArkHive's own context menus: downloaded files open
with their system default app or are revealed in their folder, library folders open in the file manager,
an archive's saved download info re-opens it in a new tab (the index comes from cache), rows and whole
groups can be removed from the list, and files or folders inside an open archive can be queued directly.

## Current format behavior

- ZIP and ZIP64: indexes the central directory without fetching file data. Stored and Deflate entries extract natively and are CRC checked;
  BZip2, LZMA, Zstandard, xz, Deflate64 and PPMd entries extract through the bundled 7-Zip, which decodes a one-file fragment of just that entry.
- RAR5: indexes CRC-checked header blocks with range reads. Stored files extract natively; non-solid compressed entries are decompressed by the bundled 7-Zip from a small, constructed archive fragment.
- 7z: fetches only the headers to list, and only the compressed block holding a file to extract it. In a solid archive that block can be large; the size is shown before you download.
- RAR4/older, split archives, encrypted entries, compressed entries in solid RAR, and unsupported ZIP compression methods are rejected with a clear error rather than silently downloading the entire archive.

Downloads answer to you: a file can be cancelled from its context menu (the one in flight stops at its next
chunk boundary and nothing partial is left on disk), failed or cancelled ones queue again from the beginning,
and a network failure restarts a download by itself — up to three attempts, then it waits for a manual retry.
The queue can be paused from the Library: no new files start while the current one finishes, and closing
ArkHive resumes it on the next launch. While an archive tab is open, its file tree shows a progress bar for
every queued or downloading file and an aggregate bar on each folder.

The library and queue are saved between launches (switch this off in settings), and library folders start
collapsed — the ones you expand are remembered too. Links are saved; custom request
headers and proxy credentials are not, so queued files from such links must be imported again after a restart.
An archive opened before is not re-indexed while its size, ETag and Last-Modified are unchanged.

## Command line

```sh
arkhive-cli verify  <url>
arkhive-cli list    <url> [--json]
arkhive-cli index   <url> [--json] -o index.json
arkhive-cli extract <url> --file <entry> [-o dir]
```

From source: `cargo run -p arkhive-cli -- list <url>`. Run `arkhive-cli --help` for all options.

| Exit code | Meaning |
|---|---|
| 0 | success |
| 1 | usage error |
| 2 | the server has no usable Range support |
| 3 | indexing failed |
| 4 | extraction failed |
| 5 | network error |

## Layout

`crates/arkhive-core` holds all archive logic (no Tauri), `crates/arkhive-cli` the command line, and `src-tauri`
the desktop shell. Real-host tests: `cargo test -p arkhive-core --test real_links -- --ignored`.
Third-party licenses are listed in [NOTICES.md](NOTICES.md).
