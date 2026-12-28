# Fixtures sintéticas de teste

Este diretório não armazena gravações reais de jogos, capturas de voz nem arquivos binários proprietários.

Todos os vetores de teste são gerados de forma determinística em memória ou em diretórios temporários exclusivos durante a execução de `cargo test`:

- **B0 (`tests/capabilities.rs`)**: geração em memória de caixas ISO BMFF/fMP4 sintéticas (`avcC`, `esds` AAC-LC 48 kHz estéreo, `moof`/`mfhd`/`traf`/`tfhd`/`tfdt` v1 64-bit/`trun`, `edts`/`elst` v1 com edição vazia `-1` e duração > 4 GiB, `co64` > 4 GiB, cabeçalho `mdat` `largesize` > 4 GiB e caixa estendida `uuid` de 16 bytes) para validar round-trip com `mp4-atom`.
- **B1–B10**: relógio falso, eventos sintéticos de foco/processo, banco SQLite temporário, quadros NV12 sintéticos com flash e tons puros (440/660/880 Hz) gerados em execução conforme cada lote for implementado.
