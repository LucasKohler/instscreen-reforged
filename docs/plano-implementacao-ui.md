# Plano de implementação — app nativo, fluxo novo (para o agente)

Este documento diz **o que construir** e **onde encontrar cada tela**. Por que a arquitetura é assim está em [`plano-arquitetura.html`](plano-arquitetura.html), que é a fonte da verdade técnica. Em caso de conflito, vale o `plano-arquitetura.html`, e a divergência deve ser anotada aqui.

- Telas de referência (exportadas do Google Stitch): [`docs/telas/`](telas/)
- Projeto no Stitch: <https://stitch.withgoogle.com/projects/15491498394977456777> (design system "Neon Arena")
- Guia visual resumido: [`docs/telas/DESIGN.md`](telas/DESIGN.md)

> O `code.html` de cada tela é HTML + Tailwind gerado pelo Stitch. **Serve de referência de layout, texto e cor; não é para portar.** A interface continua em **egui** (`src/app/`). Alguns `code.html` trazem restos de comentários HTML no texto (por exemplo `9 cols) -->` na 2.4); ignore-os.

---

## 1. Decisões fechadas (não reabrir)

| Tema | Decisão |
| :--- | :--- |
| Infra | P2P sem servidor. Sinalização MQTT pública (3 brokers). **Nada de VPS, SFU ou relay próprio.** |
| Cliente | **Só app nativo.** Quem assiste também instala; o link `instscreen://sala/<id>` abre o app direto na sala. `web/index.html` (viewer web) sai. |
| Sala | Fixa e persistida: o mesmo link vale para sempre (até o usuário clicar em "Gerar novo link"). |
| Quem transmite | **Até 4 transmissores** por sala ao mesmo tempo. Cada um é o próprio mini-SFU e manda direto a cada amigo. |
| O que transmite | Tela e/ou webcam, mais o **áudio do PC**. **Sem microfone** e sem voz. |
| Áudio por app | **Pass-through por aplicativo** (como no Parsec): o áudio do PC sai **sem** os apps de chamada (Discord, Zoom, Teams etc.), para quem assiste não ouvir a call. O próprio instscreen nunca entra na captura. Detalhes na seção 4.1. |
| Qualidade | Tela: 1080p60 + camada 720p30. Webcam: até 1080p (melhor modo da câmera) + camada 360p30. BWE/TWCC por amigo, IDR sob pedido (≤ 1/s por camada), buffer de 30–50 ms, DXVA. |
| Fora do app | Chat, voz, comunidade, replay, clipe, Discord, servidor, social. |

## 2. Design system "Neon Arena" → egui

Centralize em `src/app/theme.rs` (o arquivo já tem paleta, `Visuals` e carga de fontes). Substitua a paleta atual; não crie um segundo sistema de tema.

| Token | Valor | Uso |
| :--- | :--- | :--- |
| `bg` | `#0A0A10` | fundo da janela (grade/scanline sutil é opcional; pode ficar para depois) |
| `surface` / `surface_2` | `#12121C` / `#1A1A28` | cartões, painéis |
| `border` | `#2A2A3D`, 1 px | bordas; vira a cor de destaque no hover/ativo |
| `primary` (lime) | `#C6FF1A` | ação principal, estados "ao vivo/ok", anel de foco, glow |
| `danger` (magenta) | `#FF2E88` | selo AO VIVO, PARAR, ponto de gravação, erro |
| `info` (cyan) | `#22E1FF` | qualidade de conexão, info, links |
| `text` / `muted` | `#F2F2F7` / `#8A8AA3` | texto |

- **Forma:** raio de 4 px; botões primários e cartões-chave com canto cortado a 45° (chanfro). No egui, desenhe com `Painter::add(Shape::convex_polygon(...))` num widget próprio em `widgets.rs` (`chamfer_button`, `chamfer_frame`).
- **Glow:** só no botão primário e em elementos ao vivo (sombra externa da cor de destaque a 30–50% de opacidade; `egui::epaint::Shadow`).
- **Tipografia:**
  - Títulos: Anybody ExtraBold, em MAIÚSCULAS.
  - Corpo: Space Grotesk.
  - Rótulos, números, fps, ms e link da sala: JetBrains Mono, em maiúsculas e espaçado.

  As três fontes são OFL. Embuta-as com `include_bytes!` em `assets/fonts/` e registre-as em `FontDefinitions` (hoje `system_fonts` carrega Consolas/Segoe). Os ícones continuam no esquema atual (Segoe no Windows, Nerd Font/BMP no Linux).
- **Texto:** todo em pt-BR, curto. Status sempre visível em palavras: ONLINE / AO VIVO / AGUARDANDO / CONECTANDO / RECONECTANDO / SEM CONEXÃO.
- **Regra de ouro:** uma ação principal por tela (botão lime grande). No máximo 3 decisões na jornada de quem transmite (copiar link → escolher o que mostrar → entrar ao vivo); quem assiste só clica no link.

## 3. Jornada

```
QUEM TRANSMITE                    QUEM ASSISTE (clicou no link instscreen://)
1.1 Início ──copiar link──┐       2.1 Aguardando ──(dono entra ao vivo)──▶ 2.2 Conectando
   │ TRANSMITIR           │ link      │                                     │
   ▼                      └──────────▶│                       ┌─────────────┴─────────────┐
1.2 Escolher tela/webcam              │                  1 transmissor            2–4 transmissores
   │ ENTRAR AO VIVO                   │                       ▼                         ▼
   ▼                                  │                 2.3 Assistindo           2.4 Várias transmissões
1.3 Transmitindo ──PARAR──▶ 1.1       │                                               │ clique numa webcam
                                      │                                               ▼
Exceções: 3.1 Erro de conexão (de 2.2/2.3) · 3.2 PC fraco (sobre 2.3/2.4)     2.5 Webcam ampliada
Configurações: 3.3 (engrenagem em 1.1, 1.3, 2.4)                              2.6 Som e qualidade (painel)
"TRANSMITIR TAMBÉM" em 2.4 leva o espectador a 1.2.
```

## 4. Telas

Cada linha aponta para a imagem (`screen.png`) e o HTML de referência (`code.html`) da pasta.

### 1.1 Início — copiar link · [`telas/1.1_in_cio_copiar_link`](telas/1.1_in_cio_copiar_link/screen.png)
- **Objetivo:** primeira tela ao abrir o app. A sala já existe e o link está pronto.
- **Elementos:**
  - Topo: `INSTSCREEN`, selo `ONLINE` e engrenagem que abre a 3.3.
  - Título `SUA SALA ESTÁ PRONTA` e o subtítulo "Mande o link no grupo. Quem clicar entra direto."
  - Caixa `LINK DA SALA` com `instscreen://sala/<nome>-<código>` em mono, o botão **COPIAR LINK** e a nota "O link é fixo — vale para sempre."
  - Botão secundário grande `TRANSMITIR` ("Você escolhe a tela no próximo passo").
  - Rodapé de status: `0 ASSISTINDO · REDE OK · P2P DIRETO`.
- **Ação principal:** COPIAR LINK (copia para a área de transferência; feedback "COPIADO" por cerca de 2 s).
- **Código:** `app/mod.rs` (roteamento de telas), `app/share.rs`, `session.rs` (id da sala persistido), `config.rs`, `signal.rs` (presença).

### 1.2 Escolher tela + webcam (passo 2/2) · [`telas/1.2_escolher_tela_webcam`](telas/1.2_escolher_tela_webcam/screen.png)
- **Elementos:**
  - Abas `TELAS` / `JANELAS`: miniaturas de monitores com resolução e Hz, e as janelas abertas. A seleção é única, com check lime.
  - Cartão **WEBCAM** com chave liga/desliga e prévia ao vivo (`CAM ON`).
    - Seletor `DISPOSITIVO DE VÍDEO`.
    - Legenda `ATÉ 1080P · CAMADA BAIXA 360P30`.
  - Cartão **ÁUDIO DO PC** com chave ("Seus amigos ouvem o som do jogo").
    - Logo abaixo, o resumo da exclusão em mono, por exemplo `SEM: DISCORD, ZOOM`, com o link "Escolher apps" que abre a seção de áudio da 3.3 (seção 4.1).
    - Se um app de chamada está tocando som e **não** está excluído, aviso âmbar: "O Discord vai aparecer na transmissão" com o botão "Excluir".
  - Legenda `1080P60 · CAMADA BAIXA 720P30`.
  - Nota: "Outras pessoas da sala também podem transmitir ao mesmo tempo."
- **Ação principal:** ENTRAR AO VIVO. Fica desabilitado sem tela e sem webcam; é possível transmitir só a webcam.
- **Estados:**
  - Sala já com 4 transmissores: desabilita o botão e mostra "Sala cheia: 4 pessoas já estão transmitindo".
  - Sem encoder na GPU: aviso "Seu PC vai transmitir em 720p30" (encoder por software, Etapa 2).
- **Código:** `capture.rs` e o gêmeo Linux (listar telas/janelas), `webcam.rs` e o gêmeo Linux (`pick_best_mode`), `audio.rs`, `app/share.rs`.

### 1.3 Transmitindo ao vivo · [`telas/1.3_transmitindo_ao_vivo`](telas/1.3_transmitindo_ao_vivo/screen.png)
- **Elementos:**
  - Topo: selo magenta `● AO VIVO` e cronômetro `00:42:17`.
  - Prévia do que sai: fonte e áudio, por exemplo `MONITOR 1 · ÁUDIO DO PC LIGADO · SEM DISCORD`.
  - Quando a webcam está ligada, a prévia mostra um **indicador da webcam** (miniatura ou selo `CAM`).
  - HUD em mono: `TAXA 60 FPS`, `BITRATE 8.2 Mbps ↑`, `LATÊNCIA ~120 ms`, `REDE P2P DIRETO`.
  - Lista `ASSISTINDO (n)`: por amigo, nome, camada recebida (`1080p60` / `720p30`, com "PC mais fraco" quando caiu) e RTT em ms.
  - `COPIAR LINK DA SALA`.
- **Ação principal:** PARAR (magenta), que volta para a 1.1.
- **Código:** `session.rs`, `rtc.rs` (estatísticas por peer, camada do seletor), `stats.rs`, `encoder.rs`.

### 2.1 Aguardando · [`telas/2.1_aguardando`](telas/2.1_aguardando/screen.png)
- **Quando:** o link foi aberto e ninguém da sala está ao vivo.
- **Elementos:**
  - `SALA: <id>` e o selo `◌ AGUARDANDO`.
  - `<DONO> AINDA NÃO ESTÁ AO VIVO` e "Pode deixar aberto — você entra sozinho quando começar."
  - `VERIFICANDO SALA · ÚLTIMA VEZ AO VIVO: <quando>`, vindo da mensagem retida de presença.
  - Botão SAIR.
- **Comportamento:** escuta a presença (mensagem retida + LWT) e passa sozinho para a 2.2 quando alguém entra ao vivo.
- **Código:** `signal.rs`, `viewer.rs`, `app/watch.rs`.

### 2.2 Conectando · [`telas/2.2_conectando`](telas/2.2_conectando/screen.png)
- **Elementos:**
  - `<DONO> ESTÁ AO VIVO`.
  - Barra de progresso `SINCRONIZANDO STREAM 70%`.
  - Checklist: `✓ SALA ENCONTRADA`, `✓ CONEXÃO SEGURA`, `▸ RECEBENDO VÍDEO`.
  - `P2P DIRETO · CRIPTOGRAFADO` e o botão CANCELAR.
- **Comportamento:** os passos refletem eventos reais: sinalização ok → DTLS ok → primeiro quadro decodificado. Falha ou timeout vai para a 3.1.
- **Código:** `viewer.rs`, `rtc.rs`, `stun.rs`/`netcheck.rs`.

### 2.3 Assistindo (1 transmissor) · [`telas/2.3_assistindo_1_pessoa`](telas/2.3_assistindo_1_pessoa/screen.png)
- **Elementos:**
  - Vídeo em tela cheia na janela.
  - Overlay superior: `● AO VIVO · <NOME>` e `1080p60 · 112 ms`.
  - Overlay inferior: volume, `TELA CHEIA` e `SAIR`.
  - **O overlay some depois de 3 s sem mexer o mouse.**
- **Estado de reconexão:** faixa `RECONECTANDO… tentando de novo sozinho` sobre o último quadro. Não volta para a 2.1 nem para a 2.2.
- **Código:** `app/watch.rs`, `video.rs`, `decoder.rs`, `playback.rs`.

### 2.4 Várias transmissões (2–4) · [`telas/2.4_v_rias_transmiss_es_at_4`](telas/2.4_v_rias_transmiss_es_at_4/screen.png)
- **Layout:**
  - **Uma tela em foco** grande (1080p60), com selo AO VIVO, nome e `1080P60 · 42 MS`; se essa pessoa tem webcam, a cam dela aparece em PiP.
  - Coluna ao lado com as **outras telas** em 720p30, cada uma com o botão `FOCAR`.
  - Faixa `WEBCAMS 360P30` com as cams de cada um.
  - Dica: `CLIQUE NUMA MINIATURA PARA TROCAR O FOCO`.
  - Barra inferior: volume, **TRANSMITIR TAMBÉM** (leva à 1.2), `TELA CHEIA` e `SAIR`.
- **Comportamento:**
  - Trocar o foco pede a camada alta da nova tela (IDR, ≤ 1/s) e baixa a anterior para 720p30. Meta: menos de 1 s.
  - O áudio que toca é o da tela em foco; os outros ficam no volume da 2.6.
- **Código:** `app/watch.rs` (grade e foco), `viewer.rs` (várias faixas), `rtc.rs` (pedido de camada).

### 2.5 Webcam ampliada · [`telas/2.5_webcam_ampliada`](telas/2.5_webcam_ampliada/screen.png)
- **Quando:** clicou numa webcam da faixa.
- **Elementos:**
  - A cam vai para o foco: `CAM · BIA`, com estado transitório `TROCANDO QUALIDADE…` e depois `1080P30 · CAMADA ALTA`.
  - A tela da mesma pessoa aparece em PiP, com o botão `VOLTAR PARA A TELA`.
  - Lateral `TRANSMISSÕES · n ATIVAS` e a faixa de webcams.
  - `ÁUDIO · <NOME>` com o volume.
- **Código:** o mesmo da 2.4; a webcam sobe para a camada alta do mesmo jeito que a tela.

### 2.6 Som e qualidade (painel) · [`telas/2.6_udio_e_qualidade`](telas/2.6_udio_e_qualidade/screen.png)
- **Abre:** pelo ícone de volume na 2.4/2.5. É um painel sobreposto com o botão `×`.
- **Elementos:**
  - `VOLUME POR STREAMER`: um slider por pessoa; quem está em foco aparece com `EM FOCO · TOCANDO`, e 0% mostra `MUDO`.
  - `QUALIDADE` (só leitura): `TELA EM FOCO 1080P60`, `MINIATURAS 720P30`, `WEBCAMS 360P30`.
  - `DECODIFICAÇÃO NA GPU · OK`.
  - Aviso amarelo quando o orçamento de decodificação estoura: `PC NO LIMITE — MINIATURAS EM QUALIDADE MENOR PARA MANTER O FOCO EM 1080P60`.
- **Código:** `app/watch.rs`, `playback.rs` (ganho por faixa), `stats.rs` (`WatchStats`).

### 3.1 Erro de conexão · [`telas/3.1_erro_de_conex_o`](telas/3.1_erro_de_conex_o/screen.png)
- **Elementos:**
  - Selo `✕ SEM CONEXÃO` e o título `NÃO DEU PARA CONECTAR`.
  - Explicação simples: "A rede de vocês dois não deixou a conexão direta passar. Na maioria das vezes, tentar de novo resolve."
  - `CÓDIGO: ICE-TIMEOUT · 3 TENTATIVAS`.
  - Detalhes recolhíveis: protocolo, motivo da falha e sala.
  - Link secundário `COMO RESOLVER`.
- **Ação principal:** TENTAR DE NOVO.
- **Código:** `viewer.rs`, `netcheck.rs`. Os códigos de erro vêm do estado do ICE.

### 3.2 PC fraco — último recurso · [`telas/3.2_pc_fraco_ltimo_recurso`](telas/3.2_pc_fraco_ltimo_recurso/screen.png)
- **Elementos:**
  - Sobre a 2.3/2.4, um toast/cartão `MODO LEVE ATIVADO`: "Seu PC estava sofrendo, então caímos para 720p30 para não travar."
  - Botões `OK` e `VOLTAR PARA 1080p60`.
  - O overlay passa a mostrar `720p30`.
- **Só aparece no último degrau** da escada abaixo; os degraus anteriores são silenciosos (no máximo o aviso da 2.6).

  **Escada de degradação** (orçamento somado de decodificação, `WatchStats`; gatilho em torno de 14 ms por quadro):
  1. Miniaturas de tela: 720p30 → menos fps → 360p; pausa as que estão fora da área visível.
  2. Webcams das miniaturas pausadas (fica o último quadro com o selo "pausada").
  3. Só então a tela em foco cai de 1080p60 para 720p30, e aparece este cartão.

  Volta degrau a degrau quando sobra folga, com histerese para não oscilar. `VOLTAR PARA 1080p60` força a subida e desliga o automático até a próxima sessão.
- **Código:** `app/watch.rs`, `stats.rs`, `viewer.rs` (pedido de camada).

### 3.3 Configurações · [`telas/3.3_configura_es`](telas/3.3_configura_es/screen.png)
- **Campos** (salvam sozinhos, com feedback `✓ SALVO`):
  - `SEU NOME` ("Aparece para quem assiste").
  - `QUALIDADE`: AUTO / 1080p60 / 720p30. No AUTO, cada amigo recebe o que o PC e a internet dele aguentam.
  - `ÁUDIO DO PC` ("Capturar som do sistema").
  - `ÁUDIO DE APLICATIVOS` (pass-through por app, seção 4.1): modo, lista de apps com chave e "Restaurar padrão". Fica desabilitado quando `ÁUDIO DO PC` está desligado.
  - `ABRIR COM O WINDOWS` ("Sua sala fica online assim que o PC liga").
  - `LINK DA SALA` com COPIAR e **GERAR NOVO LINK**. Gerar novo link pede confirmação, porque o link antigo para de funcionar.
- **Rodapé:** `v<versão> · P2P · SEM SERVIDOR`.
- **Código:** `app/settings.rs`, `config.rs`, `session.rs`, `audio.rs` e o gêmeo Linux.

### 4.1 Feature: áudio por aplicativo (pass-through)

**Por quê:** o caso mais comum é estar numa call do Discord e abrir o instscreen para mostrar a tela. Quem assiste deve ouvir o jogo/vídeo, **não** a call (eco e vozes em dobro). Vale para qualquer app de chat. É o mesmo recurso do Parsec.

**O que já existe (base):** `src/media/audio.rs` tem `AudioMode::SystemExcept { pid, name }` (sistema menos **um** app) e `AudioMode::default_auto()`, que já exclui o Discord quando ele está aberto. `AudioMode::Apps` captura só apps escolhidos. Falta: excluir **vários** apps, lista editável pelo usuário e a UI.

**UI (seção `ÁUDIO DE APLICATIVOS` da 3.3):**
- Modo, em segmentado: **`TODO O PC, MENOS…`** (padrão) / `SÓ ESTES APPS`.
- Lista de apps com chave por linha, em duas partes:
  - `TOCANDO AGORA`: apps com sessão de áudio ativa, atualizada ao vivo (~2 s), com um medidor de nível pequeno ao lado do nome.
  - `APPS DE CHAMADA` (sempre listados, mesmo fechados), já **excluídos por padrão**: Discord (+ PTB/Canary e, no Linux, Vesktop/Equibop/Legcord), TeamSpeak, Mumble, Zoom, Microsoft Teams, Slack, WhatsApp, Telegram, Skype, Guilded.
- `+ ADICIONAR APP` para incluir um executável que ainda não está tocando (escolhe da lista de processos).
- "Restaurar padrão" volta à lista de apps de chamada.
- Linha fixa, sem chave: `instscreen (sempre fora: é o som dos outros transmissores)`.
- Mudança vale na hora, inclusive durante a transmissão (reabre a captura sem derrubar a faixa Opus).

**Config (`config.rs`):**
- Novo campo `audio_excluded_apps: Vec<String>` (nomes de executável, sem diferenciar maiúsculas) e `audio_app_mode: Exclude | Include`. A lista `Include` reaproveita `AudioChoice::Apps`.
- Migração: `AudioChoice::Auto` vira `Exclude` com a lista padrão de apps de chamada. `AudioChoice::App(nome)` antigo vira `Include` com um item.

**Captura — Windows (`audio.rs`, WASAPI process loopback, Windows 10 2004+):**
- O `EXCLUDE_TARGET_PROCESS_TREE` aceita **uma** árvore por stream. Então:
  - **0 apps excluídos:** loopback do sistema inteiro, menos o próprio instscreen (exclude do próprio PID).
  - **1 ou mais apps excluídos:** como o próprio instscreen também precisa ficar fora, já são 2 árvores, e um stream `EXCLUDE` não basta. Por isso: enumerar as sessões de áudio (`IAudioSessionManager2` + `IAudioSessionNotification` para apps novos) e abrir um stream `INCLUDE_TARGET_PROCESS_TREE` para **cada app tocando que não está excluído** (e nunca o próprio PID). Misturar com `mix_frame` (já existe). Fechar o stream quando a sessão expira.
  - Se o processo não suporta loopback por app (Windows antigo), cair para o sistema inteiro e mostrar aviso na 1.2: "Seu Windows não separa o som por app".
  - Mantenha o tratamento de `adopted()` (processos que o Windows conta como filhos errado).
- Comparação por nome de executável e pela árvore de processos (`processes()` → pid, ppid, exe), para pegar os processos filhos do Discord/Teams.

**Captura — Linux (gêmeo, PipeWire):** o `LinkManager` já liga nós `Stream/Output/Audio` por `Selector` (`media/pwmatch.rs`). Trocar `Selector::Exclude { names, pids, discord }` para receber a lista inteira de nomes; o próprio PID sempre entra em `pids`. Apps novos já entram sozinhos, porque o `LinkManager` reage a nós novos.

**Exclusão do próprio app:** hoje só acontece quando `voice` está ativo (`resolve_audio` em `app/mod.rs`). Como `voice` sai na Etapa 0, a exclusão do próprio PID passa a valer **sempre**, para quem transmite não reenviar o áudio dos outros transmissores.

**Testes:** lógica pura (resolver nomes → conjunto de PIDs incluídos, migração da config, lista padrão) em `src/media/` com testes de unidade nos dois SOs. A captura em si é conferida à mão.

## 5. O que sai do código (antes do redesign)

Conforme a seção 8 do `plano-arquitetura.html`, entra na Etapa 0:

- **Rust:**
  - Módulos: `community`, `voice`, `voice_host`, `web_bridge`, `files`, `discord`, `preview`, `replay`, `sounds`, `companion`, `clip`, `clipboard_img`, `thumb`.
  - Em `app/`: `chat`, `server`, `social`, `modals`, `companion`, `omarchy`.
  - Os gêmeos Linux desses módulos e `platform/secret`.
- **Web:** `index.html`, `servidor.html`, `transmitir.html`, `broadcast.js`, além do que só eles usam.
- **Fica:** `webcam` e o gêmeo Linux, `audio` (áudio do PC via Opus), `viewer`, `rtc`, `signal`, `session`, `config`, `capture`, `encoder`, `decoder`, `video`, `playback`, `stats`, `stun`, `netcheck`, `update`.
- **Antes de cortar, mova:**
  - `community::hex` e `now_secs`;
  - os utilitários HTTP de `preview`/`discord` usados pelo `update.rs`;
  - `voice::PTT_HELD` no Linux;
  - as partes de replay que estão em `session.rs`, `config.rs` e `app/`.

## 6. Ordem de trabalho para a UI

A UI vem por último na ordem das etapas (Etapa 6 do plano de arquitetura), mas pode avançar em paralelo onde não depende de mídia nova. Cada item é um PR.

1. **Tema:** tokens, fontes embutidas e os widgets `chamfer_button`, `chamfer_frame`, `status_badge` e `hud_stat` em `theme.rs`/`widgets.rs`. Faça uma tela de amostra só em debug, sem mexer no fluxo.
2. **Roteador de telas** em `app/mod.rs`: um `enum Tela { Inicio, Escolher, Transmitindo, Aguardando, Conectando, Assistindo, Erro, Config }` substitui a navegação atual. Remova as telas cortadas (chat, social, servidor).
3. **Fluxo de quem transmite:** 1.1 → 1.2 → 1.3 com 1 transmissor, só tela.
4. **Fluxo de quem assiste:** 2.1 → 2.2 → 2.3 → 3.1, com o link `instscreen://` abrindo direto na 2.1.
5. **3.3 Configurações.**
6. **Áudio por aplicativo (4.1):** config + captura multi-exclusão (Windows e Linux) + seção na 3.3 + resumo/aviso na 1.2. Pode andar em paralelo com 3–5, porque é só áudio.
7. **Webcam na 1.2/1.3** e a faixa de webcam na 2.3.
8. **Várias transmissões:** 2.4, 2.5 e 2.6. Depende da Etapa 3 (várias faixas, pedido de camada).
9. **Degradação:** escada e 3.2. Depende de `WatchStats` somado e da troca de camada (Etapas 2–3).

## 7. Critérios de aceite

- Cada tela bate com o `screen.png` correspondente em layout, hierarquia, cores e texto pt-BR. Pixel-perfect não é exigido; fontes, cores e chanfro, sim.
- Nenhuma tela tem mais de uma ação primária lime.
- Os números (fps, ms, Mbps, resolução e link) aparecem em JetBrains Mono.
- O status da conexão está sempre visível em palavras.
- Não há microfone, chat, voz ou social em lugar nenhum da UI.
- A sala recusa um 5º transmissor com mensagem clara (1.2).
- Com 3 transmissores e 5 assistindo, a tela em foco segue em 1080p60, e trocar o foco leva menos de 1 s.
- Num PC fraco, as miniaturas caem antes da tela em foco, e a 3.2 só aparece no último degrau.
- Numa call do Discord (e no Zoom/Teams), quem assiste ouve o jogo, mas **não** ouve a call. Excluir 2 apps ao mesmo tempo funciona. Um app aberto depois do início da transmissão segue a regra sem reiniciar nada.
- Quem transmite nunca reenvia o som de outro transmissor da sala.
- O link copiado na 1.1 abre o app direto na 2.1 em outra máquina, mesmo depois de reiniciar o app do dono.
- **Pronto quando:** `just verify` passa, `just clippy-windows` passa e a interface foi conferida visualmente no Windows e no Linux.
