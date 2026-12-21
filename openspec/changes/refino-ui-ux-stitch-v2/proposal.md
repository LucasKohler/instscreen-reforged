Trilha: Completa
Orquestrador: agy · Revisor: Codex
Dependências novas: nenhuma
Migração: nenhuma

# Proposal

## Why

A primeira entrega de UI Neon Arena (`etapa-6-redesign-ui`) estabeleceu a base em `egui`, mas ainda diverge do protótipo oficial **Neon Arena v2** no Google Stitch em fidelidade visual (grid tático, pools de luz ambiente por estado, cantos chanfrados em três escalas, brackets HUD, cards com brilho especular, overlays glassmorphic, sparklines/barras de sinal, stepper P2P de 3 etapas, diagnóstico ICE em 3 colunas, toast discreto de Modo Leve e drawer lateral de Som e Qualidade) e ainda exibe placeholder estático no lugar do preview real da própria webcam na seleção de fonte e durante a transmissão ao vivo.

## What Changes

- Elevar o design system Neon Arena em `src/app/theme.rs` e `src/app/widgets.rs` para reproduzir fielmente os tokens, escalas tipográficas (`Anybody`, `Space Grotesk`, `JetBrains Mono`), grid tático de 32 px, pools de luz ambiente por estado, chanfros 45° (`sm`/`md`/`lg`), brackets HUD, borda especular superior, superfícies glassmorphic, sparklines, barras de sinal, sliders neon e switches táteis do protótipo v2.
- Refinar tela a tela todas as 12 telas do aplicativo desktop em `src/app/{mod,share,watch,settings}.rs`, alinhando hierarquia, espaçamento, microinterações (hover, focus, disabled, erro, reconexão) e copy em pt-BR ao protótipo oficial do Google Stitch v2 sem quebrar nenhum fluxo funcional existente.
- Implementar preview local ativo e espelhado da própria webcam na Tela 02 (quando toggle ON) e PiP chanfrado da própria webcam (`VOCÊ · CAM · 1080P30`) + botão de alternância `WEBCAM ON/OFF` no dock inferior da Tela 03 ao vivo, com paridade de API entre Windows e Linux.
- Criar e embutir o ícone oficial Neon Arena do aplicativo (`assets/icon.svg`, `assets/icon.ico`, `packaging/linux/instscreen.svg`, recurso Win32 via `build.rs` e `window_icon()`/`tray_icon()` em `src/app/theme.rs`) para que o app apareça corretamente na barra de tarefas, Alt+Tab, bandeja e lançador no Windows e no Linux.
- Validar visualmente tela a tela as 12 telas comparando diretamente com os artefatos do projeto oficial no Google Stitch antes da conclusão.

## Capabilities

### New Capabilities

- `interface-neon-arena-v2`: Sistema visual Neon Arena v2 de alta fidelidade em `egui`, cobertura das 12 telas do protótipo oficial do Google Stitch, microinterações e preview local espelhado + PiP ao vivo da própria webcam.

### Modified Capabilities

Nenhuma (os contratos funcionais de sala fixa, transmissão nativa, multitransmissor, áudio por aplicativo, adaptação por espectador, conexão direta e instalador permanecem preservados).

## Impact

- UI e Design System: `src/app/theme.rs`, `src/app/widgets.rs`, `src/app/mod.rs`, `src/app/share.rs`, `src/app/watch.rs`, `src/app/settings.rs`.
- Captura/preview local da própria webcam e alternância ao vivo: `src/webcam.rs`, `src/platform/linux/webcam.rs`, `src/media/webcam.rs`, `src/session.rs` (área de risco `segredos e acesso` mapeada em `.agents/fabrica.yaml`, exigindo atenção redobrada e testes dedicados).
- Ícone oficial do aplicativo (barra de tarefas, janela, bandeja e lançador): `build.rs`, `assets/icon.svg`, `assets/icon.ico`, `packaging/linux/instscreen.svg`, `src/app/theme.rs`.
- Validação visual: `docs/evidencias-refino-ui-ux-stitch-v2.md` com comparativo das 12 telas.
- Dependências novas: nenhuma (reutiliza `eframe`/`egui`, fontes OFL já embutidas em `assets/fonts/` e captura de webcam existente).
- Migração: nenhuma.

## Fora de escopo

- Alteração de protocolo WebRTC/sinalização/relay (`src/signal.rs`, `src/relay.rs`, `src/rtc.rs`) ou credenciais de sala.
- Substituição de framework UI (`egui`/`eframe`) ou port para HTML/CSS/WebView.
- Funcionalidades novas de voz, microfone, chat, reações ou redes sociais.
- Alterações no instalador ou empacotamento (`packaging/**`), exceto a atualização do ícone vetorial `packaging/linux/instscreen.svg` para refletir a identidade Neon Arena.

## Referências visuais (Google Stitch v2)

- Projeto oficial: **instscreen — Revisão UI/UX v2 (Neon Arena)** · Project ID: `1831152515243208225` · URL: `https://stitch.google.com/projects/1831152515243208225`
- Acesso obrigatório durante toda a implementação via MCP `stitch` (`get_project`, `list_screens`, `download_file`) ou CLI `stitch` para inspecionar os 12 HTMLs oficiais:
  1. `01 — Início (Quem transmite)` (`node_5945763305556640516`) — `screens/01-inicio-transmissor/InicioTransmissor.html`
  2. `02 — Escolher o que transmitir` (`node_2334559492471600783`) — `screens/02-escolher-tela/EscolherTela.html`
  3. `03 — Transmitindo — AO VIVO` (`node_6731414262061799555`) — `screens/03-transmitindo-ao-vivo/TransmitindoAoVivo.html`
  4. `04 — Configurações` (`node_2067924340382672475`) — `screens/04-configuracoes/Configuracoes.html`
  5. `05 — Assistir · AGUARDANDO` (`node_4059192209613311938`) — `screens/05-assistir-aguardando/AssistirAguardando.html`
  6. `06 — Assistir · CONECTANDO` (`node_9753568725134212297`) — `screens/06-assistir-conectando/AssistirConectando.html`
  7. `07 — Erro de conexão` (`node_6980332883608221471`) — `screens/07-erro-conexao/ErroConexao.html`
  8. `08 — Assistindo · Aviso de PC fraco` (`node_11754417227332246122`) — `screens/08-assistindo-pc-fraco/AssistindoPcFraco.html`
  9. `09 — Assistindo · AO VIVO` (`node_2908358029538319864`) — `screens/09-assistindo-ao-vivo/AssistindoAoVivo.html`
  10. `10 — Assistindo · VÁRIAS TRANSMISSÕES` (`node_2843066021211306945`) — `screens/10-assistindo-varias-transmissoes/AssistindoVariasTransmissoes.html`
  11. `11 — Assistindo · WEBCAM AMPLIADA` (`node_14750224179585107949`) — `screens/11-assistindo-webcam-ampliada/AssistindoWebcamAmpliada.html`
  12. `12 — Assistindo · ÁUDIO E QUALIDADE` (`node_1380942042860389959`) — `screens/12-assistindo-audio-qualidade/AssistindoAudioQualidade.html`
