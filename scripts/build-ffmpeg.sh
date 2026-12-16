#!/usr/bin/env bash
# Builds the small, static FFmpeg that Hestia links for Vulkan Video decoding
# (H.264, HEVC and AV1 through FFmpeg's Vulkan hwaccels), so users need no
# FFmpeg of their own. Only libc is needed at run time: FFmpeg opens the
# Vulkan loader (libvulkan.so.1) itself when a stream uses it.
#
# Usage: scripts/build-ffmpeg.sh <prefix>
# The prefix gets include/, lib/libavcodec.a and lib/libavutil.a. An existing
# build of the same versions is kept.
set -euo pipefail

FFMPEG_VERSION=9.1
FFMPEG_SHA256=1a4d394ae63d190a526cd052eb4415c156b5c5e2df37efab41a7de0b8fde2433
# FFmpeg 9.1 builds against these headers; newer ones dropped a name it uses.
VULKAN_HEADERS_TAG=v1.4.365
VULKAN_HEADERS_COMMIT=c46850864f4661461b0f6cb9922c058ffea4915e

prefix="$(realpath -m "${1:?usage: $0 <prefix>}")"
stamp="$prefix/.hestia-ffmpeg-$FFMPEG_VERSION-$VULKAN_HEADERS_TAG"
if [[ -f "$stamp" ]]; then
    exit 0
fi

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

curl -sSfL -o "$work/ffmpeg.tar.xz" "https://ffmpeg.org/releases/ffmpeg-$FFMPEG_VERSION.tar.xz"
echo "$FFMPEG_SHA256  $work/ffmpeg.tar.xz" | sha256sum -c --quiet -
tar -xf "$work/ffmpeg.tar.xz" -C "$work"

git clone -q --depth 1 --branch "$VULKAN_HEADERS_TAG" \
    https://github.com/KhronosGroup/Vulkan-Headers "$work/vulkan-headers"
actual="$(git -C "$work/vulkan-headers" rev-parse HEAD)"
if [[ "$actual" != "$VULKAN_HEADERS_COMMIT" ]]; then
    echo "Vulkan-Headers $VULKAN_HEADERS_TAG is $actual, expected $VULKAN_HEADERS_COMMIT" >&2
    exit 1
fi
mkdir -p "$prefix/include"
cp -r "$work/vulkan-headers/include/." "$prefix/include/"

# The decoding runs on the GPU, so FFmpeg's x86 assembly only speeds up
# bitstream parsing. Build without it where nasm is missing.
asm=()
case "$(uname -m)" in
    x86_64 | i?86)
        if ! command -v nasm >/dev/null; then
            echo "nasm not found: building FFmpeg without x86 assembly" >&2
            asm=(--disable-x86asm)
        fi
        ;;
esac

cd "$work/ffmpeg-$FFMPEG_VERSION"
./configure "${asm[@]}" \
    --prefix="$prefix" \
    --pkg-config=false \
    --extra-cflags="-I$prefix/include" \
    --disable-everything --disable-autodetect \
    --disable-programs --disable-doc --disable-network \
    --disable-avdevice --disable-avformat --disable-avfilter \
    --disable-swscale --disable-swresample \
    --disable-shared --enable-static --enable-pic \
    --enable-vulkan \
    --enable-decoder=h264,hevc,av1 \
    --enable-parser=h264,hevc,av1 \
    --enable-hwaccel=h264_vulkan,hevc_vulkan,av1_vulkan \
    >/dev/null
make -s -j"$(nproc)"
make -s install
touch "$stamp"
