#!/usr/bin/env bash
# Build a verified ARM64 update of the existing local Hestia RS (test) app.
set -euo pipefail

root=$(git -C "$(dirname "$0")" rev-parse --show-toplevel)
installer_revision=a31256dc6b51e4c13eda6f887d6fa83c332e085b
key_blob=b945e6c1d18fe7dd4e99738e7e1172c5648b51af
signer=a5a2ff634075c2da89b26d83107815cfba69dab712b0dbd8c22b72518c995a1a

export ANDROID_HOME="${ANDROID_HOME:-$HOME/Android/Sdk}"
export JAVA_HOME="${JAVA_HOME:-/usr/lib/jvm/java-17-openjdk}"
export PATH="$JAVA_HOME/bin:$PATH"
tools="$ANDROID_HOME/build-tools/34.0.0"
for executable in "$JAVA_HOME/bin/java" "$tools/aapt2" "$tools/apksigner"; do
    if [[ ! -x "$executable" ]]; then
        printf 'Missing Android build tool: %s\n' "$executable" >&2
        exit 1
    fi
done

cd "$root"
if ! git cat-file -e "$installer_revision^{commit}" 2>/dev/null; then
    git fetch --quiet --no-tags https://github.com/PunkUnity/hestia-rs.git test/hdt-hdr
fi
work=$(mktemp -d "$root/tools/.pixel-update.XXXXXXXX")
trap 'rm -rf -- "$work"' EXIT
git show "$installer_revision:tools/test-apk/build.sh" > "$work/build.sh"
key_file=${HESTIA_TEST_KEYSTORE:-$HOME/hestia-rs/tools/test-apk/test.keystore}
if [[ -r "$key_file" && $(git hash-object "$key_file") == "$key_blob" ]]; then
    ln -s -- "$(realpath "$key_file")" "$work/test.keystore"
else
    # Reuse the exact test signing file from the established test build.
    (umask 077; git cat-file blob "$key_blob" > "$work/test.keystore")
fi

state_dir="${XDG_STATE_HOME:-$HOME/.local/state}/hestia-rs-test"
mkdir -p "$state_dir"
exec 9> "$state_dir/build.lock"
flock 9
floor=${HESTIA_TEST_INSTALLED_VERSION_CODE:-485112}
last=0
if [[ -r "$state_dir/version-code" ]]; then
    last=$(<"$state_dir/version-code")
fi
if [[ ! "$floor" =~ ^[0-9]{1,10}$ || ! "$last" =~ ^[0-9]{1,10}$ ]]; then
    printf 'The installed and last verified version codes must be integers.\n' >&2
    exit 1
fi
code=$(( ($(date +%s) - 1767225600) / 60 ))
if (( code <= 10#$floor )); then code=$((10#$floor + 1)); fi
if (( code <= 10#$last )); then code=$((10#$last + 1)); fi
if (( code > 2100000000 )); then
    printf 'The next version code exceeds Android’s supported range.\n' >&2
    exit 1
fi

# The pinned helper normally uses minutes since 2026. Use the monotonic code
# selected above, retaining its established app ID and packaging procedure.
test "$(grep -c '^code=' "$work/build.sh")" -eq 1
sed -i "s/^code=.*/code=$code/" "$work/build.sh"
HESTIA_TEST_VARIANT=test bash "$work/build.sh" "$work/apks" | sed '/^APK: /d'

apk="$work/apks/hestia-rs-test-arm64.apk"
badging=$("$tools/aapt2" dump badging "$apk")
if ! grep -Fq "package: name='com.mroz59.hestia.rs.test' versionCode='$code' " <<<"$badging"; then
    printf 'APK package or version code differs from the expected update.\n' >&2
    exit 1
fi
certificate=$("$tools/apksigner" verify --print-certs "$apk" | sed -n 's/^Signer #1 certificate SHA-256 digest: //p')
if [[ "$certificate" != "$signer" ]]; then
    printf 'APK signer differs from the existing Pixel test signer.\n' >&2
    exit 1
fi

mkdir -p "$root/apks"
mv -- "$apk" "$root/apks/hestia-rs-test-arm64.apk"
printf '%s\n' "$code" > "$state_dir/version-code.new"
mv -- "$state_dir/version-code.new" "$state_dir/version-code"
printf 'Verified Pixel update, version code %s\nAPK: %s\n' "$code" "$root/apks/hestia-rs-test-arm64.apk"
