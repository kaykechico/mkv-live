#!/usr/bin/env bash
# Compila o mkv-live para Linux (x86_64).
set -euo pipefail
cd "$(dirname "$0")/.."
. scripts/comum.sh

preparar_asm target/release
# RUSTFLAGS no ambiente anularia as opcoes; a variavel por target soma com o ~/.cargo/config.toml.
env -u RUSTFLAGS -u CARGO_ENCODED_RUSTFLAGS \
  CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS="$REMAP_RUST" \
  CFLAGS="${CFLAGS:-} $REMAP_C" CXXFLAGS="${CXXFLAGS:-} $REMAP_C" \
  cargo build --release
conferir_asm target/release
conferir_caminhos target/release/mkv-live
conferir_linux target/release/mkv-live

mkdir -p dist
cp target/release/mkv-live dist/mkv-live-linux-x86_64
echo "Pronto: dist/mkv-live-linux-x86_64"
