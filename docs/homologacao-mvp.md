# Homologação local do Izanagi · B10

Use conta comum, desktop interativo desbloqueado e diretórios de teste descartáveis. Registre em cada ensaio o commit, build do Windows, GPU e driver, volume e espaço livre, resolução, FPS, bitrate, versões dos programas, horário, resultado, métricas, evidências e passos para reproduzir falhas. Marque cenários sem equipamento como pendentes.

## Preparar a máquina

```powershell
$target = 'x86_64-pc-windows-msvc'
cargo test --target $target --test windows_hw -- --ignored --test-threads=1 --nocapture
if ($LASTEXITCODE -ne 0) { throw 'Falha no smoke completo' }
cargo test --workspace --target $target -- --ignored --test-threads=1
if ($LASTEXITCODE -ne 0) { throw 'Falha na suite de hardware' }
cargo build --release --target $target
if ($LASTEXITCODE -ne 0) { throw 'Falha na build' }
& ".\target\$target\release\izanagi.exe" --daemon
```

- [ ] No Win11 com aceleração, execute a suíte completa. O smoke abre uma janela de teste própria. Mantenha-a em foco. Os ensaios individuais de WGC usam a janela em foco, então feche conteúdo privado. Verifique H.264 em hardware, quatro AAC, fragmento com cinco trilhas, JPEG 160×90 e MP4 com moov antes de mdat, co64 válido e sem uuid.
- [ ] Repita o smoke no Windows 10 22H2. Verifique a indicação da borda obrigatória e o modo reduzido com vídeo e microfone opcional, sem mix global. Separe os testes exclusivos de loopback do Win11. No Win11 confirme Jogo, Discord e Microfone, permissões e mute. Sem login Discord ou Google.
- [ ] Teste NVIDIA, híbrido com iGPU e máquina sem MFT acelerado. Nesta última, documente a indisponibilidade segura enquanto o fallback por software estiver desativado.

## Duas horas sem GUI

- [ ] Na bandeja, abra a UI, selecione as pastas e limites, autorize o caminho completo do jogo e arme a gravação. Minimize e restaure. Confira a suspensão de repaints e prefetch. Feche pelo X com plano aberto, confira a liberação dos pins e confirme que só o daemon permanece. Repita por Enviar à bandeja.
- [ ] Faça uma medição de referência sem gravar. Use o Monitor de Desempenho ou Process Explorer, filtrando pelo PID do daemon, com amostras de 5 s. Registre Private Bytes, Working Set, CPU, handles, memória dedicada e compartilhada da GPU, motores 3D e Video Encode, tempo de GPU e latência/escrita do disco. Colete FPS e p95/p99 do tempo de quadro no mesmo percurso. Registre perdas, profundidade de filas e pressão do armazenamento com diagnóstico do processo.
- [ ] Grave por 120 min sem reabrir a UI. Compare medianas de janelas de um minuto nos minutos 10 e 120. Metas de Private Bytes em release com aceleração ≤ 50 MiB ocioso, ≤ 180 MiB gravando, variação < 20 MiB. Verifique se os handles estabilizam. Meça p95 do hover quente ≤ 50 ms ao reabrir. Saia pela bandeja e confira o término dos processos e a liberação dos arquivos.
- [ ] Faça flash e impulso simultâneos no começo e ao fim das 2 h. Calcule p95 do erro absoluto entre flash e impulso, meta ≤ 50 ms em cada amostra de ensaios. Registre deriva e latência do Discord separadamente.

## Foco, falhas e FIFO

- [ ] Exercite fullscreen exclusivo, borderless, ultrawide com crop, menu estático, 50 Alt+Tabs, Win+D, bloqueio, suspensão, GPU > 98% e jogo com EAC, BattlEye ou Vanguard. Confira a identidade mesmo sem acesso aos módulos. Exija captura da janela autorizada ou recusa segura. Procure qualquer quadro do desktop. VS Code, OBS, Spotify e navegador fullscreen não devem iniciar gravação.
- [ ] Force encerramento durante escrita, falta de espaço e remoção de volume de teste. Reinicie duas vezes e confira consistência do índice e ausência de duplicatas. Verifique descarte FIFO na cota e no piso livre, proteção de um plano aberto na borda, expiração do TTL, cancelamento durante cópia, interrupção da publicação e remoção de temporários e pins.
- [ ] Marque o último segundo antes de SaveLast. Verifique o marcador inclusive se o driver ignorar o pedido de IDR. Rejeite indicação de sucesso para cauda incompleta.

## Reprodução e edição

- [ ] Grave flash e tons de 440, 660 e 880 Hz, um em cada fonte, com duas pausas. Exporte a mesma seleção pelo Split Button nos modos Mixado e Para Edição. Compare hashes de amostras comprimidas com a origem, trims, início em IDR, duração útil e ausência de áudio duplicado ou mudo.
- [ ] Abra os dois arquivos no VLC, player do Windows, Premiere e Resolve. Confirme Mix único no primeiro modo e três trilhas independentes na edição. Registre a seleção de áudio dos players. Teste elst v1 com offset não zero e vários trechos. Se houver incompatibilidade, repita com SplitByRunNo e valide cada parte em ordem, separada por retomada, nos quatro programas.
- [ ] Anexe ao relatório a matriz por sistema e programa. Só aprove após registrar as evidências da seção 12.2. A geração do pacote não certifica o hardware.
