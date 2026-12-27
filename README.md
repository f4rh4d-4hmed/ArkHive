# ArkHive

ArkHive is a Tauri 2 desktop browser for range-addressable archive links. It verifies `Range` support with a real `bytes=0-0` request, builds file trees from archive metadata, and streams selected files only inside the Rust backend.

## Run

```powershell
npm.cmd install
npm.cmd run dev
```

Downloads are placed in `~/Downloads/<archive name or the name of biggest folder in the archive>/`.

## Current format behavior

- ZIP and ZIP64: indexes the central directory without fetching file data. Stored and Deflate entries extract natively and are CRC checked.
- RAR5: indexes CRC-checked header blocks with range reads. Stored files extract natively; non-solid compressed entries use `unrar` when it is available on `PATH`, still from a small, constructed archive fragment rather than the full remote archive.
- RAR4/older, split archives, encrypted entries, and unsupported ZIP compression methods are rejected with a clear per-file error rather than silently downloading the entire archive.

The Library is intentionally session-based at present; its queue and history reset when the app closes.
