# Izanagi

Gravador e clipador nativo de jogos open-source para **Windows 10/11 x64** (`x86_64-pc-windows-msvc`), licenciado sob **GPL-3.0-only**.

## Arquitetura v2 (Tauri v2 + React 19 + `izanagi-core`)

- **Processo único (`izanagi.exe`) com modo bandeja *destroy/recreate***: o núcleo nativo (`crates/izanagi-core`) permanece residente na bandeja do sistema gerenciando detecção, captura, buffer circular, retenção FIFO, atalhos globais e fila de exportações. Ao fechar a janela principal ou clicar em **Enviar à bandeja**, a janela WebView2 (`main`) é destruída completamente e recriada sob demanda ao reabrir.
- **Núcleo Rust isolado (`izanagi-core`)**: 100% independente de Tauri, WebView, UI e rede no perfil padrão (`default = []`), utilizando `rusqlite` (`bundled`) para o índice SQLite local.
- **Captura restrita à janela**: usa exclusivamente Windows Graphics Capture (`CreateForWindow`) e D3D11/Media Foundation H.264 em hardware (fallback software apenas por opt-in explícito), sem migração silenciosa para o monitor.
- **Mídia, player MSE e exportação sem recodificação**:
  - Buffer circular fMP4 (fragmentos de ~5 s) com 1 trilha H.264 e 4 trilhas AAC-LC (Mix, Jogo, Discord e Microfone).
  - Player de revisão embutido com **Media Source Extensions (MSE)** alimentado pelo protocolo local `izanagi-media://` (`init` e segmentos projetados de 2 trilhas — Vídeo + Mix — em leitura somente leitura com `Cache-Control: no-store`).
  - Exportação MP4 *fast-start* (`moov` antes de `mdat`, `co64`, sem caixa `uuid`) nos modos **Mixado** (1 faixa AAC) ou **Para Edição** (3 faixas AAC separadas) por cópia direta de amostras, com suporte a compactação de pausas ou divisão por trecho (`_part01`, `_part02`).
- **Extensões opcionais**: `discord-rpc` e `drive` permanecem desativadas por padrão e isoladas exclusivamente no `izanagi-core` (zero chamadas de rede no perfil offline padrão).

## Usar o pacote portátil

Extraia `izanagi.exe`, `README.md` e `SHA256SUMS.txt` em uma pasta local e confira a integridade comparando o hash SHA-256 de `izanagi.exe` com `SHA256SUMS.txt`.

- **Execução normal**: inicie `izanagi.exe` para abrir diretamente a interface principal (a instância única traz a janela existente para frente caso o aplicativo já esteja ativo).
- **Modo bandeja**: inicie com `izanagi.exe --tray` para manter apenas o núcleo residente na bandeja sem abrir a janela (usado também pela opção **Iniciar com o Windows** em Configurações).
- **Sondagem de capacidades**: `izanagi.exe --probe` ou `izanagi.exe --capabilities` imprime em JSON as capacidades detectadas do sistema sem tocar `daemon.lock` ou `index.sqlite`. Outras flags: `--version` e `--help`.

Em **Configurações**, escolha as pastas do buffer circular e de exportação, adicione seus jogos à Allowlist (por arquivo `.exe` ou pela lista de janelas abertas) e arme a captura. O microfone só é gravado mediante opt-in explícito e o botão **Testar microfone** abre o medidor VU sob demanda sem alterar essa preferência.

Na aba **Timeline**, navegue pelas sessões, faça scrub instantâneo, defina marcadores `IN`/`OUT` e exporte no modo Mixado ou Para Edição. Acompanhe o andamento, cancele jobs ativos ou abra cada arquivo/parte no Explorer pela aba **Exportações**.

O arquivo de configuração fica em `%LOCALAPPDATA%\Izanagi\config.json`. Consulte o [roteiro de homologação](docs/homologacao-mvp.md) para os critérios de verificação em hardware.

## Requisitos e compatibilidade

- **WebView2 Runtime (Evergreen)**: presente nativamente no Windows 11 e na maioria das instalações atualizadas do Windows 10. Caso ausente no Windows 10, instale o *Microsoft Edge WebView2 Runtime* oficial.
- **Vídeo acelerado**: Windows 10 1903+ com `GraphicsCaptureSession::IsSupported`, D3D11 e Media Foundation. Em edições Windows N é necessário o *Media Feature Pack*.
- **Áudio isolado por processo (Application Loopback)**: requer Windows build ≥ 20348 (Windows 11). Em builds anteriores (como Windows 10 22H2 19045), o aplicativo informa a capacidade real e opera em modo reduzido (vídeo + microfone opcional), sem simular isolamento usando o mix global do sistema.
- **Compilação local**: requer Rust (`x86_64-pc-windows-msvc`), MSVC Build Tools e Node.js 22.x (LTS). A build portátil oficial é gerada pelo workflow `.github/workflows/build-release.yml` no GitHub Actions.
