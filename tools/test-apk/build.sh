#!/usr/bin/env bash
# Build an in-place update of an existing Hestia Android installation.
# Defaults to Haven's Hestia RS (test) channel and builds arm64.
# HESTIA_SOURCE_DIR selects a different Hestia RS checkout.
# HESTIA_TEST_ABI can select armeabi-v7a for a 32-bit TV.
# HESTIA_INSTALLED_APK optionally supplies the installed base APK for verification.
# With it, the original app ID, signer, and version floor are taken from that APK.
# HESTIA_TEST_INSTALLED_VERSION_CODE can supply an additional version floor.
# Official packages additionally require the original ANDROID_KEYSTORE credentials.
# Usage: tools/test-apk/build.sh [output-dir] (default: apks/ in the source checkout)
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "${HESTIA_SOURCE_DIR:-$here/../..}" && pwd)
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

build_tools="$ANDROID_HOME/build-tools/34.0.0"
variant=${HESTIA_TEST_VARIANT:-test}
package_id=com.mroz59.hestia.rs
expected_signer=a5a2ff634075c2da89b26d83107815cfba69dab712b0dbd8c22b72518c995a1a
installed_code=0
if [[ -n "${HESTIA_INSTALLED_APK:-}" ]]; then
    badging=$("$build_tools/aapt2" dump badging "$HESTIA_INSTALLED_APK")
    installed_package=$(sed -n "s/^package: name='\([^']*\)'.*/\1/p" <<< "$badging")
    installed_code=$(sed -n "s/^package: .* versionCode='\([0-9]*\)'.*/\1/p" <<< "$badging")
    [[ $installed_code =~ ^[1-9][0-9]*$ ]] || { echo "Could not read the installed APK version." >&2; exit 1; }
    signer=$("$build_tools/apksigner" verify --print-certs "$HESTIA_INSTALLED_APK")
    expected_signer=$(sed -n 's/^Signer #[0-9]* certificate SHA-256 digest: //p' <<< "$signer")
    [[ $expected_signer =~ ^[a-f0-9]{64}$ ]] || { echo "The installed APK must have one verified signer." >&2; exit 1; }
    case "$installed_package" in
        "$package_id.test") variant=test ;;
        "$package_id.baseline") variant=baseline ;;
        "$package_id") variant=official ;;
        *) echo "The installed APK is not a supported Hestia RS package." >&2; exit 1 ;;
    esac
fi

case "$variant" in
    test|baseline)
        app_label="Hestia RS ($variant)"
        package_id+=".$variant"
        test_key=${HESTIA_TEST_KEYSTORE:-${XDG_CONFIG_HOME:-$HOME/.config}/hestia-rs/test.keystore}
        if [[ ! -r "$test_key" && -z "${HESTIA_TEST_KEYSTORE:-}" ]]; then
            test_key="$HOME/hestia-rs/tools/test-apk/test.keystore"
            if [[ ! -r "$test_key" ]]; then
                test_key="$here/test.keystore"
            fi
        fi
        export ANDROID_KEYSTORE="$test_key"
        export ANDROID_KEYSTORE_PASSWORD=${HESTIA_TEST_KEYSTORE_PASSWORD:-android}
        export ANDROID_KEY_ALIAS=${HESTIA_TEST_KEY_ALIAS:-androiddebugkey}
        export ANDROID_KEY_PASSWORD=${HESTIA_TEST_KEY_PASSWORD:-}
        ;;
    official)
        : "${HESTIA_INSTALLED_APK:?Provide the installed APK to verify the official app signer}"
        : "${ANDROID_KEYSTORE:?Set ANDROID_KEYSTORE to the original signing file for the installed app}"
        : "${ANDROID_KEYSTORE_PASSWORD:?Set the original keystore password}"
        : "${ANDROID_KEY_ALIAS:?Set the original signing key alias}"
        app_label="Hestia RS"
        ;;
    *) echo "Choose test or baseline, or provide an installed Hestia RS APK." >&2; exit 1 ;;
esac

if [[ ! -r "$ANDROID_KEYSTORE" ]]; then
    echo "The original signing file is unavailable. Set HESTIA_TEST_KEYSTORE for Haven's test app." >&2
    exit 1
fi
export ANDROID_KEYSTORE="$(realpath -- "$ANDROID_KEYSTORE")"
local_signer=$(keytool -exportcert -keystore "$ANDROID_KEYSTORE" -alias "$ANDROID_KEY_ALIAS" \
    -storepass:env ANDROID_KEYSTORE_PASSWORD | sha256sum | cut -d' ' -f1)
if [[ $local_signer != "$expected_signer" ]]; then
    echo "The signing key does not match the installed app. An in-place update requires its original key." >&2
    exit 1
fi

out=$(mkdir -p "${1:-$root/apks}" && cd "${1:-$root/apks}" && pwd)
state_base=${XDG_STATE_HOME:-$HOME/.local/state}
state="$state_base/hestia-rs/builds/$package_id"
# Preserve the lock and version code used by the earlier verified Pixel builder.
if [[ $variant == test ]]; then
    state="$state_base/hestia-rs-test"
fi
mkdir -p "$state"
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
if [[ $abi == arm64-v8a && -x scripts/build-pyrowave.sh ]]; then
    scripts/build-pyrowave.sh "$abi" "$work/jni"
fi
cp scripts/android-package.sh "$work/pkg/scripts/"
cp -r apps/hestia-app/android "$work/pkg/apps/hestia-app/"
manifest="$work/pkg/apps/hestia-app/android/AndroidManifest.xml"
sed -i "s|\"\.HestiaActivity\"|\"com.mroz59.hestia.rs.HestiaActivity\"|g; s|package=\"com.mroz59.hestia.rs\"|package=\"$package_id\"|; s|android:label=\"Hestia RS\"|android:label=\"$app_label\"|" "$manifest"

# The version floor is shared by every ABI and checkout for this app ID.
version=$(grep -m1 '^version' Cargo.toml | cut -d'"' -f2)
code=$(( ($(date +%s) - 1767225600) / 60 + 1 ))
exec 9>"$state/build.lock"
flock 9
version_state="$state/version-code"
last_code=0
if [[ -e "$version_state" ]]; then
    read -r last_code < "$version_state"
    [[ $last_code =~ ^[1-9][0-9]{0,9}$ ]] || { echo "Invalid saved version code." >&2; exit 1; }
fi
if (( code <= last_code )); then code=$((last_code + 1)); fi
if (( code <= installed_code )); then code=$((installed_code + 1)); fi
floor=${HESTIA_TEST_INSTALLED_VERSION_CODE:-0}
[[ $floor =~ ^(0|[1-9][0-9]{0,9})$ ]] || { echo "Invalid installed version code." >&2; exit 1; }
if (( code <= floor )); then code=$((floor + 1)); fi
if (( code <= 0 || code > 2100000000 )); then
    echo "No permitted Android version code remains for this package." >&2
    exit 1
fi

bash "$work/pkg/scripts/android-package.sh" "$work/jni" "$work/apks" "$code" "$version-$variant+$commit"
apk="$work/apks/hestia-rs-android-$abi.apk"
badging=$("$build_tools/aapt2" dump badging "$apk")
signer=$("$build_tools/apksigner" verify --print-certs "$apk")
actual_signer=$(sed -n 's/^Signer #[0-9]* certificate SHA-256 digest: //p' <<< "$signer")
if [[ $badging != "package: name='$package_id' versionCode='$code'"* || $actual_signer != "$expected_signer" ]]; then
    echo "The built APK failed the package ID, version code or signing verification." >&2
    exit 1
fi

name="hestia-rs-$variant-$apk_suffix"
printf '%s\n' "$code" > "$version_state.new"
mv -f -- "$version_state.new" "$version_state"
cp "$apk" "$out/$name.apk.new"
mv -f -- "$out/$name.apk.new" "$out/$name.apk"
printf '%s\n' "$app_label $version-$variant+$commit, $abi, branch $branch, version code $code" | tee "$out/$name.txt"
echo "APK: $out/$name.apk"
