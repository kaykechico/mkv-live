# Origem e licenças do app Android

O app em `android/` deriva do demo Android do iroh-live (`demos/android` e `demos/gles-yuv`), revisão `f17a5d5`, de https://github.com/n0-computer/iroh-live.

Copyright 2025 N0, INC. Licença do original: MIT OR Apache-2.0, à sua escolha. Os textos estão em [`LICENSE-MIT`](LICENSE-MIT) e [`LICENSE-APACHE`](LICENSE-APACHE).

As partes derivadas mantêm essa licença. O que foi escrito para o MKV Live é GPL-3.0-only (ver [`../LICENSE`](../LICENSE)). O app compilado, como um todo, é distribuído sob GPL-3.0-only.

## Derivado do demo (modificado para o MKV Live, salvo onde indicado)

- `rust/src/egl.rs`, `rust/src/logcat.rs` (idênticos ao original)
- `rust/src/lib.rs`, `rust/src/renderer.rs`, `rust/Cargo.toml`
- `gles-yuv/`
- `app/src/main/java/com/n0/irohlive/demo/`: `IrohBridge.kt`, `MainActivity.kt`, `Session.kt`, `ui/VideoSurface.kt`, `ui/WatchScreen.kt`
- `app/src/main/AndroidManifest.xml`, `app/src/main/res/values/themes.xml`, `app/build.gradle.kts`
- `build.gradle.kts`, `settings.gradle.kts`, `gradle.properties`, `Makefile.toml`, `gradle/`, `.gitignore`

## Escrito para o MKV Live

- `rust/src/status.rs`, `rust/audio_thread_priority/`
- os demais arquivos Kotlin em `app/src/main/java/` e os testes em `app/src/test/`
- os desenhos em `app/src/main/res/drawable/` e o ícone, e `app/src/main/res/xml/`
- o atualizador, que usa o crate [`../atualiza`](../atualiza)

## De terceiros

- `gradlew`, `gradlew.bat`, `gradle/wrapper/gradle-wrapper.jar`: Gradle Wrapper, Apache-2.0.
- `app/src/main/res/font/`: Inter e Big Shoulders Display, SIL Open Font License 1.1, em [`app/src/main/assets/licenses/OFL.txt`](app/src/main/assets/licenses/OFL.txt).
