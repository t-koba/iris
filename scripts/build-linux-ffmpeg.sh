#!/usr/bin/env bash
# Build only the pinned, signature-verified upstream shared runtime. No publishing.
set -euo pipefail
root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
prefix=${IRIS_FFMPEG_PREFIX:-$root/build/linux-ffmpeg}
[[ $prefix = /* ]] || { echo 'IRIS_FFMPEG_PREFIX must be absolute' >&2; exit 1; }
policy="$root/packaging/linux/ffmpeg.json"
if (($#)); then
    echo 'usage: build-linux-ffmpeg.sh' >&2
    exit 1
fi
# A completed prefix is revalidated before reuse. A cached prefix that no
# longer matches the current runner's system identity is discarded and rebuilt
# from the pinned, signature-verified source; custom paths are never deleted.
if [[ -e $prefix ]]; then
    if python3 "$root/scripts/linux-ffmpeg.py" validate "$prefix"; then
        exit
    fi
    if [[ $prefix != "$root/build/linux-ffmpeg" ]]; then
        echo 'cached FFmpeg prefix failed validation at a custom path; refusing to delete it' >&2
        exit 1
    fi
    echo 'cached FFmpeg prefix failed validation; rebuilding from the pinned source' >&2
    rm -rf -- "$prefix"
fi
# Failed builds leave no cache; the unique scratch tree is owned and removed by
# this invocation.
for tool in curl gpg tar make cc nasm pkg-config python3 patchelf readelf ldd; do command -v "$tool" >/dev/null; done
jobs=${IRIS_FFMPEG_JOBS:-2}
[[ $jobs =~ ^[1-9][0-9]*$ ]] || exit 1
mkdir -p "$(dirname "$prefix")"
work=$(mktemp -d "$(dirname "$prefix")/.ffmpeg-build.XXXXXXXX")
trap 'rm -rf -- "$work"' EXIT
trap 'exit 1' HUP INT TERM
export GNUPGHOME="$work/gnupg"
mkdir -m 700 "$GNUPGHOME"
get() { python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))[sys.argv[2]])' "$policy" "$1"; }
fetch_seconds=${IRIS_FFMPEG_FETCH_SECONDS:-300}
fetch_retries=${IRIS_FFMPEG_FETCH_RETRIES:-1}
fetch_retry_delay=${IRIS_FFMPEG_FETCH_RETRY_DELAY_SECONDS:-2}
[[ $fetch_seconds =~ ^[1-9][0-9]*$ ]] || { echo 'IRIS_FFMPEG_FETCH_SECONDS must be positive' >&2; exit 1; }
[[ $fetch_retries =~ ^[0-9]+$ ]] || { echo 'IRIS_FFMPEG_FETCH_RETRIES must be non-negative' >&2; exit 1; }
[[ $fetch_retry_delay =~ ^[0-9]+$ ]] || { echo 'IRIS_FFMPEG_FETCH_RETRY_DELAY_SECONDS must be non-negative' >&2; exit 1; }
fetch() {
    curl --fail --location --silent --show-error --proto '=https' --proto-redir '=https' \
        --tlsv1.2 --max-time "$fetch_seconds" --retry-all-errors --retry "$fetch_retries" \
        --retry-delay "$fetch_retry_delay" "$1" -o "$2"
}
fetch "$(get url)" "$work/source.tar.xz"
fetch "$(get signature_url)" "$work/source.tar.xz.asc"
fetch "$(get key_url)" "$work/signing-key.asc"
echo "$(get sha256)  $work/source.tar.xz" | sha256sum --check --status
gpg --batch --import "$work/signing-key.asc"
# Require the primary key identity before accepting any signature from the keyring.
gpg --batch --with-colons --fingerprint --list-keys "$(get fingerprint)" |
    grep -Fx "fpr:::::::::$(get fingerprint):"
gpg --batch --status-fd 1 --verify "$work/source.tar.xz.asc" "$work/source.tar.xz" > "$work/signature.status"
python3 "$root/scripts/linux-ffmpeg.py" signature "$work/signature.status"
tar -xJf "$work/source.tar.xz" -C "$work"
cd "$work/ffmpeg-$(get version)"
mapfile -t flags < <(python3 -c 'import json,sys; print("\n".join(json.load(open(sys.argv[1]))["configure_flags"]))' "$policy")
# No optional codec/library autodetection or built-in decoder pruning. Enable
# the compatible basic compression libraries and libc iconv explicitly so PNG,
# TIFF and other compressed built-in formats retain their normal support.
# DESTDIR keeps an interrupted installation from ever appearing complete.
./configure --prefix="$prefix" --libdir="$prefix/lib" "${flags[@]}"
python3 "$root/scripts/linux-ffmpeg.py" config config.h
make -j"$jobs"
make DESTDIR="$work/install" install
staged="$work/install$prefix"
mkdir -p "$staged/share/iris-ffmpeg"
cp "$work/"{source.tar.xz,source.tar.xz.asc,signing-key.asc,signature.status} "$staged/share/iris-ffmpeg/"
cp COPYING.LGPLv2.1 config.h config_components.h ffbuild/config.mak "$staged/share/iris-ffmpeg/"
python3 "$root/scripts/linux-ffmpeg.py" record "$staged"
# Refuse races with another builder rather than nesting under/replacing its prefix.
mv -Tn "$staged" "$prefix"
test ! -e "$staged"
