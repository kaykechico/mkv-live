# MKV Live

[English](README.en.md)

O MKV Live transmite a tela ou uma janela do computador, com o som, direto para quem assiste. A ligação é ponto a ponto (P2P, com [iroh](https://github.com/n0-computer/iroh)), cifrada de ponta a ponta e sem servidor de vídeo no meio. Não é preciso criar conta.

Baixe em [Releases](https://github.com/kaykechico/mkv-live/releases).

## Recursos

- Vídeo em até 1080p a 60 quadros por segundo.
- Som de um único programa, do sistema todo ou nenhum. Com o som só do jogo, a voz da sua chamada fica fora da transmissão.
- Compressão na placa de vídeo: VA-API e NVENC no Linux, Media Foundation no Windows.
- Qualidade que acompanha a internet de quem assiste, com opção de escolher à mão.
- Controle de volume e tela cheia para quem assiste.
- Um código novo a cada transmissão. Só entra quem tem o código.
- Atualização automática, com assinatura conferida antes de instalar.

## Sistemas

| Sistema | Transmite | Assiste | Requisitos |
| --- | --- | --- | --- |
| Linux x86_64 | sim | sim | glibc 2.34 ou mais nova; PipeWire para o áudio; no Wayland, o portal de captura do sistema |
| Windows x86_64 | sim | sim | Windows 10 versão 2004 ou mais novo |
| Android arm64 | não | sim | Android 8 ou mais novo |

A interface é em português.

## Como usar

1. No PC, abra a aba Transmitir, escolha a tela ou janela, o áudio e a qualidade, e clique em Transmitir.
2. Clique em Copiar e mande o código para quem vai assistir.
3. Quem assiste cola o código e clica em Assistir. No PC, duplo clique ou F11 alterna a tela cheia.

## Internet recomendada

| Qualidade | Vídeo | Upload por pessoa assistindo |
| --- | --- | --- |
| Alta | até 1080p60 | 8 Mbit/s |
| Média | até 720p60 | 4,5 Mbit/s |

O vídeo usa uma ligação direta entre os dois lados, então a rede precisa permitir conexões P2P.

## Instalação

- **Linux:** `chmod +x mkv-live-linux-x86_64` e execute.
- **Windows:** execute `mkv-live-windows-x86_64.exe`.
- **Android:** abra o APK e confirme a instalação. No Brasil, em aparelhos com serviços do Google, use o ADB ou o [fluxo avançado do Android](https://developer.android.com/developer-verification/guides).

## Atualização

No PC, a versão nova é baixada e instalada em segundo plano, sempre fora de uma transmissão, e passa a valer na próxima abertura ou em "Reiniciar agora". No Android, o app avisa na tela inicial, e um toque em Atualizar baixa e abre o instalador.

## Privacidade

O vídeo e o som vão cifrados de um lado ao outro. Como a ligação é direta, quem transmite e quem assiste veem o endereço IP um do outro: compartilhe o código só com quem deve assistir. Os servidores públicos da n0, que ajudam os dois lados a se encontrar, e o GitHub, consultado para atualizações, veem o IP de quem usa o app, mas não o vídeo.

## Como compilar

A atualização automática só entra em builds de publicação, feitos com `MKV_LIVE_OFICIAL=1`.

Os scripts gravam o resultado em `dist/`. É preciso Rust 1.98 ou mais novo (rustup). Com `nasm` (ou o yasm do NDK), o vídeo por software fica mais rápido.

**Linux** (compila no próprio Linux): compilador C, clang, pkg-config, binutils e os pacotes de desenvolvimento do PipeWire e do ALSA.

    scripts/build-linux.sh

**Windows** (compilação cruzada a partir do Linux): clang, lld e llvm (`llvm-rc`). O script instala o target do Rust e o `cargo-xwin`. Na primeira vez, o `cargo-xwin` baixa o CRT e o SDK do Windows da Microsoft; continuar significa aceitar a licença da Microsoft para esses arquivos.

    scripts/build-windows.sh

**Android** (compila no Linux): Android SDK (em `ANDROID_HOME` ou `~/Android/Sdk`), NDK 28 ou mais novo, JDK 17 ou mais novo, `cargo install --locked cargo-ndk cargo-make` e `rustup target add aarch64-linux-android`.

    scripts/build-android.sh

Depois de compilar os três, `python3 scripts/licencas.py` (Python 3.11 ou mais novo) gera `dist/THIRD-PARTY-LICENSES.txt`, os avisos que acompanham os binários.

## Como publicar uma versão

1. Mude a versão em `Cargo.toml` e em `android/app/build.gradle.kts`, compile os três com `MKV_LIVE_OFICIAL=1 scripts/build-….sh` e rode `python3 scripts/licencas.py`.
2. Rode `scripts/assinar.sh`. Ele confere a versão dentro de cada programa (precisa do `aapt2` do Android SDK) e gera `dist/atualizacao.json` e `.sig` com a chave em `~/.config/mkv-live/assinatura-ed25519.pem` (ou em `MKV_LIVE_CHAVE`).
3. No GitHub, crie um rascunho com a tag `v<versao>`, anexe os três programas e o `THIRD-PARTY-LICENSES.txt` e só então publique.
4. Por último, envie `atualizacao.json` e `atualizacao.json.sig` para o ramo `atualizacao`, que só tem esses dois arquivos. É ali que o app vê que há versão nova.

Quem fizer um fork precisa de chave própria (`openssl genpkey -algorithm ed25519`), com a parte pública em `CHAVE`, em `atualiza/src/lib.rs`, e do seu endereço no lugar de `kaykechico` (`grep -rn kaykechico`).

## Pastas

- `src/`: app de computador.
- `atualiza/`: atualização automática (confere a assinatura, baixa e troca o programa).
- `android/`: app Android (Kotlin em `app/`, ponte em Rust em `rust/`).
- `vendor/`: cópias modificadas de `moq-audio`, `moq-video` e `kodecs-vaapi`; cada uma tem um `CHANGES.md`.
- `scripts/`: compilação, licenças e assinatura das versões.
- `assets/`: ícone e fontes.

## Licença e créditos

O código do MKV Live é [GPL-3.0-only](LICENSE). O que vem de terceiros mantém a própria licença; o app Android deriva do demo do iroh-live (ver [android/NOTICE.md](android/NOTICE.md)).

- [iroh](https://github.com/n0-computer/iroh) e [iroh-live](https://github.com/n0-computer/iroh-live), da n0
- [moq](https://github.com/moq-dev/moq)
- [kodecs](https://github.com/moq-dev/kodecs)
- [OpenH264](https://github.com/cisco/openh264), da Cisco
- Fontes [Inter](https://github.com/rsms/inter) e [Big Shoulders](https://github.com/xotypeco/big_shoulders), SIL Open Font License
