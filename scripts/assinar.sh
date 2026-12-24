#!/usr/bin/env bash
# Gera e assina dist/atualizacao.json, que o atualizador do programa confere antes de baixar.
# So aceita build oficial (compilado com MKV_LIVE_OFICIAL=1) da versao certa.
# A chave privada: $MKV_LIVE_CHAVE ou ~/.config/mkv-live/assinatura-ed25519.pem. So o openssl a abre.
set -euo pipefail
cd "$(dirname "$0")/.."
falta() { echo "ERRO: $1" >&2; exit 1; }

# Nada de uma assinatura anterior sobra para subir junto de programas novos.
rm -f dist/atualizacao.json dist/atualizacao.json.sig

chave=${MKV_LIVE_CHAVE:-$HOME/.config/mkv-live/assinatura-ed25519.pem}
[ -f "$chave" ] || falta "chave nao encontrada em $chave."

versao=$(sed -n '/^\[package\]/,/^\[dependencies/s/^version *= *"\([^"]*\)".*/\1/p' Cargo.toml)
android=$(sed -n 's/^ *versionName *= *"\([^"]*\)".*/\1/p' android/app/build.gradle.kts)
[[ $versao =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || falta "versao do Cargo.toml nao e x.y.z: '$versao'."
[ "$versao" = "$android" ] || falta "Cargo.toml tem $versao e o versionName do Android tem '$android'."

publica=$(sed -n 's/^const CHAVE: &str = "\([0-9a-f]\{64\}\)";$/\1/p' atualiza/src/lib.rs)
[ -n "$publica" ] || falta "chave publica nao encontrada em atualiza/src/lib.rs."

tmp=$(mktemp -d dist/.assinar.XXXXXX)
trap 'rm -rf "$tmp"' EXIT

aapt2=$(ls "${ANDROID_HOME:-$HOME/Android/Sdk}"/build-tools/*/aapt2 2>/dev/null | sort -V | tail -n 1) || :

arquivos=
for nome in mkv-live-linux-x86_64 mkv-live-windows-x86_64.exe mkv-live-android-arm64.apk; do
  [ -f "dist/$nome" ] || falta "falta dist/$nome."
  tamanho=$(stat -L -c %s "dist/$nome")
  # O mesmo limite do programa (MAX_PROGRAMA em atualiza/src/lib.rs).
  [ "$tamanho" -gt 0 ] && [ "$tamanho" -le $((200 * 1024 * 1024)) ] || falta "dist/$nome vazio ou acima de 200 MB."
  # A versao que o proprio programa diz ter: um build velho nao pode ser assinado como o novo.
  outra="dist/$nome nao e da versao $versao"
  # A marca de atualiza::marca!(), que so o build oficial do PC leva dentro.
  [[ $nome = *.apk ]] || grep -aqF "mkv-live/$versao;" "dist/$nome" \
    || falta "$outra ou nao e build oficial (marca mkv-live/$versao; ausente; compile com MKV_LIVE_OFICIAL=1)."
  case $nome in
    *.exe)
      # O recurso de versao (assets/icon.rc): o bloco VS_FIXEDFILEINFO com FILEVERSION x,y,z,0.
      python3 -I -c 'import struct, sys
x, y, z = map(int, sys.argv[2].split("."))
bloco = struct.pack("<IIII", 0xfeef04bd, 0x10000, x << 16 | y, z << 16)
sys.exit(bloco not in open(sys.argv[1], "rb").read())' "dist/$nome" "$versao" || falta "$outra (recurso de versao)." ;;
    *.apk)
      [ -n "$aapt2" ] || falta "aapt2 nao encontrado no Android SDK (defina ANDROID_HOME)."
      pacote=$("$aapt2" dump badging "dist/$nome") || falta "o aapt2 nao leu dist/$nome."
      [[ ${pacote%%$'\n'*} == "package: "*" versionName='$versao'"* ]] || falta "$outra (versionName do APK)."
      # O R8 apaga o BuildConfig.OFFICIAL; o manifesto ele nao toca.
      manifesto=$("$aapt2" dump xmltree --file AndroidManifest.xml "dist/$nome") || falta "o aapt2 nao leu dist/$nome."
      marca=$(grep -A1 -F '="com.mkv.live.COMPILACAO"' <<<"$manifesto" || :)
      [[ $marca == *'="oficial"'* ]] \
        || falta "dist/$nome nao e build oficial (meta-data com.mkv.live.COMPILACAO; compile com MKV_LIVE_OFICIAL=1)." ;;
  esac
  soma=$(sha256sum "dist/$nome" | cut -d' ' -f1)
  arquivos+="${arquivos:+,}\"$nome\":{\"sha256\":\"$soma\",\"tamanho\":$tamanho}"
done
printf '{"app":"mkv-live","versao":"%s","arquivos":{%s}}\n' "$versao" "$arquivos" >"$tmp/atualizacao.json"

openssl pkeyutl -sign -rawin -inkey "$chave" -in "$tmp/atualizacao.json" -out "$tmp/atualizacao.json.sig" \
  || falta "o openssl nao conseguiu assinar."

# Confere com a chave publica que vai dentro do programa (prefixo DER fixo de uma chave ed25519).
printf "$(sed 's/../\\x&/g' <<<"302a300506032b6570032100$publica")" >"$tmp/publica.der"
openssl pkeyutl -verify -pubin -keyform DER -inkey "$tmp/publica.der" -rawin \
  -in "$tmp/atualizacao.json" -sigfile "$tmp/atualizacao.json.sig" >/dev/null 2>&1 \
  || falta "a chave $chave nao e o par da chave publica do programa."

mv "$tmp/atualizacao.json" "$tmp/atualizacao.json.sig" dist/
echo "Pronto: dist/atualizacao.json e dist/atualizacao.json.sig ($versao)"
