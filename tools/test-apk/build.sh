#!/usr/bin/env bash
# Build a "Hestia RS (test)" APK for the Pixel or a 32-bit Android TV.
#
# The test app has its own ID (com.mroz59.hestia.rs.test), so it installs
# beside the official nightly, and every build is signed with the same test
# key from the existing local test build with a higher version code, so it installs over
# the previous test build and keeps its pairing and settings.
#
# Needs Android SDK 34, NDK 30, JDK 17, rustup, and cargo-ndk.
# HESTIA_TEST_ABI selects arm64-v8a (default) or armeabi-v7a.
#
# HESTIA_TEST_VARIANT=baseline builds "Hestia RS (baseline)"
# (com.mroz59.hestia.rs.baseline) instead: a third app for A/B runs, so a
# build without a change can sit beside the test build and the nightly.
#
# Set HESTIA_TEST_KEYSTORE to the existing test app signing file.
# Usage: tools/test-apk/build.sh [output-dir]   (default: apks/)
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/../.." && pwd)
out=$(mkdir -p "${1:-$root/apks}" && cd "${1:-$root/apks}" && pwd)

: "${HESTIA_TEST_KEYSTORE:?Set HESTIA_TEST_KEYSTORE to the existing test signing file}"
if [[ ! -r "$HESTIA_TEST_KEYSTORE" ]]; then
    printf 'The existing test signing file is unavailable.\n' >&2
    exit 1
fi
ANDROID_KEYSTORE=$(realpath -- "$HESTIA_TEST_KEYSTORE")
export ANDROID_KEYSTORE ANDROID_KEYSTORE_PASSWORD=android

: "${ANDROID_HOME:=$HOME/Android/Sdk}"
ndk_version=30.0.16248370
export ANDROID_HOME
export ANDROID_NDK_HOME="$ANDROID_HOME/ndk/$ndk_version"
export ANDROID_NDK_ROOT=$ANDROID_NDK_HOME ANDROID_NDK=$ANDROID_NDK_HOME NDK_HOME=$ANDROID_NDK_HOME
export ANDROID_JAR="$ANDROID_HOME/platforms/android-34/android.jar"
# d8 from build-tools 34 can't read class files from newer JDKs.
if [ -z "${JAVA_HOME:-}" ]; then
    for jdk in /usr/lib/jvm/java-17-openjdk /usr/lib/jvm/java-17-openjdk-amd64; do
        [ -d "$jdk" ] && export JAVA_HOME=$jdk && break
    done
fi
[ -n "${JAVA_HOME:-}" ] && export PATH="$JAVA_HOME/bin:$PATH"
for need in "$ANDROID_NDK_HOME" "$ANDROID_JAR" "$ANDROID_HOME/build-tools/34.0.0"; do
    [ -e "$need" ] || { echo "Missing Android build dependency $need" >&2; exit 1; }
done

abi=${HESTIA_TEST_ABI:-arm64-v8a}
case "$abi" in
    arm64-v8a)
        rust_target=aarch64-linux-android
        apk_suffix=arm64
        ;;
    armeabi-v7a)
        rust_target=armv7-linux-androideabi
        apk_suffix=armeabi-v7a
        ndk_lib="$ANDROID_NDK_HOME/toolchains/llvm/prebuilt/linux-x86_64/lib"
        if [[ -z "${LIBCLANG_PATH:-}" && -r "$ndk_lib/libclang.so" ]]; then
            export LIBCLANG_PATH="$ndk_lib"
        fi
        ;;
    *)
        printf 'Choose arm64-v8a or armeabi-v7a. Received %s.\n' "$abi" >&2
        exit 2
        ;;
esac

variant=${HESTIA_TEST_VARIANT:-test}
case $variant in
    test) app_label="Hestia RS (test)" ;;
    baseline) app_label="Hestia RS (baseline)" ;;
    *) echo "unknown HESTIA_TEST_VARIANT $variant (test or baseline)" >&2; exit 1 ;;
esac

cd "$root"
commit=$(git rev-parse --short=7 HEAD)
branch=$(git rev-parse --abbrev-ref HEAD)
[ "$branch" = HEAD ] && branch=${GITHUB_REF_NAME:-detached}
# Settings → About shows "Hestia RS <version> (<commit>)".
export HESTIA_BUILD_ID=$commit
if ! rustup target list --installed | grep -Fxq "$rust_target"; then
    rustup target add "$rust_target"
fi
cargo ndk -t "$abi" --platform 26 build --release -p hestia-app --lib

target_dir=${CARGO_TARGET_DIR:-$root/target}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
mkdir -p "$work/jni/$abi" "$work/pkg/scripts" "$work/pkg/apps/hestia-app"
cp "$target_dir/$rust_target/release/libhestia_app.so" "$work/jni/$abi/"
cp scripts/android-package.sh "$work/pkg/scripts/"
cp -r apps/hestia-app/android "$work/pkg/apps/hestia-app/"
# The activity class keeps its Java package (com.mroz59.hestia.rs), so its
# short manifest name must be made absolute before the app ID changes.
sed -i "s|\"\.HestiaActivity\"|\"com.mroz59.hestia.rs.HestiaActivity\"|g; s|package=\"com.mroz59.hestia.rs\"|package=\"com.mroz59.hestia.rs.$variant\"|; s|android:label=\"Hestia RS\"|android:label=\"$app_label\"|" \
    "$work/pkg/apps/hestia-app/android/AndroidManifest.xml"

version=$(grep -m1 '^version' Cargo.toml | cut -d'"' -f2)
# Minutes since 2026-01-01: always higher than the last build's.
code=$(( ($(date +%s) - 1767225600) / 60 ))
bash "$work/pkg/scripts/android-package.sh" "$work/jni" "$work/apks" "$code" "$version-$variant+$commit"
name="hestia-rs-$variant-$apk_suffix"
cp "$work/apks/hestia-rs-android-$abi.apk" "$out/$name.apk"
printf '%s\n' "$app_label $version-$variant+$commit, $abi, branch $branch, version code $code" | tee "$out/$name.txt"
echo "APK: $out/$name.apk"
