# Cópia modificada de kodecs-vaapi

Origem: crate `kodecs-vaapi` 0.4.2 do crates.io (revisão `473174c`), de https://github.com/moq-dev/kodecs. Licença: BSD-3-Clause (`LICENSE`), com os avisos de `LICENSE.cros-codecs` e `LICENSE.libva`. A procedência anterior está no `README.md`.

Este código foi modificado para o MKV Live. Principais mudanças:

- Redimensionamento e conversão de cor numa fila só de computação do Vulkan (`src/compute.rs`, `src/compute.comp`, `src/compute.spv`), para não disputar a fila gráfica com um jogo.
- Codificador: a taxa de quadros do controle de taxa pode mudar em andamento; ajustes no controle de taxa; saída truncada ou vazia vira erro.
- Codificador H.264: o VCE da radeonsi (visto numa RX 580) grava errado o cabeçalho de slice quando ele precisa do byte de escape `00 00 03`, e o decodificador de hardware pinta o topo do quadro de verde. Esse quadro é descartado e codificado de novo como quadro-chave, até 2 vezes; depois disso vira erro e o quadro seguinte é quadro-chave.
- Decodificador: um SPS sem limite de reordenação é tratado como sem reordenação.
- A cópia não traz `Cargo.lock`, `CHANGELOG.md` nem `MIGRATE.md`.
