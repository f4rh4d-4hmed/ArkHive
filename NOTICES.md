# Third-party notices

## 7-Zip

ArkHive's installers and CLI archives include the unmodified 7-Zip command-line program (`arkhive-7zz`,
plus `7z.dll` on Windows), version 26.06, Copyright (C) 1999-2026 Igor Pavlov. It runs as a separate
process and is used to list and extract 7z archives and to decompress RAR5 entries.

- Source code and binaries: <https://github.com/ip7z/7zip/releases/tag/26.06> and <https://www.7-zip.org/>
- License: GNU LGPL 2.1 or later for most of the code; some files are under the BSD 2-clause or 3-clause
  licenses; the RAR decoder is under the LGPL with the unRAR restriction.
- unRAR restriction: the unRAR code may not be used to develop a RAR (WinRAR) compatible archiver.
- 7-Zip's own license file is in `licenses/7-Zip-License.txt`; LGPL 2.1: <https://www.gnu.org/licenses/old-licenses/lgpl-2.1.html>

The download URLs and SHA-256 checksums are pinned in `sidecars.lock.json`.
