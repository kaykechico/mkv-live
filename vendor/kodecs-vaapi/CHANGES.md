# Cópia modificada de kodecs-vaapi

Origem: crate `kodecs-vaapi` 0.4.2 do crates.io (revisão `473174c`), de https://github.com/moq-dev/kodecs. Licença: BSD-3-Clause (`LICENSE`), com os avisos de `LICENSE.cros-codecs` e `LICENSE.libva`. A procedência anterior está no `README.md`.

Este código foi modificado para o MKV Live. Principais mudanças:

- Redimensionamento e conversão de cor numa fila só de computação do Vulkan (`src/compute.rs`, `src/compute.comp`, `src/compute.spv`), para não disputar a fila gráfica com um jogo.
- Codificador: a taxa de quadros do controle de taxa pode mudar em andamento; ajustes no controle de taxa; saída truncada ou vazia vira erro.
- Codificador H.264: o VCE da radeonsi (visto numa RX 580) grava errado o cabeçalho de slice quando ele precisa do byte de escape `00 00 03`, e o decodificador de hardware pinta o topo do quadro de verde. Esse quadro é descartado e codificado de novo como quadro-chave, até 2 vezes; depois disso vira erro e o quadro seguinte é quadro-chave.
- Codificador, controle de taxa: o CBR do VCE (RX 580) guarda o orçamento que os quadros não gastam e, perto de 130 Mbit acumulados (medido em 1080p a 10 e 720p a 6 Mbit/s), o movimento borra até o codificador ser reaberto; a taxa de quadros declarada muda em 1 antes disso. O buffer HRD passou de 6 para 12 quadros, e o primeiro quadro-chave sai mais limpo (num desktop a 1080p e 10 Mbit/s, 35,5 dB contra 24,0).
- Decodificador: um SPS sem limite de reordenação é tratado como sem reordenação.
- A cópia não traz `Cargo.lock`, `CHANGELOG.md` nem `MIGRATE.md`.
