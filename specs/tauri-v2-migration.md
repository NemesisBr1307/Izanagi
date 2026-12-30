# Izanagi v2 · Migração para Tauri, React e um núcleo reutilizável

**Revisão 2** · Especificação para implementação · NemesisBr1307/Izanagi · Windows 10/11 x64, `x86_64-pc-windows-msvc` · GPL-3.0-only

**Base inspecionada** · `fd2db5522531021fe66f55d219d58e25dffe70af`. Os caminhos de origem referem-se a esse commit. Os lotes e os critérios de aceite abaixo são trabalho futuro.

## 1. Resultado esperado e invariantes

Um único processo residente `izanagi.exe` hospeda o motor Rust, a bandeja e a casca Tauri v2. Abrir a interface cria uma WebView2 descartável. Fechá-la libera o player e a WebView sem interromper gravação, atalhos, retenção ou exportações confirmadas. Os subprocessos do runtime WebView2 existem enquanto necessários. A meta em modo bandeja é **zero processos WebView2 do perfil Izanagi e aproximadamente 0 MB atribuíveis a eles** após a liberação assíncrona.

- A casca chama o núcleo em memória. Eliminar o segundo executável em execução, o Named Pipe, o handshake e a serialização entre cliente e daemon. Somente a fronteira JavaScript ↔ Tauri usa comandos, eventos e canais serializados. Mídia segue por respostas binárias.
- Preservar o formato do buffer, a leitura de sessões antigas e o remux por cópia de amostras. O player recebe uma representação temporária com vídeo e Mix. Nenhuma conversão ou migração dos arquivos existentes.
- Manter o Izanagi open-source independente, compilável sem Ikelos, conta ou serviço remoto. Espelhar a stack indicada para o Ikelos. Nenhuma referência a caminhos, serviços, credenciais ou pacotes privados do projeto irmão.
- Manter processamento síncrono em threads dedicadas. Fechar a interface, atrasar o JavaScript ou indisponibilizar o player nunca pode bloquear a captura. Uma falha nativa agora compartilha o processo com o gravador. Isolar erros na origem e preservar recuperação após interrupção.

## 2. Mapa da migração

| Origem no commit | Responsabilidade e destino |
|---|---|
| `src/main.rs`, `src/daemon/mod.rs`, `src/daemon/tray.rs`, `src/icon.rs`, `src/logging.rs` | Substituir launcher, servidor, abertura de processo e bandeja própria pela inicialização Tauri. Manter logs, diagnóstico, ícone de `assets/izanagi_logo.png`, atalhos de abertura e sondagem de capacidades. |
| `src/daemon/{actor,clock,config,foreground,runtime,recording,shortcuts}.rs`, `src/detect/{mod,rules}.rs` | Mover estado, relógios, regras, armazenamento, gravação, exportador e atalhos para o núcleo. Separar o controle hoje dependente de `Arc<IpcRouter>` da lógica de execução. |
| `src/capture/{mod,types,wgc,processor,health,encoder}.rs` | Preservar WGC por janela, D3D11, conversão GPU para NV12, crop, sondagem de adaptador, saúde da janela e encoder H.264 MFT. Remover apenas o decoder de prévia. |
| `src/audio/{mod,process_loopback,microphone,resample,mixer,vu}.rs`, `src/encode/{mod,aac}.rs` | Manter WASAPI, identificação das árvores de processos, correção de deriva, mix, telemetria do microfone e quatro encoders AAC. |
| `src/media/{mod,init,samples,fragment,remux}.rs`, `src/store/{mod,index,writer,thumbnails,retention,recovery}.rs`, `migrations/001_initial.sql` | Mover em conjunto, mantendo IDs, hashes, migração, publicação, WIC, FIFO e exportação. Acrescentar no núcleo uma função de seleção de trilhas fMP4 em memória sem tipos web. |
| `src/ipc/protocol.rs` | Extrair consultas, revisão de configuração, sugestões, registro de planos, pins, cancelamento, `finalize_save_last_with_open_tail` e `execute_queued_export_job`. Preservar erros de domínio e contratos opcionais. Remover transporte após portar seus consumidores. |
| `src/ui/`, `src/media/preview_decoder.rs` | Portar interações e cálculos de tempo para TypeScript. Mover operações Win32 de diálogos e Explorer para a casca. Substituir leitura por caminho absoluto, MFT de preview, NV12 → RGBA e upload de texturas por MSE. |

### 2.1 Workspace final

```text
Cargo.toml                         workspace virtual, resolver = "2"
crates/izanagi-core/
  Cargo.toml                       lib izanagi_core, edition 2021, default = []
  migrations/001_initial.sql
  src/
    lib.rs                         fachada e contratos públicos
    engine/                        ator, configuração, relógio, gravação e trabalhos
    sources/                       contratos e adaptadores WGC/WASAPI
    capture/  audio/  encode/  detect/  media/  store/
    platform/                      atalhos e autostart Win32
  tests/
src-tauri/
  Cargo.toml  build.rs  tauri.conf.json  capabilities/  icons/
  src/                             main, lib, lifecycle, tray, commands, events, media, win32
  tests/
package.json  package-lock.json  tsconfig.json  vite.config.ts  index.html
src/                               React e TypeScript
  main.tsx  App.tsx  styles.css
  bridge/  hooks/  player/  timeline/  exports/  settings/
```

Os dois membros finais são `crates/izanagi-core` e `src-tauri`. O segundo depende do primeiro por `path = "../crates/izanagi-core"`. Mover a migração com a biblioteca preserva o `include_str!("../../migrations/001_initial.sql")` em `src/store/index.rs` e permite empacotar o núcleo sozinho. Não publicar cópia paralela da migração. Manter licença e metadados da biblioteca explícitos.

**Dependências do núcleo.** Rust autoral, sem Tauri, WebView, eframe, egui, wgpu, tray-icon, FFmpeg, C++, diretório `native/` ou `build.rs`. Manter as bibliotecas de domínio necessárias, incluindo `windows` e `windows-core` 0.58 em Windows, `mp4-atom`, `rusqlite` com SQLite oficial `bundled`, `rubato`, `sha2`, Serde e canais internos. O C de terceiros do SQLite permanece encapsulado pela dependência. Serde continua disponível para JSON persistido. Remover Base64 da prévia. Reavaliar dependências e features Win32 pelos usos restantes.

**Extensões.** Hoje o manifesto declara `discord-rpc` e `drive` com `dep:tokio` e `dep:reqwest`, desativadas por padrão. `OptionalService`, indicadores de compilação e operações indisponíveis estão em `src/ipc/protocol.rs`. O esquema já reserva voz e upload. Os clientes completos e o autostart Win32 não foram encontrados no commit. Preservar a distinção entre capacidade compilada, implementação disponível, autorização e ativação.

- Manter as duas features somente no `izanagi-core`, com as dependências opcionais atuais. Migrar `OptionalService::{Discord, GoogleDrive}` e o resultado de domínio `UnsupportedFeature { feature, message }`. No código atual este último é uma variante de `SplitButtonOutcome` em `src/ui/export.rs`. O roteador usa `IpcErrorCode::Unsupported` com a feature associada. Preservar essa tradução no adaptador legado.
- Conservar integralmente o esquema SQLite, inclusive `discord_voice_events`, `voice_status`, `drive_folders` e todos os campos de upload de `exports`. Preservar campos conhecidos e desconhecidos do JSON conforme §6.5. A captura Discord via WASAPI independe de RPC. Sem provedor, informar indisponibilidade.
- Adiar módulos e cofre até haver implementação real. Nenhuma feature espelhada na casca, matriz extra, login, Rich Presence ou envio na v2. Tokio permanece permitido na casca e nas integrações opcionais do núcleo. O gravador continua síncrono.

### 2.2 Fachada de controle e entradas internas

A fachada abaixo expressa contratos de domínio. Os nomes são propostos. As mensagens de comando são tipadas, com retorno individual e erro estruturado. Nenhum tipo de janela Tauri, URI, IPC, DTO do front-end ou callback JavaScript cruza a API.

```rust
IzanagiEngine::start(options, event_sink) -> Result<IzanagiEngine, CoreError>
engine.handle() -> CoreHandle                         // clonável
handle.snapshot() -> Result<Snapshot, CoreError>
handle.submit(command: Command) -> Result<ReplyReceiver, CoreError>
handle.media_reader() -> MediaReader                 // leitura independente
engine.shutdown(self) -> Result<ShutdownReport, CoreError>

trait EventSink: Send + Sync {
    fn try_publish(&self, event: CoreEvent) -> PublishResult;
}

// Internos ao núcleo. O tipo de quadro permite simular vídeo sem COM.
trait VideoFrameSource {
    type Frame;
    fn try_next(&mut self) -> Result<Option<Self::Frame>, SourceError>;
}
trait AudioFeedSource {
    fn try_next(&mut self) -> Result<Option<PcmBlock>, SourceError>;
}
```

1. O motor controla inicialização, recuperação, parada e `join`. O handle envia `Command` por `std::sync::mpsc::sync_channel(64)` com `try_send`. Distinguir fila cheia, conflito de revisão, mídia expirada, armazenamento offline, comando inválido e encerramento. Sinalizar parada fora da fila para não depender de vaga. Aguardar respostas fora da thread da UI e dos callbacks de captura. Não executar código de consumidor lento no gravador.
2. Um despachante lê eventos Rust como `CaptureChanged`, `SegmentSealed`, `ExportProgress`, `ExportFinished`, `StorageChanged` e `MicLevel`. Entregar apenas após a transição efetiva. Coalescer telemetria, sinalizar lacunas por sequência e reconciliar por snapshot. Resultados de exportação ficam no SQLite. A gravação funciona com zero assinantes.
3. Hoje `daemon/mod.rs` cria o `Arc<IpcRouter>` compartilhado por `runtime::{record,exports}` e `recording::Storage`. O `DaemonActor` em `actor.rs` já opera com relógio, estado e efeitos. Extrair do roteador o estado de controle, publicação da raiz, telemetria, pins, reserva e cancelamento de jobs, SaveLast e execução de remux. Os workers consomem o estado interno do núcleo. No Lote 1 o roteador passa a depender da fachada, sem duplicar regras ou manter outro dono do índice.
4. Isolar em um ponto de montagem nativo as criações hoje feitas por `Recording::start` e `Sound::start`. O worker de gravação inicializa WinRT MTA (`RoInitialize`). WGC usa `CreateFreeThreaded`, ativa `ID3D11Multithread::SetMultithreadProtected(true)` e entrega dispositivo/contexto D3D11 ao processador e, por referências clonadas, ao MFT em `Recording::tick`. Preservar essa proteção, a serialização do processamento e a vida da textura NV12 até seu consumo. A entrada de vídeo traz textura, dimensões, geração e tempo QPC. O encoder recebe dispositivo e contexto na montagem, sem criar WGC. Preservar crop, miniaturas, saúde e descarte de callbacks de geração antiga.
5. O adaptador WASAPI entrega PCM estéreo f32 de 48 kHz por fonte com tempo QPC e sinais de descontinuidade. Manter reamostragem e correção de deriva uma só vez, mistura em blocos de 480 frames, deduplicação das árvores, ganhos, mute e limitador. As threads de microfone e medição inicializam COM MTA. Compartilhar apenas `ActiveMicTelemetry` (estado e pico atômicos, nome sob mutex). Preservar a matemática de `audio/vu.rs`. Não mover objetos COM para a casca.
6. Distinguir ticks QPC com frequência dos tempos absolutos já em 100 ns de WGC/WASAPI. Subtrair a mesma origem da sessão e converter em inteiros para 90/48 kHz. UTC só para calendário, consulta e retenção. O `SegmentWriter` recebe apenas amostras comprimidas e metadados.

Na v2, implementar WGC e WASAPI e testar com entradas simuladas. A API pública permanece independente de Tauri, WebView e transporte. Adiar compartilhamento de recursos e injeção de sessão ou relógio externos até existir um host concreto.

### 2.3 Persistência, compatibilidade e encerramento

- Em `src/daemon/runtime.rs::boot`, o diretório padrão é `%LOCALAPPDATA%\Izanagi`. Com `--db`, é o diretório pai do caminho absoluto do índice. Preservar ali `config.json`, `buffer-id` e a exclusão por handle de `daemon.lock` com `share_mode(0)` antes da recuperação. A mera existência do arquivo não indica ocupação. O índice padrão e `.izanagi-buffer-marker.json` ficam em `<buffer_root>\IzanagiBuffer\<uuid>\`, com banco `index.sqlite`. Não contornar falha de posse criando outro buffer.
- Preservar WAL, chaves estrangeiras, `busy_timeout=5000`, `synchronous=NORMAL`, migração inicial e verificação aditiva de `exports.output_paths_json`. Executar recuperação antes de admitir comandos. Reconciliar sessões interrompidas, `writing`, `deleting`, arquivos parciais, caudas, exportações e pins. Validar que repetir a recuperação é idempotente.
- Manter `SegmentWriter` e publicação atômica. Reservar espaço e inserir `writing`, gravar `.part`, sincronizar e fechar, renomear sem sobrescrever, registrar miniaturas disponíveis, checksum e pins na publicação `ready`. Miniaturas WIC 160×90 usam fila limitada e podem chegar depois. Só emitir `SegmentSealed` após commit. FIFO por idade, teto e piso livre, respeitando pins, reserva da próxima escrita e suspensão da expiração por UTC em salto de relógio.
- A troca a quente de `buffer_root` já aparece em `handle_set_config` e em `runtime.rs`. Com plano ou exportação em `planning`, `awaiting_tail`, `queued` ou `remuxing`, **recusar imediatamente** com conflito e IDs envolvidos, sem alterar revisão ou aguardar no ator. Verificar e reservar a transição em uma operação serializada que também impeça novos jobs até o fim da troca.
- Sem trabalho ativo, validar e preparar o destino fora do ator, selar a sessão e suspender novas leituras. Invalidar requisições antigas, cancelar pendências e drenar o pool em worker próprio. Fechar as conexões antigas, persistir configuração e ponteiro de forma recuperável, incrementar a geração e reabrir as conexões de gravação, exportação e leitura contra a nova raiz. Publicar `StorageChanged` só quando prontas. Chaves de leitura incluem geração e IDs. Em falha, reabrir a última raiz consistente, invalidar respostas obsoletas e sinalizar o erro. Não mover nem excluir o buffer anterior.

## 3. Stack e fronteira desktop

| Camada | Contrato obrigatório |
|---|---|
| Raiz | Node `>=22.14.0`, npm, `package.json` e `package-lock.json` versionados. Retirar as duas exclusões atuais do `.gitignore` no lote de front-end. Manter `node_modules/`, `dist/`, `target/` e `Cargo.lock` ignorados. Sem Bun, `bun.lock` ou outro gerenciador. |
| UI | `react` e `react-dom` `^19.0.1`, `lucide-react` `^0.546.0`, `@tauri-apps/api` `^2.12.5`. Hooks do React, componentes próprios, sem Redux, Zustand ou biblioteca pesada de UI. |
| Compilação | `typescript` `^7.0.2` com `target: "ES2022"`, `module: "ESNext"`, `moduleResolution: "bundler"`, `jsx: "react-jsx"`, `noEmit: true` e modo estrito. `vite` `^8.3.0`, `@vitejs/plugin-react` `^6.1.1`, `tailwindcss` e `@tailwindcss/vite` `^4.3.3`. Verificar tipos antes de gerar `dist/`. |
| Tipos e testes | `@types/react` e `@types/react-dom` `^19.0.0`, `vitest` `^5.0.0` em devDependencies. `npm test` executa `vitest run` sem modo interativo. `npm run typecheck` executa `tsc --noEmit`. |
| Casca | Rust 2021, `tauri = "2"` com `tray-icon`, `tauri-build = "2"` em build-dependencies, `tauri-plugin-single-instance = "2"`, `tokio = "1"`, `windows = "0.58"`, `windows-core = "0.58"`. Em `src-tauri/build.rs`, somente `fn main() { tauri_build::build() }`. |
| Integração desde o Lote 3 | Vite com plugins React e Tailwind v4, dev local em `http://127.0.0.1:5173` com porta fixa, `frontendDist: "../dist"`, `beforeDevCommand` e `beforeBuildCommand` via npm. Produção embute os assets e dispensa Node na máquina do jogador. |

**Compatibilidade verificada em 30/12/2026.** Consulta somente em memória ao [registro npm](https://registry.npmjs.org/) com Node 26.15.0 e semver do npm 11.21.3. As faixas acima selecionaram React e React DOM 19.3.1, TypeScript 7.1.2, Vite 8.4.6, plugin-react 6.4.0, Tailwind e plugin Vite 4.3.5, Lucide 0.546.0, API Tauri 2.13.0, tipos React 19.3.4 e React DOM 19.3.0 e Vitest 5.1.2. Os pares obrigatórios diretos são compatíveis. Node 22.14.0 satisfaz os `engines` declarados. Na CI usar Node 22.x ≥22.14.0 ou outra linha suportada também pelo Vitest 5 (`^22.12.0 || ^24.0.0 || >=26.0.0`). O piso sozinho não garante suporte a todas as linhas futuras. Resolução transitiva, lockfile, tipos e execução ficam para o Lote 3.

Usar somente o plugin single-instance. O núcleo fornece `RegisterHotKey` com thread de mensagens e autostart opcional em `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`, valor Izanagi com executável absoluto entre aspas e `--tray`. Conferir registro real, tratar executável portátil movido e remover apenas o valor da aplicação ao desativar.

**Diálogos no processo do gravador.** Executar `IFileOpenDialog` para pasta ou executável em thread COM STA dedicada, preservando as opções originais e acrescentando [`FOS_FORCEFILESYSTEM | FOS_NOCHANGEDIR | FOS_DONTADDTORECENT`](https://learn.microsoft.com/en-us/windows/win32/api/shobjidl_core/ne-shobjidl_core-_fileopendialogoptions) e `FOS_PICKFOLDERS` para pasta. Não manter locks do motor enquanto o diálogo estiver aberto. Tratar cancelamento e descartar resultado de janela extinta. A STA isola a espera, mas extensões de shell de terceiros podem travar ou derrubar o processo inteiro. Só considerar auxiliar descartável se houver instabilidade demonstrada. Abrir `explorer.exe /select,"<arquivo>"` por argumento controlado, sem shell, após resolver exportação e parte no núcleo.

### 3.1 Ciclo de vida

**Inicialização e CLI**

1. Em `main()`, interpretar argumentos **antes de construir `tauri::Builder` e registrar `tauri-plugin-single-instance`**. Hoje `src/main.rs` encaminha `--probe` e `--capabilities` a `run_probe()`, com JSON formatado em stdout e erro em stderr. Em release com `windows_subsystem = "windows"`, preservar handles herdados e redirecionamentos. Se faltar console, usar [`AttachConsole(ATTACH_PARENT_PROCESS)`](https://learn.microsoft.com/en-us/windows/console/attachconsole) e revalidar as saídas. Emitir somente JSON em stdout, fazer flush e retornar o código de saída antes de tocar em bandeja, lock, índice ou instância residente. Tratar também ajuda e versão antes da UI.
2. Para a aplicação, usar `tauri::Builder::default()`, registrar single-instance primeiro e configurar protocolo e comandos. Segunda execução com `--tray` termina silenciosamente sem abrir nem focar. Segunda execução normal solicita abertura à residente. Enfileirar o pedido se a inicialização ainda estiver em curso.
3. Em `setup`, adquirir o lock da §2.3 antes de abrir o banco. Se ocupado por v1, informar via Win32 que é preciso sair da versão anterior e encerrar sem tocar no índice. Não apagar o lock. Gerenciar um `Mutex<Option<IzanagiEngine>>`, handles, estado de ciclo de vida e `TrayIcon` durante a vida do app. Em `app.windows` declarar `{ "label": "main", "create": false, "visible": false }`. A partida normal pede abertura após o setup. `--tray` e autostart não criam WebView.
4. Se o WebView2 Runtime estiver ausente ou corrompido, mostrar mensagem nativa `MessageBoxW` orientando instalar ou reparar o Microsoft Edge WebView2 Runtime e tentar novamente. Não depender de HTML para reportar a falha. Se apenas a criação da janela falhar, manter motor e bandeja e permitir nova tentativa. Em falha fatal do bootstrap, liberar recursos iniciados e sair com erro.

**Transições de `main`**

Serializar pedidos por geração da janela. Clique esquerdo ao soltar, duplo clique, **Abrir Izanagi**, atalho e segunda execução normal chamam `open_or_focus_main`. Desativar menu no clique esquerdo. Usar [`WebviewWindowBuilder::from_config`](https://docs.rs/tauri/latest/tauri/webview/struct.WebviewWindowBuilder.html) em tarefa assíncrona, fora de comandos e handlers síncronos. Nunca manter mutex durante criação, foco ou destruição.

| Estado | Abrir | X, enviar à bandeja ou sair |
|---|---|---|
| Ausente | Reservar geração e passar a criando, ainda invisível. | Fechamento é idempotente. Sair inicia parada. |
| Criando | Coalescer pedidos. Depois de um fechamento pendente, guardar no máximo uma reabertura. | Marcar descarte ao concluir. Destruir imediatamente sem mostrar ou focar. Se a criação falhar, voltar a ausente e concluir a limpeza. |
| Aberta | Restaurar, mostrar e focar. | Interceptar `WindowEvent::CloseRequested` do X, marcar destruindo antes de permitir o fechamento nativo. Em `send_to_tray` ou saída, marcar destruindo e despachar `window.destroy()` em tarefa assíncrona fora do handler síncrono. |
| Destruindo | Guardar uma reabertura para depois de `WindowEvent::Destroyed`. | Não duplicar destruição. Sair cancela a reabertura. |

Na conclusão da criação, conferir geração, descarte e saída antes de mostrar. Em `Destroyed`, invalidar aquela geração, cancelar leituras, parar VU, soltar referências, canais e planos não confirmados da janela, liberar seus pins e voltar a ausente. Executar em Rust mesmo se React falhar. Só reabrir se solicitado e fora de saída. Não usar `hide()` nem manter WebView auxiliar. Gravação e jobs confirmados continuam ao fechar a UI.

**Saída e logoff**

- Usar `.build(tauri::generate_context!())` e `app.run(|app_handle, event| ...)`. No [`RunEvent::ExitRequested`](https://docs.rs/tauri/latest/tauri/enum.RunEvent.html), chamar `api.prevent_exit()` sempre que `allow_exit == false` e enquanto houver parada voluntária pendente dentro do prazo. Começar com saída desautorizada. Só **Sair** ou término confirmado pelo Windows autoriza saída.
- **Sair** inicia uma única parada com prazo monotônico total de **10 s**, inclusive criação ou destruição pendente. Definir `shutting_down` e `allow_exit = true`, rejeitar novas aberturas, comandos e leituras, cancelar reabertura e destruir `main`. Aguardar de forma assíncrona o estado ausente e a limpeza dos recursos da janela **antes** de retirar o motor com `take()` sob o mutex. Soltar o mutex e chamar `engine.shutdown()` em um worker que recebe a posse do motor. Nunca bloquear o loop de eventos em `join`.
- Parar fontes, drenar AAC/H.264, publicar somente segmento válido, reconciliar caudas e marcar sessão fechada ou interrompida. Finalizar ou cancelar cooperativamente jobs, persistir estados recuperáveis, encerrar workers e hotkeys, fazer checkpoint passivo WAL, fechar conexões e liberar lock. Ao concluir, marcar parada terminada e chamar `app.exit(0)`. Em falha, registrar diagnóstico e retornar erro. Um temporizador independente do worker vence aos 10 s mesmo sem `Destroyed` ou com MFT travado. Liberar o veto de saída, solicitar `app.exit(1)` sem aguardar threads presas e deixar inconsistências para `recover_store`, sem declarar sucesso.
- Receber mensagens do Windows inclusive em bandeja por uma janela Win32 de topo oculta sem WebView, apta a receber broadcasts. Em [`WM_QUERYENDSESSION`](https://learn.microsoft.com/en-us/windows/win32/shutdown/wm-queryendsession), iniciar preparação reversível para flush e responder TRUE prontamente. Em [`WM_ENDSESSION`](https://learn.microsoft.com/en-us/windows/win32/shutdown/wm-endsession) com FALSE desfazer preparação. Com TRUE cancelar reabertura, autorizar saída sem veto, salvar imediatamente o que for possível antes de retornar, respeitando o prazo menor imposto pelo SO. Não contar com callbacks posteriores nem exibir diálogos. Recuperar no próximo boot.

**Perfil e aceleração.** Aplicar `.data_directory(...)` em `%LOCALAPPDATA%\Izanagi\WebView2` e `.additional_browser_args(WEBVIEW2_BROWSER_ARGS)` a toda criação. Definir `WEBVIEW2_BROWSER_ARGS` como constante da casca, inicialmente `--use-angle=d3d11 --enable-accelerated-video-decode`. Avaliar os argumentos efetivos e defaults do runtime no Windows. Não desligar segurança web, sandbox ou validações de driver. ANGLE seleciona o backend gráfico. A escolha do decoder depende do WebView2, codec, GPU e driver. Medir uso de Video Decode e NVDEC em NVIDIA, separadamente de Video Encode, e testar iGPU/híbrido e software. Não prometer NVDEC só pela flag.

O [modelo de processos do WebView2](https://learn.microsoft.com/en-us/microsoft-edge/webview2/concepts/process-model) associa os processos ao perfil. Medir apenas os do Izanagi, aguardando a liberação após destruir a última WebView. Investigar referências persistentes em caso de retenção. Nunca matar processos Edge por nome.

### 3.2 Comandos, eventos e restauração

| Interface da casca | Contrato |
|---|---|
| `get_snapshot`, `set_recording`, `save_last`, `resolve_suggested_game` | Estado atual, motivo, jogo, capacidades, versão da configuração, geração do buffer, resumo de segmentos e sequência de eventos. Comandar gravação por valor desejado. SaveLast recebe duração e chave idempotente. |
| `query_timeline`, `list_thumbnails`, `get_playback_manifest` | Consulta UTC paginada por cursor estável, até 500 entradas e até 128 miniaturas por página. Manifesto paginado por sequência, até 256 segmentos ou 256 KiB por página, o que vier primeiro, com geração, sessão, hash de configuração, codecs, escala, identificadores, sequências, runs, motivos, tempos, trims, tamanhos e referências de mídia. Sem caminhos absolutos do buffer como fonte do player. |
| `export_clip`, `list_exports`, `cancel_export`, `reveal_export` | Sessão, intervalo original, modo, estratégia e chave idempotente. Rust valida e planeja, confirma, enfileira e retorna ID. Revelar por ID e índice de parte. |
| `get_config`, `set_config`, `choose_folder`, `choose_game`, `list_windows`, `set_shortcuts`, `set_autostart` | Patch com `expected_revision`, validação no núcleo, conflitos explícitos e resultado real de registro. Diálogo cancelado não altera o rascunho. |
| `start_mic_test`, `stop_mic_test`, `send_to_tray` | Assinatura identificada pela geração da janela e ID do teste. `tauri::ipc::Channel<MicLevelDto>` exclusivo do teste. Destruição da janela sempre encerra a assinatura. |
| Eventos com `emit` direcionado a `main` | `capture-changed`, `segment-sealed`, `storage-changed`, `export-progress`, `export-finished`, `config-changed` e diagnósticos. Nenhum quadro, PCM ou arquivo por JSON. |

Apenas `src-tauri` traduz `#[tauri::command]`, eventos, canais e erros. Validar chamador local, escopo da janela e parâmetros na casca e invariantes no motor. Representar IDs e tempos inteiros de 64 bits potencialmente inseguros para JS por strings decimais. Converter para segundos apenas no limite do player. Assinar antes de pedir snapshot, descartar eventos anteriores à sua sequência e consultar novamente se houver lacuna ou troca de geração. Ao recriar a janela, reconstruir a UI a partir do estado residente e do índice, sem rearmar a captura.

## 4. Formato confirmado no disco

### 4.1 Inicialização e amostras

`src/store/writer.rs` grava `s{session_id:06}/init.mp4`, `s{session_id:06}/{seq:06}.m4s` e `s{session_id:06}/thumbs/{seq:06}-{timestamp_ms}.jpg` sob a raiz gerenciada. Os seis dígitos são largura mínima. `tails/export-*.m4s` é privado de SaveLast. O limite por fragmento ou cauda é 32 MiB.

`src/media/init.rs::build_init_segment` gera `ftyp` (major `isom`, versão menor 512, compatíveis `isom iso6 mp41 avc1`) e `moov` com `mvhd` de escala 1000, duração zero, próximo ID 6, cinco `trak` e `mvex` com cinco `trex`. Cada trilha tem `stsd` e tabelas `stts/stsc/stsz/stco` vazias. O validador do armazenamento exige precisamente os IDs 1 a 5 nessa ordem, `avcC` e quatro `esds`.

| ID de origem | Conteúdo | Sample entry e relógio | Uso |
|---|---|---|---|
| 1 | Vídeo H.264 AVC | `avc1/avcC`, 90.000 Hz | Player e ambos os modos de exportação |
| 2 | Jogo | `mp4a/esds`, 48.000 Hz | Para Edição |
| 3 | Discord | `mp4a/esds`, 48.000 Hz | Para Edição, independente de RPC |
| 4 | Microfone | `mp4a/esds`, 48.000 Hz | Para Edição |
| 5 | Mix de Jogo, Discord e Microfone | `mp4a/esds`, 48.000 Hz | Player e Mixado |

**Perfil e nível H.264.** Em `src/capture/encoder.rs` o MFT recebe tentativas Main (77), High (100), Baseline (66) e por fim sem perfil imposto. O código não fixa o nível. Os SPS/PPS efetivos alimentam `Avcc::new`. Ler do registro AVCDecoderConfigurationRecord em `avcC` os bytes de perfil, compatibilidade e nível, após o byte de versão. Formar `avc1.PPCCLL` com dois dígitos hexadecimais por byte. A fixture `default_synthetic_h264_sps_pps` contém `67 4D 40 28`, portanto `avc1.4D4028`, Main nível 4.0. Nunca fixar esse exemplo para sessões reais. O encoder solicita GOP de aproximadamente 5 s e zero B-frames. A representação atual pressupõe DTS = PTS, sem offsets de composição. Validar esse pressuposto por driver.

**Áudio.** `src/encode/aac.rs` e `src/audio/mixer.rs` produzem quatro fluxos independentes AAC-LC, MPEG-4 Audio `0x40`, AOT 2, estéreo, 48 kHz, 1.024 amostras por unidade de acesso (AU), nominalmente 128 kbit/s por trilha. Indicação de perfil/nível do MFT `0x29`. ASC típico `11 90`, codec `mp4a.40.2`. Manter o ASC real de `esds`. As AUs são cruas, sem ADTS. Ganhos, mutes e limitador já alimentam o Mix. O `source_mask` indica disponibilidade de fontes (1, 2 e 4 como bits), sem determinar o número de trilhas. Uma fonte muda pode render AAC válido com silêncio.

### 4.2 Fragmentos

`Recording::publish` chama `publish_sealed_five_track_segment` de `src/media/samples.rs`. O caminho normal grava vídeo e **quatro trilhas AAC no mesmo arquivo**. `take_tracks_for_video_segment` só inclui a trilha que possui pacotes no run. Uma AU cujo PTS inicia antes do fim do vídeo pertence ao fragmento atual, mesmo quando termina no seguinte. Ao fechar o run, o drain inclui os pacotes restantes. Logo, conferir os `traf` presentes por ID. Jamais inferir Mix pela posição ou supor quatro `traf` de áudio em qualquer arquivo aceito pelo parser.

- O assembler converte Annex B para AVC com comprimentos de NAL, aguarda IDR e sela no próximo IDR elegível após a meta de 5 s, ou no flush. Cada fragmento começa com vídeo de acesso aleatório. A duração é dada pelas amostras, inclusive em quadros estáticos e pausas.
- `src/media/fragment.rs` grava `moof(mfhd, traf...)` + `mdat` + `uuid`. Cada `traf` contém `tfhd` v0 com `default-base-is-moof` (`0x020000`), `tfdt` v1 com base de decodificação de 64 bits e `trun` v0 (`0x000701`) com offset, duração, tamanho e flags por amostra. O `mdat` concatena os dados por trilha. O `tfdt` do vídeo é seu primeiro PTS a 90 kHz e o do áudio é o primeiro PTS de sua fila a 48 kHz. Eles podem diferir.
- A caixa privada usa o identificador `IZANAGI_FRAGMENT_UUID`, magic `IZG1` e payload v1 de 168 bytes com sessão, sequência, `run_no`, intervalos locais/UTC, motivo, máscara, trims das quatro trilhas, hash da configuração e digest SHA-256 de `moof`, `mdat` e cabeçalho canônico. Há também checksum do arquivo completo. Preservar íntegros em disco. O player não interpreta essa caixa.
- `src/media/remux.rs` já oferece `parse_init_track_descriptors` e `read_fragment_sample_index` para descritores e intervalos de amostras. Compartilhar a lógica de leitura validada com a nova seleção. O remux de exportação produz MP4 final fast-start com tabelas e edições, diferente dos fragmentos requeridos pelo MSE.

**Trims e ordem de apresentação.** `SegmentWriter` entrega o mesmo `AudioTrimMap` ao `uuid` e à publicação no índice. `migrations/001_initial.sql` exige `segments.audio_trim_json` preenchido em `ready`. `src/store/index.rs` serializa o mapa por segmento e `RemuxSourceFragment::from_segment_record` o lê. Não há registro separado de priming por run. Em `samples.rs`, cada faixa recebe `start_samples` do primeiro pacote extraído e `end_samples` do último. O MFT marca priming só no primeiro pacote do run e padding no drain. O primeiro PTS de saída parte do primeiro bloco PCM e avança em 1.024 amostras por AU. O priming padrão é 1.024 amostras. Existe `measure_priming_samples`, sem chamada no fluxo de produção inspecionado. Zeros posteriores não invalidam o valor inicial. `CODECAPI_AVEncMPVDefaultBPictureCount = 0` é um pedido ao encoder. Exigir teste com driver real porque o `trun` sem CTS não representa reordenação.

## 5. Protocolo local e reprodução

### 5.1 Acesso binário seguro

Registrar `register_asynchronous_uri_scheme_protocol("izanagi-media", ...)` na casca. Usar o [mapeamento de esquema do Tauri no Windows](https://docs.rs/tauri/latest/tauri/struct.Builder.html#method.register_asynchronous_uri_scheme_protocol). A origem lógica `izanagi-media://localhost` corresponde por padrão a `http://izanagi-media.localhost` na WebView2. Centralizar a geração da URL (por exemplo com `convertFileSrc` e o esquema customizado), confirmar a forma recebida pelo handler e usar a mesma opção de HTTPS em toda a configuração caso habilitada. Sem listener TCP ou servidor HTTP externo.

| Rota relativa proposta | Consulta e resposta |
|---|---|
| `/v1/{generation}/{session}/video/init.mp4` e `/v1/{generation}/{session}/audio/init.mp4` | Sessão da raiz atual com pelo menos um segmento `ready`, mesmo se a sessão já terminou. Retornar init de uma trilha, ID 1 em `video/mp4` ou ID 5 em `audio/mp4`. |
| `/v1/{generation}/{session}/video/{segment_id}.m4s` e `/v1/{generation}/{session}/audio/{segment_id}.m4s` | Segmento `ready` da sessão. Fragmento de uma trilha, respectivamente `video/mp4` ou `audio/mp4`. Sem AU de Mix no arquivo válido, responder 204 sem corpo na rota de áudio. |
| `/v1/{generation}/{session}/thumbs/{thumbnail_id}.jpg` | Miniatura indexada vinculada a segmento `ready` da sessão. JPEG original, `image/jpeg`. |

1. Aceitar apenas GET, com OPTIONS restrito se o runtime pedir preflight. Verificar janela `main`, origem local autorizada, host e gramática exata. Usar IDs decimais de intervalo verificado. Rejeitar caminhos livres, query inesperada, segmentos vazios, pontos, escapes percentuais, separadores codificados ou invertidos, NUL, drive, UNC e ADS. Nunca concatenar entrada do navegador ao sistema de arquivos.
2. Enfileirar em pool de leitura com **4 threads**, uma conexão por worker e fila limitada a 32 pedidos. Em conexão SQLite independente, obter descritor imutável por ID e geração, conferir estado, vínculo, raiz, marcador e configuração. Encerrar transação antes de abrir arquivos. Usar `ManagedBufferRoot::ensure_online` e `resolve_safe_rel_path` mesmo para valores do índice. Recusar links, junctions e reparse points. Validar destino final, volume e ancestralidade pelo handle aberto, ler do mesmo handle e evitar reabertura por caminho após validar. Nunca segurar mutex de captura, ator, mixer, encoder ou fila de exportação durante consulta, I/O, projeção ou resposta.
3. Limitar leitura a tamanho indexado e máximo permitido, validar caixas, offsets e contagens antes de alocar. Revalidar geração e disponibilidade antes da entrega. Se o FIFO vencer a corrida, devolver 410 e atualizar manifesto. Não manter pins de reprodução. Negar `writing`, `deleting`, `lost`, `.part`, caudas, exports, SQLite, marcador e perfil. Responder uma vez inclusive em cancelamento. Usar 400/403/405 para entrada, origem ou método, 404/410 para ausência ou expiração, 422 para mídia inválida e 503 para indisponibilidade ou saturação. Sem caminhos nos erros.
4. GET completo, sem Range, com `Content-Length` real quando houver corpo, `Cache-Control: no-store`, `X-Content-Type-Options: nosniff` e `Vary: Origin`. Restringir `Access-Control-Allow-Origin` à origem exata da janela, `http://tauri.localhost` em produção ou `http://127.0.0.1:5173` somente em desenvolvimento. Aplicar também a 204 e erros de origem autorizada. Negar origem ausente, nula ou externa. Sem credenciais, curingas ou acesso genérico a arquivos.
5. Validar origem, rota, método solicitado GET e subconjunto de cabeçalhos permitido antes do preflight. Responder OPTIONS sem leitura de mídia, com `204 No Content`, sem corpo, `Access-Control-Allow-Origin` exato, `Access-Control-Allow-Methods: GET, OPTIONS`, `Access-Control-Allow-Headers: Accept, Content-Type` e `Vary: Origin, Access-Control-Request-Method, Access-Control-Request-Headers`. Rejeitar métodos ou cabeçalhos fora da lista.
6. Usar `<img crossOrigin="anonymous" src={url}>` direto na rota JPEG, com modo CORS definido antes de `src`. Nenhum fetch, Blob ou gerenciamento de URL temporária de miniatura no React. Manter a URL de blob apenas para o MediaSource.

Configurar `app.security.csp` e `app.security.devCsp` separadamente a partir do Lote 3. Preservar hashes/nonces injetados pelo Tauri. Permitir estilos inline para posição e escala dinâmicas. No desenvolvimento usar o nonce do Vite ou script externo para o preâmbulo do React Refresh. Restringir capabilities a `main` local, bloquear navegação externa e novas janelas.

```json
{
  "csp": "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; font-src 'self' data:; img-src 'self' http://izanagi-media.localhost blob:; connect-src 'self' ipc: http://ipc.localhost http://izanagi-media.localhost; media-src 'self' blob:; object-src 'none'; base-uri 'none'; frame-src 'none'",
  "devCsp": "default-src 'self'; script-src 'self' http://127.0.0.1:5173; style-src 'self' 'unsafe-inline'; font-src 'self' data:; img-src 'self' http://izanagi-media.localhost blob:; connect-src 'self' ipc: http://ipc.localhost http://izanagi-media.localhost http://127.0.0.1:5173 ws://127.0.0.1:5173; media-src 'self' blob:; object-src 'none'; base-uri 'none'; frame-src 'none'"
}
```

### 5.2 Projeção fMP4 de uma trilha por resposta

Um `MediaSource` com **dois SourceBuffers independentes** em modo `segments`. Vídeo usa `video/mp4; codecs="avc1.PPCCLL"` com os bytes reais do §4.1. Áudio usa `audio/mp4; codecs="mp4a.40.2"`. Cada buffer recebe seu próprio init e apenas fragmentos com o mesmo ID. Nunca enviar o init de cinco trilhas ao player.

1. Em runtime, ler a estrutura do init e o índice de amostras do fragmento. Validar IDs, sessão, sequência, configuração registrada, timestamps, IDR, unicidade, tamanhos, contagens e limites dos offsets no `mdat`, com aritmética verificada. Reaproveitar o parser estrutural sem chamar `parse_and_verify_fragment_m4s` no handler. Ler apenas as regiões necessárias do mesmo handle.
2. Gerar em memória `ftyp + moov` com `mvhd`, um `trak` e um `trex` do ID 1 ou 5. Manter ID, escalas, próximo ID 6 e descritor original `avc1/avcC` ou `mp4a/esds`. Recalcular tamanhos. Preservar o validador de cinco trilhas para o formato persistido.
3. Gerar `moof(mfhd, traf)` e `mdat` somente com as amostras daquela trilha, sem caixa privada. Preservar `tfhd`, **`tfdt` original sem reescrita**, sequência, durações, flags e dados comprimidos. Na segunda passagem, ajustar `trun.data_offset` para tamanho do novo `moof` mais cabeçalho do novo `mdat`. Sem arquivo temporário, recodificação ou FFmpeg.
4. Verificar integridade SHA-256 de origem na recuperação pós-crash e nos testes. Comparar hashes de amostras da projeção com as originais apenas nos testes de [conformidade ISO BMFF para MSE](https://www.w3.org/TR/mse-byte-stream-format-isobmff/). Nenhum recálculo SHA-256 por requisição, seek ou prefetch. A gravação mantém checksums e digest atuais.

### 5.3 Eixo estável, pausas e sincronismo

- Ao abrir uma sessão, fixar a âncora do primeiro trecho disponível e manter o mapa por geração do armazenamento, sessão e run. Ordenar `ready` por `seq`, paginar e armazenar os limites dos runs já observados. Em cada trecho, `V0` é o primeiro `tfdt` de vídeo ancorado e `V1` o fim exclusivo da última amostra em ticks de 90 kHz. A base visual `B` é o fim visual anterior, inicialmente zero. Usar ticks inteiros, convertendo em segundos só no MSE. O fim é `B + (V1 - V0) / 90000`. Expandir o último run sem alterar bases já atribuídas.
- Antes do primeiro append do run ou seek, aplicar [`timestampOffset`](https://developer.mozilla.org/en-US/docs/Web/API/SourceBuffer/timestampOffset) de forma independente. No vídeo, `offset_video = B - V0 / 90000`. No Mix, `offset_audio = offset_video - priming_do_run / 48000`. Preservar a diferença original de PTS. Por exemplo, vídeo em [2, 7), [12, 16) e [20, 23) s forma [0, 5), [5, 9) e [9, 12) s no player, com offsets de vídeo −2, −7 e −11 s. Os marcadores `||` não ocupam duração de mídia.
- Mapear o inverso por trecho para exportar. No exemplo, a seleção visual [4, 6) s corresponde às partes originais [6, 7) e [12, 13) s, delimitadas por In 6 e Out 13. Na junção exata, In pertence ao próximo run e Out ao anterior. A régua, o playhead, as alças e o player usam a mesma transformação. Perdas e trocas de dispositivo recebem aviso separado. Lacunas por expiração ou corrupção exigem reconsulta, sem simular continuidade.
- Obter `priming_do_run` de `audio_trim_json.mix.start_samples` no fragmento que contém o primeiro pacote de Mix, mesmo ao abrir no fim ou paginar a partir do meio. Incluir o valor consolidado por run no manifesto e mantê-lo enquanto o run estiver disponível, mesmo depois que o FIFO apagar o primeiro segmento. Não sobrescrever com zeros posteriores. Na reabertura sem início nem valor conhecido, usar o padrão v1 de 1.024 apenas para material identificado desse encoder, marcar estimativa e medir a precisão. Para origem desconhecida sem metadados, sinalizar sincronismo indeterminado e oferecer prévia por miniatura. Nunca deduzir um priming exato a partir do zero de um segmento intermediário.
- Manter o deslocamento constante durante todo o run, sem arredondar a múltiplos de AU. No teste, 1.600 amostras deslocam apenas o áudio em 33,333 ms. Preservar os carimbos inteiros de ambos os fragmentos. No vídeo manter a janela padrão [0, +∞) e converter o offset com cuidado para não posicionar o primeiro IDR abaixo de zero por arredondamento.
- Configurar `appendWindowStart` e `appendWindowEnd` **apenas no áudio**, no início e no fim real do run. Início em `B`, fim no menor entre o fim visual do run e `offset_audio + (fim_AAC_48k - mix.end_samples) / 48000`. Enquanto o run estiver aberto, manter o fim em infinito. Se o fechamento for informado após o append da cauda, remover o excedente no buffer de áudio e aguardar `updateend` antes do próximo run. Para mudar de janela, restaurar primeiro o fim para infinito, ajustar o início e só então o novo fim. Se não houver intervalo útil, tratar como lacuna. Nunca truncar bytes de uma AU. Preservar a AU que atravessa dois fragmentos contínuos, sem reaplicar priming nem recortar a cada 5 s. Avaliar lacunas de borda de até uma AU (≈21,3 ms) e testar valores não múltiplos de 1.024.
- Quando o FIFO expirar o prefixo, **avançar somente `min_visual_time`** até o primeiro ponto retido. Não recalcular `B`, `V0`, offsets ou duração das pausas já mapeadas. Enfileirar `SourceBuffer.remove(0, min_visual_time)` em ambos os buffers se o intervalo for positivo. Não recriar `MediaSource`. Preservar o playhead se válido. Se expirou, buscar o primeiro trecho reproduzível e informar o usuário. Invalidar cortes afetados e pedir ajuste. Tratar buracos internos por perda ou pins separadamente, sem renumerar o eixo. Se não restar mídia, pausar e aguardar publicação.

### 5.4 Alimentação e descarte no React

1. Associar uma URL de `MediaSource` ao `<video playsInline>`, aguardar `sourceopen`, testar os dois MIME com `MediaSource.isTypeSupported` e criar os dois buffers. Cada um tem fila própria de init, offsets, janelas, append e remoção. Aguardar `updateend` e `updating === false` no buffer afetado. Barreira de ambos antes de seek ou reprodução. Anexar o init correspondente uma vez por buffer.
2. Ordenar por sequência em cada fila e limitar o conjunto a **2 requisições simultâneas e 32 MiB agregados** de mídia pendente no JS, incluindo respostas à espera de append. Reservar antes do fetch pelo limite superior no manifesto, liberar após consumo ou descarte e serializar as duas requisições se necessário. Começar pausado no último quadro reproduzível, indicando o fim selado na régua. Ao dar play no fim, voltar ao In válido ou ao primeiro ponto disponível. Usar `video.currentTime` e `requestVideoFrameCallback` para a UI.
3. Seek fora da janela cancela prefetch por `AbortController`, invalida respostas por número de pedido, busca o IDR do segmento e o fragmento anterior do mesmo run se necessário para o AAC. Reaplicar offsets e aguardar cobertura. Não reconstruir o player em seek, 410 ou rotação normal. Atualizar o manifesto em 410. Recriar MediaSource somente em troca de sessão, configuração de mídia, geração do armazenamento ou erro irrecuperável.
4. Em áudio 204, pular o append vazio, continuar as duas filas e conferir cobertura por AU vizinha. AAC contendo silêncio é válido. Dois buffers ainda exigem [interseção dos intervalos ativos no MSE](https://www.w3.org/TR/media-source-2/). Se houver lacuna confirmada, passar explicitamente ao próximo ponto comum e sinalizar o salto. Se não houver ponto comum após consultar os vizinhos disponíveis, pausar com miniatura, motivo e nova tentativa ao selar ou por ação do usuário. Não bloquear a fila nem substituir o Mix por outra trilha.
5. Manter até 15 s atrás e 30 s à frente, com tolerância de um fragmento por lado. Usar [`SourceBuffer.remove`](https://developer.mozilla.org/en-US/docs/Web/API/SourceBuffer/remove) nos dois buffers, preservando o GOP em uso e alinhando os descartes de vídeo a IDR. Em `QuotaExceededError`, reduzir prefetch, remover regiões frias e tentar uma vez após `updateend`. Encerrar o stream apenas no fim definitivo de sessão fechada com ambas as filas vazias.
6. Em erro irrecuperável de append ou decode, tentar uma reconstrução com os dois inits e IDR válido. Em falha persistente, ausência de MSE ou codec incompatível, pausar com miniatura e **Tentar novamente**. Preservar seleção, exportação válida e gravação. Ao desmontar, abortar leituras, cancelar callbacks, remover listeners, pausar, soltar `src`, chamar `load()`, revogar a URL do MediaSource e liberar filas. Limpeza idempotente sob React StrictMode.

## 6. Experiência da interface

### 6.1 Identidade e navegação

Adotar superfícies escuras sem preto puro, geometria inspirada no ícone do Izanagi, bordas de 1 px, cantos de 4 a 8 px, foco visível, ícones Lucide com rótulos acessíveis e números tabulares nos tempos. Usar o azul definido abaixo como referência. Vermelho exclusivo de gravação ativa e alertas, playhead branco, verde para sucesso. Sempre combinar cor com texto ou símbolo.

```css
@import "tailwindcss";

@theme {
  --color-bg-base: #0B0E14;
  --color-bg-surface: #121722;
  --color-bg-elevated: #1A2232;
  --color-border-subtle: #253045;
  --color-accent: #1F5EFF;
  --color-accent-hover: #3B7BFF;
  --color-text-primary: #F4F7FC;
  --color-text-secondary: #94A3B8;
  --color-recording: #EF4444;
  --color-success: #10B981;
}
```

Três áreas, **Timeline e Clipes**, **Exportações** e **Configurações**, com uma barra superior persistente. Hooks separados para snapshot e eventos, mídia, viewport, seleção, trabalhos e rascunho de configuração. Usar `useReducer` nas transições complexas e `useRef` para o player e filas. A UI sempre se reconcilia com o estado autoritativo do núcleo.

### 6.2 Barra superior e bandeja

- Exibir jogo e estado efetivo do ator. **Gravando** exige captura ativa. **Gravando em segundo plano** indica jogo sem foco com captura mantida. **Pausado manualmente** corresponde ao desarme explícito, que fecha e sela a sessão atual como no runtime existente. Retomar rearma a detecção. **Pausado (jogo minimizado)** vem de `PauseReason::Minimized`. Separar aguardando jogo, perda de foco, bloqueio, suspensão, falta de espaço, dispositivo indisponível e conteúdo protegido.
- Oferecer **Salvar últimos 30 s**, **Pausar/Retomar captura** e **Enviar à bandeja**. Bandeja com **Abrir Izanagi**, pausar/retomar, salvar e **Sair**. Compartilhar o mesmo comando de domínio entre barra, bandeja e atalhos. Mostrar indisponibilidade com motivo e resultado de cada ação.
- Preservar WGC exclusivamente por janela autorizada, sem fallback para monitor. Exibir borda obrigatória e capacidades reais. Windows 10 1903+ depende de WGC disponível, D3D11 e Media Foundation, inclusive Media Feature Pack nas edições N. Abaixo da build 20348, sinalizar loopback por processo indisponível e modo reduzido com vídeo e microfone opcional. Nunca substituir por captura global do dispositivo.

### 6.3 Timeline e clipes no estilo Steam

- Player 16:9 com ajuste de aspecto sem deformar, áudio nativo sincronizado, volume e mute independentes do mixer de gravação. Controles **−10 s**, **Play/Pause** (Espaço) e **+10 s** limitados à mídia disponível. Régua `MM:SS` com minutos cumulativos, playhead e seleção distinguíveis. Desabilitar atalhos do editor durante digitação ou interação com controles que consomem a tecla.
- Consultar resumo de todo o índice e paginar inclusive períodos fora da primeira janela UTC. Selecionar sessão por jogo e horário. Começar no fim do último `ready`. Seguir novas publicações só enquanto o usuário estiver no fim sem editar. Mostrar região em gravação como indisponível para seleção. Sem dados, oferecer orientação para armar a captura.
- Amostrar por largura visível, de 1 a 64 células. Para cada centro em tempo visual, converter para tempo original do run e buscar a miniatura indexada mais próxima dentro da tolerância da célula. Paginar todo o intervalo visível, deduplicar por ID, nunca repetir a última imagem para preencher espaço. Em lacuna, usar marcador neutro. Cancelar consultas antigas e limitar o LRU da UI a **128 itens ou 16 MiB**, o que vier primeiro. Estimar memória decodificada por largura × altura × 4, soltar referências de imagens removidas e medir o cache interno do navegador separadamente. Miniaturas tardias atualizam só as células afetadas.
- Pausas comprimidas como `||`, com duração real e motivo ao passar o mouse. Roda aplica zoom ancorado no tempo sob o cursor. Recalcular origem por `tempo_âncora − x_cursor × nova_escala` e limitar à sessão. Usar barra de pan horizontal e Shift + Roda. Preservar limites atuais de 10 a 6.000 ms/px e permitir ajustar à sessão.
- **Selecionar clipe** (`C`) seleciona 30 s úteis centrados no playhead. Deslocar para dentro dos limites nas extremidades e usar toda a mídia se menor. **Início aqui** (`[`) e **Fim aqui** (`]`) movem In/Out. Arrastar alças com captura de ponteiro, área de acerto mínima de 16 px e separação temporal mínima de 500 ms. Impedir cruzamento e seleção entre sessões. Em intervalo menor que o mínimo, informar motivo e desativar exportação.
- Calcular estimativa local instantânea somando `size_bytes × duração_intersectada / duração_segmento` nos trechos selecionados, sem acesso ao disco ou reserva de pins durante o arraste. Exibir como aproximação do material de origem, pois inclui as quatro faixas. Depois mostrar tempos e tamanho efetivos do remux.
- **Exportar Clipe** executa em um clique o modo escolhido, **Mixado** por padrão ou **Para Edição**. Nenhuma segunda confirmação em condições normais. Mostrar ajuste ao IDR anterior, estratégia de pausas e eventual divisão antes do disparo quando previsível.

### 6.4 Exportações e SaveLast

1. O núcleo resolve nome sanitizado e caminho único em `export_root`, revalida sessão, geração e intervalo, seleciona candidatos com preroll de 20 s e postroll de 5 s conforme o remux atual e calcula o corte efetivo. Preservar `request_key`, pins transacionais e TTL monotônico padrão de 60 s para planos. Confirmar apenas uma vez. Em erro ou abandono antes de confirmar, liberar plano e pins. O fechamento da janela não cancela um job aceito.
2. Mixado copia IDs de origem 1 e 5. Para Edição copia 1, 2, 3 e 4 como trilhas independentes. Manter fast-start, tabelas `co64`, trims, checksums e ausência do `uuid` privado. Usar `CompactWithElst` para pausas deliberadas (`focus` nas retomadas) e `SplitByRunNo` para `loss`, `device` ou opção explícita por compatibilidade com editores. Preservar interpretação de planos antigos com prefixo `split-`. Nunca compactar silenciosamente perda de mídia.
3. **Salvar últimos 30 s** preserva a captura da cauda aberta com `awaiting_tail`, pins de segmentos selados, snapshot privado limitado e reconciliação ao selar ou fechar. A restrição `ready` do player não elimina essa função. Não informar sucesso se faltar o último trecho. Manter fallback de divisão por run quando necessário.
4. Listar `planning`, `awaiting_tail`, `queued`, `remuxing`, `local_ready`, `failed` e `cancelled` em português, com progresso, erro, cancelamento, modo e intervalo efetivo. Registrar todos os caminhos de `RemuxOutputReport.files` em `output_paths_json` junto à conclusão do trabalho. Não ignorar falha de persistência. Usar `ExportOutcomeRecord::resolved_output_paths` para compatibilidade com histórico e partes `_part01.mp4`, `_part02.mp4` etc. Oferecer **Mostrar no Explorer** para cada arquivo existente. Indicar remoção externa sem inventar um caminho.
5. Manter `upload_state` disponível no histórico e distinguir o resultado local do remoto. Só apresentar ações de envio quando houver integração funcional.

### 6.5 Configurações e microfone

Preservar `AppConfig`, `ConfigPatch`, `AudioMixConfig`, `CatalogGameRule`, valores padrão, normalização, validação, estimador de espaço e gravação atômica. Ler arquivos antigos com defaults seguros. Exibir conflitos por `expected_revision` e manter edições locais não salvas ao receber uma atualização. Para novas opções, usar campos aditivos com `#[serde(default)]`. Na v2 preservar também campos desconhecidos, inclusive aninhados, ao aplicar patches e salvar em builds offline. Mesclar os campos validados com o documento original ou usar mapas de extensão com `#[serde(flatten)]`. Testar leitura, edição e regravação sem perda. A desserialização tipada atual não garante essa preservação.

| Grupo | Comportamento |
|---|---|
| Pastas e retenção | Seletores nativos para `buffer_root` e `export_root`. Mostrar espaço, duração efetiva e limites de FIFO. Preservar `retention_secs` (7.200), `max_buffer_bytes` (15 GB decimais) e `min_free_reserve_bytes` (2 GB). Bloquear destinos incompatíveis conforme validação atual. |
| Vídeo e tempo | Preservar `max_width`, `max_height`, `fps` (1920×1080 a 60 por padrão), `video_bitrate_bps` (12 Mbit/s), `aac_bitrate_bps`, `ultrawide_16_9_crop`, `allow_software_h264` desativado, `pause_resource_release_ms`, `stability_ms` e `reconcile_interval_ms`. Manter estes campos mesmo quando não editáveis na UI. |
| Detecção | `allowlist`, `blocklist`, `known_catalog`, `strict_mode`, seleção por executável ou janela e sugestão de jogo com confirmar, bloquear ou ignorar. Normalizar caminho e nome sem diferenciar caixa, deduplicar e preservar precedência dos vetos e bloqueios. |
| Comportamento | `auto_record_on_start` desligado por padrão e independente de iniciar com Windows. Em JSON legado, somente a ausência do campo usa o default de desserialização. `pause_when_minimized` ausente resulta em `true` pela função de default. `pause_on_focus_loss` ausente resulta em `false` por `#[serde(default)]`. Valores explícitos de ambos prevalecem. `load_from_file` desserializa, normaliza e valida sem forçar preferências. |
| Áudio | Ganho e mute por Jogo, Discord e Microfone, `microphone_enabled` somente por escolha explícita. Preservar `game_gain`, `discord_gain`, `mic_gain`, `game_muted`, `discord_muted` e `mic_muted`. Testar não ativa a gravação do microfone. |
| Sistema e extensões | Atalhos globais iniciais Ctrl+Alt+F9 para salvar, F10 com os mesmos modificadores para pausar/retomar e F11 para abrir. Reportar conflito e restaurar binding anterior em falha. Persistir personalização e autostart como extensões aditivas. Só mostrar integrações disponíveis. |

Em `ConfigPatch`, omitir um dos campos de pausa preserva o valor já salvo. `AppConfig::affects_active_media_pipeline` compara exatamente `buffer_root`, `max_width`, `max_height`, `fps`, `video_bitrate_bps`, `aac_bitrate_bps`, `ultrawide_16_9_crop`, `allow_software_h264` e `audio.microphone_enabled`. Mudança nesses campos exige transição controlada do pipeline, sujeita à recusa da §2.3. Alterações de regras, destino da exportação, retenção, política de pausa, ganhos ou mutes não reiniciam o pipeline por si.

**Teste de Microfone.** Só criar o canal ao ligar o teste. Reutilizar `ActiveMicTelemetry` quando a captura já tem microfone, ou abrir `OnDemandMicMeter` temporariamente. Entregar pico, dBFS, retenção de pico, clipping, nome e estado do dispositivo a até 20 Hz, coalescendo amostras. Manter a matemática de `src/audio/vu.rs` com ganho e mute, piso −60 dBFS, atenção a −6, clip a −1 e retenção de pico de 750 ms. Enviar `stop_mic_test` ao desligar ou sair da seção. Encerrar também em erro de `Channel::send`, `WindowEvent::Destroyed` ou saída da aplicação. Tornar a parada idempotente por geração e ID, sem heartbeat nem prazo de renovação. Liberar apenas o recurso temporário, nunca o microfone usado pelo gravador. Sem teste, zero transmissões de VU para a WebView.

## 7. Remoção do legado

Executar a remoção definitiva no Lote 4, depois de migrar a lógica útil e cobrir os comportamentos por testes.

- Remover `eframe`, `egui` (hoje via eframe), `wgpu` e backend DX12 da UI. Retirar a dependência direta do antigo `tray-icon`. O Tauri pode usar a própria dependência transitiva de bandeja. Manter D3D11 e os MFTs de **encode**.
- Excluir `src/ipc/pipe.rs`, `src/ipc/mod.rs` e o restante de `src/ipc/protocol.rs`. Retirar `NamedPipeServer`, clientes, framing JSON, PID/token, herança de handle, limite de preview Base64, `PROTOCOL_VERSION` e features Win32 exclusivas desse IPC. Remover `--pipe`, `--auth-stdin`, `--auth-handle`, `--daemon-pid`, spawn e supervisão de processos. Substituir modos `--daemon`, `--ui` e `--open-ui` por `--tray` ou abertura normal. Se mantidos temporariamente como aliases, nunca iniciar subprocesso.
- Retirar `src/media/preview_decoder.rs` e todos os `src/ui/*.rs` atuais, incluindo `mod.rs`, `dialogs.rs`, `export.rs`, `preview.rs`, `settings.rs`, `timeline.rs` e `video_preview.rs`. Remover a bandeja de `src/daemon/tray.rs`, a orquestração antiga de `src/daemon/mod.rs`, `UiSpawnGuard` e os entrypoints Rust da raiz após migração. Manter ícone, logs, cálculos e rotinas Win32 nos destinos indicados.
- O snapshot contém referências avulsas `public/assets/aistudio/encoder_ddd30d2a.rs` e `public/assets/aistudio/mf_h264_encoder_c514f9d6.cpp`. Não fazem parte do pipeline Rust atual. Desabilitar cópia de `public/` pelo Vite desde o Lote 3 (`publicDir: false`) e retirar os dois arquivos legados no Lote 4. Nunca compilar ou distribuir essa ponte FFI. Não criar `native/`.
- Portar os testes úteis de IPC, processos, preview e editor para API do núcleo, protocolo Tauri e TypeScript antes de retirar os testes obsoletos. Atualizar futuramente README, instruções de execução, requisitos do WebView2, homologação e release portátil. A especificação antiga continua como referência histórica.

## 8. CI e distribuição

Hoje `.github/workflows/ci.yml` roda diretamente em `[self-hosted, windows]` e a auditoria geral rejeita Tokio. `.github/workflows/build-release.yml` repete a auditoria e empacota o binário portátil. Adaptar ambos ao workspace. Separar a auditoria desde o Lote 1 nos dois workflows. Hoje o CI admite lock versionado ou gerado e a release não exige `--locked`. Na v2 proibir lock Cargo rastreado em ambos.

### 8.1 Gate Ubuntu desde o Lote 1

A inspeção estática indica uma fronteira portável viável. O manifesto atual restringe `windows` e `windows-core` por alvo, mas ainda inclui eframe no pacote raiz. `ManagedBufferRoot` e `resolve_safe_rel_path` usam `std::fs` e `Path`. Reparse points são específicos de Windows. Fora dele há UUID local de teste, relógio baseado em `Instant`, espaço livre simulado, JPEG por software e conversão de data alternativa no remux. O boot com `daemon.lock`, captura e drivers são específicos de Windows. Manter `#[cfg(windows)]` no módulo e seus imports e reexports, inclusive nos pontos de entrada dos workers. Deixar o decoder de prévia no legado. A biblioteca ainda não existe no commit base, portanto a compilação no Linux é um critério de aceite do Lote 1.

1. Disparar em PR para `main`, push em `main` e execução manual, com `contents: read`, concorrência por referência e cancelamento de execução superada. Fazer checkout sem persistir credenciais. Rejeitar qualquer `Cargo.lock`, `bun.lock` ou `bun.lockb` rastreado e, a partir do Lote 3, exigir o manifesto npm e `package-lock.json` da raiz.
2. Verificar estrutura, formatação e metadados. Gerar o lock efêmero no job. Rodar `cargo check --locked --manifest-path crates/izanagi-core/Cargo.toml -p izanagi-core --lib --no-default-features` e `cargo test --locked --manifest-path crates/izanagi-core/Cargo.toml -p izanagi-core --lib`. Cobrir relógio e saltos UTC simulados, defaults e patches JSON, mapa de trims, Annex B/AVCC, montagem e parsing BMFF, layout `co64`, SQLite WAL, caminhos relativos e FIFO com espaço simulado. Não inferir comportamento de NTFS, WIC, COM ou captura real. Não compilar a casca no Linux.
3. Nos Lotes 1 e 2, não executar npm nem exigir `dist/`. A partir do Lote 3 executar `npm ci`, `npm run typecheck`, `npm test` e `npm run build` com Node da §3. Testar mapas de tempo, seleção, viewport e as duas filas MSE. A build exclui fontes de referência. Mocks no Ubuntu não homologam WebView2.
4. Liberar o runner Windows via `needs` somente após o gate e para revisão confiável. PRs de forks ficam no runner hospedado até revisão explícita de um SHA confiável. Nunca executar código externo diretamente em máquina pessoal self-hosted com segredos ou via `pull_request_target`.

### 8.2 Windows self-hosted

Usar `runs-on: [self-hosted, windows]`, `shell: powershell`, MSVC x64, SDK Windows, Rust, WebView2 desde o Lote 2 e Node compatível desde o Lote 3. Checkout limpo, sem reaproveitar lock antigo. Gerar `Cargo.lock` efêmero por job e usar `--locked` dentro da execução. Registrar versões e hash do lock nos logs para diagnosticar deriva sem versioná-lo. Em PowerShell, usar `$ErrorActionPreference = 'Stop'` e verificar `$LASTEXITCODE` após cada processo nativo, inclusive nas etapas de release.

| Ordem | Verificação exigida |
|---|---|
| 1 | Desde o Lote 1, `cargo generate-lockfile` na raiz e `$target = 'x86_64-pc-windows-msvc'`. Somente a partir do Lote 3, `npm ci`, tipos, testes e build de produção antes de embutir `dist/`. |
| 2 | Executar separadamente `cargo check --locked --manifest-path crates/izanagi-core/Cargo.toml -p izanagi-core --lib --no-default-features --target $target`. Confirmar `default = []`. |
| 3 | `cargo tree --locked --manifest-path crates/izanagi-core/Cargo.toml -p izanagi-core --no-default-features --edges normal --target $target --prefix none`. Rejeitar Tauri, plugins, WebView, eframe, egui, wgpu, tray-icon, FFmpeg, tokio e reqwest na árvore padrão. Inspecionar também `--edges features` para verificar as features Win32 do núcleo. |
| 4 | Em invocações distintas, `cargo check --locked --workspace --all-targets --target $target`, `cargo test --locked --workspace --target $target` e uma verificação conjunta `cargo check --locked --manifest-path crates/izanagi-core/Cargo.toml -p izanagi-core --all-features --target $target`. Sem matriz por integração. |
| 5 | No Lote 1 preservar release do legado. No Lote 2 validar a casca com o HTML embutido e no 3 com assets Vite. Manter o pacote público legado até a troca. No Lote 4 usar `cargo build --locked --release -p izanagi --features custom-protocol --target $target`, com feature da casca ligada a `tauri/custom-protocol`. Abrir sem Vite e conferir bandeja e UI. |

O caminho do manifesto não desanexa o pacote do workspace. Usar `resolver = "2"`, selecionar somente o núcleo com `-p` em processos Cargo separados, sem `--workspace` nas auditorias. Assim as features Win32 da casca não mascaram dependências ausentes no núcleo.

Na release por tag `v*` ou acionamento manual confiável, preservar pacote `izanagi.exe`, README, `SHA256SUMS.txt` e artefato por SHA. Não incluir perfil, buffer ou credenciais. Testes ignorados de hardware continuam opt-in com desktop interativo preparado e execução serial (`cargo test --locked --workspace --target $target -- --ignored --test-threads=1`). Registrar build do Windows, WebView2, GPU, driver, uso de memória, handles, tempos e resultados por dispositivo. Sem evidência, marcar o cenário como pendente.

## 9. Execução incremental

Cada lote deve terminar com código compilável, validações automatizadas aplicáveis e um executável usável. Durante a coexistência manter somente um dono de gravação por raiz. Não lançar versão antiga e nova simultaneamente contra o mesmo buffer.

### Lote 1 · Workspace e núcleo

**Entrega.** Usar temporariamente a raiz como pacote legado e workspace com `crates/izanagi-core`. Migrar a lógica da seção 2 e testes de domínio. Reexportar os tipos necessários no pacote anterior e manter nele um adaptador de `IpcRouter` para a API tipada. O motor inicia sem UI ou pipe. Preservar a UI antiga executável até a troca. Remover dependências reversas, inclusive usos de `crate::` que apontem para a casca. Encapsular `RegisterHotKey` e adicionar autostart Win32 opt-in.

**Aceite e testes.**

- `cargo check --workspace --all-targets` e `cargo test --workspace` em Windows. Exigir gate Ubuntu e auditoria isolada da §8 já neste lote, incluindo a verificação conjunta das features do núcleo. Testar fila cheia em 64 comandos, parada sob saturação e recusa imediata da troca de raiz com job ativo. O host de teste inicia, consulta, grava com fontes simuladas, pausa, retoma e encerra sem Tauri e sem criar WGC adicional. Sink lento ou ausente não afeta a publicação.
- Portar `tests/{audio,capabilities,detector,foreground,fragment,recovery,remux,ring}.rs` e casos de domínio de `fixes_v2.rs` e `settings_detection.rs`. Validar JSON legado, relógio, mudança de raiz, conflito de atalho, revisão, retenção com pins, SaveLast, cancelamento e duas recuperações sucessivas de cópia de índice v1.
- Conferir que uma sessão existente permanece legível e exportável nos dois modos com hashes das amostras preservados. Executar o smoke WGC/NV12/H.264/quatro AAC/WIC de `tests/windows_hw.rs` em máquina preparada. O adaptador antigo ainda permite gravar e exportar.

### Lote 2 · Casca, bandeja, comandos e protocolo

**Entrega.** Adicionar `src-tauri` com nome temporário distinto do legado, ícone, ciclo de vida, single-instance, ponte, rotas independentes de vídeo e Mix e cancelamento por geração. Usar apenas um harness de teste com `src-tauri/harness/index.html` e script local mínimo para verificar comandos e protocolo. Sem mini-UI.

No `tauri.conf.json` transitório usar `"build": { "frontendDist": "harness" }`, relativo ao arquivo. Omitir `devUrl`, `beforeDevCommand` e `beforeBuildCommand`. Usar a CSP local de produção. Em ambos os workflows continuar a auditoria isolada e testar a casca com assets estáticos embutidos, sem Node, `npm ci`, React, Vite, `package-lock.json` ou `dist/`.

**Aceite e testes.**

- Compilar e iniciar em Windows. `--tray` não cria WebViews. Testar 20 ciclos alternando X e envio à bandeja, com gravação ativa. Abrir por clique, duplo clique, menu, hotkey e segunda instância simultâneos. Exigir um processo Izanagi residente, uma bandeja, no máximo uma `main` e nenhuma segunda inicialização do motor. Após cada fechamento, conferir em até 30 s a meta de zero processos do perfil, VU e assinaturas zerados e novos segmentos gravados. Se o runtime persistir, registrar PIDs e investigar antes de aceitar a meta.
- Testar `--probe` e `--capabilities` em release no terminal e com redirecionamento, com residente ativa. Validar JSON e ausência de abertura. Repetir `--tray` sem foco. Simular lock v1 ocupado, Runtime ausente, X concorrente com reabertura, envio à bandeja e saída durante criação. Medir latência de abertura, CPU, I/O do perfil, GPU e p95/p99 dos tempos de quadro do jogo durante inicialização a frio, comparando ao mesmo trecho com UI fechada.
- Substituir testes de handshake de `ipc_ui.rs` e de reabertura do daemon em `windows_hw.rs` por testes de comandos, reconciliação e saída. **Sair** durante gravação deve produzir último segmento válido, índice reabrível, `quick_check` íntegro e arquivos liberados. Fechar a janela com exportação confirmada não cancela o remux. Confirmar ordem de destruição antes do shutdown, saída em até 10 s com drain bloqueado e recuperação após interrupção. Exercitar logoff cancelado e confirmado.
- Exercitar handlers com IDs inexistentes, origem externa, traversal simples e duplo, junction, troca de raiz, estado não pronto, caixa truncada e exclusão concorrente. Validar MIME, CORS, OPTIONS 204, CSP e ausência de `uuid`. Por rota, exigir um `trak/trex` no init, um `traf` no fragmento presente, ID e `tfdt` preservados, e 204 para Mix ausente. Comparar amostras por hash nos testes. Injetar checksum errado na recuperação. Verificar progresso da captura com leitura lenta e descarte de respostas antigas após troca de raiz.

### Lote 3 · React, player e timeline

**Entrega.** Adicionar stack npm, retirar o harness, ativar Vite com `devUrl` local, `frontendDist: "../dist"`, hooks npm, `devCsp` e etapas npm nos workflows, aplicar tema e implementar barra, hooks, player, editor e exportação em um clique pela API do Lote 2. Portar regras de `tests/timeline_editor.rs` e `tests/preview.rs` para testes de cálculos e mídia, mantendo os testes de leitura de contêiner no núcleo.

**Aceite e testes.**

- Checkout limpo com `npm ci`, tipos, testes e build, seguido da compilação da casca. Testar atalhos, clipe centrado próximo às bordas, mínimo de seleção, pan, zoom ancorado, miniaturas únicas com paginação longa, playhead no fim e preservação da edição quando chega um segmento.
- Em WebView2 real, reproduzir gravação de pelo menos 20 min com duas pausas e três runs. Incluir seeks nas duas direções e tons identificáveis por fonte. Conferir Video Decode em NVIDIA compatível e testar GPU híbrida. Usar mídia decodificável real e casos de teste para priming de 1.024, 1.600 e 2.112 amostras, AU atravessando fragmento, padding de drain, Mix ausente e início expirado.
- **Medição A/V reproduzível.** Gravar flash e impulso simultâneos a cada segundo em uma janela de teste. Reproduzir a 1× e capturar a saída HDMI com vídeo e áudio embutido no mesmo relógio externo (≥60 fps e 48 kHz). Calibrar antes pela reprodução direta do sinal de referência e registrar o atraso fixo do instrumento. Para cada marcador, detectar o primeiro quadro acima de 50% da variação de brilho e a primeira amostra acima de 50% do pico do impulso correspondente. Calcular `abs(t_áudio − t_flash − atraso_instrumento)` em ms. Obter ao menos 30 pares no início, após cada retomada e no fim. Em cada janela ordenar e exigir valor de posição `ceil(0,95 × n)` (base 1) ≤ 50 ms. Registrar erros assinados e deriva entre janelas. Impulso ausente, duplicado ou eco reprova o ensaio.
- Monitorar intervalos em `buffered`, bytes em voo, heap e memória dos processos. Após aquecimento e descarte, manter a janela de 15 + 30 s com tolerância de um fragmento por borda, sem crescimento proporcional à sessão. Exercitar quota, expiração FIFO, codec incompatível, Mix ausente e troca de sessão. O usuário mantém acesso à timeline e exportação após falha do player.

### Lote 4 · Exportações, configurações, VU, retirada e CI

**Entrega.** Concluir histórico, Explorer, edição de preferências, teste de microfone, retirada da seção 7 e consolidação dos pipelines já ativos da seção 8. Tornar a raiz workspace virtual e a casca o único binário `izanagi`. Atualizar materiais de uso e homologação para o modelo novo.

**Aceite e testes.**

- Testar jobs com parte única e múltiplas, reabertura do histórico, Explorer por parte, falha de persistência, arquivo removido, espaço insuficiente, cancelamento e falha durante publicação. Validar Mixado com vídeo + uma faixa e Para Edição com vídeo + três faixas, além de SaveLast incluindo o último segundo. Verificar compactação e divisão em players e editores segundo `docs/homologacao-mvp.md`.
- Testar rascunho com alterações pendentes, revisão concorrente, allowlist/blocklist, modo estrito, Alt+Tab, minimização, troca de buffer, hotkeys, autostart desativável, modo reduzido, permissão negada, ganho, mute e clipping. Ligar e desligar VU com e sem gravação, destruir a janela durante teste e verificar zero envios e zero medidores temporários sem perder áudio gravado.
- Gate Ubuntu e Windows aprovados, sem locks proibidos, artefato portátil abrindo offline, sem pipeline legado ou dependências gráficas antigas. Repetir a homologação de 120 minutos em bandeja com amostras de 5 s. Medir memória do host separada da WebView, CPU, handles, GPU e continuidade dos segmentos. Comparar medianas dos minutos 10 e 120 com a referência do MVP (variação de Private Bytes < 20 MiB). Registrar separadamente a meta de WebView2 zerada e regressões do host.
- **Segundo ensaio de 120 min com UI aberta.** Gravar continuamente com retenção de 10 min e volume suficiente para girar por idade. Quando atingir o limite, alternar reprodução normal com cinco seeks por minuto, arraste de playhead, zoom e pan. Manter um trecho ainda válido selecionado durante várias expirações e depois forçar a expiração da seleção. Registrar a cada 5 s geração, identidade do MediaSource, reinicializações, `min_visual_time`, posição, filas, bytes em trânsito, cache, memória e segmentos. Exigir zero recriações causadas pelo FIFO, zero saltos de posição em material ainda válido, aviso na expiração, gravação contínua, duas requisições no máximo, ≤32 MiB pendentes e LRU ≤128 itens e ≤16 MiB. Verificar avanço sem stall em lacunas, limites da §5.4 e repetir o p95 A/V no fim.

## 10. Prontidão e validações restantes

**Pronta para iniciar o Lote 1.** O primeiro lote independe de npm e WebView2. Preservar a licença GPL-3.0-only e a independência do build em eventual integração futura. A base de código foi revisada estaticamente. Os critérios de aceite da §9 ainda exigem execução nos respectivos lotes.

| Momento | Evidência para avançar |
|---|---|
| Lote 1 | Núcleo independente nos dois alvos, compatibilidade com configuração e índice antigos, preservação de campos desconhecidos, recusa de troca de raiz sob exportação e testes do adaptador legado. |
| Lote 2 | Ciclos de abertura, destruição, cold start e saída sob gravação, liberação do perfil, comportamento do portátil, falha de diálogo e projeções unitárias verificadas em fixture real. |
| Lote 3 | Resolução completa travada em `package-lock.json`, HMR e CSP de produção, reprodução com dois buffers, offsets e medição por hardware. |
| Lote 4 | Dois ensaios prolongados, retirada do legado, CI e pacote portátil verificados. |

Esta revisão documental não instala dependências, executa builds ou certifica o hardware.
