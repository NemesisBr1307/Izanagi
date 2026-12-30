# Homologação local do Izanagi · v2 (Tauri v2 + React + `izanagi-core`)

Use conta comum, desktop interativo desbloqueado e diretórios de teste descartáveis. Registre em cada ensaio o commit, build do Windows, versão do WebView2 Runtime, GPU e driver, volume e espaço livre, resolução, FPS, bitrate, versões dos programas, horário, resultado, métricas, evidências e passos para reproduzir falhas. Marque cenários sem equipamento como pendentes.

> Nota histórica: o roteiro original do MVP v1 (`B10`, processo dual `--daemon`/`--ui` em `egui`/`eframe`) foi consolidado nesta versão v2 de processo único (`izanagi.exe`, Tauri v2 + WebView2 *destroy/recreate*), mantendo todas as metas de captura, sincronia A/V, FIFO e integridade MP4.

## Preparar a máquina e validar capacidades

- [ ] Confirme a presença do **Microsoft Edge WebView2 Runtime** (nativo no Windows 11; instalado no Windows 10) e execute `izanagi.exe --probe` para validar JSON de capacidades (WGC, D3D11, MFT H.264, Application Loopback e Media Feature Pack) sem criar `daemon.lock` ou `index.sqlite`.
- [ ] No Windows 11 com aceleração em hardware, execute a suíte opt-in de hardware (`windows_hw` em `izanagi-core`, via `--ignored --test-threads=1`). O smoke cria uma janela própria e a captura via `IzanagiEngine` com `enable_native_capture = true`. Verifique H.264 em hardware, quatro faixas AAC, fragmento com cinco trilhas, miniaturas JPEG 160×90 e MP4 final com `moov` antes de `mdat`, `co64` válido e sem caixa `uuid`.
- [ ] Repita o smoke no Windows 10 22H2. Verifique a indicação da borda amarela obrigatória WGC e o modo reduzido com vídeo + microfone opcional, sem captura do mix global. No Windows 11 confirme isolamento de Jogo, Discord e Microfone, permissões e mute. Sem credenciais Discord ou Google.
- [ ] Teste GPU NVIDIA, máquina híbrida com iGPU e ambiente sem MFT acelerado (confirmando recusa segura enquanto `allow_software_h264` estiver desativado).

## Ciclo de janela, bandeja, instância única e encerramento

- [ ] Inicie `izanagi.exe --tray`: confirme que apenas o ícone na bandeja aparece, sem janela `main` nem processo WebView2 ativo.
- [ ] Execute uma segunda instância `izanagi.exe --tray`: confirme que a janela `main` **não** é aberta. Execute `izanagi.exe` sem flags: confirme que a instância ativa abre e foca `main`.
- [ ] Em **Configurações**, abra um plano na Timeline, feche pelo `X` ou clique em **Enviar à bandeja**: confirme liberação dos pins não confirmados, destruição completa dos processos WebView2 da janela e manutenção de exportações já confirmadas em andamento.
- [ ] Com gravação ativa e janela `main` aberta, clique em **Sair** na bandeja: confirme destruição de `main`, encerramento limpo do `IzanagiEngine`, liberação de `daemon.lock` e integridade do `index.sqlite` (`PRAGMA quick_check`).

## Resistência 1 · 120 minutos em modo bandeja (sem WebView2)

- [ ] Arme a captura, feche a janela principal para a bandeja (confirmando ausência de WebView2 no Gerenciador de Tarefas / Process Explorer) e grave continuamente por **120 minutos**.
- [ ] Monitore a cada 5 s o PID único de `izanagi.exe`: Private Bytes, Working Set, CPU, handles, VRAM dedicada/compartilhada, motores 3D e Video Encode e escrita em disco. Compare medianas nos minutos 10 e 120:
  - Metas de Private Bytes em release com aceleração (modo bandeja): **≤ 50 MiB ocioso**, **≤ 180 MiB gravando**, variação **< 20 MiB** entre os minutos 10 e 120; contagem de handles estabilizada.
- [ ] Faça flash visual e impulso de áudio simultâneos no início e ao final das 2 horas. Calcule p95 do erro absoluto A/V (**meta ≤ 50 ms**). Registre deriva e latência do Discord separadamente.
- [ ] Ao reabrir a janela após 2 h, valide carregamento imediato da Timeline e scrub suave.

## Resistência 2 · 120 minutos com janela `main` aberta sob FIFO contínuo

- [ ] Configure um teto de buffer reduzido (ex.: 2–4 GB) para forçar descarte FIFO contínuo durante **120 minutos** com a janela `main` aberta na aba **Timeline** (reprodução/scrub periódicos).
- [ ] Verifique que:
  - segmentos descartados pelo FIFO desaparecem da régua sem erros travados no player MSE (`404` / `409` tratados com reconciliação limpa);
  - a troca automática de `storage_generation` ou atualização contínua de novos segmentos selados não acumula `SourceBuffer`, `ObjectURL` ou handles de arquivo;
  - o consumo de memória da casca e do WebView2 estabiliza após o aquecimento sem crescimento monotônico.

## Foco, falhas, Configurações, VU Meter e SaveLast

- [ ] Exercite fullscreen exclusivo, borderless, ultrawide com recorte 16:9, menu estático, 50 Alt+Tabs, `Win+D`, bloqueio de tela, suspensão do sistema, GPU > 98% e jogo com anti-cheat (EAC, BattlEye ou Vanguard). Exija captura exclusiva da janela autorizada ou recusa segura; VS Code, OBS, Spotify e navegador fullscreen não devem disparar gravação.
- [ ] Em **Configurações**, edite um campo sem salvar e dispare uma alteração externa (ex.: confirmar jogo sugerido): confirme preservação do rascunho sujo e aviso de revisão. Tente trocar `buffer_root` durante exportação ativa: confirme recusa exibindo os IDs ativos. Cancele `choose_folder` e `choose_game`: confirme que o rascunho permanece limpo.
- [ ] No **Medidor VU**, confirme que entrar em Configurações não abre o microfone; clique em **Testar microfone**, valide escala `-60 / -6 / -1 dBFS`, *peak hold* 750 ms e indicador `CLIP`; troque para a aba Timeline e confirme encerramento imediato da captura de teste sem habilitar `microphone_enabled`.
- [ ] Force encerramento durante escrita, falta de espaço e desconexão do volume de teste. Reinicie duas vezes e confirme consistência do índice e ausência de duplicatas.
- [ ] Marque o último segundo antes de acionar **Salvar últimos 30 s** (botão ou atalho `Ctrl+Alt+F9`). Verifique a presença do marcador inclusive quando o driver ignorar pedido de IDR e valide recusa caso a cauda esteja incompleta.

## Reprodução, Exportações e Edição

- [ ] Grave flash e tons de 440, 660 e 880 Hz (um por fonte) com duas pausas. Exporte a mesma seleção nos modos **Mixado** e **Para Edição** (compactado e dividido por trecho `_part01`/`_part02`).
- [ ] Na aba **Exportações**, valide os 7 estados em PT-BR, cancelamento de job em fila/remux, **Mostrar no Explorer** para arquivo único e para cada parte individualmente, e o comportamento ao remover externamente uma parte do disco (`Ausente em disco`).
- [ ] Abra os MP4 exportados no VLC, reprodutor do Windows, Adobe Premiere e DaVinci Resolve. Confirme 1 faixa AAC no modo Mixado e 3 trilhas independentes no modo Edição, sem duplicação de áudio, mudo indevido ou dessincronia em `elst` v1; valide também todas as partes na divisão `split_by_run_no`.
- [ ] Anexe ao relatório final a matriz por sistema operacional e editor de vídeo. A geração do pacote portátil no CI não substitui a homologação em hardware real.
