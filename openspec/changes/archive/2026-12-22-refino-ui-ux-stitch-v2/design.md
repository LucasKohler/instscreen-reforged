# Design

## Mapa de Contexto

### Arquivos envolvidos
- **Design System e Primitivos (`src/app/`)**:
  - `src/app/theme.rs` (731 linhas) — Paleta Neon Arena (`CLASSIC`), fontes OFL embutidas (`Anybody-ExtraBold.ttf`, `SpaceGrotesk-Regular.ttf`, `JetBrainsMono-Regular.ttf`), helpers de texto/ícone e visual `egui`.
  - `src/app/widgets.rs` (1.370 linhas) — Primitivos `chamfer_polygon`, `chamfer_button`, `chamfer_frame`, `status_badge`, `hud_stat`, `signal_bars`, `sparkline`, `meter`, `segmented`, `toggle`, amostra debug.
- **Telas do Aplicativo (`src/app/`)**:
  - `src/app/mod.rs` (6.646 linhas) — Estado global `App`, roteador `Tela`, top bar/header, shell principal, ciclo de vida de sessões e texturas de preview.
  - `src/app/share.rs` (4.515 linhas) — Telas 01 (`Início`), 02 (`Escolher o que transmitir`, incluindo `webcam_card` e áudio por app) e 03 (`Transmitindo — AO VIVO`).
  - `src/app/settings.rs` (2.430 linhas) — Tela 04 (`Configurações`), incluindo autosave, áudio por aplicativo, abertura com Windows e rotação de link.
  - `src/app/watch.rs` (6.784 linhas) — Telas 05 (`Aguardando`), 06 (`Conectando`), 07 (`Erro de conexão`), 08 (`Aviso de PC fraco`), 09 (`Assistindo AO VIVO`), 10 (`Várias transmissões`), 11 (`Webcam ampliada`) e 12 (`Drawer Áudio e Qualidade`).
- **Captura e Preview Local de Webcam**:
  - `src/media/webcam.rs` (18 linhas) — Tipos compartilhados de webcam.
  - `src/webcam.rs` (409 linhas) — Captura Media Foundation no Windows (`Cam`, `list`, `size`).
  - `src/platform/linux/webcam.rs` (909 linhas) — Gêmeo Linux (V4L2/PipeWire) com API pública idêntica.
  - `src/session.rs` — Sessão ativa do transmissor (onde a webcam é aberta junto à tela e enviada no WebRTC; hoje já possui `preview` da tela principal).

### Dependências e restrições
- Sem dependências novas no `Cargo.toml` — todos os efeitos visuais (grid tático, pools radiais de luz ambiente, chanfros 45°, brackets HUD, brilho especular, superfícies glassmorphic translúcidas, sparklines, barras de sinal, sliders neon e switches táteis) são desenhados diretamente com `egui::Painter` e `Shape` / `Mesh`.
- Paridade estrita de API pública entre os gêmeos Windows (`src/webcam.rs`) e Linux (`src/platform/linux/webcam.rs`).
- Validador obrigatório em toda fatia: `just verify` e `just clippy-windows` (sem habilitar GTK/`libappindicator` no Linux).
- Área de risco: `src/session.rs` está listada em `risco: segredos e acesso` em `.agents/fabrica.yaml`. Qualquer alteração ali deve ser cirúrgica, restrita ao buffer de preview local da webcam e ao controle de ligar/desligar a faixa de webcam ao vivo, sem tocar em tokens, geração de sala ou autenticação.

## Goals / Non-Goals

**Goals:**
- Reproduzir com fidelidade extrema o sistema visual **Neon Arena v2** do Google Stitch (`1831152515243208225`) nas 12 telas do aplicativo desktop em `egui`.
- Entregar preview real, fluido e espelhado horizontalmente da própria webcam na Tela 02 (quando toggle ON) e PiP chanfrado + botão `WEBCAM ON/OFF` funcional na Tela 03 ao vivo.
- Preservar integralmente todos os fluxos funcionais existentes (sala fixa, simulcast, áudio por aplicativo, multitransmissor até 4, adaptação/Modo Leve, reconexão automática).

**Non-Goals:**
- Alterar protocolo WebRTC, sinalização ou relay.
- Portar HTML/CSS ou embutir WebView.
- Mudar semântica de permissões, tokens ou armazenamento de configurações.

## Decisions

### 1. Primitivos Neon Arena v2 centralizados em `theme.rs` e `widgets.rs`
- **Decisão**: Concentrar todos os novos tokens e primitivos visuais na Fatia 1 (`theme.rs` + `widgets.rs`) antes de refinar qualquer tela:
  - Escala de chanfros: `CHAMFER_SM = 7.0` (ou 8.0), `CHAMFER_MD = 10.0..12.0`, `CHAMFER_LG = 14.0..16.0`.
  - Paleta v2 refinada: manter `#0A0A10` (`bg`), `#12121C` (`surface`), `#1A1A28` (`surface_elevated`), `#222234` (`surface_hover`), `#2A2A3D` (`border_subtle`), `#C6FF1A` (`primary`), `#FF2E88` (`secondary`), `#22E1FF` (`tertiary`), `#F2F2F7` (`on_surface`), `#8A8AA3` (`on_surface_muted`), `#5E5E74` (`on_surface_subtle`).
  - Helpers de pintura no `Painter`:
    - `paint_tactical_grid(painter, rect)` — grade ortogonal de 32 px com `rgba(42,42,61,0.24)`.
    - `paint_ambient_pool(painter, rect, center_norm, color, intensity)` — gradiente radial suave em camadas concêntricas simulando o `radial-gradient` do Stitch sem shader customizado.
    - `paint_hud_brackets(painter, rect, arm_len, thickness, color)` — 4 cantoneiras em L nos vértices.
    - `paint_card_specular(painter, rect)` — linha especular superior de 1 px (`rgba(255,255,255,0.06)`).
    - `glass_hud_fill()` / `glass_drawer_fill()` — superfícies semitransparentes (`rgba(10,10,16,0.82)` e `rgba(14,14,22,0.92)`) com borda sutil e brilho especular.
    - `neon_slider(...)`, `tactile_switch(...)`, `chamfer_progress_bar(...)`, `hud_telemetry_card(...)` (com sparkline/barras).
- **Alternativa descartada**: Desenhar chanfros e brackets inline em cada tela. Aumentaria duplicação e causaria deriva visual entre as 12 telas.

### 2. Preview local espelhado da própria webcam na Tela 02 (pré-live)
- **Decisão**: Criar um leitor leve de preview local da webcam (`WebcamPreview` / `preview_reader` com API idêntica em `src/webcam.rs` e `src/platform/linux/webcam.rs`, expondo frames RGBA/BGRA recentes em um `Arc<Mutex<Option<PreviewFrame>>>`) ativado **somente** enquanto o usuário está na Tela 02 com o toggle `WEBCAM` ligado e uma câmera válida selecionada.
- **Liberação determinística do dispositivo**: Como Media Foundation (Windows) e V4L2 (Linux) frequentemente exigem acesso exclusivo à câmera, o preview local da Tela 02 **MUST** ser parado e dropado (com join breve) imediatamente ao: (a) desligar o toggle `WEBCAM`, (b) trocar o dispositivo de câmera, (c) sair da Tela 02, ou (d) clicar em `ENTRAR AO VIVO →` antes de iniciar a `Session`.
- **Espelhamento horizontal**: No `egui::Painter::image(...)`, inverter as coordenadas UV horizontais (`Rect::from_min_max(pos2(1.0, 0.0), pos2(0.0, 1.0))`) — custo zero em CPU/GPU.
- **Alternativa descartada**: Manter a câmera aberta na Tela 02 e tentar reutilizar o handle na `Session`. Introduziria complexidade alta entre DX11/MF e PipeWire/V4L2; o `open()` em `src/webcam.rs` já possui retry de 5 s para reabertura limpa.

### 3. PiP da própria webcam e toggle `WEBCAM ON/OFF` ao vivo na Tela 03
- **Decisão**:
  - Para o PiP chanfrado na Tela 03 (`VOCÊ · CAM · 1080P30`), a `Session` passa a expor um buffer de último frame local da faixa de webcam (`pub webcam_preview: Arc<Mutex<Option<WebcamPreviewFrame>>>`) preenchido diretamente a partir dos frames capturados pela própria câmera ativa (ou em taxa reduzida ~15–30 fps para não onerar a UI), desenhado no canto inferior direito do preview 16:9 com UV espelhado horizontalmente, moldura chanfrada `chamfer_sm` lima e brackets ciano.
  - Para o botão `WEBCAM ON/OFF` no dock inferior da Tela 03, reutilizar o fluxo de reconfiguração/reinício suave de mídia da sessão (ou ativação/desativação da track de webcam na sessão mantendo a sala fixa e os espectadores conectados), garantindo que o estado real da faixa (`session.has_webcam()` / `session.webcam_active()`) governe tanto o botão quanto a visibilidade do PiP.
- **Alternativa descartada**: Abrir uma segunda captura da mesma câmera só para o PiP da Tela 03. Falharia por lock exclusivo da câmera no Windows/Linux.

### 4. Referência obrigatória ao Stitch v2 durante a implementação
- **Decisão**: Cada fatia de tela referencia explicitamente os nós e arquivos HTML do projeto Stitch `1831152515243208225` e deve inspecionar o HTML correspondente antes de editar, garantindo fidelidade de hierarquia, espaçamento, rótulos em pt-BR, cores de destaque e microinterações.

### 5. Ícone oficial do aplicativo (barra de tarefas, janela e bandeja)
- **Decisão**: Criar o ícone Neon Arena (fundo `#0A0A10` chanfrado com moldura sutil e símbolo/monograma `#C6FF1A`) em `assets/icon.svg` e `assets/icon.ico` (multi-resolução 16, 32, 48, 64 e 256 px), sincronizar `packaging/linux/instscreen.svg`, atualizar `window_icon()` (64×64 RGBA nítido) e `tray_icon(live)` em `src/app/theme.rs`, e adicionar `build.rs` em Rust puro que gera um `.res` Win32 (`RT_ICON` + `RT_GROUP_ICON`) em `OUT_DIR` e passa `cargo:rustc-link-arg-bin=instscreen=<path.res>` quando o alvo for Windows (`CARGO_CFG_TARGET_OS == "windows"`).
- **Por quê**: No Windows, o ícone da barra de tarefas e do Explorer depende do recurso `.ico` embutido no `.exe` (além do `WM_SETICON` do `eframe`). Gerar o `.res` em Rust puro no `build.rs` evita adicionar crates novas no `Cargo.toml` e funciona com `lld-link` e `link.exe` sem depender de `rc.exe` no PATH.
- **Alternativa descartada**: Adicionar `winresource` no `Cargo.toml`. Introduziria nova dependência de build e ainda dependeria de `rc.exe`/`llvm-rc` no ambiente.

## Paralelismo

### 1. Arquivos que cada módulo toca
- **Fatia 1 (Design System v2)**: `src/app/theme.rs`, `src/app/widgets.rs`
- **Fatia 2 (Preview local & PiP de Webcam — backend/mídia)**: `src/media/webcam.rs`, `src/webcam.rs`, `src/platform/linux/webcam.rs`, `src/session.rs`
- **Fatia 1.4 (Ícone oficial do aplicativo — barra de tarefas, janela e bandeja)**: `build.rs`, `assets/icon.svg`, `assets/icon.ico`, `packaging/linux/instscreen.svg`, `src/app/theme.rs` (após `0.1`, sem disputar com nenhuma outra tarefa da Onda 1)
- **Fatia 3 (Telas do Transmissor — 01, 02 e 03)**: `src/app/share.rs`, `src/app/mod.rs` (apenas cabeçalho/estado de preview de webcam do transmissor)
- **Fatia 4 (Configurações — Tela 04)**: `src/app/settings.rs`
- **Fatia 5 (Espectador Pré-live e Erro — Telas 05, 06 e 07)**: `src/app/watch.rs` (seções Aguardando, Conectando, Erro)
- **Fatia 6 (Espectador Ao Vivo, Modo Leve, Multitransmissor, Webcam Ampliada e Drawer — Telas 08, 09, 10, 11 e 12)**: `src/app/watch.rs` (seções Assistindo 1 pessoa, Modo Leve, Multitransmissor, Webcam ampliada e Drawer Som e Qualidade)
- **Fatia 7 (Validação visual tela a tela + polish final)**: `docs/evidencias-refino-ui-ux-stitch-v2.md` e ajustes cirúrgicos se alguma divergência for encontrada.

### 2. Arquivos disputados e saída
- `src/app/theme.rs` e `src/app/widgets.rs`: disputados por todas as telas → **resolvidos integralmente na Fatia 1 (base)** com todos os primitivos e tokens fechados antes das telas começarem.
- `src/app/watch.rs`: arquivo único de 6.784 linhas que contém tanto as telas 05–07 quanto 08–12 → **sequencial entre Fatia 5 e Fatia 6** (não paralelizar duas fatias editando `watch.rs` ao mesmo tempo para evitar conflitos de merge).
- `src/app/mod.rs`: contém o shell/header compartilhado e estado `App` → mudanças de estado do preview da webcam ficam concentradas na **Fatia 3**; Fatias 4, 5 e 6 não editam `mod.rs` (ou apenas consomem contratos já prontos).

### 3. Contratos entre as partes (fechados na base)
- **Design System (`theme.rs` + `widgets.rs`)**:
  - Constantes `CHAMFER_SM`, `CHAMFER_MD`, `CHAMFER_LG`, `GRID_STEP = 32.0`.
  - Funções `paint_tactical_grid`, `paint_ambient_pool`, `paint_hud_brackets`, `paint_card_specular`, `glass_hud_fill`, `glass_drawer_fill`, `chamfer_panel`, `tactile_switch`, `neon_slider`, `chamfer_progress_bar`, `hud_telemetry_card`.
- **Preview de Webcam (`media/webcam.rs`, `webcam.rs`, `platform/linux/webcam.rs`, `session.rs`)**:
  - `pub struct PreviewFrame { pub width: u32, pub height: u32, pub rgba: Arc<[u8]>, pub seq: u64 }` em `src/media/webcam.rs`.
  - `pub struct WebcamPreview` (implementado com assinatura idêntica em Windows e Linux): `WebcamPreview::start(link: &str) -> Result<Self>`, `pub fn latest(&self) -> Option<PreviewFrame>`, `pub fn error(&self) -> Option<String>`, e `Drop` que encerra a thread e libera o dispositivo.
  - Em `Session`: `pub fn webcam_preview_frame(&self) -> Option<PreviewFrame>` (ou `pub webcam_preview: Arc<Mutex<Option<PreviewFrame>>>`) e suporte para alternar webcam ligada/desligada preservando a sala.

### 4. O que é sequencial e por quê
- **Onda 1 (paralela)**: Fatia 1 (Design System v2) e Fatia 2 (Preview & PiP de Webcam backend) — conjuntos de arquivos 100% disjuntos!
- **Onda 2 (paralela após Onda 1)**: Fatia 3 (Telas 01–03 em `share.rs`/`mod.rs`), Fatia 4 (Tela 04 em `settings.rs`) e Fatia 5 (Telas 05–07 em `watch.rs`) — todos consomem a Fatia 1 (e Fatia 3 consome também a Fatia 2), em arquivos 100% disjuntos!
- **Onda 3 (após Fatia 5)**: Fatia 6 (Telas 08–12 em `watch.rs`) — sequencial à Fatia 5 por tocar o mesmo arquivo `src/app/watch.rs`.
- **Onda 4 (final, após Ondas 2 e 3)**: Fatia 7 (Validação visual tela a tela das 12 telas comparando com o Stitch v2 e fechamento de evidências).

## Risks / Trade-offs

- **Conflito de acesso exclusivo à webcam entre Tela 02 e Tela 03** → Mitigação: parar e fazer `Drop` do `WebcamPreview` antes de chamar o início da `Session`, preservando o retry de 5 s em `webcam::open`.
- **Custo de CPU/GPU do grid tático e pools de luz em `egui`** → Mitigação: desenhar linhas de grid em um único batch de `Shape` apenas quando o fundo não está coberto por vídeo full-bleed (Telas 08–09 não usam grid tático) e usar poucas camadas concêntricas de baixa opacidade para o pool radial.
- **Alteração em `src/session.rs` (área de risco `segredos e acesso`)** → Mitigação: manter o diff em `session.rs` estritamente limitado ao buffer de preview da webcam e controle da track de webcam, com testes unitários dedicados e revisão cruzada rigorosa pelo Codex.
- **Divergência de fontes/ícones entre Windows (Segoe Fluent) e Linux (Nerd Font / fallback)** → Mitigação: manter todo mapeamento de glifos centralizado em `theme.rs::gl()` / `icon_glyph()` e validar `just verify` + `just clippy-windows` em toda fatia.
