#!/usr/bin/env bash
# Gera o APK espectador (Android arm64) a partir de android/ (derivado do demo do iroh-live).
set -euo pipefail
cd "$(dirname "$0")/.."

. scripts/comum.sh

# Pre-requisitos
export ANDROID_HOME="${ANDROID_HOME:-$HOME/Android/Sdk}"
[ -d "$ANDROID_HOME" ] || falta "Android SDK nao encontrado em $ANDROID_HOME (defina ANDROID_HOME)."
ndk_ok=
for d in "$ANDROID_HOME"/ndk/*/; do
  v=$(basename "$d"); v=${v%%.*}
  case $v in ''|*[!0-9]*) continue ;; esac
  [ "$v" -ge 28 ] && ndk_ok=1
done
[ -n "$ndk_ok" ] || falta "NDK 28 ou mais novo nao encontrado em $ANDROID_HOME/ndk/ (instale com sdkmanager)."
command -v java >/dev/null || falta "java nao encontrado (precisa do JDK 17+)."
jv=$(java -version 2>&1 | grep -m1 'version "' | sed 's/.*"\([0-9]*\)[."].*/\1/')
[ "${jv:-0}" -ge 17 ] || falta "java 17+ necessario (encontrado: ${jv:-desconhecido})."
command -v cargo-ndk >/dev/null || falta "cargo-ndk ausente (cargo install --locked cargo-ndk)."
command -v cargo-make >/dev/null || falta "cargo-make ausente (cargo install --locked cargo-make)."
rustup target list --installed | grep -qx aarch64-linux-android \
  || falta "target Rust ausente (rustup target add aarch64-linux-android)."

# O gradle-wrapper.jar ja esta em android/gradle/wrapper (o upstream o ignora).
[ -f android/gradle/wrapper/gradle-wrapper.jar ] \
  || falta "android/gradle/wrapper/gradle-wrapper.jar ausente."

mkdir -p android/rust/target
rustc --test --edition 2024 android/rust/src/status.rs -o android/rust/target/status-teste
android/rust/target/status-teste
rustc --test --edition 2024 vendor/moq-video/src/decode/backend/mediacodec/wait.rs -o android/rust/target/wait-teste
android/rust/target/wait-teste
# As opcoes vao por target: o cargo-ndk acrescenta as dele ao CFLAGS e liga por um wrapper proprio.
(cd android && ./gradlew :app:testReleaseUnitTest \
  && env -u RUSTFLAGS -u CARGO_ENCODED_RUSTFLAGS \
    CARGO_TARGET_AARCH64_LINUX_ANDROID_RUSTFLAGS="$REMAP_RUST" \
    "CFLAGS_aarch64-linux-android=$REMAP_C" "CXXFLAGS_aarch64-linux-android=$REMAP_C" \
    cargo make apk)
unzip -p android/app/build/outputs/apk/release/app-release.apk '*.so' | conferir_caminhos -

mkdir -p dist
cp android/app/build/outputs/apk/release/app-release.apk dist/mkv-live-android-arm64.apk
echo "Pronto: dist/mkv-live-android-arm64.apk"
