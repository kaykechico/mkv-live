# Cópia modificada de moq-audio

Origem: `rs/moq-audio` de https://github.com/moq-dev/moq, versão 0.22.0, revisão `333b925`. Licença: MIT OR Apache-2.0 (`LICENSE-MIT`, `LICENSE-APACHE`).

Este código foi modificado para o MKV Live. Principais mudanças:

- Linux (PipeWire): o áudio do sistema é a soma dos programas que tocam, menos o próprio app, em vez do monitor da saída padrão; programas que dividem um executável (Wine, Electron) são separados pelo nome.
- Windows (WASAPI): escolha do processo certo entre várias cópias, WebView2 contado como parte do programa que o usa, buracos na captura marcados, prioridade da thread de reprodução.
- Fila de captura que aguenta buffers muito pequenos.
- Cópia local dos dados de teste de conformidade do upstream (`doc/concept/audio-jitter`).
