# Comum aos scripts de build. Usar com source, ja na raiz do projeto.

falta() { echo "ERRO: $1" >&2; exit 1; }

# Os scripts copiam de target/ no proprio projeto; uma pasta ou um target vindos do ambiente deixariam
# ali um binario velho. shortcut: nao cobre build.target-dir nem build.target num config.toml do cargo.
unset CARGO_TARGET_DIR CARGO_BUILD_TARGET_DIR CARGO_BUILD_TARGET

# Caminhos pessoais fora dos binarios (Rust e C/C++). shortcut: nao aceita caminho com espaco.
de_cargo=${CARGO_HOME:-$HOME/.cargo}
de_rustup=${RUSTUP_HOME:-$HOME/.rustup}
# O cargo passa ao compilador o caminho real do projeto, sem links simbolicos.
projeto=$(pwd -P)
REMAP_RUST="--remap-path-prefix=$de_cargo=/cargo --remap-path-prefix=$de_rustup=/rustup --remap-path-prefix=$projeto=/mkv-live"
REMAP_C="-ffile-prefix-map=$de_cargo=/cargo -ffile-prefix-map=$de_rustup=/rustup -ffile-prefix-map=$projeto=/mkv-live"

# $@: arquivos ja compilados; para .so de um APK, passar "-" e mandar pela entrada.
conferir_caminhos() {
  local n
  n=$(cat -- "$@" | { grep -acF -e "$HOME" -e "$(cd "$HOME" && pwd -P)" -e "$projeto" || [ $? = 1 ]; }) \
    || falta "nao deu para ler o binario a conferir."
  [ "$n" = 0 ] || falta "o binario contem caminhos de $HOME ($n linhas)."
}

# $1: binario Linux. Reprova o que o impede de abrir em distro com glibc 2.34 ou em processador sem v2.
conferir_linux() {
  local versoes simbolos notas ruins
  versoes=$(LC_ALL=C readelf -V -W -- "$1") && simbolos=$(LC_ALL=C readelf --dyn-syms -W -- "$1") \
    && notas=$(LC_ALL=C readelf -n -W -- "$1") || falta "nao deu para ler o binario a conferir."
  # O carregador confere a lista de versoes exigidas, nao os simbolos: um simbolo fraco so e
  # inofensivo se a versao dele tambem estiver marcada como fraca (o mold nao marca).
  ruins=$(awk '$2 == "Name:" && $3 ~ /^GLIBC_/ && !/Flags: WEAK/ {
      v = substr($3, 7); split(v, n, ".")
      if ((v !~ /^[0-9]/ || n[1] > 2 || (n[1] == 2 && n[2] > 34)) && !visto[$3]++) printf "%s ", $3
    }' <<<"$versoes")
  if [ -n "$ruins" ]; then
    simbolos=$(awk -v r="$ruins" 'BEGIN { split(r, a, " "); for (i in a) ruim[a[i]] = 1 }
      split($8, s, "@") == 2 && ruim[s[2]] { printf "%s ", $8 }' <<<"$simbolos")
    falta "o binario exige mais que a glibc 2.34: $ruins(${simbolos% })."
  fi
  notas=$(grep -oE 'ISA needed: (x86-64-(baseline|v[234])(, )?)+' <<<"$notas" || :)
  [[ $notas != *x86-64-v* ]] || falta "o binario recusa processador antigo (${notas%, })."
}

# Verdadeiro se qualquer build do openh264-sys2 em $1 (target/[<triple>/]release) saiu sem assembly.
asm_falhou() {
  grep -rqF --include=output --include=stdout 'Failed to compile NASM files' "$1"/build/openh264-sys2* 2>/dev/null
}

# $1: target/[<triple>/]release; resto: argumentos extras do cargo clean.
# O cargo nao recompila so porque o nasm apareceu: limpa o openh264 guardado sem assembly.
preparar_asm() {
  local dir=$1
  shift
  ASM=1
  if ! command -v nasm >/dev/null; then
    if scripts/nasm -v >/dev/null; then
      export PATH="$PWD/scripts:$PATH"
    else
      ASM=
      echo "AVISO: sem nasm e sem o yasm do NDK; o video por software vai ficar mais lento." >&2
      return 0
    fi
  fi
  if asm_falhou "$dir"; then
    cargo clean --release -p openh264-sys2 "$@"
  fi
}

# Depois do build: o openh264-sys2 so avisa quando o assembly falha.
conferir_asm() {
  [ -n "$ASM" ] || return 0
  find "$1/build" -path '*/openh264-sys2*' \( -name output -o -name stdout \) 2>/dev/null | grep . >/dev/null \
    || falta "saida do build do openh264-sys2 nao encontrada em $1/build."
  if asm_falhou "$1"; then falta "o openh264 saiu sem assembly (veja $1/build/openh264-sys2*)."; fi
}
