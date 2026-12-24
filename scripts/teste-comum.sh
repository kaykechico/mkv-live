#!/usr/bin/env bash
# Teste das checagens de comum.sh, sem compilar nada.
set -euo pipefail
cd "$(dirname "$0")/.."
. scripts/comum.sh
t=$(mktemp -d)
trap 'rm -rf "$t"' EXIT

mkdir -p "$t/build/openh264-sys2/a/run" "$t/build/openh264-sys2-b"
if asm_falhou "$t/nada"; then falta "sem build nao e falha"; fi
echo 'Failed to compile NASM files, not using any assembly.' > "$t/build/openh264-sys2/a/run/stdout"
asm_falhou "$t" || falta "layout novo nao detectado"
sleep 0.1; echo ok > "$t/build/openh264-sys2-b/output"
asm_falhou "$t" || falta "uma saida ruim entre boas conta"
mv "$t/build/openh264-sys2/a/run/stdout" "$t/build/openh264-sys2/a/run/outro"
if asm_falhou "$t"; then falta "so saidas boas nao sao falha"; fi
echo 'Failed to compile NASM files' > "$t/build/openh264-sys2-b/output"
asm_falhou "$t" || falta "layout antigo nao detectado"

echo limpo > "$t/limpo"
echo "$HOME/.cargo/x.rs" > "$t/sujo"
conferir_caminhos "$t/limpo"
echo "$(pwd -P)/src/x.rs" > "$t/projeto"
if (conferir_caminhos "$t/projeto") 2>/dev/null; then falta "caminho do projeto passou"; fi
if (conferir_caminhos "$t/sujo") 2>/dev/null; then falta "caminho pessoal passou"; fi
if (conferir_caminhos "$t/nao-existe") 2>/dev/null; then falta "arquivo ausente passou"; fi
# Um CARGO_TARGET_DIR de fora faria os scripts copiarem um binario velho de target/.
(export CARGO_TARGET_DIR=/x CARGO_BUILD_TARGET_DIR=/y CARGO_BUILD_TARGET=z
 . scripts/comum.sh
 [ -z "${CARGO_TARGET_DIR+x}${CARGO_BUILD_TARGET_DIR+x}${CARGO_BUILD_TARGET+x}" ]) \
  || falta "pasta de build do ambiente passou"

# conferir_linux com um readelf de mentira: $t/v versoes exigidas, $t/s simbolos, $t/n notas.
readelf() {
  case $1 in -V) cat "$t/v" ;; --dyn-syms) cat "$t/s" ;; -n) cat "$t/n" ;; *) return 1 ;; esac
}
# $1: o que a mensagem de erro tem que citar.
reprova() {
  local msg
  if msg=$(conferir_linux bin 2>&1); then falta "passou o que devia reprovar: $1"; fi
  [[ $msg == *"$1"* ]] || falta "a mensagem nao citou $1: $msg"
}
boas() {
  cat > "$t/v" <<'E'
  0x0010:   Name: GLIBC_2.2.5  Flags: none  Version: 2
  0x0020:   Name: GLIBC_2.34  Flags: none  Version: 3
  0x0030:   Name: GLIBC_2.39  Flags: WEAK  Version: 4
  0x0040:   Name: GCC_3.0  Flags: none  Version: 5
E
  cat > "$t/s" <<'E'
     1: 0000000000000000     0 FUNC    GLOBAL DEFAULT  UND fmod@GLIBC_2.2.5 (2)
     2: 0000000000000000     0 FUNC    WEAK   DEFAULT  UND pidfd_getpid@GLIBC_2.39 (4)
E
  echo '      Properties: x86 ISA needed: x86-64-baseline, x86 ISA used: x86-64-v3' > "$t/n"
}

boas
conferir_linux bin || falta "binario bom reprovado"
echo '  0x0050:   Name: GLIBC_2.38  Flags: none  Version: 6' >> "$t/v"
echo '     3: 0000000000000000     0 FUNC    GLOBAL DEFAULT  UND fmodf@GLIBC_2.38 (6)' >> "$t/s"
reprova fmodf@GLIBC_2.38
# Simbolo fraco sem a versao marcada como fraca: o carregador recusa mesmo assim.
boas; sed -i 's/WEAK  Version/none  Version/' "$t/v"
reprova pidfd_getpid@GLIBC_2.39
boas; echo '  0x0050:   Name: GLIBC_ABI_DT_RELR  Flags: none  Version: 6' >> "$t/v"
reprova GLIBC_ABI_DT_RELR
boas; echo '      Properties: x86 ISA needed: x86-64-baseline, x86-64-v2, x86-64-v3' > "$t/n"
reprova x86-64-v3
boas; rm "$t/n"
reprova "nao deu para ler"
unset -f readelf
echo OK
