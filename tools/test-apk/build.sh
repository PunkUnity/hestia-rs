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
export ANDROID_KEY_PASSWORD=${ANDROID_KEY_PASSWORD:-${HESTIA_TEST_KEY_PASSWORD:-}}
find_signing_alias() {
    local key=$1
    [[ -r $key ]] || return 1
    keytool -J-Duser.language=en -J-Duser.country=US -list -v -keystore "$key" \
        -storepass:env ANDROID_KEYSTORE_PASSWORD 2>/dev/null |
        awk -v expected="$expected_signer" '
            /^Alias name: / { alias = substr($0, 13); private_key = 0; leaf = 0 }
            /^Entry type: PrivateKeyEntry$/ { private_key = 1 }
            /^Certificate\[1\]:$/ { leaf = 1 }
            private_key && leaf && /^[[:space:]]*SHA256:/ {
                leaf = 0
                digest = tolower($2)
                gsub(/:/, "", digest)
                if (!found && digest == expected) { print alias; found = 1 }
            }
            END { if (!found) exit 1 }
        '
}

use_matching_keystore() {
    local alias
    alias=$(find_signing_alias "$1") || return 1
    [[ -n $alias ]] || return 1
    ANDROID_KEYSTORE=$(realpath -- "$1") || return 1
    ANDROID_KEY_ALIAS=$alias
}

shopt -s nullglob
key_candidates=(
    "${ANDROID_KEYSTORE:-}"
    "${HESTIA_TEST_KEYSTORE:-}"
    "$HOME/.android/debug.keystore"
    "${XDG_CONFIG_HOME:-$HOME/.config}"/hestia-rs/*.{keystore,jks,p12}
    "$HOME"/hestia-rs*/tools/test-apk/*.{keystore,jks,p12}
    "$HOME"/hestia-test-apk-backup.*/*.{keystore,jks,p12}
)
export ANDROID_KEYSTORE= ANDROID_KEY_ALIAS=
for key in "${key_candidates[@]}"; do
    if [[ -n $key ]] && use_matching_keystore "$key"; then
        break
    fi
done
if [[ -z $ANDROID_KEYSTORE ]]; then
    while IFS= read -r -d '' key; do
        if use_matching_keystore "$key"; then
            break
        fi
    done < <(find "$HOME" -maxdepth 6 \
        \( -type d \( -name .git -o -name .cache -o -name .gradle -o -name .rustup -o -name node_modules -o -name target \) -prune \) -o \
        \( -type f \( -iname '*.keystore' -o -iname '*.jks' -o -iname '*.p12' \) -print0 \) 2>/dev/null)
fi
if [[ -z $ANDROID_KEYSTORE ]]; then
    printf '%s\n' 'No local keystore matched the installed Vulkan APK certificate. The Vulkan APK was not rebuilt.' >&2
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
