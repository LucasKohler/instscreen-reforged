<img src="assets/icon.svg" width="64" height="64" alt="">

# instScreen

**Compartilhe a tela com um link.** A forma mais fácil, de código aberto, de transmitir a tela para os amigos: quem assiste abre o link no app nativo (Windows ou Linux). P2P, grátis, sem conta.

**[Baixar](https://github.com/LucasKohler/instscreen-reforged/releases/latest)**

[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](LICENSE)

Compartilhamento de tela e áudio do sistema entre amigos — **grátis, de código aberto**, escrito em Rust para Windows e Linux. Alternativa ao Discord para compartilhar tela.

O vídeo sai **do seu PC direto para cada amigo (P2P)**, cifrado, sem servidor de mídia e com custo de infra zero. Quem transmite e quem assiste usam o app nativo: o amigo recebe o link e cola na aba **Assistir**.

## Por que existe

Em meados de 2026, as transmissões in-game e a câmera do Discord (Go Live) foram bloqueadas no Brasil. As alternativas que restaram — OBS + câmera virtual, compartilhar tela pelo navegador, outras ferramentas de stream — ou pesam no jogo, ou passam a mídia por um servidor, ou as duas coisas.

O instScreen nasceu para esse recorte: **poucos amigos vendo a tela de quem está jogando**, com o jogo em primeiro lugar. Sem hook, sem injeção, sem encode na CPU no caminho principal, sem copiar o frame da GPU para a RAM.

Documentação interna do projeto: [PRD.md](PRD.md) (requisitos e decisões) e [METRICS.md](METRICS.md) (metas e medições).

## O que tem

- **Captura sem hook nem injeção** (`Windows.Graphics.Capture`): monitor, janela ou webcam. Seguro com anti-cheat porque não toca no processo do jogo.
- **Frame na GPU até o encoder de hardware** (AMF, NVENC ou QuickSync via Media Foundation). Conversão BGRA → NV12 e o encode acontecem na VRAM (`VideoProcessorBlt` + `MFCreateDXGISurfaceBuffer`). Zero cópia GPU→CPU no caminho principal.
- **1 encode para todos os amigos** (até 5 viewers por padrão; o teto da config é 10). Os mesmos NALs H.264 são enviados a cada peer.
- **Amigos assistem pelo app** (aba Assistir), com o link nativo da sala (`instscreen://#s=…&t=…`).
- **Áudio do sistema sem a voz do Discord**, só os apps que você marcar, ou nenhum. WASAPI loopback → Opus.
- **Atalhos globais:** `Ctrl+Shift+L` inicia ou para a transmissão. `Ctrl+Shift+G` (Smart Game Share) captura a janela do jogo em foco e o áudio do processo dela.
- Um único `.exe`, sem instalador. Atualização opcional pelo GitHub Releases (SHA-256 conferido no download).

## Usar

### Pelo app para Windows

1. Baixe o `instscreen.exe` em [Releases](https://github.com/LucasKohler/instscreen-reforged/releases/latest) (arquivo único, Windows 10 2004 ou superior) ou compile (abaixo).
2. Escolha **o que transmitir** (monitor, janela ou webcam), o **áudio** (sistema, só os apps marcados, ou nenhum) e a **qualidade** (preset de resolução/bitrate, ou a resolução do preset com **Bitrate próprio**).
3. Clique em **Iniciar transmissão** ou aperte **Ctrl+Shift+L**.
4. Clique em **Copiar** e mande o link.

- **Várias telas ao mesmo tempo:** ao vivo, **Adicionar tela** põe mais um monitor, janela ou câmera no ar, cada um com o próprio link. O upload medido é dividido entre elas.
- **Quem pode entrar:** **Qualquer um com o link**, ou **Só quem eu aceitar**.
- **Dica:** em **Seu upload**, clique em **medir**. O app usa esse valor para dividir a banda e recusar um amigo a mais quando o upload não comporta.

O app fica no ícone da bandeja (vermelho enquanto transmite). Fechar a janela só a esconde; para sair, use **Sair** no menu da bandeja.

#### Borda amarela da captura no Windows 11

No Windows 11, o app pede ao sistema para capturar sem a borda de destaque. Se a opção estiver disponível, abra **Configurações → Privacidade e segurança → Bordas de captura de tela** (`ms-settings:privacy-graphicscapturewithoutborder`), permita que aplicativos da área de trabalho desativem a borda e inicie um novo compartilhamento.

Comportamento confirmado no Windows 11 23H2 (build 22631.6199), em captura de janela:

- com a permissão ativa para aplicativos da área de trabalho, a captura saiu sem a borda amarela e os quadros continuaram chegando;
- com a sessão exigindo a borda (`IsBorderRequired = true`), a borda amarela apareceu e a captura continuou.

### Receber o convite (Assistir pelo app)

Quem recebe o link precisa do app (Windows ou Linux): cole o link na aba **Assistir** e clique em **Assistir**. Tela cheia com **F11** ou duplo clique. O botão **+** adiciona mais um link (várias telas ao mesmo tempo, cada uma com volume e mute próprios).

Pelo terminal: `instscreen watch "<link>"` ou `instscreen "<link>"`. No Linux, com o app já aberto, `instscreen watch "<link>"` entrega o link à instância aberta.

### O amigo não consegue conectar?

Sem TURN, algumas combinações de rede não se conectam: os dois lados sem IPv6 e atrás de CGNAT restritivo. O app mostra o motivo na tela de quem assiste. O que costuma resolver:

1. **Ativar o IPv6 no roteador**, de um dos dois lados.
2. Testar outra rede (ex.: o roteador do celular).

## Compilar o app nativo (Windows)

Requisitos:

- Windows 10 2004 ou superior (API `Windows.Graphics.Capture`).
- [Rust estável](https://rustup.rs/) com toolchain **MSVC** e suporte a `edition = "2024"` (rustc ≥ 1.85).
- Não precisa de cmake, Node, nem SDK extra além do Windows.

```bat
git clone https://github.com/LucasKohler/instscreen-reforged.git
cd instscreen-reforged
cargo build --release
target\release\instscreen.exe
```

O CI (`.github/workflows/ci.yml`) roda clippy + testes em `windows-latest` e fmt + clippy + testes em Linux. O release (tag `v*`) roda `cargo build --release --locked` e anexa o `.exe`.

**Atualizações do binário baixado:** ao abrir, o app pergunta ao GitHub se existe versão nova (requisição anônima). O botão **Atualizar para vX** baixa, confere o SHA-256 publicado e troca o `.exe`. Nada é baixado sem o clique.

### Linha de comando

Flags conferidas em `src/main.rs`. Sem argumentos (ou com `--gui`) abre a janela. Com `serve`, o stdin aceita `kick NOME`, `accept NOME`, `refuse NOME` e `stop`.

```
instscreen [--gui] [<link>]
instscreen --license
instscreen list
instscreen serve [--monitor N | --window TITULO]
                 [--height 1080] [--fps 60] [--kbps 6000]
                 [--port 8787] [--upload-kbps 40000] [--max-viewers 5]
                 [--no-audio | --audio-system | --audio-app EXE]
                 [--no-internet] [--private]
                 [--stats-csv f.csv] [--seconds N]
instscreen watch "<link>"
instscreen watch-test "<link>" [--name NOME] [--seconds N]
instscreen bench [--monitor 0] [--window TITULO] [--seconds 30]
                 [--out teste.h264] [--stats-csv cp0.csv]
                 [--height 1080] [--fps 60] [--kbps 6000]
instscreen loadgen [--seconds 30]
instscreen upload-test
instscreen relay-test "<link de internet>"
instscreen ctl <toggle-live | game-share | show | status | watch <link> | quit>   (só Linux)
```

`--license` imprime a MIT License embutida no executável (arquivo único) e sai, sem abrir o app — é como consultar o aviso mesmo com só o `.exe` em mãos.

Faixas aceitas pelo CLI: `--height` 144–4320, `--fps` 1–240, `--kbps` 200–50000, `--port` 1024–65520, `--max-viewers` 1–10. Presets da UI (`src/media/pipeline.rs`): 720p30 / 720p60 / 1080p60 / 1440p60.

## Linux / Omarchy

Há um build nativo para Linux (Wayland, testado no Omarchy com Hyprland): captura pelo portal e PipeWire, áudio por app (com a opção de excluir o Discord), encode e decode H.264 por VA-API (com OpenH264 como reserva) e webcam V4L2.

- **Instalar:** `makepkg -si` em `packaging/arch`, ou `cargo build --release` + `just install-desktop`. `just doctor` confere as dependências.
- **Abrir:** pelo launcher ou `uwsm app -- instscreen`. Aberto direto de um terminal, os atalhos globais do portal não casam com o `instscreen` do Hyprland.
- **Atalhos:** `bind = CTRL SHIFT, L, exec, instscreen ctl toggle-live` (e `game-share` com `Ctrl+Shift+G`), ou o portal GlobalShortcuts.
- **Dados:** `~/.config/instscreen/`; socket de controle em `$XDG_RUNTIME_DIR/instscreen.sock`.

Guia completo (atalhos, regras de janela, áudio, aceleração e solução de problemas): [docs/linux.md](docs/linux.md).

## Convite e sinalização

Não há página web nem assets servidos pelo app — quem assiste sempre usa o app nativo.

- **Rede local:** o próprio app aceita **somente `POST /offer`** por HTTP (`tiny_http`, porta padrão 8787, `src/signal.rs`); ele não serve `index.html`, `relay.js` nem nenhum outro arquivo. O link LAN é `http://<ip>:<porta>/#t=…` e aponta para o PC de quem transmite.
- **Internet:** o host está atrás de CGNAT e não consegue servir HTTP para fora. Sem página publicada e sem domínio ativo, o convite de internet é o link nativo (`instscreen://#s=…&t=…`, `src/relay.rs`): quem assiste abre esse link no app (aba **Assistir**, `instscreen watch "<link>"` ou `instscreen "<link>"`). Os downloads vivem nos [Releases do GitHub](https://github.com/LucasKohler/instscreen-reforged/releases/latest). A mídia **não** passa pelo GitHub: SDP/ICE vai cifrado pelos brokers MQTT e vídeo e áudio vão P2P.

Para trocar os brokers de internet, edite `brokers` em `%APPDATA%\instScreen\config.json`.

## Como funciona

```
Seu PC: WGC → textura D3D11 → conversão NV12 na GPU → encoder H.264 de hardware ─┐
        WASAPI loopback → Opus ──────────────────────────────────────────────────┤
                                                                                 ▼
                                                              str0m (WebRTC) → N amigos (P2P, DTLS-SRTP)
Sinalização (só SDP/ICE, AES-256-GCM): LAN = POST /offer HTTP do próprio app
                                       (sem páginas nem arquivos);
                                       internet = 3 brokers MQTT públicos via WebSocket.
Convite: link nativo `instscreen://#s=…&t=…` na internet (via brokers MQTT) ou link LAN `http://<ip>:<porta>/#t=…` do próprio app.
Viewer nativo (aba Assistir): mesma sinalização → str0m → decoder H.264 do Windows
                              (Media Foundation, NV12) → shader na GPU (egui/OpenGL);
                              Opus → WASAPI, jitter buffer de ~40 ms.
Encontrar o host: STUN + endereços cifrados nos brokers MQTT + furo de NAT.
```

- O token da sala vai no fragmento `#` do link; a chave da sala sai desse token.
- Quem foi expulso não volta com o mesmo nome durante a transmissão.
- Brokers e STUN estão em `%APPDATA%\instScreen\config.json`. Uma VPS futura (PRD §7.1) entra só trocando esses campos — o MVP não tem TURN nem SFU.

Threads de captura, encode, rede e áudio rodam em prioridade `BELOW_NORMAL` (`src/prio.rs`): o jogo fica na frente. Tela estática reenvia o último frame a 5 fps. Fila curta: se o encoder atrasar, o frame cai; a pipeline não espera a rede.

## Desempenho

O princípio (PRD §3): **o jogo tem prioridade**. Se a stream e o jogo disputarem, a stream perde qualidade; o jogo não deve ser afetado.

Isso está no código, não só no texto:

| Escolha | Onde | Por quê |
|---|---|---|
| Captura WGC, sem hook | `src/capture.rs` | Não injeta no jogo (anti-cheat). |
| Device D3D11 com `VIDEO_SUPPORT` | `src/gpu.rs` | O conversor e o MFT exigem isso. |
| BGRA → NV12 na GPU (`VideoProcessorBlt`) | `src/gpu.rs` | Escala e converte na VRAM. |
| Encoder HW NV12 via DXGI surface | `src/encoder.rs` | `MFCreateDXGISurfaceBuffer`; sem software H.264 no MVP. |
| Sem B-frames, low-latency, Baseline | `src/encoder.rs` | Compatível com Firefox/OpenH264; menos atraso. |
| 1 encode, fan-out dos mesmos NALs | `src/rtc.rs` | Custo de encode não cresce com o nº de viewers. |
| Threads abaixo do normal | `src/prio.rs` | MMCSS “Capture” subiria a prioridade e disputaria o jogo. |
| Sem TURN / sem SFU | `src/relay.rs`, PRD N7 | Mídia P2P; infra R$ 0. |

**Números medidos** (não inventados). PC de desenvolvimento em 2026-11-28, Ryzen 7 5700X3D + RX 9070 XT (AMF / `AMDh264Encoder`), stream 1080p60 6 Mbps. Tabela completa e protocolo A/B em [METRICS.md](METRICS.md). CSVs em `bench/results/`.

| Métrica | Valor | Fonte | Observação |
|---|---|---|---|
| ΔFPS% (proxy `loadgen`) | 0,03% (295,6 → 295,5 fps) | `bench/results/ab.txt`, M0.1 | **Não é jogo real.** Falta PresentMon em jogo. |
| Δp99 frame time (proxy) | −0,01 ms | idem, M0.2 | Mesma ressalva. |
| Encode p50 / p99 | 4,9 / 9,6 ms | M0.3 | **Não bateu** a meta (≤ 2 / ≤ 4 ms). Latência da stream, não do frame time do jogo. |
| Cópias GPU→CPU no caminho principal | 0 | M0.8, código | WGC → VideoProcessorBlt → MFCreateDXGISurfaceBuffer. |
| CPU do instScreen | 0,4–0,9% | M0.5 | Nesse PC, transmitindo. |
| RAM transmitindo | 62–91 MB | M0.7 | |
| Tamanho do `.exe` | 13,1 MB | M5.2 | Meta ≤ 20 MB. |
| Idle na bandeja | ~0% CPU / 0,1 MB working set | M5.4 | Com a janela aberta, ~84 MB (OpenGL). |
| FPS no viewer | 59–61 | M1.3 | LAN, fonte a 60 fps. |
| Link → 1º frame | 0,89 s | M1.2 | |
| 5 viewers (4 Chromium + 1 Firefox headless) | 60 fps, 0 descartes, 1 encoder, CPU do host ~2% | M4.1 / M4.3 | Não foram 5 amigos em casas diferentes. |
| Soak 4,08 h | RAM −0,15 MB/h, 0 crashes | `bench/results/soak4h.csv`, M6.1–M6.2 | Tela majoritariamente estática. |

**Ainda pendente** (METRICS.md): A/B com PresentMon em jogo real; sucesso de conexão entre operadoras diferentes; 5 viewers reais; NVIDIA e Intel; anti-cheat (ex. Valorant) por 1 h; amigo que não programa do download ao 1º frame.

Não use os números de proxy (`loadgen`) como “não pesa em qualquer jogo”. O desenho (zero-copy + encoder de hardware + um encode + prioridade baixa) é o que o código garante hoje.

## Contribuir

Issues e PRs em [LucasKohler/instscreen-reforged](https://github.com/LucasKohler/instscreen-reforged). O princípio que guia o código: **o jogo tem prioridade** (PRD §3). Captura, encode e rede não podem ganhar da thread do jogo.

1. Fork e branch a partir de `master`.
2. App nativo: o CI roda clippy + testes no Windows e fmt + clippy + testes no Linux (`just verify` localmente).
3. Sinalização: LAN é só `POST /offer` em `src/signal.rs` (nenhuma página ou asset é servido); internet é o convite nativo `instscreen://#s=…&t=…` de `src/relay.rs` pelos brokers MQTT. Se mudar o protocolo, mude os dois lados (host em `src/signal.rs`/`src/relay.rs`, viewer em `src/viewer.rs`).
4. Métricas novas: protocolo em METRICS.md; CSVs em `bench/results/`. Não invente números no README.
5. Backlog conhecido: [IMPROVEMENTS.md](IMPROVEMENTS.md).

Testes unitários vivem nos próprios módulos (`#[cfg(test)]` em `src/*.rs`). Há binário para Windows e Linux; o CI roda os dois.

## Licença

O instScreen está licenciado sob a [MIT License](LICENSE). Copyright (c) 2026 Eduardo Tai de Salles Rodrigues.

O `.exe` avulso traz esse texto embutido: rode `instscreen --license` para imprimir a licença completa no terminal, sem abrir o app. No pacote Arch (`/usr/share/licenses/instscreen/LICENSE`) e no tarball Linux o mesmo `LICENSE` vai como arquivo ao lado do binário.

As fontes embutidas no app estão sob a SIL Open Font License 1.1.

- [Anybody ExtraBold](https://github.com/Etcetera-Type-Co/Anybody) · [Licença OFL](assets/fonts/Anybody-OFL.txt)
- [Space Grotesk Regular](https://github.com/floriankarsten/space-grotesk) · [Licença OFL](assets/fonts/SpaceGrotesk-OFL.txt)
- [JetBrains Mono Regular](https://github.com/JetBrains/JetBrainsMono) · [Licença OFL](assets/fonts/JetBrainsMono-OFL.txt)
