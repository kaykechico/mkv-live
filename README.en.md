# MKV Live

[Português](README.md)

MKV Live streams your screen or a single window, with its sound, straight to the people watching. The connection is peer to peer (P2P, over [iroh](https://github.com/n0-computer/iroh)), encrypted end to end, with no video server in between. You don't need an account.

Download it from [Releases](https://github.com/kaykechico/mkv-live/releases).

## Features

- Video up to 1080p at 60 frames per second.
- Sound from a single program, from the whole system, or none. With only the game's sound, your call stays out of the stream.
- Encoding on the graphics card: VA-API and NVENC on Linux, Media Foundation on Windows.
- Quality that follows the viewer's connection, with a manual choice.
- Volume control and full screen for viewers.
- A new code for every stream. Only people with the code can join.
- Automatic updates, with the signature checked before anything is installed.

## Systems

| System | Streams | Watches | Requirements |
| --- | --- | --- | --- |
| Linux x86_64 | yes | yes | glibc 2.34 or newer; PipeWire for audio; on Wayland, the system's screen capture portal |
| Windows x86_64 | yes | yes | Windows 10 version 2004 or newer |
| Android arm64 | no | yes | Android 8 or newer |

The interface is in Portuguese.

## Usage

1. On a PC, open the Transmitir (stream) tab, pick the screen or window, the audio and the quality, and click Transmitir.
2. Click Copiar (copy) and send the code to whoever will watch.
3. The viewer pastes the code and clicks Assistir (watch). On a PC, double-click or F11 toggles full screen.

## Recommended connection

| Quality | Video | Upload per viewer |
| --- | --- | --- |
| Alta (high) | up to 1080p60 | 8 Mbit/s |
| Média (medium) | up to 720p60 | 4.5 Mbit/s |

Video uses a direct connection between the two sides, so the network must allow P2P connections.

## Installing

- **Linux:** `chmod +x mkv-live-linux-x86_64` and run it.
- **Windows:** run `mkv-live-windows-x86_64.exe`.
- **Android:** open the APK and confirm the installation. In Brazil, on devices with Google services, use ADB or [Android's advanced flow](https://developer.android.com/developer-verification/guides).

## Updates

On a PC, a new version is downloaded and installed in the background, never during a stream, and takes effect the next time you open the app or when you click "Reiniciar agora" (restart now). On Android, the app shows a notice on the start screen, and tapping Atualizar (update) downloads it and opens the installer.

## Privacy

Video and sound are encrypted from one side to the other. Because the connection is direct, the streamer and the viewers see each other's IP address, so share the code only with people who should watch. n0's public servers, which help the two sides find each other, and GitHub, which is checked for updates, see the IP address of whoever uses the app, but not the video.

## Building

Automatic updates are only included in publishing builds, made with `MKV_LIVE_OFICIAL=1`.

The scripts write to `dist/`. Rust 1.98 or newer is required (rustup). With `nasm` (or the NDK's yasm), software video is faster.

**Linux** (builds on Linux): a C compiler, clang, pkg-config, binutils and the PipeWire and ALSA development packages.

    scripts/build-linux.sh

**Windows** (cross-compiled from Linux): clang, lld and llvm (`llvm-rc`). The script installs the Rust target and `cargo-xwin`. On the first run, `cargo-xwin` downloads Microsoft's Windows CRT and SDK; continuing means accepting Microsoft's license for those files.

    scripts/build-windows.sh

**Android** (builds on Linux): the Android SDK (in `ANDROID_HOME` or `~/Android/Sdk`), NDK 28 or newer, JDK 17 or newer, `cargo install --locked cargo-ndk cargo-make` and `rustup target add aarch64-linux-android`.

    scripts/build-android.sh

After building all three, `python3 scripts/licencas.py` (Python 3.11 or newer) writes `dist/THIRD-PARTY-LICENSES.txt`, the notices that ship with the binaries.

## Releasing a version

1. Change the version in `Cargo.toml` and in `android/app/build.gradle.kts`, build all three with `MKV_LIVE_OFICIAL=1 scripts/build-….sh` and run `python3 scripts/licencas.py`.
2. Run `scripts/assinar.sh`. It checks the version inside each program (it needs `aapt2` from the Android SDK) and writes `dist/atualizacao.json` and `.sig` with the key at `~/.config/mkv-live/assinatura-ed25519.pem` (or `MKV_LIVE_CHAVE`).
3. On GitHub, create a draft with the tag `v<version>`, attach the three programs and `THIRD-PARTY-LICENSES.txt`, and only then publish it.
4. Last, push `atualizacao.json` and `atualizacao.json.sig` to the `atualizacao` branch, which holds only those two files. That is where the app learns about a new version.

A fork needs its own key (`openssl genpkey -algorithm ed25519`), with the public half in `CHAVE` in `atualiza/src/lib.rs`, and its own address in place of `kaykechico` (`grep -rn kaykechico`).

## Folders

- `src/`: desktop app.
- `atualiza/`: automatic updates (checks the signature, downloads and swaps the program).
- `android/`: Android app (Kotlin in `app/`, Rust bridge in `rust/`).
- `vendor/`: modified copies of `moq-audio`, `moq-video` and `kodecs-vaapi`; each has a `CHANGES.md`.
- `scripts/`: building, licenses and signing releases.
- `assets/`: icon and fonts.

## License and credits

The MKV Live code is [GPL-3.0-only](LICENSE). Third-party parts keep their own licenses; the Android app derives from the iroh-live demo (see [android/NOTICE.md](android/NOTICE.md), in Portuguese).

- [iroh](https://github.com/n0-computer/iroh) and [iroh-live](https://github.com/n0-computer/iroh-live), by n0
- [moq](https://github.com/moq-dev/moq)
- [kodecs](https://github.com/moq-dev/kodecs)
- [OpenH264](https://github.com/cisco/openh264), by Cisco
- [Inter](https://github.com/rsms/inter) and [Big Shoulders](https://github.com/xotypeco/big_shoulders) fonts, SIL Open Font License
