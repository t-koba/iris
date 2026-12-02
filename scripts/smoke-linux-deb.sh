#!/usr/bin/env bash
# Run on a fresh Ubuntu runner: prove the packaged native runtimes load from
# /usr, not the build tree. Both ordinary CI and release packaging use this installed smoke.
set -euo pipefail

desktop_archive= desktop_report=
if [[ ${3:-} == --desktop && ( $# -eq 6 || $# -eq 8 ) ]]; then
    desktop_archive=$(realpath "$4")
    desktop_report=$5
    set -- "$1" "$2" "${@:6}"
fi
if [[ $# -ne 3 && $# -ne 5 ]]; then
    echo "usage: $0 <iris.deb> <AppDir> [--desktop <AppDir tar.gz> <report.json>] <pdf_thumbnail_smoke executable> [<video_thumbnail_smoke executable> <clip>]" >&2
    exit 1
fi
deb=$(realpath "$1")
appdir=$2
smoke=$3
video=${4:-}
clip=${5:-}
repo_root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
test -f "$deb"
test -x "$smoke"
test -f "$appdir/usr/bin/Iris"
test -f "$appdir/usr/lib/iris/libpdfium.so"
# Do not replace a pre-existing package, installation, or smoke executable.
package_status=$(dpkg-query -W -f='${db:Status-Abbrev}' iris 2>/dev/null || :)
if [[ $package_status == i* ]]; then
    echo "package iris is already installed or being installed; refusing to replace it" >&2
    exit 1
fi
for path in /usr/bin/Iris /usr/lib/iris /usr/bin/iris-video-smoke /usr/bin/iris-pdfium-smoke; do
    [[ ! -e $path && ! -L $path ]]
done

install_deb=$deb
snapshot_dir=
install_attempted=0

cleanup() {
    local result=$?
    trap - EXIT
    if (( install_attempted )); then
        sudo rm -f /usr/bin/iris-pdfium-smoke /usr/bin/iris-video-smoke || result=1
        sudo apt-get remove -y iris || result=1
        if [[ -e /usr/lib/iris ]]; then
            test -z "$(find /usr/lib/iris -mindepth 1 -print -quit)" || result=1
        fi
        test ! -e /usr/bin/iris-video-smoke || result=1
        test ! -e /usr/bin/iris-pdfium-smoke || result=1
        test ! -e /usr/bin/Iris || result=1
        test ! -e /usr/lib/iris/libpdfium.so || result=1
    fi
    if [[ -n $snapshot_dir ]]; then
        rm -rf -- "$snapshot_dir" || result=1
    fi
    exit "$result"
}
# Register before apt: even a partially failed installation must be removed.
trap cleanup EXIT
trap 'exit 1' HUP INT TERM
desktop_smoke() {
    xvfb-run --auto-servernum --server-args='-screen 0 1280x800x24 -nolisten tcp' \
        python3 "$repo_root/scripts/linux-desktop-smoke.py" "$@" "$desktop_report"
}
if [[ -n $desktop_archive ]]; then
    rm -f -- "$desktop_report"
    # Test copies of the exact release bytes without depending on mutable
    # staging paths. Only this process writes the copies; _apt needs read access.
    snapshot_dir=$(mktemp -d)
    chmod 0755 "$snapshot_dir"
    install_deb="$snapshot_dir/${deb##*/}"
    cp --reflink=auto -- "$deb" "$desktop_archive" "$snapshot_dir"
fi
[[ $(dpkg-deb -f "$install_deb" Package) == iris ]]
depends=$(dpkg-deb -f "$install_deb" Depends)
system_dependencies=$(<"$appdir/usr/share/doc/iris/system-dependencies.txt")
if [[ "$depends" != "$system_dependencies" ]]; then
    echo "DEB Depends differs from the staged system-dependencies.txt" >&2
    exit 1
fi
if [[ ", $depends, " != *", libxkbcommon-x11-0,"* ]]; then
    echo "DEB does not declare the xkbcommon-dl X11 runtime dependency" >&2
    exit 1
fi
if [[ -n $desktop_archive ]]; then
    # Launch the extracted AppRun before installation can mask a missing DSO.
    desktop_smoke appdir "$snapshot_dir/${desktop_archive##*/}" "$install_deb"
fi
install_attempted=1
sudo apt-get install -y "$install_deb"
test -x /usr/bin/Iris
test -f /usr/share/applications/iris.desktop
test -f /usr/share/doc/iris/pdfium/LICENSE
cmp "$appdir/usr/bin/Iris" /usr/bin/Iris
cmp "$appdir/usr/lib/iris/libpdfium.so" /usr/lib/iris/libpdfium.so
python3 "$repo_root/scripts/linux-ffmpeg.py" check / \
    "${IRIS_LINUX_INSTALLED_AUDIT:-$repo_root/dist/linux/installed-ffmpeg-audit.json}"
if [[ -n $video ]]; then
    test -x "$video"
    test -f "$clip"
    sudo cp "$video" /usr/bin/iris-video-smoke
    sudo chmod 0755 /usr/bin/iris-video-smoke
    sudo patchelf --set-rpath '$ORIGIN/../lib/iris' /usr/bin/iris-video-smoke
    /usr/bin/iris-video-smoke "$clip"
fi
sudo cp "$smoke" /usr/bin/iris-pdfium-smoke
sudo chmod 0755 /usr/bin/iris-pdfium-smoke
sudo patchelf --set-rpath '$ORIGIN/../lib/iris' /usr/bin/iris-pdfium-smoke
/usr/bin/iris-pdfium-smoke

if [[ -n $desktop_archive ]]; then
    # This phase also verifies the original release files still match the report.
    desktop_smoke deb "$desktop_archive" "$deb"
fi
