# interface-neon-arena-v2 Specification

## Purpose

TBD - created by archiving change refino-ui-ux-stitch-v2. Update Purpose after archive.

## Requirements

### Requirement: Sistema visual Neon Arena v2
A interface desktop MUST reproduzir fielmente os tokens de cor, tipografia, fundo tático, pools de luz ambiente por estado, chanfros a 45° em três escalas, brackets HUD, brilho especular superior e superfícies glassmorphic definidos no protótipo oficial do Google Stitch v2 (Project ID `1831152515243208225`).

#### Scenario: Paleta, tipografia e fundo tático aplicados globalmente
- **WHEN** qualquer tela não full-bleed do aplicativo é renderizada
- **THEN** o fundo utiliza `#0A0A10` com grid tático sutil de 32 px (`rgba(42,42,61,0.24)`) e pool radial de luz ambiente coerente com o estado da tela (lima no início/seleção, magenta ao vivo/erro, ciano em aguardando/conectando/configurações)
- **AND** títulos usam `Anybody`, corpo usa `Space Grotesk` e telemetria/labels usam `JetBrains Mono` com dígitos tabulares e contraste legível em toda a hierarquia.

#### Scenario: Microinterações e estados de controle preservados
- **WHEN** o usuário passa o cursor, foca pelo teclado, pressiona ou encontra um controle desabilitado
- **THEN** cada botão chanfrado, card selecionável, switch tátil, slider neon e campo de texto exibe feedback visual distinto para hover, focus, active e disabled sem quebrar o contraste nem o alinhamento.

### Requirement: Tela 01 — Início (Quem transmite)
A tela inicial do transmissor MUST apresentar o console central com link fixo da sala emoldurado por brackets HUD ciano, botão de cópia com confirmação temporária, CTA principal chanfrado `TRANSMITIR` com atalho `[ENTER]` e barra de telemetria inferior.

#### Scenario: Cópia do link fixo com feedback visual
- **WHEN** o transmissor clica em `COPIAR LINK` no card de link fixo da sala
- **THEN** o link `instscreen://sala/<id>` é copiado para a área de transferência e o rótulo alterna temporariamente para `COPIADO!` antes de retornar ao estado original.

#### Scenario: Abertura da seleção de fonte por clique ou Enter
- **WHEN** o transmissor clica em `TRANSMITIR` ou pressiona `Enter` na tela inicial
- **THEN** o aplicativo navega para a Tela 02 mantendo o rodapé de telemetria coerente com o estado real da rede e da sala.

### Requirement: Tela 02 — Escolher o que transmitir e preview espelhado da webcam
A tela de seleção MUST apresentar o controle segmentado `TELAS`/`JANELAS`, grade de monitores com destaque lima e brackets HUD no item selecionado, grade de janelas abertas, painel lateral `WEBCAM` com toggle ON/OFF, preview ao vivo espelhado horizontalmente da própria câmera quando ligada, seletor de dispositivo e dock inferior com toggle de áudio do PC, telemetria de simulcast e CTA `ENTRAR AO VIVO →`.

#### Scenario: Preview ativo e espelhado da própria webcam
- **WHEN** o transmissor ativa o toggle `WEBCAM` na Tela 02 e há câmera disponível
- **THEN** o quadro 16:9 exibe vídeo ao vivo espelhado horizontalmente da câmera selecionada, com brackets HUD nos quatro cantos e badge glassmorphic `PREVIEW · ESPELHADO` no canto superior esquerdo
- **AND** ao desligar o toggle ou sair da Tela 02, o dispositivo da câmera é liberado imediatamente para não bloquear a transmissão nem outros aplicativos.

#### Scenario: Falha ou ausência de câmera tratada sem travar o fluxo
- **WHEN** nenhuma câmera é detectada ou o dispositivo selecionado está ocupado por outro aplicativo
- **THEN** o painel `WEBCAM` informa o estado de forma clara em pt-BR sem travar a seleção de monitor/janela nem impedir a transmissão apenas de tela.

#### Scenario: Troca de fonte, áudio por app e bloqueio sem fonte
- **WHEN** nenhuma tela, janela ou webcam está selecionada
- **THEN** a ação `ENTRAR AO VIVO →` permanece bloqueada com orientação clara; quando uma fonte válida está selecionada, o dock exibe o estado de `ÁUDIO DO PC` (incluindo os controles de áudio por aplicativo) e inicia a transmissão ao clicar.

### Requirement: Tela 03 — Transmitindo — AO VIVO com PiP da própria webcam
A tela ao vivo do transmissor MUST exibir header com badge `AO VIVO` magenta, cronômetro tabular e configurações, cockpit em 8+4 colunas com preview 16:9 com overlays glassmorphic, PiP chanfrado da própria webcam quando ativa, 4 cards de telemetria com sparklines/barras, painel `ASSISTINDO (N)` com qualidade e barras de sinal por espectador, e dock inferior com `TROCAR TELA`, `ÁUDIO ON/OFF`, `WEBCAM ON/OFF` e `PARAR TRANSMISSÃO`.

#### Scenario: PiP chanfrado da própria webcam durante a transmissão
- **WHEN** o transmissor entra ao vivo com tela e webcam ativas
- **THEN** o preview principal exibe o PiP chanfrado da própria webcam espelhada no canto inferior direito acima da barra de metadados, com brackets ciano e legenda `VOCÊ · CAM · 1080P30` (ou a resolução ativa da câmera).

#### Scenario: Alternância de WEBCAM ON/OFF durante a transmissão ao vivo
- **WHEN** o transmissor clica em `WEBCAM ON` ou `WEBCAM OFF` no dock inferior durante a transmissão
- **THEN** a transmissão alterna o envio e o PiP da própria webcam sem perder a sala nem desconectar o link fixo, atualizando o estado visual do botão no dock.

#### Scenario: Telemetria e espectadores refletem dados reais da sessão
- **WHEN** a sessão está ativa com um ou mais espectadores
- **THEN** os cards `TAXA`, `BITRATE`, `LATÊNCIA` e `REDE` exibem medições reais com sparklines/barras atualizadas, e a lista `ASSISTINDO` exibe avatar chanfrado, nome, latência, camada de qualidade e barras de sinal de cada espectador conectado.

### Requirement: Tela 04 — Configurações
A tela de configurações MUST organizar em coluna centralizada os cards chanfrados `SEU NOME`, `QUALIDADE`, `ÁUDIO DO PC` (com seção de áudio por aplicativo), `ABRIR COM O WINDOWS` (somente no Windows, oculto no Linux) e `LINK DA SALA` com confirmação antes de gerar novo link, além do badge `SALVO` no header.

#### Scenario: Autosave e proteção na rotação de link
- **WHEN** o usuário altera nome, qualidade ou áudio
- **THEN** a mudança é persistida automaticamente e o header exibe o indicador `SALVO`
- **AND** ao clicar em `GERAR NOVO LINK`, uma confirmação explícita é exigida antes de invalidar o link atual.

### Requirement: Telas 05, 06 e 07 — Espera, Conexão P2P e Erro de conexão
As telas de pré-visualização e falha do espectador MUST apresentar o radar tático e card de telemetria em `AGUARDANDO` (Tela 05), barra de progresso chanfrada e stepper P2P de 3 etapas orientado a eventos reais em `CONECTANDO` (Tela 06), e card central magenta com bloco técnico de diagnóstico ICE em 3 colunas (`PROTOCOLO`, `FALHA`, `SALA`) e ações `TENTAR DE NOVO` e `COMO RESOLVER` em `Erro de conexão` (Tela 07).

#### Scenario: Stepper P2P de 3 etapas reflete progresso real
- **WHEN** o espectador entra em uma sala cujo transmissor está ao vivo
- **THEN** a Tela 06 exibe a barra de progresso chanfrada ciano e os três passos (`SALA ENCONTRADA`, `CONEXÃO SEGURA`, `RECEBENDO VÍDEO`) transitando entre aguardando, ativo com pulso e concluído lima conforme eventos reais da conexão.

#### Scenario: Diagnóstico ICE em 3 colunas e recuperação de erro
- **WHEN** a negociação P2P falha por timeout ou restrição de rede
- **THEN** a Tela 07 exibe código/tentativas no cabeçalho técnico, as 3 colunas `PROTOCOLO`, `FALHA` e `SALA`, e permite tentar novamente com um clique em `TENTAR DE NOVO` ou consultar orientações em `COMO RESOLVER`.

### Requirement: Telas 08 e 09 — Assistindo AO VIVO e Aviso de PC fraco (Modo Leve)
A tela de assistir um único transmissor MUST renderizar vídeo full-bleed com vinhetas sutis nas bordas, pills glassmorphic superiores (`AO VIVO · <NOME>`, `<RES> · <MS>` com barras de sinal e card discreto `ESTADO: RECONECTANDO` quando em recuperação), dock flutuante inferior que some após 3 s de inatividade (Tela 09), e toast tático discreto `MODO LEVE ATIVADO` no canto inferior direito com `VOLTAR PARA 1080P60` e `OK` quando a degradação atingir o último recurso (Tela 08).

#### Scenario: Auto-ocultação do dock e recuperação discreta
- **WHEN** o espectador permanece 3 segundos sem mover o ponteiro ou usar o teclado durante a reprodução
- **THEN** o dock flutuante inferior desaparece liberando 100% do quadro de vídeo e reaparece imediatamente ao interagir
- **AND** durante perda transitória de pacotes, o último quadro permanece congelado com o card discreto `ESTADO: RECONECTANDO` no topo direito.

#### Scenario: Toast de Modo Leve sem bloquear o vídeo
- **WHEN** o orçamento de decodificação atinge o último degrau de degradação
- **THEN** o toast `MODO LEVE ATIVADO` aparece no canto inferior direito com brackets ciano e permite clicar em `VOLTAR PARA 1080P60` (fixando até sair da sala) ou dispensar com `OK`.

### Requirement: Telas 10, 11 e 12 — Várias transmissões, Webcam ampliada e Drawer de Som e Qualidade
A visualização multitransmissor MUST compartilhar header compacto e layout 9+3 com stream em foco, PiP de webcam, rail direito de miniaturas/webcams e dock unificado (Tela 10), ampliação de webcam com pill `TROCANDO QUALIDADE…`, PiP da tela e CTA `VOLTAR PARA A TELA` (Tela 11), e drawer lateral direito glassmorphic `SOM E QUALIDADE` com volume por streamer, qualidade adaptativa, estado GPU e aviso de limite (Tela 12).

#### Scenario: Troca de foco, ampliação de webcam e retorno à tela
- **WHEN** o espectador clica numa miniatura do rail direito ou amplia uma webcam na Tela 10
- **THEN** o palco principal troca o foco preservando o layout 9+3 e, na Tela 11, exibe a webcam ampliada com o PiP da tela correspondente e o botão `VOLTAR PARA A TELA` que restaura o foco da tela.

#### Scenario: Controle de volume por streamer e leitura de qualidade no drawer
- **WHEN** o espectador abre `SOM E QUALIDADE` a partir do dock
- **THEN** o drawer lateral direito glassmorphic sobrepõe o palco levemente escurecido, permite ajustar volume e mudo independentemente por streamer (destacando o streamer em foco), exibe as camadas atuais (`TELA EM FOCO`, `MINIATURAS`, `WEBCAMS`) e o status real da decodificação GPU.

### Requirement: Ícone oficial do aplicativo na barra de tarefas e na janela
O aplicativo MUST exibir um ícone próprio com identidade visual Neon Arena (`#0A0A10` + `#C6FF1A`, com variação `#FF2E88` na bandeja quando ao vivo) na barra de tarefas, no Alt+Tab, no título da janela e na bandeja do sistema, tanto no Windows quanto no Linux.

#### Scenario: Ícone visível na barra de tarefas do Windows e na janela
- **WHEN** o executável do aplicativo é compilado e aberto no Windows ou no Linux
- **THEN** o binário Windows inclui recurso Win32 `.ico` multi-resolução e a janela recebe `IconData` nítido em alta resolução, exibindo o ícone Neon Arena na barra de tarefas e no Alt+Tab em vez de um ícone em branco ou genérico
- **AND** a bandeja do sistema exibe a variante padrão quando em espera e a variante magenta quando ao vivo.

### Requirement: Validação visual tela a tela contra o protótipo Stitch v2
Antes da conclusão do change, todas as 12 telas implementadas MUST ser validadas visualmente comparando diretamente com os 12 artefatos do projeto oficial no Google Stitch (`1831152515243208225`), com registro objetivo das evidências e eventuais divergências técnicas justificadas.

#### Scenario: Conferência das 12 telas documentada
- **WHEN** todas as fatias de implementação das 12 telas estão integradas
- **THEN** um relatório de evidências registra a conferência de cada uma das 12 telas em relação à hierarquia, paleta, tipografia, chanfros, brackets HUD, overlays e fluxos interativos, sem divergências não resolvidas.
