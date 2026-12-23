#!/usr/bin/env bash
# Builds the optional GStreamer decoder library into OUTPUT_DIR (the
# directory named lib beside the executable). Needs GStreamer's development
# files: libgstreamer1.0-dev and libgstreamer-plugins-base1.0-dev on Debian.
set -euo pipefail
out=${1:?usage: build-gst-decoder.sh OUTPUT_DIR}
repo=$(cd "$(dirname "$0")/.." && pwd)
mkdir -p "$out"
read -ra gst < <(pkg-config --cflags --libs gstreamer-app-1.0 gstreamer-video-1.0)
"${CC:-cc}" -O2 -fPIC -shared -Wall -Wextra -Wl,--as-needed -Wl,-soname,libhestia-gst.so.0 \
    -o "$out/libhestia-gst.so.0" "$repo/crates/hestia-media/gst/hestia-gst.c" "${gst[@]}"
