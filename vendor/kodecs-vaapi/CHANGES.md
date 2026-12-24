# Cópia modificada de kodecs-vaapi

Origem: crate `kodecs-vaapi` 0.4.2 do crates.io (revisão `473174c`), de https://github.com/moq-dev/kodecs. Licença: BSD-3-Clause (`LICENSE`), com os avisos de `LICENSE.cros-codecs` e `LICENSE.libva`. A procedência anterior está no `README.md`.

Este código foi modificado para o MKV Live. Principais mudanças:

- Redimensionamento e conversão de cor numa fila só de computação do Vulkan (`src/compute.rs`, `src/compute.comp`, `src/compute.spv`), para não disputar a fila gráfica com um jogo.
- Codificador: a taxa de quadros do controle de taxa pode mudar em andamento; ajustes no controle de taxa; saída truncada ou vazia vira erro.
- Decodificador: um SPS sem limite de reordenação é tratado como sem reordenação.
- A cópia não traz `Cargo.lock`, `CHANGELOG.md` nem `MIGRATE.md`.
