# Tela 03: transmitindo ao vivo

Protótipo: Stitch, Neon Arena v2 | baixado em 23/12/2026 | 1440x1024
Dados da captura: `cargo test telas_png -- --ignored` gera `target/telas/03.png` com os dados do protótipo (Rafa 18 ms, Bia 32 ms, Duda 95 ms com PC mais fraco, sala privada, 00:42:17, 60 FPS, 8.2 Mbps, 120 ms).
Código: `App::live` em `src/app/share.rs`; componentes em `src/app/widgets.rs`.

## Medidas, cores, fontes e ícones

Medido no `code.html` aberto a 1440x1024. `x` e `y` contam do canto da janela. Tolerância: 1 px nas medidas, 2 px na largura dos itens que se ajustam ao texto. Todo canto chanfrado corta só em cima à esquerda e embaixo à direita.

Cores: fundo `#0A0A10`, superfície `#12121C`, superfície elevada `#1A1A28`, borda `#2A2A3D`, texto `#F2F2F7`, texto fraco `#8A8AA3`, lima `#C6FF1A`, magenta `#FF2E88`, ciano `#22E1FF`. Todas já existem no tema.

Fontes: "mono" é JetBrains Mono, "título" é Anybody ExtraBold e "corpo" é Space Grotesk. O espaço entre letras da mono (0.08em) já está embutido na fonte do app.

### Topo e grade

| Elemento | Medidas (px) | Cor | Fonte | Ícone |
| :--- | :--- | :--- | :--- | :--- |
| Topo | altura 81, margem lateral 40, itens da direita a 16 um do outro | fundo a 85%, linha de baixo em borda | | |
| Selo AO VIVO | 107x26, chanfro 7 | cheio magenta, texto `#0A0A10` | mono 12 | ponto de 8 |
| Relógio | 106x38, canto 4 | superfície elevada, borda | mono 14, texto | |
| Engrenagem | 40x40, canto 4 | superfície elevada, borda, ícone em texto fraco | | 18 |
| Coluna esquerda | x 120, y 105, largura 792, 20 entre a prévia e os cartões | | | |
| Coluna direita | x 936, y 105, 384x816 | | | |
| Fundo | grade de 32; luz com centro a 36% da largura e 42% da altura | luz magenta: 11% no centro, 3% a 36%, some a 68% | | |
| Barra de baixo | y 945, altura 79, itens a 16 um do outro | superfície a 95%, linha de cima em borda | | |

### Prévia

| Elemento | Medidas (px) | Cor | Fonte | Ícone |
| :--- | :--- | :--- | :--- | :--- |
| Moldura | 792x447, borda 2, chanfro 10 | magenta a 75% | | |
| Etiqueta PREVIEW AO VIVO | 160x31, a 16 do topo e da esquerda da imagem, canto 4 | `#0A0A10` a 78%, borda | mono 11, texto | ponto magenta de 8 |
| Etiqueta da fonte | altura 33, a 16 da base e da esquerda da imagem, canto 4 | igual à de cima | mono 11, texto | monitor, 15, lima |
| Texto da etiqueta da fonte | `MONITOR 1 · ÁUDIO DO PC LIGADO · 1080P60`, com a qualidade real no fim | | | |
| Webcam | 224x127, a 16 da direita e 56 da base da imagem, borda 1, chanfro 7 | lima a 70% | | |
| Legenda da webcam | faixa na largura toda da webcam, altura 22, colada na base | `#0A0A10` a 78%, linha de cima em borda | mono 11, texto | ponto lima de 6 |
| Texto da legenda | `VOCÊ · CAM · 1080P30`, com a qualidade real; sem esse dado, só `VOCÊ · CAM` | | | |

### Cartões de telemetria

| Elemento | Medidas (px) | Cor | Fonte | Ícone |
| :--- | :--- | :--- | :--- | :--- |
| Cartão | quatro de 186x90, 16 entre eles, margem interna 16, canto 4 | superfície, borda | | |
| Rótulo | no alto à esquerda | texto fraco | mono 11 | |
| Valor | embaixo à esquerda | TAXA lima, BITRATE texto, LATÊNCIA ciano, REDE ciano | mono 24; REDE mono 18 | |
| Gráfico de TAXA e LATÊNCIA | 48x16 no alto à direita, linha de 1,75 | cor do valor | | a variação precisa aparecer: escala pelo mínimo e máximo da série |
| Gráfico de BITRATE | 22x14, quatro barras de 4 com 2 entre elas | ciano, de 60% a 100% | | as quatro últimas amostras |
| Sinal da REDE | 15 no alto à direita | ciano | | sinal |
| Textos | `60 FPS`, `8.2 Mbps ↑`, `~120 ms` (sem casa decimal), `P2P DIRETO` | | | |

### Quem assiste

| Elemento | Medidas (px) | Cor | Fonte | Ícone |
| :--- | :--- | :--- | :--- | :--- |
| Painel | margem interna 20, chanfro 10 | superfície, borda | | |
| Título ASSISTINDO (3) | linha embaixo, a 16 do texto | texto | título 18 | |
| Selo SALA PRIVADA | 112x23, canto 4 | superfície elevada, borda, texto fraco | mono 11 | |
| Linha de pessoa | 342x70, 12 entre linhas, margem interna 14, canto 4; a primeira a 20 da linha do título | superfície elevada, borda | | |
| Avatar | 40x40, chanfro 7 | cor da qualidade: fundo a 15%, borda a 40% | título 14 | |
| Nome | a 12 do avatar | texto | corpo 15 | |
| Subtítulo | embaixo do nome, nunca cortado nesta largura | texto fraco | `18 ms` em mono 11; `PC mais fraco · 95 ms` em corpo 13 | |
| Selo de qualidade | altura 19, margem 8 dos lados e 2 em cima e embaixo, canto 4 | cor da qualidade: fundo a 15%, borda a 40% | mono 11 | |
| Sinal | 22x14, quatro barras de 4 (alturas 6, 8, 12 e 14), 2 entre elas, a 10 do selo | cor da qualidade; barra apagada em borda | | |
| COPIAR LINK DA SALA | 342x47, colado na base do painel (y 853), chanfro 7 | fundo, borda e texto em ciano | mono 14 | copiar, 15 |

Cor da qualidade: camada alta em lima, camada baixa em ciano. Sinal com uma ou duas barras fica em âmbar, a cor de alerta do app.

### Barra de baixo

| Elemento | Medidas (px) | Cor | Fonte | Ícone |
| :--- | :--- | :--- | :--- | :--- |
| TROCAR TELA | 157x41, canto 4, sem chanfro | superfície elevada, borda, texto | mono 12 | trocar, 15, ciano |
| ÁUDIO ON e WEBCAM ON | 132x41 e 141x41, canto 4, sem chanfro | superfície elevada, borda lima a 50%, texto lima | mono 12 | 15, cheio, lima |
| Divisor | 1x28, 8 a mais de cada lado | borda | | |
| PARAR TRANSMISSÃO | 267x46, chanfro 10, brilho magenta de 22 a 42% | cheio magenta, texto `#0A0A10` | título 14 | parar, 18, cheio |

## Estados

- **Ninguém assistindo:** `ASSISTINDO (0)` e o texto que já existe, "Ninguém ainda. Mande o link para os amigos."
- **Conectando:** a lista `CONECTANDO (n)` continua embaixo de quem já assiste.
- **Pedido de entrada esperando:** o selo da sala mostra a contagem (`SALA PRIVADA · 1 PENDENTE`) em lima, com a janela fechada. Sem isso, o pedido ficaria escondido.
- **Avisos e erros** (codificação em software, webcam, sala cheia): continuam aparecendo, embaixo dos cartões ou na lista, como hoje.
- **Desligado:** `ÁUDIO OFF` e `WEBCAM OFF` em texto fraco, com borda comum. Sem tela, o áudio fica desabilitado com a dica que já existe.
- **Foco pelo teclado:** todo botão, selo clicável e o X têm foco visível.
- **Janela pequena (780x560):** nada cortado nem sobreposto. Se a barra de baixo não couber, ADICIONAR TELA vira só ícone, com o nome na dica.

## Só no app

Aprovado pelo Lucas em 27/12/2026:

| Item | Lugar |
| :--- | :--- |
| Quem pode entrar | janela aberta pelo selo SALA PRIVADA ou SALA PÚBLICA |
| Prévia e cursor | um botão de opções na barra de baixo |
| Adicionar tela | barra de baixo, ao lado de TROCAR TELA, no mesmo estilo |
| CAM ON | sai: repete WEBCAM ON |
| ASSISTIR | fica no topo, à esquerda do selo AO VIVO |
| Sinalização pela internet | só aparece quando não estiver ok |
| X de expulsar | aparece ao passar o mouse na linha ou focar pelo teclado, sem mover o selo nem o sinal |
| "Novo link" e "copiar link da rede local" | dentro da janela do selo da sala, para o COPIAR LINK DA SALA ficar na base do painel |
| Abas "Tela 1", "Tela 2" com mais de uma transmissão | ficam no topo, como hoje; com uma transmissão só, não aparecem |

## Diferenças aceitas

Aprovadas pelo Lucas em 27/12/2026:

- Imagem da prévia e da webcam | a captura usa imagem de teste, não a foto do protótipo.
- Iniciais `RA` no lugar de `RF` | o app usa as duas primeiras letras do nome.
- Duda em `360P30`, não `720P30` | é a camada baixa que o app envia de verdade.
- Barras do sinal: quatro até 60 ms, três até 120 ms, duas até 250 ms, uma acima disso; perda acima de 1% dá no máximo duas e acima de 5%, uma | o protótipo só mostra os casos de quatro e três barras.
- Mono em peso 600 onde o protótipo usa 700 e 800, e nome em peso 400 onde usa 600 | o app só embute esses pesos; incluir outros é tarefa à parte.
- LATÊNCIA mostra o tempo de codificação, não o atraso até quem assiste | medir o atraso real é lógica, não tela.

## Comparação

27/12/2026 | agy, gate visual da fatia `tela-03-fiel` | abertas: alta 0, média 0, baixa 1

- Baixa | legenda da webcam na captura exibe `VOCÊ · CAM` sem `1080P30` porque a fixture de captura não abre encoder real de webcam (fallback previsto na ficha; sessões reais exibem a qualidade).

27/12/2026 | Claude, antes da tarefa, com a captura da `dev` em `31493a0` | abertas: alta 3, média 6, baixa 1

- Alta | os itens de "Só no app" ainda estão no lugar antigo e enchem a área que o protótipo deixa livre.
- Alta | `PC mais fraco · 95 ms` aparece cortado.
- Alta | os gráficos de TAXA e LATÊNCIA aparecem como um traço e o de BITRATE como um borrão.
- Média | selo de qualidade esticado na altura.
- Média | sinal com três barras, sempre em lima; o protótipo tem quatro, na cor da qualidade.
- Média | avatares todos em ciano, sem relação com a qualidade.
- Média | cartões com 84 de altura e 10 entre eles, no lugar de 90 e 16.
- Média | linha de pessoa com 64 de altura, no lugar de 70.
- Média | botões da barra de baixo chanfrados, no lugar de canto 4; legenda da webcam em etiqueta, no lugar de faixa.
- Baixa | faltam `↑` no bitrate, `~` na latência e a qualidade nas etiquetas da prévia e da webcam.
