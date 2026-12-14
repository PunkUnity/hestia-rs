#!/usr/bin/env bash
# Build an in-place update for the Pixel's Hestia Vulkan Alpha installation.
set -euo pipefail

root=$(cd "$(dirname "$0")/../.." && pwd)
cd "$root"
package=com.punkunity.hestia.vulkan
expected_signer=${HESTIA_VULKAN_SIGNER_SHA256:-}
if [[ ! $expected_signer =~ ^[[:xdigit:]]{64}$ ]]; then
    printf '%s\n' 'Set HESTIA_VULKAN_SIGNER_SHA256 to the installed Vulkan APK certificate SHA-256.' >&2
    exit 1
fi
expected_signer=${expected_signer,,}
if ! grep -Fq "package=\"$package\"" apps/hestia-app/android/AndroidManifest.xml; then
    printf '%s\n' 'This checkout does not have the Hestia Vulkan Alpha manifest.' >&2
    exit 1
fi

export ANDROID_HOME=${ANDROID_HOME:-$HOME/Android/Sdk}
export JAVA_HOME=${JAVA_HOME:-/usr/lib/jvm/java-17-openjdk}
export PATH="$JAVA_HOME/bin:$PATH"
export ANDROID_NDK_HOME="$ANDROID_HOME/ndk/30.0.16248370"
export ANDROID_NDK_ROOT=$ANDROID_NDK_HOME ANDROID_NDK=$ANDROID_NDK_HOME
export ANDROID_NDK_LATEST_HOME=$ANDROID_NDK_HOME ANDROID_NDK_PATH=$ANDROID_NDK_HOME NDK_HOME=$ANDROID_NDK_HOME
export ANDROID_JAR="$ANDROID_HOME/platforms/android-34/android.jar"
tools="$ANDROID_HOME/build-tools/34.0.0"
for need in "$ANDROID_NDK_HOME" "$ANDROID_JAR" "$tools/aapt2" "$tools/apksigner"; do
    if [[ ! -e $need ]]; then
        printf 'Missing Android build input %s\n' "$need" >&2
        exit 1
    fi
done

export ANDROID_KEYSTORE_PASSWORD=${ANDROID_KEYSTORE_PASSWORD:-${HESTIA_TEST_KEYSTORE_PASSWORD:-android}}
export ANDROID_KEY_ALIAS=${ANDROID_KEY_ALIAS:-${HESTIA_TEST_KEY_ALIAS:-androiddebugkey}}
key_matches() {
    local key=$1 certificate_hash
    [[ -r $key ]] || return 1
    LC_ALL=C keytool -list -v -keystore "$key" -alias "$ANDROID_KEY_ALIAS" \
        -storepass:env ANDROID_KEYSTORE_PASSWORD 2>/dev/null | grep -Fx 'Entry type: PrivateKeyEntry' >/dev/null || return 1
    certificate_hash=$(keytool -exportcert -keystore "$key" -alias "$ANDROID_KEY_ALIAS" \
        -storepass:env ANDROID_KEYSTORE_PASSWORD 2>/dev/null | sha256sum) || return 1
    [[ ${certificate_hash%% *} == "$expected_signer" ]]
}

shopt -s nullglob
key_candidates=(
    "${ANDROID_KEYSTORE:-}"
    "${HESTIA_TEST_KEYSTORE:-}"
    "${XDG_CONFIG_HOME:-$HOME/.config}"/hestia-rs/*.keystore
    "$HOME"/hestia-rs*/tools/test-apk/*.keystore
    "$HOME"/hestia-test-apk-backup.*/test.keystore
)
export ANDROID_KEYSTORE=
for key in "${key_candidates[@]}"; do
    if key_matches "$key"; then
        ANDROID_KEYSTORE=$(realpath -- "$key")
        break
    fi
done
if [[ -z $ANDROID_KEYSTORE ]]; then
    printf '%s\n' 'The installed Vulkan signing key was not found. Set ANDROID_KEYSTORE to your existing Vulkan keystore and check its alias and password.' >&2
    exit 1
fi

min_code=${HESTIA_VULKAN_MIN_VERSION_CODE:-0}
if [[ ! $min_code =~ ^[0-9]{1,10}$ ]] || (( 10#$min_code >= 2100000000 )); then
    printf '%s\n' 'HESTIA_VULKAN_MIN_VERSION_CODE must be an Android version code below 2100000000.' >&2
    exit 1
fi

out=$(mkdir -p "${1:-$root/apks}" && cd "${1:-$root/apks}" && pwd)
work=$(mktemp -d "$out/.hestia-vulkan.XXXXXX")
trap 'rm -rf -- "$work"' EXIT
export HESTIA_BUILD_ID=$(git rev-parse HEAD)
cargo ndk -t arm64-v8a --platform 26 -o "$work/jni" build --release -p hestia-app --lib
scripts/build-pyrowave.sh arm64-v8a "$work/jni/arm64-v8a"

apk="$out/hestia-rs-vulkan-arm64.apk"
exec 9>"$out/.hestia-vulkan.lock"
flock 9
code=$(date +%s)
if (( code <= 10#$min_code )); then
    code=$((10#$min_code + 1))
fi
if [[ -f $apk ]]; then
    previous=$("$tools/aapt2" dump badging "$apk" | sed -n "s/^package: .*versionCode='\([0-9]\+\)'.*/\1/p")
    if [[ $previous =~ ^[0-9]{1,10}$ ]] && (( code <= 10#$previous )); then
        code=$((10#$previous + 1))
    fi
fi
if (( code > 2100000000 )); then
    printf '%s\n' 'The calculated version code exceeds the Android limit.' >&2
    exit 1
fi

version=$(awk -F '"' '/^version = / {print $2; exit}' Cargo.toml)
scripts/android-package.sh "$work/jni" "$work/apks" "$code" "$version-vulkan+${HESTIA_BUILD_ID:0:7}"
candidate="$work/apks/hestia-rs-android-arm64-v8a.apk"
if ! "$tools/apksigner" verify --print-certs "$candidate" | grep -Fx "Signer #1 certificate SHA-256 digest: $expected_signer" >/dev/null; then
    printf '%s\n' 'The packaged APK does not match the installed Vulkan signing certificate.' >&2
    exit 1
fi
if ! "$tools/aapt2" dump badging "$candidate" | grep -F "package: name='$package' versionCode='$code'" >/dev/null; then
    printf '%s\n' 'The packaged APK has an unexpected app ID or version code.' >&2
    exit 1
fi
mv -f -- "$candidate" "$apk"
printf 'Hestia Vulkan Alpha %s, version code %s\nAPK: %s\n' "${HESTIA_BUILD_ID:0:7}" "$code" "$apk"
