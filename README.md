# Izanagi

Gravador e clipador nativo de jogos open-source para **Windows 10/11 x64** (`x86_64-pc-windows-msvc`), licenciado sob **GPLv3**.

## Arquitetura do MVP (B0–B10)

- **100% código autoral em Rust**: sem Tauri, WebView2, Node/Electron, WebRTC, backend próprio ou fontes C/C++ autorais (nenhum `build.rs` no projeto).
- **Nota de distribuição sobre SQLite**: a crate `rusqlite` com a feature `bundled` incorpora o SQLite oficial (código C de terceiro) no binário final. A exigência de Rust integral aplica-se ao código autoral; o usuário final não precisa de compilador, runtime web ou SQLite instalado no sistema. Para compilar localmente no Windows é necessário o conjunto MSVC Build Tools.
- **Execução dual (`--daemon` e `--ui`)**: um único `izanagi.exe` com daemon headless residente (bandeja, atalhos, captura e buffer circular) e processo gráfico descartável em `egui`/`eframe` + `wgpu` (`Backends::DX12`, `PowerPreference::LowPower`).
- **Captura restrita à janela**: usa exclusivamente Windows Graphics Capture (`CreateForWindow`) e D3D11/Media Foundation, sem migração silenciosa para o monitor.
- **Mídia e exportação sem recodificação**: buffer circular fMP4 (fragmentos de ~5 s) com 1 trilha H.264 e 4 trilhas AAC-LC (Jogo, Discord, Microfone e Mix), permitindo exportação rápida mixada ou separada para edição por cópia de amostras.
- **Extensões opcionais (`B11–B13`)**: `discord-rpc` e `drive` ficam desativadas por padrão no `Cargo.toml`, isolando `tokio` e `reqwest` fora do núcleo offline.

## Usar o pacote portátil

Extraia os três arquivos e compare `(Get-FileHash .\izanagi.exe -Algorithm SHA256).Hash` com `SHA256SUMS.txt`. Execute `.\izanagi.exe --daemon` e abra a interface pela bandeja ou com `.\izanagi.exe --ui`. Em Configurações, adicione o caminho completo do jogo à allowlist, confirme as pastas e arme a captura. O microfone exige ativação explícita. A mudança da pasta do buffer vale após reiniciar e cada pasta conserva seu próprio índice.

Feche a janela para liberar a GUI. Use a bandeja para salvar os últimos segundos ou sair. Para exportar, selecione um trecho na timeline e escolha Mixado ou Para Edição. Se o editor não interpretar as pausas, selecione a divisão por trecho. Acompanhe a fila em Exportações.

O arquivo de configuração fica em `%LOCALAPPDATA%\Izanagi\config.json`. Consulte o [roteiro de homologação](docs/homologacao-mvp.md) no repositório. A build portátil é gerada no GitHub Actions por execução manual de Build portátil Windows ou por tag `v*`. Habilite `run_hw_tests` apenas em sessão interativa preparada.

## Compatibilidade

- **Vídeo automático**: Windows 10 1903+ com `GraphicsCaptureSession::IsSupported`, D3D11 e Media Foundation. Em edições Windows N é necessário o *Media Feature Pack*.
- **Áudio isolado por processo (Application Loopback)**: requer Windows build ≥ 20348 (Windows 11). Em builds anteriores (como Windows 10 22H2 19045), o aplicativo informa a capacidade real e opera em modo reduzido (vídeo + microfone), sem simular isolamento com o mix global do dispositivo.

## Compilação e verificação (Windows PowerShell)

```powershell
$ErrorActionPreference = 'Stop'
$target = 'x86_64-pc-windows-msvc'
rustup target add $target
if ($LASTEXITCODE -ne 0) { throw 'Target MSVC indisponível' }
cargo check --workspace --all-targets --target $target
if ($LASTEXITCODE -ne 0) { throw 'Falha no cargo check' }
cargo test --workspace --target $target
if ($LASTEXITCODE -ne 0) { throw 'Falha no cargo test' }
```

Para executar a sondagem de capacidades no terminal em modo debug:

```powershell
cargo run -- --probe
```
