# Cópia modificada de moq-video

Origem: `rs/moq-video` de https://github.com/moq-dev/moq, versão 0.22.0, revisão `333b925`. Licença: MIT OR Apache-2.0 (`LICENSE-MIT`, `LICENSE-APACHE`); o aviso do Opus está em `LICENSE-OPUS`.

Este código foi modificado para o MKV Live. Principais mudanças:

- Codificadores: o controle de taxa segue a taxa de quadros real da fonte (`src/encode/pace.rs`).
- VA-API, NVENC, Media Foundation e OpenH264: recuperação de falhas do codificador e da GPU, limites de pico e reserva pela CPU.
- Decodificação: o MediaCodec entrega a imagem sem esperar o quadro seguinte; o Media Foundation devolve I420; SPS H.264 sem limite de reordenação não atrasa a saída.
- Captura: a tela parada é repetida a cada 50 ms, em vez de 250 ms, para a imagem ficar nítida mais cedo.
- Captura: reabertura após GPU perdida, monitor desligado ou janela redimensionada; fechamento da sessão do portal no Wayland.
- Desenho: quando um quadro não pode ser importado pela GPU, ele é copiado pela memória.
- A cópia não traz `benches/`, `examples/`, `CHANGELOG.md` nem `MIGRATE.md`.
