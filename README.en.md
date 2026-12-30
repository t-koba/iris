[日本語](README.md) | **English**

# Iris

Iris is a cross-platform file manager built with Rust and [iced](https://iced.rs). It brings local disks, NFS/SMB
shares, S3, pCloud, and HTTPS WebDAV into one workspace, with a focus on fast browsing and previews
of photos, RAW images, video, and PDFs.

## Features

- **Browse:** two panes, tabs, list and grid views, virtual scrolling for directories with up to
  100,000 entries, breadcrumbs, and path autocomplete.
- **Connections:** local disks, NFS mounts, a native SMB2/3 client that does not rely on OS mounts,
  SFTP, S3, pCloud, Google Drive, OneDrive, and HTTPS WebDAV. See the [Google Drive guides](docs/google-drive.md) for OAuth scopes
  and limits, the [OneDrive guide](docs/onedrive.md), the [WebDAV guide](docs/webdav.md), and the [SFTP guide](docs/sftp.md). On Linux, shares mounted through
  GIO (`gio mount` or the desktop file manager) also appear as volumes.
- **Mapped transfers:** enable an SFTP mapping to copy or move regular files between a mounted
  SMB/NFS share and a separate local disk over SSH. The deepest enabled mount path wins. If multiple enabled mappings match at that depth, Iris uses the mount instead. Verify that the SSH folder
  points to the same files: when copying from a share, Iris checks size and modification time, not content identity.
  Uploads use a checked sibling stage. Iris uses the mount if SSH setup fails or, for moves to a share,
  the server lacks `fsync@openssh.com` v1.
  On Linux and macOS, moving to a new name verifies the staged file before sending the original
  to Trash. For moves from a share, Iris uses the mount instead of SSH if it cannot bind
  the SSH reader to the original with a temporary hard link.
  Windows asks about each file separately when moving regular files between local NTFS
  and a mounted SMB share, with or without an SSH mapping.
  Cancel stops the selection without reversing completed moves. Unconfirmed files are not queued across restarts.
  For moves from a share, an SSH mapping uses a temporary hard link when available;
  otherwise the mount supplies the source. Recover local originals in Jobs; share originals
  stay in the original folder with `.iris-recovery` appended and must be restored or removed manually.
- **Previews:** JPEG, PNG, GIF, BMP, TIFF, WebP, ICO, AVIF, JPEG 2000, JPEG XR, JPEG XL, and
  HEIC/HEIF; embedded RAW previews for ARW, CR3, DNG, NEF, and NRW (CR2, ORF, RAF, RW2, and X3F are
  also available with `raw-full`); video thumbnails through FFmpeg; and PDFs.
  On Linux, automatic previews run on recognized local filesystems and supported network mounts,
  including NFS, SMB, SSHFS, DAV and GIO. Unknown mounts, including unrecognized FUSE filesystems,
  are skipped to avoid reads that may
  silently download cloud files; use a built-in remote connection for supported services.
- **Filters:** fuzzy name matching, type, size, date, camera and lens, GPS bounds on a map, PDF
  text, and recursive subfolder search.
- When copying over a local file or writing through the NFS adapter, Iris needs read and write access and temporary space for
  both versions. It updates the existing file in place to keep permissions, and tries to
  restore the original bytes on write failure. This is not atomic. If recovery fails, check
  the reported `.iris-write-…/original` in the destination folder before retrying. A crash may
  leave incomplete files. Do not edit the destination during transfer. Staging requires a writable
  parent directory. On Linux and macOS, only you may have write access to the temporary
  folder and its exposed files. For example, Linux exFAT mounts with your user ID and
  `umask=0022` allow new files, but others may see partial data. Overwrites require a
  private temporary folder (`dmask=0077`) to protect the old contents.
  On NFS, replacing a file requires locking and consistent file IDs;
  creating one requires no-replace rename or hard links. A connection loss during the final
  write can prevent recovery.
- **File operations:** copy and move (move is copy, verify, then delete the source),
  pause/resume/cancel, resume after restart for jobs saved to disk, conflict handling, undo, and redo.
  S3 file moves are supported only on standard AWS endpoints when the source has a nonempty, non-`null`
  `VersionId`; Iris verifies the destination before deleting only that source version. An earlier
  version may then become visible, and this move cannot be undone. Within the same S3 connection,
  normal copies up to 5 GB use `CopyObject`. On default AWS endpoints, larger copies use
  version-pinned multipart `UploadPartCopy` up to AWS's 50 TB object maximum when a non-`null`
  `VersionId` exists (lower than the 48.8 TiB part-arithmetic limit). Without one, Iris relays a
  single full `GetObject` response through the client into a multipart upload, up to 5 TB; this uses
  the client's network and may incur normal S3 data-transfer charges. A versionless copy over 5 TB
  fails. Copy-delete moves from S3 require a non-`null` `VersionId` and are limited to 5 TB so Iris
  can verify the full bytes before deleting; larger S3-source moves are refused before copying.
  Custom endpoints retain the 5 GB `CopyObject` limit. Custom-endpoint copies, S3 folder moves,
  and overwriting an existing Google Drive file from S3 are not supported. Iris refuses copy-delete
  moves when it cannot bind deletion to the exact source copied (for example, local-path to another
  backend or a move from Drive). SMB regular-file moves bind reading and deletion to the same open
  handle; folder moves are not supported. Copy, explicit delete, and native moves within a
  connection remain available. Destination modification times match the source except where a
  destination such as S3 or pCloud cannot preserve them. Local symbolic links are copied as links.
  If the destination cannot store a link, including on cloud uploads, Iris reports an error
  instead of copying its target. Earlier items in the folder may already have been copied.
- **Windows Move records:** In the sidebar, open Jobs → View Move records, even with no active jobs.
  Next shows one more record; Refresh starts over. Close hides the private paths. Quotes and escapes
  distinguish recorded names (for example, `\\` represents one backslash). Viewing does not access the files.
  Choose **Check** to compare the file and parent IDs on local NTFS for this record only.
  A match at Original or Recovery applies only at check time and says nothing about the other path
  or file contents. Not verified does not mean missing. Checking changes nothing.
  If Recovery matched, choose **Restore…**, review both paths, then **Cancel** or **Confirm restore**.
  Iris rechecks the record and IDs before moving the file back to Original without overwriting.
  If another file occupies Original, leave Recovery alone. Only if safe, rename the other file
  first, then Check again and retry Restore. Never delete a file to make room.
  Restore keeps the record. If the outcome is uncertain, the file may already have moved.
  Check again before retrying. Only a Check matching Original offers **Clear record…**.
  Review both paths, then **Cancel** or **Confirm clear record**. Iris rechecks the record and
  Original before removing just this recovery record permanently. Neither file is affected.
  Before renaming, moving or deleting the restored file, clear its record while Original still
  matches. Otherwise Iris may no longer be able to verify it.
  Refresh to reload records. If clearing was uncertain, Iris waits for pending writes before
  listing records; if the record remains, Check again before retrying. Hiding Jobs does not
  cancel either confirmed action; reopen Jobs for the result. On Windows, moving one regular file
  between two local connections does not use an ordinary copy-delete move. Iris first asks you to
  confirm, showing the source, destination, and the private recovery folder that will hold the
  retained original next to the source, so the retained copy uses space on the source volume
  rather than the destination volume. If you confirm, Iris copies the file to the destination
  without overwriting, verifies it, and only then keeps the original in that folder and records the
  move above; cancelling the prompt, or a failure before verification, leaves the original where it
  is. In Move records, Discard recovery copy… is a separate confirmed action that permanently
  deletes the retained copy and removes the record (the destination is untouched). Until you discard
  it, Restore can bring the original back. Retrying a retained Move asks for confirmation again, and
  Iris never falls back to an ordinary copy-delete move for it. This flow covers a single regular
  file to an NTFS destination that does not yet exist; folders, symbolic links, multi-file moves without a mapped share, and destinations on other backends keep the ordinary rules above. Ordinary local copy-delete
  moves remain disabled; the retained flow above is the exception for the one-file case.
- **Other:** command palette, configurable shortcuts, English/Japanese UI, and light/dark themes.
- **Select by pattern:** Open the command palette (Ctrl+P or ⌘P), choose **Select by pattern**, type a pattern such as `IMG_????.jpg`, and press Enter. Iris matches whole names of loaded, visible items, case-sensitively. `?` matches one Unicode scalar and `*` zero or more, including line breaks. Everything else is literal. Matches replace the selection without changing the filter, sort or folder. Esc, invalid input or no matches leave the selection unchanged.

### Number files in display order

Select two or more files and choose **Batch Rename → Number** from the command palette.
By default Iris appends `01`, `02`, … directly to each name before the extension.
Enter a **Base name** to replace the original stems, or leave it blank to keep them.
To turn `IMG_9321.jpg` into `01-IMG_9321.jpg`, check **Number first** and enter `-` as
**Separator**. Iris uses the separator exactly as typed, including spaces. Adjust **Start**
and **Padding** as needed and check the preview for invalid names or conflicts.

**Padding** sets the minimum digit count, excluding the minus sign. Use `0` for no padding.
To limit preview allocations, Iris rejects widths above 255 by default rather than rounding them down.
To change the limit, close Iris and set `batch_rename_max_padding` (0–65535) at the top level of
`settings.json`. The complete filename must still fit the destination’s limits.

## Supported systems

| OS | Release build |
|---|---|
| macOS 14 or later | Includes the standard preview features |
| Linux (Wayland/X11) | Built with standard features; release packages include a verified PDFium library |
| Windows | Validated product stage includes verified FFmpeg/PDFium; video and PDF previews enabled |

The Rust version for source builds is pinned in `rust-toolchain.toml` (1.99.0).

### Standard source build requirements

Standard features are `video`, `pdf`, and `raw-full`. Video previews require FFmpeg
development libraries and `pkg-config`.

- macOS: `brew install ffmpeg pkg-config`
- Ubuntu: `sudo apt-get install pkg-config clang libavcodec-dev libavformat-dev libavutil-dev libavfilter-dev libavdevice-dev libswscale-dev libswresample-dev`

The report-only macOS FFmpeg runtime validation is separate from the normal build. It temporarily
builds static liblzma from the pinned XZ Utils 5.8.4 source, signature, and 0BSD license document;
it does not substitute Homebrew/SDK liblzma, retains only size-limited JSON, and removes the source,
key, library, app, and Cargo work area when finished. This does not approve a license or change the
release path. See [runtime validation inputs and evidence scope](packaging/macos/ffmpeg-README.md).

Outside macOS, PDF previews need the PDFium shared library at runtime. Iris searches in this order:
next to the executable, the installation's `lib/iris` directory (for example `/usr/lib/iris`), the
working directory, then the system library path. Without it, PDF thumbnails are not shown.

## Download and install releases

Choose the file for your OS from [GitHub Releases](https://github.com/t-koba/iris/releases) and verify it against the `.sha256` file in the same
release. The `v<version>` tag must match the workspace version in the root `Cargo.toml` and point to a
commit on `main`. Before publishing, all OS artifacts, checksums, and product runtimes are
verified; incomplete releases for only some OSes are not published.

**Important trust note:** Iris releases are unsigned. The macOS app has an ad-hoc signature that
does not identify the publisher. Neither the app nor the PKG is notarized. Windows setup and
`Iris.exe` have no Authenticode signature. SHA-256 confirms file equality, not safety or publisher identity.

For warnings and safe verification before installation, see the [English release guide](docs/release.md).

### macOS

- `Iris-macos.zip`: extract it and move `Iris.app` to `/Applications`.
- `Iris-macos.pkg`: run the installer to install `Iris.app` in `/Applications`.

macOS 14 or later is required. If Gatekeeper warns about an unsigned `Iris.app`, Apple's
app-specific procedure in the guide may be available after verifying the official release and
SHA-256. That procedure is for apps and may not apply to a blocked `.pkg`. If the PKG is
blocked, use the ZIP; do not proceed if a warning indicates malware or corruption. Iris's actual
first-run warning from an ordinary download has not been confirmed.

### Linux

Official Linux artifacts are built and launch-tested on Ubuntu 24.04 LTS (amd64). This is the
minimum verified environment; other distributions and releases have not been tested.

- `iris_<version>_<arch>.deb`: on Debian/Ubuntu, install the downloaded file with:

  ```bash
  sudo apt install ./iris_<version>_<arch>.deb
  ```

  Remove it with `sudo apt remove iris`. The `.deb` declares both linked shared libraries and the
  runtime-loaded X11 keyboard library `libxkbcommon-x11-0` as dependencies.
- `Iris-linux-appdir.tar.gz`: extract it and run `Iris.AppDir/AppRun`. This is an AppDir archive,
  not an AppImage, and requires host shared libraries. The package list is in
  `Iris.AppDir/usr/share/doc/iris/system-dependencies.txt`; on Debian/Ubuntu X11, also install
  `libxkbcommon-x11-0` with `sudo apt install libxkbcommon-x11-0`.

Linux release builds are configured to include the PDFium shared library for PDF previews (currently
pinned to 159.0.8138.0) and its license documents. It is installed at
`Iris.AppDir/usr/lib/iris/libpdfium.so` in the AppDir or `/usr/lib/iris/libpdfium.so` in the `.deb`.
Iris searches next to the executable, the installation's `lib/iris`, the working directory, then
the system library path.

### Windows

- `Iris-windows.zip`: extract it and run `Iris.exe`.
- `Iris-windows-setup.exe`: installs per user, without administrator rights, to `%LOCALAPPDATA%\Programs\Iris`; it adds a Start menu
  entry and offers a desktop shortcut. Uninstall it from Windows' installed-app list.

The Windows build is x64 only. Both the ZIP and setup installer require Microsoft's supported
**Visual C++ Redistributable for Visual Studio 2015–2022 (x64)**. Iris does not bundle or download
it. The setup installer stops if any required runtime DLL is missing. See Microsoft's [redistribution guidance](https://learn.microsoft.com/en-us/cpp/windows/redistributing-visual-cpp-files?view=msvc-170) and
[latest supported package](https://learn.microsoft.com/en-us/cpp/windows/latest-supported-vc-redist?view=msvc-170), as well as the [English release guide](docs/release.md#windows).

Windows may warn that unsigned downloads are unrecognized in SmartScreen. Even if `More info` /
`Run anyway` appears, proceed only after obtaining the file from the official release and verifying
its SHA-256. Smart App Control does not offer a per-app exception when it blocks an app. Do not
disable Smart App Control, SmartScreen, Defender, or other system protections; do not run Iris on
that device if blocked.

### Verify checksums

Before installing, compare the artifact's SHA-256 with its matching `.sha256` file. On Linux use
`sha256sum -c Iris-linux-appdir.tar.gz.sha256`; on macOS use `shasum -a 256 -c Iris-macos.zip.sha256`. In Windows PowerShell, compare `Get-FileHash -Algorithm SHA256 .\Iris-windows.zip` with the hash at the
beginning of `Iris-windows.zip.sha256`.

## Build and run

Fonts and icons are embedded in the executable.

```bash
cargo run -p iris-ui-shell
```

Pass a folder to open it in a new window (the “Open in New Window” action uses the same method):

```bash
cargo run -p iris-ui-shell -- ~/Pictures
```

A release executable is written to `target/release/Iris`:

```bash
cargo build --release -p iris-ui-shell
```

A minimal build without FFmpeg or PDFium is also available:

```bash
cargo build --release -p iris-ui-shell --no-default-features --features minimal
```

| Feature | Contents |
|---|---|
| `video` | FFmpeg video thumbnails (enabled by default) |
| `pdf` | PDF previews through PDFium (enabled by default) |
| `raw-full` | Embedded RAW previews for ARW, CR2, CR3, DNG, NEF, NRW, ORF, RAF, RW2, and X3F (enabled by default) |
| `raw-core` / `minimal` | RAW previews for ARW, CR3, DNG, NEF, and NRW; `minimal` also disables video and PDF |

## Storage locations

| Data | Location |
|---|---|
| Settings (`settings.json`, `layout.json`, `connections.json`) | OS settings directory (for example, `~/Library/Application Support/iris` on macOS) |
| Cache index and transfer jobs (SQLite) | `iris/` in the OS local-data directory |
| Logs | `iris/logs/` in the OS data directory |
| Help | Status-bar Help button on all platforms (macOS Help menu unchanged); writes the guide matching the selected UI language to `iris/help/` as a text file and opens it |
| Passwords and tokens | OS credential store (such as Keychain) |

If a settings file or database version differs from the current version, old data is not loaded.
Settings files are renamed with a `.corrupt-<time>` suffix, Iris starts with defaults and shows a startup
notice, and the cache index and interrupted jobs are rebuilt. Settings and tabs are also saved when
a window closes.

pCloud returns a folder's full entry list in one response. Each pCloud account in `connections.json`
has a finite `max_list_folder_json_bytes` limit (default `16777216`, 16 MiB). If an unusually large
folder exceeds it, close Iris and raise the positive byte value for that account; larger limits can
increase memory use. Other pCloud JSON responses, including upload responses, remain limited to 4 MiB.
Older connection entries use the 16 MiB default.

### Backend thumbnail limits

Close Iris and edit the top-level `direct_thumbnail` object in `settings.json`. Omitted fields use these defaults:

```json
"direct_thumbnail": { "max_edge_px": 512, "max_alloc_bytes": 8388608 }
```

For each uncached backend JPEG, PNG or WebP thumbnail, `max_edge_px` limits both width and height
in pixels before resizing. `max_alloc_bytes` sets the `image` decoder's `max_alloc` budget in bytes
(8 MiB), not a cap on total RAM. Use nonnegative integers. Zero for either skips backend thumbnails;
if decoding exceeds a limit, Iris falls back to the original file. These settings do not change the
requested thumbnail size, download limits or original-file decoding.

### PDF text-search limits

You can edit `pdf_text_search` in `settings.json` after closing Iris. Omitted values use these defaults, and
existing settings files continue to load:

```json
"pdf_text_search": {
  "input_bytes": 8388608,
  "decoded_bytes": 16777216,
  "text_bytes": 1048576
}
```

For each PDF, at most 8 MiB of input is read, 16 MiB total decoded stream data is processed, and 1
MiB of whitespace-normalized extracted text is retained as UTF-8. These defaults preserve ordinary
text search while limiting memory use from files or compressed data. Each recursive search uses up
to four workers; concurrent searches add their own workers. In addition to the input buffer, decoded
data for only one stream is retained at a time. String parsing workspace and allocator capacity also
use memory, so these are not process-wide memory limits. Consider concurrency before increasing the
values. `0` stops processing at that budget; it does not mean unlimited.

A PDF stopped by a limit, read error, or unsupported/corrupt stream remains in the search results
with the annotation “PDF text scan incomplete.” A match in extracted partial text shows a snippet;
otherwise Iris reports that it cannot determine whether there is a match. Reaching an input or
decoded-data budget exactly is also conservatively treated as incomplete so that no extra read
exceeds the limit.

Text search uses a simple stream parser. It does not provide page selection or a count of scanned
pages (`pages_scanned` is always `None`), fully interpret encryption, complex fonts/character
mappings, or unsupported filters, or perform OCR. Even a result that stays within the budgets does
not guarantee complete text extraction. These settings do not affect PDF preview or thumbnail
rendering.

## Development

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

| Task | Command |
|---|---|
| Fuzzing (requires nightly and `cargo-fuzz`) | `FUZZ_RUNS=1000 ./scripts/fuzz-all.sh` |
| SFTP/SMB integration tests (requires Docker) | `./scripts/perf-transfer-containers.sh` |
| Dependency vulnerability audit (requires `cargo-audit`) | `./scripts/audit-dependencies.sh` |
| Package builds | `./scripts/package-macos-app.sh`, `./scripts/package-linux-appdir.sh`, `./scripts/package-windows.ps1` |

GitHub Actions workflows:

- `ci.yml`: formatting, lint, tests, and builds on every push and pull request, plus weekly.
- `release.yml`: verifies archives, installers, and SHA-256 checksums for all three OSes from a
  matching `v<version>` tag on `main`, then attaches them to a GitHub Release.
- `fuzz-long.yml`: long-running fuzz tests weekly.
