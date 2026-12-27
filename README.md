<div align="center">

<img src="assets/icon.svg" width="96" height="96" alt="">

# instScreen

**Sua tela e sua webcam direto para os amigos, por um link que não muda.**

Compartilhamento P2P para Windows e Linux. Sem conta, sem servidor de vídeo, com o jogo em primeiro lugar.

[![Release](https://img.shields.io/github/v/release/LucasKohler/instscreen-reforged?label=vers%C3%A3o&color=c6f135&labelColor=0e0e13)](https://github.com/LucasKohler/instscreen-reforged/releases/latest)
[![CI](https://img.shields.io/github/actions/workflow/status/LucasKohler/instscreen-reforged/ci.yml?branch=dev&label=CI&labelColor=0e0e13)](https://github.com/LucasKohler/instscreen-reforged/actions/workflows/ci.yml)
![Windows e Linux](https://img.shields.io/badge/Windows%20%7C%20Linux-nativo-22d3ee?labelColor=0e0e13)
[![Licença MIT](https://img.shields.io/badge/licen%C3%A7a-MIT-e935c1?labelColor=0e0e13)](LICENSE)

### [Baixar a versão mais recente](https://github.com/LucasKohler/instscreen-reforged/releases/latest)

[Usar](#como-usar) · [Instalar](#instalar) · [Conexão](#como-a-conexão-funciona) · [Linha de comando](#linha-de-comando) · [Contribuir](#contribuir)

<img src="docs/telas/2.4_v_rias_transmiss_es_at_4/screen.png" width="900" alt="Sala com quatro transmissões: uma em foco e as outras em miniatura">

</div>

<table>
  <tr>
    <td width="50%"><img src="docs/telas/1.1_in_cio_copiar_link/screen.png" alt="Tela inicial com o link da sala e o botão de transmitir"></td>
    <td width="50%"><img src="docs/telas/1.3_transmitindo_ao_vivo/screen.png" alt="Transmissão ao vivo com prévia e lista de quem assiste"></td>
  </tr>
  <tr>
    <td align="center"><sub>Sua sala, com link fixo</sub></td>
    <td align="center"><sub>Transmitindo ao vivo</sub></td>
  </tr>
</table>

<div align="center"><sub>Imagens do design das telas, com conteúdo ilustrativo. O app pode variar nos detalhes.</sub></div>

## Por que existe

Em meados de 2026, o Go Live e a câmera do Discord foram bloqueados no Brasil. As alternativas pesavam no jogo, passavam o vídeo por um servidor, ou as duas coisas.

O instScreen resolve um caso só: **poucos amigos vendo a tela uns dos outros enquanto jogam**.

## O que ele faz

| | |
| :--- | :--- |
| **Sala fixa** | O link é seu e continua valendo entre sessões. Se vazar, gere outro e o antigo deixa de funcionar. |
| **Até 4 pessoas transmitindo** | Todas na mesma sala, ao mesmo tempo. Você põe uma em foco e ajusta o volume de cada uma. |
| **Tela, webcam ou as duas** | A webcam vai em um vídeo separado, sem cobrir a tela. |
| **Até 1080p60** | Codificação na placa de vídeo. Quem tem conexão pior recebe uma versão mais leve, sem baixar a dos outros. |
| **Áudio por aplicativo** | Apps de chamada ficam de fora por padrão. Você também pode enviar só os apps que marcar, e trocar ao vivo. |
| **Controle de entrada** | Entra qualquer um com o link, ou só quem você aceitar. |
| **Leve com o jogo** | Captura sem hook nem injeção no processo do jogo, e threads em prioridade baixa. |

## Como usar

1. **Mande o link.** Abra o app e clique em **Copiar link**. É o mesmo link sempre.
2. **Transmita.** Escolha monitor, janela ou webcam, o áudio e a qualidade: 1080p60, 720p60 ou 720p30.
3. **Assista.** Quem recebe o link precisa ter o instScreen instalado. Ao abrir o link, o app entra na sala. Também dá para colar o link na aba **Assistir**.

| Atalho | Ação |
| :--- | :--- |
| <kbd>Ctrl</kbd> + <kbd>Shift</kbd> + <kbd>L</kbd> | Inicia ou para a transmissão |
| <kbd>Ctrl</kbd> + <kbd>Shift</kbd> + <kbd>G</kbd> | Transmite a janela do jogo em foco, com o áudio dele |
| <kbd>F11</kbd> | Tela cheia ao assistir (<kbd>Esc</kbd> sai) |

Fechar a janela só esconde o app na bandeja. Para encerrar, use **Sair** no menu do ícone. No Linux, os atalhos globais dependem do compositor: veja o [guia do Linux](docs/linux.md#atalhos-globais-no-hyprland).

## Instalar

### Windows 10 (2004 ou mais novo) e 11

Baixe na [página de releases](https://github.com/LucasKohler/instscreen-reforged/releases/latest):

- **`instscreen-setup.exe`**: instalador. Recomendado, porque faz os links `instscreen://` abrirem direto no app.
- **`instscreen.exe`**: versão portátil, em um arquivo só.

O instalador não tem assinatura de código, então o SmartScreen pode mostrar um aviso. Os hashes para conferência estão em `SHA256SUMS.txt`, na mesma página.

### Linux (Wayland e PipeWire)

Há um binário pronto nas releases, `instscreen-linux-x86_64.tar.gz`. No Arch, dá para gerar o pacote a partir do código:

```bash
git clone https://github.com/LucasKohler/instscreen-reforged.git
cd instscreen-reforged/packaging/arch
makepkg -si
```

Requisitos, atalhos no Hyprland, portal de captura e VA-API estão em [docs/linux.md](docs/linux.md).

## Como a conexão funciona

```mermaid
flowchart LR
    A["Quem transmite"] <==>|"vídeo e áudio cifrados, direto"| B["Quem assiste"]
    A -.->|"convite cifrado"| M(["Brokers MQTT públicos"])
    B -.->|"convite cifrado"| M
```

O vídeo vai de um PC para o outro. Os brokers públicos só ajudam os dois lados a se encontrar, e recebem as mensagens cifradas com AES-256-GCM. Para abrir o caminho direto, o app tenta, nesta ordem:

1. IPv6 direto;
2. porta aberta no roteador por UPnP, NAT-PMP ou PCP;
3. IPv4 com STUN (*hole punching*).

### Limites conhecidos

- **Não há servidor de retransmissão (TURN).** Se os dois lados estiverem em CGNAT restritivo e sem IPv6, a conexão pode falhar. Ative o IPv6 em um dos lados ou teste outra rede.
- **Seu upload define quantos assistem.** Cada pessoa recebe o próprio fluxo. Em 1080p60, conte de 8 a 12 Mbps por espectador. O botão **Medir**, ao lado do seu upload, ajuda a ajustar.
- **São 5 espectadores por padrão**, com máximo configurável de 10.
- **Sem encoder de hardware, a qualidade cai** para 720p30, e o app avisa.
- **Não dá para assistir pelo navegador.** Todos usam o app.

<details>
<summary><b>Borda amarela em volta da tela no Windows 11</b></summary>

<br>

É um aviso do próprio Windows durante a captura. Para tirar, abra **Configurações → Privacidade e segurança → Bordas de captura de tela** e permita para aplicativos da área de trabalho. O atalho é `ms-settings:privacy-graphicscapturewithoutborder`.

Confirmado no Windows 11 23H2 (22631.6199).

</details>

## Linha de comando

O mesmo executável funciona sem interface:

```bash
instscreen list                         # monitores e janelas disponíveis
instscreen serve --monitor 0            # transmite e mostra o link
instscreen watch "<link>"               # assiste
```

<details>
<summary><b>Todos os comandos e opções</b></summary>

<br>

```text
instscreen [--gui] [<link>]
instscreen --license
instscreen list
instscreen serve [--monitor N | --window TITULO] [--webcam | --webcam-only]
                 [--join "<link>"]
                 [--height 1080] [--fps 60] [--kbps 12000]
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
instscreen ctl <toggle-live | game-share | show | status | watch <link> | quit>   # só Linux
```

Durante o `serve`, o terminal aceita `accept NOME`, `refuse NOME`, `kick NOME` e `stop`.

</details>

<details>
<summary><b>Formatos de link e configuração</b></summary>

<br>

| Uso | Formato |
| :--- | :--- |
| Sala | `instscreen://sala/<id>#t=<token>` |
| Rede local | `http://<ip>:8787/#t=<token>` |

O token dá acesso à sala: trate o link como uma senha.

A configuração, incluindo a lista de brokers e servidores STUN, fica em `%APPDATA%\instScreen\config.json` no Windows e em `~/.config/instscreen/` no Linux.

</details>

## Por dentro

| Etapa | Windows | Linux |
| :--- | :--- | :--- |
| Captura | Windows.Graphics.Capture | Portal do Wayland e PipeWire |
| Vídeo (H.264) | Media Foundation: NVENC, AMF ou QuickSync | VA-API, com OpenH264 de reserva |
| Áudio (Opus) | WASAPI loopback | PipeWire |
| Webcam | Media Foundation | V4L2 |
| Interface e rede | `egui` e `str0m` (WebRTC) | `egui` e `str0m` (WebRTC) |

No Windows, o quadro fica na placa de vídeo da captura até o encoder, sem cópia para a RAM no caminho principal.

<details>
<summary><b>Medições de desempenho</b></summary>

<br>

Feitas em 28/11/2026, **antes da versão 1.0.0**, com Ryzen 7 5700X3D e RX 9070 XT, em 1080p60 a 6 Mbps:

| Medida | Resultado |
| :--- | :--- |
| Impacto no FPS médio (carga sintética) | 0,03% |
| Uso de CPU | 0,4 a 0,9% |
| Memória | 62 a 91 MB |
| Tempo de encode, p50 / p99 | 4,9 / 9,6 ms (acima da meta de 2 / 4 ms) |
| Do link ao primeiro quadro | 0,89 s |
| Teste contínuo | 4 h sem travar |

A carga sintética não substitui um jogo real. Ainda faltam testes com jogos, com placas NVIDIA e Intel e entre operadoras diferentes. Metas, método e pendências estão em [METRICS.md](METRICS.md).

</details>

## Contribuir

Precisa de Rust (a versão está fixada em `rust-toolchain.toml`) e [`just`](https://github.com/casey/just). No Windows, use a toolchain MSVC.

```bash
cargo build --release
just doctor     # confere as ferramentas locais
just verify     # formatação, clippy e testes
```

- Crie a branch a partir da `dev` e abra o PR para a `dev`.
- Rode `just verify` antes de enviar.
- Mudou algo na captura ou no encode? Meça com `instscreen bench` e não publique números que não mediu.

O comportamento esperado de cada parte está em [`openspec/specs`](openspec/specs). O [PRD.md](PRD.md) registra o plano do MVP original e não descreve a versão atual.

## Créditos e licença

Fork do **instscreen**, criado por Eduardo Tai de Salles Rodrigues. Código sob a [licença MIT](LICENSE).

As fontes [Anybody](https://github.com/Etcetera-Type-Co/Anybody), [Space Grotesk](https://github.com/floriankarsten/space-grotesk) e [JetBrains Mono](https://github.com/JetBrains/JetBrainsMono) usam a SIL Open Font License. Os textos estão em [`assets/fonts`](assets/fonts).
