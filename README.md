<img src="assets/icon.svg" width="64" height="64" alt="">

# instScreen

Compartilhamento de tela e áudio entre amigos, feito em Rust para **não pesar no jogo**.
O vídeo vai **direto do seu PC para cada amigo (P2P)**, criptografado, sem servidor de mídia e com custo zero.

- Captura sem hook nem injeção (Windows.Graphics.Capture): seguro com anti-cheat.
- O frame fica na GPU e vai direto para o encoder de hardware (AMF, NVENC ou QuickSync), sem cópia para a CPU.
- **1 encode para todos os amigos**, com até 5 viewers.
- Os amigos assistem **pelo navegador**, só abrindo o link, ou **pelo próprio app** (aba Assistir), com o mesmo link.
- Áudio do sistema **sem a voz do Discord**, ou só o áudio de um app.

Documentação do projeto: [PRD.md](PRD.md) (requisitos) e [METRICS.md](METRICS.md) (metas e medições).

## Usar

1. Abra `instscreen.exe`.
2. Escolha **o que transmitir** (monitor ou janela), o **áudio** e a **qualidade**.
3. Clique em **Iniciar transmissão** ou aperte **Ctrl + Shift + L**.
4. Clique em **Copiar** e mande o link para os amigos.

### Assistir pelo app (opcional)

Quem tem o `instscreen.exe` pode assistir sem navegador: abra a aba **Assistir**, cole o link e clique em **Assistir**. É o mesmo link da página; quem transmite não precisa mudar nada. Tela cheia com **F11** ou duplo clique.

Também dá para abrir direto pelo terminal: `instscreen watch "<link>"`.

O app fica no ícone da bandeja. O ícone fica vermelho enquanto está transmitindo. Fechar a janela só a esconde; para sair, use **Sair** no menu da bandeja.

**Dica:** em **Seu upload**, clique em **medir**. O app usa esse valor para dividir a banda entre os amigos e recusar um amigo a mais quando o upload não comporta.

### O amigo não consegue conectar?

Sem servidor intermediário (TURN), algumas combinações de rede não se conectam: os dois lados sem IPv6 e atrás de CGNAT restritivo. A página do amigo mostra o motivo. O que costuma resolver:

1. **Ativar o IPv6 no roteador**, de um dos dois lados.
2. Testar outra rede (ex.: o roteador do celular).

## Baixar

O `instscreen.exe` pronto fica em [Releases](https://github.com/eduardotai/instscreen/releases/latest). É um arquivo único, sem instalação.

## Compilar

Requisitos: Rust estável (MSVC) e Windows 10 2004 ou superior. Não precisa de cmake nem de nenhum SDK extra.

```
cargo build --release
target\release\instscreen.exe
```

### Linha de comando (sem interface)

```
instscreen list                                     # monitores e janelas
instscreen bench --monitor 0 --seconds 30 --out t.h264 --stats-csv cp0.csv   # CP0: captura+encode
instscreen serve --monitor 0 [--window TITULO] [--height 1080 --fps 60 --kbps 6000]
                 [--upload-kbps 40000] [--max-viewers 5] [--no-audio | --audio-system | --audio-app jogo.exe]
                 [--no-internet] [--viewer-url URL] [--stats-csv f.csv] [--seconds N]
instscreen relay-test "<link de internet>"          # testa a sinalização pelos 3 brokers
instscreen watch "<link>"                           # abre o app já na aba Assistir
instscreen watch-test "<link>" [--name N] [--seconds 10]   # viewer nativo sem janela: imprime fps/kbps/rtt
```

Com `serve`, o stdin aceita os comandos `kick NOME` e `stop`.

## Como funciona

```
Seu PC: WGC -> textura D3D11 -> conversão NV12 na GPU -> encoder H.264 de hardware --+
        WASAPI loopback -> Opus ------------------------------------------------------+-> str0m (WebRTC) -> N amigos (P2P)
Sinalização (só SDP, cifrado AES-256-GCM): rede local = HTTP do próprio app;
                                           internet = brokers MQTT públicos via WebSocket.
Página do viewer: web/index.html (servida pelo app na rede local e pelo GitHub Pages na internet).
Viewer nativo (aba Assistir): mesma sinalização -> str0m -> decoder H.264 do Windows (Media Foundation)
                              -> NV12 -> shader na GPU (egui/OpenGL); Opus -> WASAPI com buffer de ~60 ms.
```

- O token da sala vai no `#` do link, que o navegador nunca envia a servidor nenhum. A chave da criptografia sai desse token.
- Quem foi expulso não consegue voltar com o mesmo nome durante a transmissão.
- Os brokers e a URL da página estão em `%APPDATA%\instScreen\config.json`. Uma VPS futura (PRD §7.1) entra só trocando esses campos.

## Publicar a página do viewer (uma vez)

O link de internet aponta para `https://eduardotai.github.io/instscreen/`. Para ele funcionar:

1. Envie o repositório para o GitHub (`eduardotai/instscreen`).
2. Em **Settings → Pages**, coloque **Source** em **GitHub Actions**. O workflow `.github/workflows/pages.yml` publica a pasta `web/`.

Para usar outro endereço, troque `viewer_url` no `config.json`.
