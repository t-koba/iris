# Iris Linux FFmpeg runtime

This directory accompanies the dynamically linked FFmpeg libraries in
`usr/lib/iris` (or `/usr/lib/iris` after Debian installation). FFmpeg is a
separate work under LGPL 2.1 or later; see `COPYING.LGPLv2.1`. This is not a
license declaration for Iris. PDFium has its own adjacent notices/provenance.
`openjpeg2-pure-rs-license.txt` is the verbatim BSD-2-Clause notice for the
pure-Rust JPEG 2000 decoder compiled into Iris; its bytes are pinned by
`manifest.json`. `noto-sans-cjk-jp-OFL.txt` is the verbatim SIL OFL 1.1 notice
for the Noto Sans CJK JP subset compiled into Iris.
`material-symbols-apache-2.0.txt` is the exact `LICENSE` bytes from
`material-foundation/material-symbols-and-variable-fonts` for the 48-glyph
Material Symbols Outlined subset compiled into Iris, pinned at SHA-256
`58d1e17ffe5109a7ae296caafcadfdbe6a7d176f0bc4ab01e12a689b0499d8bd`.
Both notices are pinned by `manifest.json`.
`block-mit.txt` is the canonical MIT License text from SPDX for the Iris-owned
Apple Blocks ABI glue in `crates/block-compat`, which uses released block2
0.6.2 only for runtime FFI symbols. The original `block` author Steven Sheldon
and the released `block2` author Mads Marquart are credited; neither crate
ships a LICENSE file, no year is asserted, and this is not a verbatim upstream
LICENSE.
It is pinned at SHA-256 `c03279ae97d85e23e2431cd9d949f7f95a8655bd0ba8d70a20685b79ef0c1afb`
and hash-bound by `manifest.json`.

`manifest.json` records the exact upstream source URL and SHA-256, required
signing-key fingerprint, successful detached-signature status, actual library
ABI/configuration/license strings, enabled codecs, hashes and build tool versions.
FFmpeg system dependencies are limited to an explicit glibc/GCC/zlib/bzip2/liblzma
runtime allowlist; the runtime manifest records each resolved file hash,
binary/source package identity, and distro copyright digest. The bounded product
audit report separately records each non-bundled system library directly resolved
by Iris, including package identity, file hash, configured license reference, and
distro copyright digest. Unknown packages block the audit; this is runtime
inventory evidence, not legal approval. These platform libraries
are not bundled and receive updates through the OS package manager. `config.h`,
`config_components.h` and `config.mak` record generated configuration and the
enabled built-in codecs. GPL, version3 and nonfree are disabled; shared/PIC is
on. Optional external libraries are not autodetected. Basic zlib/bzip2/liblzma
compression support and libc iconv are enabled explicitly so compressed PNG,
TIFF and other built-in codecs are not lost. Built-in decoders are not pruned. The ELF RUNPATH is changed with patchelf to `$ORIGIN`, with no changes
to the upstream source. Iris uses `$ORIGIN/../lib/iris`.

## Source and rebuilding/replacement

The exact, unmodified corresponding source is included as `source.tar.xz`, with
`source.tar.xz.asc` and `signing-key.asc`. The official source is also available
at https://ffmpeg.org/releases/ffmpeg-8.1.3.tar.xz. Verify the SHA-256 in the
manifest and verify the signature with the fingerprint recorded there before
building. The upstream license, copyright notices, configure script, build
system and source are all in the archive.

Install a C compiler, binutils, make, nasm, pkg-config, patchelf, and the
zlib, bzip2 and liblzma development headers/libraries (on Ubuntu:
`zlib1g-dev libbz2-dev liblzma-dev`). Extract the
archive, enter `ffmpeg-8.1.3`, and run `./configure --prefix=/absolute/prefix
--libdir=/absolute/prefix/lib` followed by every flag from the manifest's
`policy.configure_flags` array. Run `make -j2 && make install`. Set each real
shared library's RUNPATH with `patchelf --set-rpath '$ORIGIN' path/to/library`.
The Iris source tree automates digest/signature verification and these steps
with `scripts/build-linux-ffmpeg.sh`. The build and Linux packager default to
`build/linux-ffmpeg` under the repository root; `IRIS_FFMPEG_PREFIX` overrides it
with an absolute prefix. This keeps the verified runtime outside Cargo's cached
`target/` directory: `Swatinem/rust-cache@v2` can restore an incomplete native
prefix without its required manifest, which validation correctly rejects.
`IRIS_FFMPEG_JOBS` chooses parallelism (default 2). Each pinned-source
transfer has a per-request maximum duration (`IRIS_FFMPEG_FETCH_SECONDS`, default
300 seconds) and retries (`IRIS_FFMPEG_FETCH_RETRIES`, default 1; set to 0 to
disable), with a delay controlled by `IRIS_FFMPEG_FETCH_RETRY_DELAY_SECONDS`
(default 2 seconds). A positive value requests that fixed delay; `0` is passed
to curl and selects its default exponential backoff, not immediate retries.
These bounded transport retries do not relax the pinned source digest, signing-key
fingerprint, or detached-signature checks. A completed prefix is revalidated on
reuse; delete it when intentionally rebuilding or updating.

Linux packaging also stages pinned PDFium via `scripts/fetch-pdfium-runtime.sh`.
`IRIS_PDFIUM_FETCH_RETRIES` (default 3 retries after the initial attempt; 0 disables
retries) and `IRIS_PDFIUM_FETCH_RETRY_DELAY_SECONDS` (default 2 seconds) accept
non-negative integers. A positive delay is fixed; 0 selects curl's default
exponential backoff, not immediate retries. CI packaging, report-only Linux
runtime validation, and Release packaging read the matching repository `vars.*`
settings with these same defaults; local packaging accepts environment variables.
Retries do not relax the exact HTTPS URL, TLS floor, archive size/SHA-256 pin,
or optional attestation verification; exhausted retries still fail packaging.

These are replaceable shared libraries, not statically linked into Iris.
Keep the ABI-compatible SONAME symlinks, replace the libraries in `usr/lib/iris`
and run Iris normally; no Iris object files or relink step is required. You may
modify/rebuild FFmpeg and use it with Iris, and reverse engineer Iris as needed
to debug those modifications. The official packaging gate verifies its pinned
runtime; that gate does not restrict local replacement. The library RUNPATH
also supports a compatible replacement through the dynamic loader's normal
`LD_LIBRARY_PATH` mechanism. No integrity check is imposed by the Iris app.

## Security and system dependencies

The upstream security page (https://ffmpeg.org/security.html) lists fixes for CVE-2026-8461
and CVE-2026-30999 in 8.1.2; this runtime selects n8.1.3 (libavcodec 62.28.103). The
upstream n8.1.3 Changelog (https://github.com/FFmpeg/FFmpeg/blob/n8.1.3/Changelog) records
the 8.1-branch backports for CVE-2026-70628 (DVB subtitle parser signed overflow),
CVE-2026-70629 (RSCC uninitialized data), CVE-2026-70630 (Screenpresso short deflate
output), CVE-2026-70631 (TIFF short inflate output) and CVE-2026-70632 (CFHD transform-2
output width). Debian's tracker lists distribution versions, while NVD/CVE CPE ranges
describe upstream releases as before 9.0; neither models those 8.1-branch backports in
n8.1.3, and the upstream security web page has no 8.1.3 section.

The upstream n8.1.4 Changelog (https://github.com/FFmpeg/FFmpeg/blob/n8.1.4/Changelog) adds
changes in components reached by Iris video previews, including odd-width/last-line and
bounds handling in libswscale, H.264/H.265 parser or decoder checks, and MOV/container demux
bounds or overflow handling. Iris's video-thumbnail path uses libavformat input, a video
decoder, and swscale conversion to RGB24 in crates/thumb-preview/src/video.rs. This is a
source-level applicability mapping; the changelog does not establish that every entry is
security-related, a CVE, a severity, an affected input, or exploitability in a shipped
binary. These additional 8.1.4 changes are not part of the selected 8.1.3 source. The
current release decision retains n8.1.3 and accepts the unresolved residual risk for this
release; promotion is deferred to a separate review. Untrusted media remains untrusted;
malformed media must not be assumed safe. This is not proof of shipped-artifact equivalence
or a broader security review.

To ship FFmpeg fixes, distributors must update the source/hash/signature pin and rebuild;
Ubuntu does not update these private bundled libraries. Debian `Depends`
declares the system runtime requirements for Iris and the bundled native
libraries. `dpkg-shlibdeps` discovers ELF-linked dependencies; `xkbcommon-dl`
loads `libxkbcommon-x11-0` through `dlopen`, so packaging declares that runtime
requirement explicitly. Unknown/missing package mappings block packaging. The
AppDir uses the same Debian package list on the build's Ubuntu baseline and is
not a universal Linux binary; `system-dependencies.txt` records the final set.
The runtime's allowed system SONAMEs are explicit in the manifest policy.

## Validation without publication

The registered `.github/workflows/ci.yml` calls the reusable Linux FFmpeg
validation job only on `workflow_dispatch`, at the caller's exact SHA (no source
override). It builds with Rust 1.99.0 and locked/offline Cargo, then packages
locally. It verifies actual Iris ELF resolution to these exact DSOs,
ABI/configuration/license/closure, binary size, PDFium and video thumbnails in
the AppDir and after a clean Debian install. Only bounded JSON audit reports
may leave that runner; no library, AppDir, source bundle, archive or installer
is uploaded. A passing report is runtime evidence, not legal approval or a
cross-platform release approval.
