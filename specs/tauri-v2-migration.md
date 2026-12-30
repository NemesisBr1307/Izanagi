# Izanagi v2 · Migração para Tauri, React e um núcleo reutilizável

**Especificação para implementação** · NemesisBr1307/Izanagi · Windows 10/11 x64, `x86_64-pc-windows-msvc` · GPL-3.0-only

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
    platform/                      atalhos, autostart, contratos de credenciais
    discord/  drive/               contratos de extensão e capacidades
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

- Expor contratos de presença (atualizar/limpar atividade), voz, conexão/desconexão e de upload (enfileirar, progresso, repetir, cancelar) sem tipos de rede públicos. Reservar `discord/{rpc,voice}`, `drive/{oauth,folders,upload,permissions}` e o adaptador de cofre Win32. Propagar as duas features pela casca independentemente. Sem provedor, devolver `UnsupportedFeature` e manter a gravação offline funcional, inclusive o áudio Discord via WASAPI.
- Preservar `discord_voice_events`, `voice_status`, `drive_folders`, `upload_state`, conta, pasta, arquivo, link, bytes, tentativas, próxima tentativa e erros. Configuração opcional futura com valores padrão desativados e leitura/gravação mesmo em builds sem a feature. Segredos somente no cofre. Não implementar login, Rich Presence, envio ou rede nesta migração.
- Tokio é permitido na casca e nos adaptadores opcionais. `reqwest` fica restrito às integrações no núcleo. O gravador nunca depende de executor assíncrono, mesmo com ambas habilitadas.

### 2.2 API para o aplicativo e para um futuro host

A fachada abaixo expressa contratos de domínio. Os nomes são propostos. As mensagens de comando são tipadas, com retorno individual e erro estruturado. Nenhum tipo de janela Tauri, URI, IPC, DTO do front-end ou callback JavaScript cruza a API.

```rust
IzanagiEngine::start(options, sources, event_sink) -> Result<IzanagiEngine, CoreError>
engine.handle() -> CoreHandle                         // clonável
handle.snapshot() -> Result<Snapshot, CoreError>
handle.submit(command: Command) -> Result<ReplyReceiver, CoreError>
handle.media_reader() -> MediaReader                 // leitura independente
engine.shutdown(self) -> Result<ShutdownReport, CoreError>

trait EventSink: Send + Sync {
    fn try_publish(&self, event: CoreEvent) -> PublishResult;
}
trait VideoFrameSource {
    fn device(&self) -> DeviceContext;
    fn try_next(&mut self) -> Result<Option<VideoEvent>, SourceError>;
    fn stop(&mut self);
}
trait AudioFeedSource {
    fn try_next(&mut self) -> Result<Option<AudioEvent>, SourceError>;
    fn stop(&mut self);
}
```

1. O dono do motor controla inicialização, recuperação, parada e `join`. O handle envia comandos por fila limitada, por exemplo `std::sync::mpsc::sync_channel` com `try_send`. Distinguir fila cheia, conflito de revisão, mídia expirada, armazenamento offline, comando inválido e encerramento. Aguardar respostas fora da thread da UI e dos callbacks de captura. Não executar código de consumidor lento no gravador.
2. Um despachante lê eventos Rust como `CaptureChanged`, `SegmentSealed`, `ExportProgress`, `ExportFinished`, `StorageChanged` e `MicLevel`. Entregar apenas após a transição efetiva. Coalescer telemetria, sinalizar lacunas por sequência e reconciliar por snapshot. Resultados de exportação ficam no SQLite. A gravação funciona com zero assinantes.
3. Injetar fábricas de fontes no início para instanciar cada provedor na thread adequada a COM/D3D11. O modo independente usa detector e fontes nativas. Um host poderá fornecer sua própria sessão, relógio, diretórios e fontes e desativar detector, hotkeys e autostart. O motor só encerra recursos que possui. `stop` de uma fonte emprestada solta a assinatura. Nenhuma dependência do Ikelos.
4. Hoje `Recording::start` cria `WgcWindowCapturer`, `tick` pega dispositivo/contexto em `r.wgc` e `Sound::start` cria a captura de microfone. Mover essas construções para os adaptadores. O encoder recebe dispositivo/contexto compatíveis e uma textura NV12, dimensões, geração e carimbo QPC. O provedor WGC mantém seleção por HWND, conversão BGRA, crop e miniatura opcional. O encoder e o `SegmentWriter` desconhecem a origem. Este último só recebe amostras comprimidas e metadados.
5. Contratar posse da textura por referência COM e garantia de conteúdo estável até liberação pelo consumidor, inclusive repetição de quadro estático. Serializar uso do contexto imediato, conferir dispositivo/LUID, formato e tamanho. Fila limitada privilegia o quadro mais recente. Perda de dispositivo ou mudança incompatível encerra a geração e exige novo IDR e configuração válida. Rejeitar callbacks antigos.
6. O adaptador WASAPI normaliza por fonte para PCM estéreo f32 a 48 kHz com origem (Jogo, Discord, Microfone), identidade, geração, descontinuidade e QPC. Encapsular reamostragem e controle de deriva existentes uma única vez antes da mistura em blocos de 480 frames. Preservar deduplicação de árvores, silêncio para fonte indisponível, ganho, mute e limitador. Distinguir ticks QPC com frequência de valores absolutos já em 100 ns de WGC/WASAPI. Subtrair a mesma origem da sessão e converter com aritmética inteira para 90/48 kHz. UTC só para calendário, consulta e retenção.

Na v2 implementar apenas WGC e WASAPI em produção. Testar os contratos com fontes de teste injetadas, inclusive retomada sem abrir outra sessão WGC.

### 2.3 Persistência, compatibilidade e encerramento

- Manter `%LOCALAPPDATA%\Izanagi\config.json`, `buffer-id`, exclusão mútua de `daemon.lock` compatível com versões antigas, e `<buffer_root>\IzanagiBuffer\<uuid>\` com `.izanagi-buffer-marker.json` e `index.sqlite`. Adquirir a exclusão antes de `recover_store`. Uma instância antiga ativa impede abrir o mesmo índice para gravação. Não criar um buffer novo silenciosamente para contornar falha de posse.
- Preservar WAL, chaves estrangeiras, `busy_timeout=5000`, `synchronous=NORMAL`, migração inicial e verificação aditiva de `exports.output_paths_json`. Executar recuperação antes de admitir comandos. Reconciliar sessões interrompidas, `writing`, `deleting`, arquivos parciais, caudas, exportações e pins. Validar que repetir a recuperação é idempotente.
- Manter `SegmentWriter` e publicação atômica. Reservar espaço e inserir `writing`, gravar `.part`, sincronizar e fechar, renomear sem sobrescrever, registrar miniaturas disponíveis, checksum e pins na publicação `ready`. Miniaturas WIC 160×90 usam fila limitada e podem chegar depois. Só emitir `SegmentSealed` após commit. FIFO por idade, teto e piso livre, respeitando pins, reserva da próxima escrita e suspensão da expiração por UTC em salto de relógio.
- Dar a cada worker sua conexão. Usar transações curtas e geração do armazenamento junto aos IDs. A troca de raiz já aparece em `handle_set_config` e nos workers de `runtime.rs`, apesar da orientação de reinício no README. Preparar e validar destino, aguardar ou recusar com indicação de trabalhos ativos, selar sessão antiga, persistir configuração e ponteiro de forma recuperável, trocar geração, invalidar leituras antigas e reabrir conexões. Em falha, conservar a última raiz consistente. Não mover nem excluir a anterior.

## 3. Stack e fronteira desktop

| Camada | Contrato obrigatório |
|---|---|
| Raiz | Node `>=22.14.0`, npm, `package.json` e `package-lock.json` versionados. Retirar as duas exclusões atuais do `.gitignore` no lote de front-end. Manter `node_modules/`, `dist/`, `target/` e `Cargo.lock` ignorados. Sem Bun, `bun.lock` ou outro gerenciador. |
| UI | `react` e `react-dom` `^19.0.1`, `lucide-react` `^0.546.0`, `@tauri-apps/api` `^2.12.5`. Hooks do React, componentes próprios, sem Redux, Zustand ou biblioteca pesada de UI. |
| Compilação | `typescript` `^7.0.2` com `target: "ES2022"`, `module: "ESNext"`, `moduleResolution: "bundler"`, `jsx: "react-jsx"`, `noEmit: true` e modo estrito. `vite` `^8.3.0`, `@vitejs/plugin-react` `^6.1.1`, `tailwindcss` e `@tailwindcss/vite` `^4.3.3`. Verificar tipos antes de gerar `dist/`. |
| Casca | Rust 2021, `tauri = "2"` com `tray-icon`, `tauri-build = "2"` em build-dependencies, `tauri-plugin-single-instance = "2"`, `tokio = "1"`, `windows = "0.58"`, `windows-core = "0.58"`. Em `src-tauri/build.rs`, somente `fn main() { tauri_build::build() }`. |
| Integração | Vite com plugins React e Tailwind v4, dev local em `http://127.0.0.1:5173` com porta fixa, `frontendDist: "../dist"`, `beforeDevCommand` e `beforeBuildCommand` via npm. Produção embute os assets e dispensa Node na máquina do jogador. |

Usar somente o plugin single-instance. O núcleo fornece `RegisterHotKey` com thread de mensagens e autostart opcional em `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`, valor Izanagi com executável absoluto entre aspas e `--tray`. Conferir registro real, tratar executável portátil movido e remover apenas o valor da aplicação ao desativar. A casca reutiliza a parte Win32 de `IFileOpenDialog` em thread COM STA, incluindo seletor de pasta, seleção de executável e cancelamento. Abrir `explorer.exe /select,"<arquivo>"` por argumento controlado, sem shell, após resolver exportação e parte no núcleo.

### 3.1 Ciclo de vida

1. Usar `tauri::Builder::default()`, registrar single-instance primeiro, configurar protocolo e comandos e criar em `setup` um único motor, estado gerenciado e `TrayIcon` com tempo de vida da aplicação. Criar a janela só quando solicitada. Em `tauri.conf.json`, declarar em `app.windows` a configuração `{ "label": "main", "create": false, "visible": false }`. Partida normal pede abertura após inicialização. `--tray` e autostart não instanciam WebView. Preservar `--probe` e `--capabilities` sem abrir a UI.
2. Construir com `.build(tauri::generate_context!())` e controlar o loop com `app.run`. O estado residente começa com `allow_exit = false`. Fechamento da última janela não autoriza encerrar.
3. Clique esquerdo ao soltar, duplo clique, **Abrir Izanagi**, atalho de abertura ou segunda instância convergem em `open_or_focus_main`. Desativar menu no clique esquerdo. Serializar as transições `ausente → criando → aberta → destruindo → ausente`. Coalescer aberturas concorrentes. Se aberta, restaurar, mostrar e focar. Se destruindo, registrar uma única reabertura após `Destroyed`. Ignorar pedidos durante saída. A segunda instância não inicializa o motor.
4. Agendar a criação em tarefa assíncrona separada do callback síncrono, sem segurar mutex durante a construção. Usar `WebviewWindowBuilder::from_config` para `main`, aplicar diretório e argumentos, construir, mostrar e focar. Em falha, voltar a ausente e exibir diagnóstico pela bandeja. O [builder do Tauri para Windows](https://docs.rs/tauri/latest/tauri/webview/struct.WebviewWindowBuilder.html) alerta sobre deadlock na criação síncrona dentro de handlers.
5. O X permite o fechamento nativo. **Enviar à bandeja** solicita `window.destroy()` em Rust. Nunca substituir por `hide()`, janela auxiliar invisível ou pré-aquecimento. No `WindowEvent::Destroyed` de `main`, invalidar a geração da janela, cancelar leituras e streams, parar o teste de microfone, liberar assinaturas, handles de WebView, planos não confirmados daquela janela e pins associados. Usar limpeza idempotente em Rust mesmo se o JavaScript falhar. Manter a sessão, hotkeys e jobs confirmados. Minimizar normalmente pode suspender renderização e prefetch.
6. **Sair** é ação da bandeja. Marcar `shutting_down` de forma atômica, rejeitar novas aberturas e comandos mutáveis, definir `allow_exit = true` e proteger contra saída prematura durante o flush. Parar fontes, drenar AAC e H.264, publicar o segmento aberto válido, reconciliar caudas de SaveLast e marcar sessão fechada ou interrompida com erro. Finalizar ou cancelar cooperativamente trabalhos em curso, persistir estados recuperáveis e liberar pins conforme o estado. Encerrar VU, hotkeys e workers, executar checkpoint passivo WAL, fechar conexões e liberar lock. Só depois marcar `shutdown_complete` e chamar `app.exit(0)`. Não bloquear o loop de eventos esperando `join`. Registrar erros e não marcar mídia incompleta como pronta.

Fluxo ilustrativo do [evento de saída](https://docs.rs/tauri/latest/tauri/enum.RunEvent.html), com flags lidas do estado da aplicação.

```rust
app.run(|app_handle, event| {
    if let tauri::RunEvent::ExitRequested { api, .. } = event {
        let state = app_handle.state::<Lifecycle>();
        if !state.allow_exit() || !state.shutdown_complete() {
            api.prevent_exit();
        }
    }
});
```

**Perfil e aceleração.** Aplicar `.data_directory(...)` em `%LOCALAPPDATA%\Izanagi\WebView2` e `.additional_browser_args(WEBVIEW2_BROWSER_ARGS)` a toda criação. Definir `WEBVIEW2_BROWSER_ARGS` como constante da casca, inicialmente `--use-angle=d3d11 --enable-accelerated-video-decode`. Avaliar os argumentos efetivos e defaults do runtime no Windows. Não desligar segurança web, sandbox ou validações de driver. ANGLE seleciona o backend gráfico. A escolha do decoder depende do WebView2, codec, GPU e driver. Medir uso de Video Decode e NVDEC em NVIDIA, separadamente de Video Encode, e testar iGPU/híbrido e software. Não prometer NVDEC só pela flag.

O [modelo de processos do WebView2](https://learn.microsoft.com/en-us/microsoft-edge/webview2/concepts/process-model) associa os processos ao perfil. Medir apenas os do Izanagi, aguardando a liberação após destruir a última WebView. Investigar referências persistentes em caso de retenção. Nunca matar processos Edge por nome.

### 3.2 Comandos, eventos e restauração

| Interface da casca | Contrato |
|---|---|
| `get_snapshot`, `set_recording`, `save_last`, `resolve_suggested_game` | Estado atual, motivo, jogo, capacidades, versão da configuração, geração do buffer, resumo de segmentos e sequência de eventos. Comandar gravação por valor desejado. SaveLast recebe duração e chave idempotente. |
| `query_timeline`, `list_thumbnails`, `get_playback_manifest` | Consulta UTC paginada por cursor estável, até 500 entradas e até 128 miniaturas por página. Manifesto com geração, sessão, hash de configuração, codecs, escala, identificadores, sequências, runs, motivos, tempos, trims, tamanhos e referências de mídia. Sem caminhos absolutos do buffer como fonte do player. |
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

## 5. Protocolo local e reprodução

### 5.1 Acesso binário seguro

Registrar `register_asynchronous_uri_scheme_protocol("izanagi-media", ...)` na casca. Usar o [mapeamento de esquema do Tauri no Windows](https://docs.rs/tauri/latest/tauri/struct.Builder.html#method.register_asynchronous_uri_scheme_protocol). A origem lógica `izanagi-media://localhost` corresponde por padrão a `http://izanagi-media.localhost` na WebView2. Centralizar a geração da URL (por exemplo com `convertFileSrc` e o esquema customizado), confirmar a forma recebida pelo handler e usar a mesma opção de HTTPS em toda a configuração caso habilitada. Sem listener TCP ou servidor HTTP externo.

| Rota relativa proposta | Consulta e resposta |
|---|---|
| `/v1/{generation}/{session}/init.mp4` | Sessão da raiz ativa com pelo menos um segmento `ready`, init validado e filtrado para 1 e 5. `video/mp4`. |
| `/v1/{generation}/{session}/segments/{segment_id}.m4s` | Registro `ready` da mesma sessão, projeção fMP4 1 e 5. `video/iso.segment`. |
| `/v1/{generation}/{session}/thumbs/{thumbnail_id}.jpg` | Miniatura indexada vinculada a segmento `ready` da sessão. JPEG original, `image/jpeg`. |

1. Aceitar apenas GET, com OPTIONS restrito se o runtime pedir preflight. Verificar janela `main`, origem local autorizada, host e gramática exata. Usar IDs decimais de intervalo verificado. Rejeitar caminhos livres, query inesperada, segmentos vazios, pontos, escapes percentuais, separadores codificados ou invertidos, NUL, drive, UNC e ADS. Nunca concatenar entrada do navegador ao sistema de arquivos.
2. Enfileirar em pool limitado de leitura. Em conexão SQLite independente, obter descritor imutável por ID e geração, conferir estado, vínculo, raiz, marcador e configuração. Encerrar transação antes de abrir arquivos. Usar `ManagedBufferRoot::ensure_online` e `resolve_safe_rel_path` mesmo para valores do índice. Recusar links, junctions e reparse points. Validar destino final, volume e ancestralidade pelo handle aberto, ler do mesmo handle e evitar reabertura por caminho após validar. Nunca segurar mutex de captura, ator, mixer, encoder ou fila de exportação durante consulta, I/O, hash, projeção ou resposta.
3. Limitar leitura a tamanho indexado e máximo permitido, validar caixas, offsets e contagens antes de alocar. Revalidar geração e disponibilidade antes da entrega. Se o FIFO vencer a corrida, devolver 410 e atualizar manifesto. Não manter pins de reprodução. Negar `writing`, `deleting`, `lost`, `.part`, caudas, exports, SQLite, marcador e perfil. Responder uma vez inclusive em cancelamento. Usar 400/403/405 para entrada, origem ou método, 404/410 para ausência ou expiração, 422 para mídia inválida e 503 para indisponibilidade ou saturação. Sem caminhos nos erros.
4. GET completo com `Content-Length` dos bytes retornados, `Cache-Control: no-store`, `X-Content-Type-Options: nosniff`, `Vary: Origin` e `Access-Control-Allow-Origin` somente para a origem local exata autorizada (produção padrão `http://tauri.localhost`, desenvolvimento apenas o Vite configurado). Sem curingas ou credenciais. Buscar inclusive JPEG via `fetch` CORS e criar URL de blob temporária. Sem Range no fluxo MSE. Nunca oferecer leitura arbitrária via protocolo asset.
5. CSP de produção com `default-src 'self'`, `script-src 'self'` mais hashes/nonces gerados pelo Tauri, `connect-src 'self' ipc: http://ipc.localhost http://izanagi-media.localhost`, `media-src 'self' blob:`, `img-src 'self' blob:`, `object-src 'none'`, `base-uri 'none'` e `frame-src 'none'`. Permitir HMR só em desenvolvimento. Restringir capabilities à janela local e às operações necessárias. Bloquear navegação externa e novas janelas.

### 5.2 Projeção fMP4 no núcleo

Usar um único `SourceBuffer` multiplexado em modo `segments`, com vídeo 1 e Mix 5. Não depender da seleção de `audioTracks` pelo Chromium. Filtrar tanto o init quanto cada fragmento. Nunca anexar o init original de cinco trilhas seguido por fragmentos de duas, nem apenas remover caixas sem ajustar offsets.

1. Validar a entrada pelos validadores originais, incluindo `validate_init_segment` e `parse_and_verify_fragment_m4s`. Verificar sessão, sequência, hash, IDR, timestamps, limites no `mdat` e ausência de IDs repetidos. O índice sozinho não substitui a verificação. Recusar configuração incompatível.
2. Gerar em memória `ftyp + moov` com `mvhd`, somente os `trak` 1 e 5 e somente os dois `trex` correspondentes. Conservar IDs, próximo ID 6, escalas e descritores `avc1/avcC` e `mp4a/esds` intactos. Recalcular tamanhos de caixas e validar com um verificador específico para a projeção. Não afrouxar o validador de cinco trilhas do armazenamento.
3. Recriar `moof` com `mfhd` e dois `traf`. Conservar sequência, IDs, flags, durações, base temporal e tamanhos das amostras selecionadas, ressalvado o ajuste de borda do AAC descrito adiante. Copiar apenas os bytes comprimidos de vídeo e Mix para novo `mdat`. Calcular em duas passagens `trun.data_offset = tamanho(moof) + cabeçalho(mdat) + bytes anteriores no novo mdat`, relativo ao início do `moof`. Descartar o `uuid` somente na resposta. Não usar o escritor persistente para gravar a projeção.
4. Verificar o [formato ISO BMFF para MSE](https://www.w3.org/TR/mse-byte-stream-format-isobmff/) e comparar hashes das amostras da projeção com as de origem. Sem FFmpeg, transcodificação, arquivo temporário ou escolha de outra faixa no lugar do Mix. Se faltar o ID 5, verificar cobertura pelo pacote anterior. Se faltar áudio útil, sinalizar trecho indisponível para A/V e oferecer nova tentativa ou prévia por miniatura. Não substituir Mix por microfone, Discord ou jogo.

### 5.3 Tempo, pausas e sincronismo

- O manifesto ordena por sessão e `seq` os segmentos selados. Agrupar intervalos contíguos por `run_no`. Para cada trecho, obter `V0` do primeiro `tfdt` de vídeo e `V1` do fim exclusivo da última amostra em ticks de 90 kHz. Definir `D = (V1 - V0) / 90000` e `B` como a soma das durações úteis anteriores. Manter ticks inteiros e evitar acumular arredondamentos de milissegundos. Não preencher pausas com quadros fictícios.
- Para o run, definir [`timestampOffset`](https://developer.mozilla.org/en-US/docs/Web/API/SourceBuffer/timestampOffset) como `B - V0 / 90000` antes do primeiro append e após seek que mude de trecho. Aplicar o mesmo deslocamento às duas trilhas, mantendo a diferença dos PTS. Não zerar cada fragmento separadamente. Por exemplo, vídeo em [2, 7), [12, 16) e [20, 23) s forma [0, 5), [5, 9) e [9, 12) s no player, com offsets −2, −7 e −11 s. Os marcadores `||` em 5 e 9 s não ocupam duração de mídia.
- Mapear o inverso por trecho para exportar. No exemplo, a seleção visual [4, 6) s corresponde às partes originais [6, 7) e [12, 13) s, delimitadas por In 6 e Out 13. Na junção exata, In pertence ao próximo run e Out ao anterior. A régua, o playhead, as alças e o player usam a mesma transformação. Perdas e trocas de dispositivo recebem aviso separado. Lacunas por expiração ou corrupção exigem reconsulta, sem simular continuidade.
- O MSE desconhece `audio_trims.mix`. No início real do run, descontar o priming uma vez na linha de tempo AAC e ignorar padding após o fim útil. Como o MFT inicia PTS no primeiro bloco PCM, projetar cada AU em `(pts_48k - priming_do_run) / 48000` antes do offset comum. Usar base assinada no cálculo e remover AUs inteiras de preroll já externas, sem escrever `tfdt` negativo. Manter a mesma correção em fragmentos seguintes e seeks. Não reaplicar priming no meio de um run ou quando o início tiver expirado sem metadados. Nesse caso usar a base disponível e sinalizar precisão limitada.
- Atribuir cada AU a uma única resposta. Preservar AUs que atravessam fronteiras internas, carregar o segmento anterior como preroll quando necessário e aplicar limites de append apenas nas bordas do run. Ajustar `tfdt` ao primeiro pacote retido. Não truncar bytes de AAC. Se uma borda parcial exigir descartar uma AU, medir a lacuna de até 1.024/48.000 s (≈21,3 ms) por borda. Validar transições em WebView2 com material real, incluindo o efeito de `appendWindowStart/End` em frames parciais. A duração seguinte vem do vídeo, sem acumular erro de AAC.

### 5.4 Alimentação e descarte no React

1. Criar `MediaSource`, associar URL de blob ao `<video playsInline>` e aguardar `sourceopen`. Testar `MediaSource.isTypeSupported('video/mp4; codecs="avc1.PPCCLL, mp4a.40.2"')` com os bytes reais substituídos. Criar o buffer, anexar uma vez o init filtrado e esperar `updateend`. A aceitação do MIME não comprova decodificação.
2. Fila única serializa append, mudança de offset, janelas temporais e remoção, sempre com `updating === false` e MediaSource aberto. Buscar `ArrayBuffer` por ordem de sequência com até duas requisições em voo, limitar a fila por bytes e descartar resultados de gerações antigas. Iniciar pausado no último quadro decodificável antes do fim selado e indicar o fim lógico na régua. Para reproduzir no fim, voltar ao In selecionado ou ao início disponível. O relógio é `video.currentTime`. Sincronizar a UI por `requestVideoFrameCallback` ou eventos de tempo.
3. Seek fora do buffer cancela prefetch via `AbortController`, invalida operações antigas, recupera IDR do segmento de destino e vizinho quando necessário, aplica o offset do run e aguarda cobertura antes de posicionar. Recriar MediaSource em troca de sessão, configuração, geração do armazenamento ou remapeamento pela FIFO. Preservar posição por ID e PTS se ainda existir. Novo segmento amplia duração sem deslocar edição em curso. Usar `endOfStream()` só ao fim definitivo da sessão fechada com fila vazia.
4. Janela inicial de retenção de 15 s atrás e 30 s à frente, ajustável por bitrate e quota. Remover faixas antigas e distantes com [`SourceBuffer.remove`](https://developer.mozilla.org/en-US/docs/Web/API/SourceBuffer/remove) em limites de IDR, preservando o GOP em uso. Limitar bytes em trânsito, revogar blobs descartados e não manter a sessão inteira em memória. Em `QuotaExceededError`, reduzir prefetch, remover faixas frias e tentar uma vez após `updateend`.
5. Em 410 atualizar manifesto. Em erro de append/decode, tentar uma reconstrução com init e IDR válidos. Em falha persistente, ausência de MSE/codec ou mídia inválida, pausar e mostrar miniatura com motivo e **Tentar novamente**. Manter seleção, exportação de material válido e gravação independentes. No descarte, abortar fetches, remover listeners, parar player, soltar `src`, chamar `load()`, revogar URLs e liberar filas. Tornar a limpeza segura sob remontagem do React.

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
- Amostrar por largura visível, de 1 a 64 células. Para cada centro em tempo visual, converter para tempo original do run e buscar a miniatura indexada mais próxima dentro da tolerância da célula. Paginar todo o intervalo visível, deduplicar por ID, nunca repetir a última imagem para preencher espaço. Em lacuna, usar marcador neutro. Cancelar consultas antigas e limitar cache LRU por quantidade e bytes. Miniaturas tardias atualizam só as células afetadas.
- Pausas comprimidas como `||`, com duração real e motivo ao passar o mouse. Roda aplica zoom ancorado no tempo sob o cursor. Recalcular origem por `tempo_âncora − x_cursor × nova_escala` e limitar à sessão. Usar barra de pan horizontal e Shift + Roda. Preservar limites atuais de 10 a 6.000 ms/px e permitir ajustar à sessão.
- **Selecionar clipe** (`C`) seleciona 30 s úteis centrados no playhead. Deslocar para dentro dos limites nas extremidades e usar toda a mídia se menor. **Início aqui** (`[`) e **Fim aqui** (`]`) movem In/Out. Arrastar alças com captura de ponteiro, área de acerto mínima de 16 px e separação temporal mínima de 500 ms. Impedir cruzamento e seleção entre sessões. Em intervalo menor que o mínimo, informar motivo e desativar exportação.
- Calcular estimativa local instantânea somando `size_bytes × duração_intersectada / duração_segmento` nos trechos selecionados, sem acesso ao disco ou reserva de pins durante o arraste. Exibir como aproximação do material de origem, pois inclui as quatro faixas. Depois mostrar tempos e tamanho efetivos do remux.
- **Exportar Clipe** executa em um clique o modo escolhido, **Mixado** por padrão ou **Para Edição**. Nenhuma segunda confirmação em condições normais. Mostrar ajuste ao IDR anterior, estratégia de pausas e eventual divisão antes do disparo quando previsível.

### 6.4 Exportações e SaveLast

1. O núcleo resolve nome sanitizado e caminho único em `export_root`, revalida sessão, geração e intervalo, seleciona candidatos com preroll de 20 s e postroll de 5 s conforme o remux atual e calcula o corte efetivo. Preservar `request_key`, pins transacionais e TTL monotônico padrão de 60 s para planos. Confirmar apenas uma vez. Em erro ou abandono antes de confirmar, liberar plano e pins. O fechamento da janela não cancela um job aceito.
2. Mixado copia IDs de origem 1 e 5. Para Edição copia 1, 2, 3 e 4 como trilhas independentes. Manter fast-start, tabelas `co64`, trims, checksums e ausência do `uuid` privado. Usar `CompactWithElst` para pausas deliberadas (`focus` nas retomadas) e `SplitByRunNo` para `loss`, `device` ou opção explícita por compatibilidade com editores. Preservar interpretação de planos antigos com prefixo `split-`. Nunca compactar silenciosamente perda de mídia.
3. **Salvar últimos 30 s** preserva a captura da cauda aberta com `awaiting_tail`, pins de segmentos selados, snapshot privado limitado e reconciliação ao selar ou fechar. A restrição `ready` do player não elimina essa função. Não informar sucesso se faltar o último trecho. Manter fallback de divisão por run quando necessário.
4. Listar `planning`, `awaiting_tail`, `queued`, `remuxing`, `local_ready`, `failed` e `cancelled` em português, com progresso, erro, cancelamento, modo e intervalo efetivo. Registrar todos os caminhos de `RemuxOutputReport.files` em `output_paths_json` junto à conclusão do trabalho. Não ignorar falha de persistência. Usar `ExportOutcomeRecord::resolved_output_paths` para compatibilidade com histórico e partes `_part01.mp4`, `_part02.mp4` etc. Oferecer **Mostrar no Explorer** para cada arquivo existente. Indicar remoção externa sem inventar um caminho.
5. Reservar área discreta de status e ação futura do Google Drive, vinculada a `upload_state` e capacidade efetiva. Sem integração ativa, ocultar envio ou indicar **Em breve**. Separar sucesso local do estado remoto.

### 6.5 Configurações e microfone

Preservar `AppConfig`, `ConfigPatch`, `AudioMixConfig`, `CatalogGameRule`, valores padrão, normalização, validação, estimador de espaço e gravação atômica. Ler arquivos antigos com defaults seguros. Exibir conflitos por `expected_revision` e manter edições locais não salvas ao receber uma atualização. Para novas opções, usar campos aditivos com `serde(default)`. Não perder seções opcionais ao salvar em builds offline.

| Grupo | Comportamento |
|---|---|
| Pastas e retenção | Seletores nativos para `buffer_root` e `export_root`. Mostrar espaço, duração efetiva e limites de FIFO. Preservar `retention_secs` (7.200), `max_buffer_bytes` (15 GB decimais) e `min_free_reserve_bytes` (2 GB). Bloquear destinos incompatíveis conforme validação atual. |
| Vídeo e tempo | Preservar `max_width`, `max_height`, `fps` (1920×1080 a 60 por padrão), `video_bitrate_bps` (12 Mbit/s), `aac_bitrate_bps`, `ultrawide_16_9_crop`, `allow_software_h264` desativado, `pause_resource_release_ms`, `stability_ms` e `reconcile_interval_ms`. Manter estes campos mesmo quando não editáveis na UI. |
| Detecção | `allowlist`, `blocklist`, `known_catalog`, `strict_mode`, seleção por executável ou janela e sugestão de jogo com confirmar, bloquear ou ignorar. Normalizar caminho e nome sem diferenciar caixa, deduplicar e preservar precedência dos vetos e bloqueios. |
| Comportamento | `auto_record_on_start` desligado por padrão e independente de iniciar com Windows. `pause_when_minimized=true` e `pause_on_focus_loss=false` inclusive para JSON legado. Regras, retenção, destino de exportação, ganhos e mutes mudam a quente. Usar `affects_active_media_pipeline` para fechar e reiniciar de forma controlada quando mudar raiz, formato, encoder ou habilitação do microfone. |
| Áudio | Ganho e mute por Jogo, Discord e Microfone, `microphone_enabled` somente por escolha explícita. Preservar `game_gain`, `discord_gain`, `mic_gain`, `game_muted`, `discord_muted` e `mic_muted`. Testar não ativa a gravação do microfone. |
| Sistema e extensões | Atalhos globais iniciais Ctrl+Alt+F9 para salvar, F10 com os mesmos modificadores para pausar/retomar e F11 para abrir. Reportar conflito e restaurar binding anterior em falha. Persistir personalização e autostart como extensões aditivas. Reservar seções opcionais Discord Rich Presence e Google Drive. |

**Teste de Microfone.** Só criar o canal ao ligar o teste. Reutilizar `ActiveMicTelemetry` quando a captura já tem microfone, ou abrir `OnDemandMicMeter` temporariamente. Entregar pico, dBFS, retenção de pico, clipping, nome e estado do dispositivo a até 20 Hz, coalescendo amostras. Manter a matemática de `src/audio/vu.rs` com ganho e mute, piso −60 dBFS, atenção a −6, clip a −1 e retenção de pico de 750 ms. Encerrar ao desligar, sair da seção, perder o canal, destruir a janela ou sair do aplicativo. Em falha da UI, manter uma expiração de segurança equivalente aos 2,5 s atuais com renovação somente durante o teste. Liberar apenas o recurso temporário, nunca o microfone usado pelo gravador. Sem teste, zero transmissões de VU para a WebView.

## 7. Remoção do legado

Executar a remoção definitiva no Lote 4, depois de migrar a lógica útil e cobrir os comportamentos por testes.

- Remover `eframe`, `egui` (hoje via eframe), `wgpu` e backend DX12 da UI. Retirar a dependência direta do antigo `tray-icon`. O Tauri pode usar a própria dependência transitiva de bandeja. Manter D3D11 e os MFTs de **encode**.
- Excluir `src/ipc/pipe.rs`, `src/ipc/mod.rs` e o restante de `src/ipc/protocol.rs`. Retirar `NamedPipeServer`, clientes, framing JSON, PID/token, herança de handle, limite de preview Base64, `PROTOCOL_VERSION` e features Win32 exclusivas desse IPC. Remover `--pipe`, `--auth-stdin`, `--auth-handle`, `--daemon-pid`, spawn e supervisão de processos. Substituir modos `--daemon`, `--ui` e `--open-ui` por `--tray` ou abertura normal. Se mantidos temporariamente como aliases, nunca iniciar subprocesso.
- Retirar `src/media/preview_decoder.rs` e todos os `src/ui/*.rs` atuais, incluindo `mod.rs`, `dialogs.rs`, `export.rs`, `preview.rs`, `settings.rs`, `timeline.rs` e `video_preview.rs`. Remover a bandeja de `src/daemon/tray.rs`, a orquestração antiga de `src/daemon/mod.rs`, `UiSpawnGuard` e os entrypoints Rust da raiz após migração. Manter ícone, logs, cálculos e rotinas Win32 nos destinos indicados.
- O snapshot contém referências avulsas `public/assets/aistudio/encoder_ddd30d2a.rs` e `public/assets/aistudio/mf_h264_encoder_c514f9d6.cpp`. Não fazem parte do pipeline Rust atual. Desabilitar cópia de `public/` pelo Vite desde o Lote 3 (`publicDir: false`) e retirar os dois arquivos legados no Lote 4. Nunca compilar ou distribuir essa ponte FFI. Não criar `native/`.
- Portar os testes úteis de IPC, processos, preview e editor para API do núcleo, protocolo Tauri e TypeScript antes de retirar os testes obsoletos. Atualizar futuramente README, instruções de execução, requisitos do WebView2, homologação e release portátil. A especificação antiga continua como referência histórica.

## 8. CI e distribuição

Hoje `.github/workflows/ci.yml` roda diretamente em `[self-hosted, windows]` e a auditoria geral rejeita Tokio. `.github/workflows/build-release.yml` repete a auditoria e empacota o binário portátil. Adaptar ambos ao workspace. A separação da auditoria deve entrar com a casca para não quebrar o CI intermediário.

### 8.1 Gate Ubuntu

1. Disparar em PR para `main`, push em `main` e execução manual, com `contents: read`, concorrência por referência e cancelamento de execução superada. Fazer checkout sem persistir credenciais. Rejeitar qualquer `Cargo.lock`, `bun.lock` ou `bun.lockb` rastreado e, a partir do Lote 3, exigir o manifesto npm e `package-lock.json` da raiz.
2. Validar estrutura, formatação dos pacotes migrados, metadados Cargo, ausência de GUI e código nativo autoral no núcleo e testes portáveis sem abrir WGC. Usar `cargo test -p izanagi-core --lib` para casos portáveis com isolamento por `cfg(windows)`. Não exigir build Linux da casca desktop Windows.
3. Com o front-end, configurar Node compatível, executar `npm ci`, `npm run typecheck`, `npm test` e `npm run build`. Exigir testes de mapas de tempo, seleção, viewport e fila MSE. A build deve excluir arquivos fonte de referência. Um teste com mocks no Ubuntu não homologa WebView2.
4. Liberar o runner Windows via `needs` somente após o gate e para revisão confiável. PRs de forks ficam no runner hospedado até revisão explícita de um SHA confiável. Nunca executar código externo diretamente em máquina pessoal self-hosted com segredos ou via `pull_request_target`.

### 8.2 Windows self-hosted

Usar `runs-on: [self-hosted, windows]`, `shell: powershell`, MSVC x64, SDK Windows, Rust, Node compatível e WebView2. Checkout limpo, sem reaproveitar lock antigo. Gerar `Cargo.lock` efêmero por job e usar `--locked` dentro da execução. Registrar versões e hash do lock nos logs para diagnosticar deriva sem versioná-lo. Em PowerShell, usar `$ErrorActionPreference = 'Stop'` e verificar `$LASTEXITCODE` após cada processo nativo, inclusive nas etapas de release.

| Ordem | Verificação exigida |
|---|---|
| 1 | `npm ci`, tipos, testes e build de produção antes de embutir `dist/`. `cargo generate-lockfile` na raiz. Definir `$target = 'x86_64-pc-windows-msvc'`. |
| 2 | `cargo check --locked --workspace --all-targets --target $target` e `cargo test --locked --workspace --target $target`. |
| 3 | `cargo tree --locked -p izanagi-core --no-default-features --edges normal --target $target --prefix none`. Rejeitar Tauri, plugins, WebView, eframe, egui, wgpu, tray-icon, FFmpeg, tokio e reqwest nessa árvore. Conferir separadamente que `default = []` e que nenhuma feature puxa UI. Evitar unificação com dependências da casca nesta auditoria. |
| 4 | Executar `cargo check --locked -p izanagi-core --target $target --features discord-rpc`, repetir com `drive`, depois `cargo check --locked --workspace --all-features --target $target`. Validar integrações indisponíveis sem rede nem credenciais. |
| 5 | Compilar release com assets embutidos e protocolo de produção, por exemplo `cargo build --locked --release -p izanagi --features custom-protocol --target $target` com feature da casca encaminhada a `tauri/custom-protocol`. Abrir sem Vite, conferir tray e UI. |

Na release por tag `v*` ou acionamento manual confiável, preservar pacote `izanagi.exe`, README, `SHA256SUMS.txt` e artefato por SHA. Não incluir perfil, buffer ou credenciais. Testes ignorados de hardware continuam opt-in com desktop interativo preparado e execução serial (`cargo test --locked --workspace --target $target -- --ignored --test-threads=1`). Registrar build do Windows, WebView2, GPU, driver, uso de memória, handles, tempos e resultados por dispositivo. Sem evidência, marcar o cenário como pendente.

## 9. Execução incremental

Cada lote deve terminar com código compilável, validações automatizadas aplicáveis e um executável usável. Durante a coexistência manter somente um dono de gravação por raiz. Não lançar versão antiga e nova simultaneamente contra o mesmo buffer.

### Lote 1 · Workspace e núcleo

**Entrega.** Usar temporariamente a raiz como pacote legado e workspace com `crates/izanagi-core`. Migrar a lógica da seção 2 e testes de domínio. Reexportar os tipos necessários no pacote anterior e manter nele um adaptador de `IpcRouter` para a API tipada. O motor inicia sem UI ou pipe. Preservar a UI antiga executável até a troca. Remover dependências reversas, inclusive usos de `crate::` que apontem para a casca. Encapsular `RegisterHotKey` e adicionar autostart Win32 opt-in.

**Aceite e testes.**

- `cargo check --workspace --all-targets` e `cargo test --workspace` em Windows. Auditoria isolada do núcleo e builds com cada feature e ambas. O host de teste inicia, consulta, grava com fontes simuladas, pausa, retoma e encerra sem Tauri e sem criar WGC adicional. Sink lento ou ausente não afeta a publicação.
- Portar `tests/{audio,capabilities,detector,foreground,fragment,recovery,remux,ring}.rs` e casos de domínio de `fixes_v2.rs` e `settings_detection.rs`. Validar JSON legado, relógio, mudança de raiz, conflito de atalho, revisão, retenção com pins, SaveLast, cancelamento e duas recuperações sucessivas de cópia de índice v1.
- Conferir que uma sessão existente permanece legível e exportável nos dois modos com hashes das amostras preservados. Executar o smoke WGC/NV12/H.264/quatro AAC/WIC de `tests/windows_hw.rs` em máquina preparada. O adaptador antigo ainda permite gravar e exportar.

### Lote 2 · Casca, bandeja, comandos e protocolo

**Entrega.** Adicionar `src-tauri` com nome temporário distinto do legado, página local mínima embutida de diagnóstico, ícone e inicialização sem Vite obrigatório. Implementar ciclo de vida, single-instance, ponte, protocolo, projeção 1+5 e cancelamento por geração. Isolar a auditoria de dependências nos dois workflows. Não exigir arquivos React do próximo lote.

**Aceite e testes.**

- Compilar e iniciar em Windows. `--tray` não cria WebViews. Testar 20 ciclos alternando X e envio à bandeja, com gravação ativa. Abrir por clique, duplo clique, menu, hotkey e segunda instância simultâneos. Exigir um processo Izanagi residente, uma bandeja, no máximo uma `main` e nenhuma segunda inicialização do motor. Após cada fechamento, conferir em até 30 s a meta de zero processos do perfil, VU e assinaturas zerados e novos segmentos gravados. Se o runtime persistir, registrar PIDs e investigar antes de aceitar a meta.
- Substituir testes de handshake de `ipc_ui.rs` e de reabertura do daemon em `windows_hw.rs` por testes de comandos, reconciliação e saída. **Sair** durante gravação deve produzir último segmento válido, índice reabrível, `quick_check` íntegro e arquivos liberados. Fechar a janela com exportação confirmada não cancela o remux.
- Exercitar handlers com IDs inexistentes, origem externa, traversal simples e duplo, junction, raiz trocada, estado não pronto, caixa truncada, checksum errado e exclusão concorrente. Validar tipos, CORS, CSP, ausência de `uuid` na resposta, exatamente dois `trak/trex/traf` no caso normal e bytes comprimidos idênticos. Simular leitura lenta e observar avanço da captura.

### Lote 3 · React, player e timeline

**Entrega.** Adicionar stack npm, substituir a página de diagnóstico, aplicar tema e implementar barra, hooks, player, editor e exportação em um clique pela API do Lote 2. Portar regras de `tests/timeline_editor.rs` e `tests/preview.rs` para testes de cálculos e mídia, mantendo os testes de leitura de contêiner no núcleo.

**Aceite e testes.**

- Checkout limpo com `npm ci`, tipos, testes e build, seguido da compilação da casca. Testar atalhos, clipe centrado próximo às bordas, mínimo de seleção, pan, zoom ancorado, miniaturas únicas com paginação longa, playhead no fim e preservação da edição quando chega um segmento.
- Em WebView2 real, reproduzir gravação válida de ao menos 20 minutos com duas pausas, áudio identificável por fonte, seeks para frente e para trás e três runs. Testar flash e impulso no início, nas retomadas e no fim. Meta p95 de erro A/V absoluto ≤ 50 ms sem deriva crescente, eco ou fontes duplicadas. Conferir aceleração pelo motor de GPU em NVIDIA compatível. Fixtures sintéticas de empacotamento não comprovam decodificação.
- Monitorar intervalos em `buffered`, bytes em voo, heap e memória dos processos. Após aquecimento e descarte, manter a janela de 15 + 30 s com tolerância de um fragmento por borda, sem crescimento proporcional à sessão. Exercitar quota, expiração FIFO, codec incompatível, Mix ausente e troca de sessão. O usuário mantém acesso à timeline e exportação após falha do player.

### Lote 4 · Exportações, configurações, VU, retirada e CI

**Entrega.** Concluir histórico, Explorer, edição de preferências, teste de microfone, integração visual futura, retirada da seção 7 e pipelines da seção 8. Tornar a raiz workspace virtual e a casca o único binário `izanagi`. Atualizar materiais de uso e homologação para o modelo novo.

**Aceite e testes.**

- Testar jobs com parte única e múltiplas, reabertura do histórico, Explorer por parte, falha de persistência, arquivo removido, espaço insuficiente, cancelamento e falha durante publicação. Validar Mixado com vídeo + uma faixa e Para Edição com vídeo + três faixas, além de SaveLast incluindo o último segundo. Verificar compactação e divisão em players e editores segundo `docs/homologacao-mvp.md`.
- Testar rascunho sujo, revisão concorrente, allowlist/blocklist, modo estrito, Alt+Tab, minimização, troca de buffer, hotkeys, autostart desativável, modo reduzido, permissão negada, ganho, mute e clipping. Ligar e desligar VU com e sem gravação, destruir a janela durante teste e verificar zero envios e zero medidores temporários sem perder áudio gravado.
- Gate Ubuntu e Windows aprovados, sem locks proibidos, artefato portátil abrindo offline, sem pipeline legado ou dependências gráficas antigas. Repetir a homologação de 120 minutos em bandeja com amostras de 5 s. Medir memória do host separada da WebView, CPU, handles, GPU e continuidade dos segmentos. Comparar medianas dos minutos 10 e 120 com a referência do MVP (variação de Private Bytes < 20 MiB). Registrar separadamente a meta de WebView2 zerada e regressões do host.

## 10. Validações recomendadas antes do Lote 1

| Risco | Decisão baseada em evidência |
|---|---|
| Perfil variável e sincronismo após pausa | Guardar amostras reais de diferentes encoders, com dois ou mais runs, priming, padding e flash/impulso. Provar projeção 1+5, offsets e transições no WebView2 alvo. Não modificar o formato persistido para resolver incompatibilidade do player. |
| WebView residente ou criação concorrente | Medir em um protótipo isolado os ciclos de criação e destruição, liberação do perfil, callbacks simultâneos e aceleração em NVIDIA e GPU híbrida. Tratar 0 MB e NVDEC como metas de homologação. |
| Extração do motor compartilhado | Fixar contrato de posse de textura, relógio e geração, autorização de hotkeys e política de troca de raiz com jobs ativos. Validar cópia de banco e configuração antigos, incluindo extensões e caminhos multipartes. Definir integração futura com o Ikelos respeitando GPL-3.0-only e independência de build. |
| Dependências e distribuição | Confirmar resolução das faixas npm solicitadas, compatibilidade Node/TypeScript/Vite e disponibilidade do WebView2 Runtime no Windows alvo antes de congelar a matriz de CI. Não trocar versões silenciosamente. Planejar diagnóstico de runtime ou codecs ausentes para a distribuição portátil. |

A implementação só pode ser considerada homologada com evidências dos testes de software e dos cenários de hardware aplicáveis. Este documento não altera a aplicação nem registra resultados de execução.
