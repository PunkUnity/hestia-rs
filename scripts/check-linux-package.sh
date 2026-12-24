#!/usr/bin/env bash
# Run on each native Linux builder. Keep the user's data and compositor out of the test.
set -euo pipefail
build=$(realpath "${1:?missing build directory}")
image=$(realpath "${2:?missing AppImage}")
work=$(mktemp -d)
cd "$work"
cleanup() {
    if [[ -n ${app:-} ]]; then kill "$app" 2>/dev/null || true; fi
    if [[ -n ${compositor:-} ]]; then kill "$compositor" 2>/dev/null || true; fi
    rm -rf "$work"
}
trap cleanup EXIT
"$image" --appimage-extract >/dev/null
cmp "$build/hestia-app" squashfs-root/AppRun
cmp "$build/lib/libpyrowave-shared.so.0" squashfs-root/usr/bin/lib/libpyrowave-shared.so.0
cmp "$build/lib/libhestia-gst.so.0" squashfs-root/usr/bin/lib/libhestia-gst.so.0
# Libraries every desktop distribution ships. VA-API, EGL, GBM, Vulkan and
# GStreamer are opened at run time so their absence only disables a feature.
allowed='^(ld-linux-[a-z0-9_-]+\.so\.[0-9]|lib(c|m|dl|rt|pthread)\.so\.[0-9]|libgcc_s\.so\.1|libstdc\+\+\.so\.6|libasound\.so\.2|libfontconfig\.so\.1)$'
for binary in "$build/hestia" squashfs-root/AppRun squashfs-root/usr/bin/lib/libpyrowave-shared.so.0; do
    needed=$(readelf -d "$binary" | sed -nE 's/.*\(NEEDED\).*\[(.*)\]/\1/p')
    if unexpected=$(grep -vE "$allowed" <<<"$needed"); then
        echo "$binary needs libraries a desktop may lack:" $unexpected >&2
        exit 1
    fi
    version=$(readelf --version-info "$binary" | grep -oE 'Name: GLIBC_[0-9.]+' | cut -d_ -f2 | sort -V | tail -1)
    echo "$binary requires glibc $version"
    if ! printf '%s\n' "$version" 2.36 | sort -VC; then exit 1; fi
done
unset DISPLAY SLINT_BACKEND
export XDG_RUNTIME_DIR="$work" WAYLAND_DISPLAY=wayland-hestia HESTIA_DATA_DIR="$work/data"
weston --backend=headless-backend.so --no-config --socket="$WAYLAND_DISPLAY" --idle-time=0 >weston.log 2>&1 &
compositor=$!
for _ in {1..100}; do
    [[ -S $WAYLAND_DISPLAY ]] && break
    sleep .1
done
[[ -S $WAYLAND_DISPLAY ]] || { cat weston.log; exit 1; }

# Older and newer libwayland releases print object IDs with @ or #.
# Look for a buffer on the application's own xdg_surface, excluding decorations.
launch() {
    local mode=$1 surface
    # Create the log first: the loop below can read it before the
    # background shell has opened it, and a missing file ends the script.
    : >"$mode.log"
    WAYLAND_DEBUG=1 RUST_LOG=hestia=info ./squashfs-root/AppRun >>"$mode.log" 2>&1 &
    app=$!
    for _ in {1..200}; do
        kill -0 "$app" 2>/dev/null || break
        surface=$(sed -nE 's/.*get_xdg_surface\(.*(wl_surface[@#][0-9]+)\).*/\1/p' "$mode.log" | tail -1)
        if [[ -n $surface ]] && grep -Fq "$surface.attach(wl_buffer" "$mode.log"; then
            kill "$app" 2>/dev/null || true
            wait "$app" || true
            app=
            return
        fi
        sleep .1
    done
    tail -80 "$mode.log" >&2
    exit 1
}
launch default
grep -q 'GPU video colour conversion ready' default.log
# Mask EGL without altering the runner. The client should retry exactly once.
mkdir no-egl
touch no-egl/libEGL.so.1 no-egl/libEGL.so
export LD_LIBRARY_PATH="$work/no-egl${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
launch fallback
[[ $(grep -c 'Retrying with the software renderer' fallback.log) == 1 ]]

# The AppImage itself adds its app menu entry, in a home of its own. CI has no
# FUSE, so the entry must unpack as well; the unpacked app above adds nothing.
export HOME="$work/home" XDG_DATA_HOME="$work/home/share" XDG_DATA_DIRS="$work/none"
entry="$XDG_DATA_HOME/applications/hestia-rs.desktop"
mkdir "$HOME" unpacked
[[ ! -e data/app-menu-added ]]
# Its own process group: the runtime waits for the app as a separate process.
TMPDIR="$work/unpacked" RUST_LOG=hestia=info setsid "$image" --appimage-extract-and-run >menu.log 2>&1 &
app=$!
for _ in {1..200}; do
    [[ -e data/app-menu-added ]] && break
    kill -0 "$app" 2>/dev/null || break
    sleep .1
done
kill -- "-$app" 2>/dev/null || true
wait "$app" || true
app=
[[ -f $entry ]] || { tail -80 menu.log >&2; exit 1; }
cat "$entry"
grep -Fxq 'Name=Hestia' "$entry"
grep -Fxq "Exec=\"$image\" --appimage-extract-and-run" "$entry"
grep -Fxq "TryExec=$image" "$entry"
cmp "$(sed -n 's/^Icon=//p' "$entry")" squashfs-root/hestia-rs.png
