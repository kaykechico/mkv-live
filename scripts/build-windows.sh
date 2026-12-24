#!/usr/bin/env bash
# Cross-compila o mkv-live para Windows (x86_64) a partir do Linux.
#
# AVISO DE LICENCA: o cargo-xwin baixa o CRT e o SDK do Windows da Microsoft
# na primeira execucao (varios centenas de MB). Rodar este script significa
# aceitar a licenca da Microsoft para esses arquivos.
set -euo pipefail
cd "$(dirname "$0")/.."

. scripts/comum.sh

TARGET=x86_64-pc-windows-msvc

command -v clang >/dev/null || { echo "ERRO: clang ausente (sudo pacman -S clang lld)." >&2; exit 1; }
command -v lld >/dev/null || command -v ld.lld >/dev/null \
  || { echo "ERRO: lld ausente (sudo pacman -S clang lld)." >&2; exit 1; }
command -v llvm-rc >/dev/null || { echo "ERRO: llvm-rc ausente (sudo pacman -S llvm)." >&2; exit 1; }

# A pausa e a janela para cancelar antes de aceitar a licenca; as checagens acima falham antes dela.
# Com o CRT ja no cache (marcado por xwin/DONE) a licenca ja foi aceita.
XWIN_CACHE=${XWIN_CACHE_DIR:-${XDG_CACHE_HOME:-$HOME/.cache}/cargo-xwin}
if [ ! -f "$XWIN_CACHE/xwin/DONE" ]; then
  echo "AVISO: o cargo-xwin vai baixar o CRT e o SDK do Windows da Microsoft."
  echo "Continuar significa aceitar a licenca da Microsoft. Ctrl+C para cancelar (5 s)."
  sleep 5
fi

rustup target add "$TARGET"
command -v cargo-xwin >/dev/null || cargo install --locked cargo-xwin
preparar_asm "target/$TARGET/release" --target "$TARGET"
# CRT estatico: sem ele o app nao abre num Windows sem o Visual C++ Redistributable.
# RUSTFLAGS no ambiente anularia a opcao.
# /guard:cf: o decodificador em C le dados vindos da rede.
# O cargo-xwin leva CL_FLAGS so ao C/C++ do Windows; o clang-cl exige o prefixo /clang:.
env -u RUSTFLAGS -u CARGO_ENCODED_RUSTFLAGS \
  CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS="-C target-feature=+crt-static -C control-flow-guard=yes $REMAP_RUST" \
  CL_FLAGS="${CL_FLAGS:-} /guard:cf /clang:${REMAP_C// / /clang:}" \
  cargo xwin build --release --target "$TARGET"
conferir_asm "target/$TARGET/release"
conferir_caminhos "target/$TARGET/release/mkv-live.exe"

if grep -qa 'VCRUNTIME140.dll' "target/$TARGET/release/mkv-live.exe"; then
  echo "ERRO: o .exe saiu com o CRT dinamico." >&2; exit 1
fi

mkdir -p dist
cp "target/$TARGET/release/mkv-live.exe" dist/mkv-live-windows-x86_64.exe
echo "Pronto: dist/mkv-live-windows-x86_64.exe"
