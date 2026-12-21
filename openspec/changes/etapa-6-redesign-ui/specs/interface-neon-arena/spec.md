# Spec Delta

## Purpose

Oferecer jornadas de transmissão e visualização nativas consistentes com o design Neon Arena.

## ADDED Requirements

### Requirement: Tema e navegação

O app SHALL usar o tema Neon Arena em egui, status textual pt-BR, números e URIs em JetBrains Mono e no máximo uma ação primária lime por tela.

#### Scenario: Walkthrough visual nos dois SOs

- **WHEN** São exercitadas as 12 referências em Windows e Linux
- **THEN** Layout, hierarquia, texto, fontes, paleta e chanfros correspondem às referências e a UI não oferece microfone, chat, voz ou social.

### Requirement: Transmitir

As telas 1.1–1.3 SHALL permitir copiar o convite fixo, escolher fonte e iniciar/parar; o HUD SHALL mostrar fonte, métricas e espectadores atuais.

#### Scenario: Da cópia ao vivo

- **WHEN** O usuário copia o convite, escolhe uma tela/uma webcam ou ambas, entra ao vivo e para
- **THEN** A cópia recebe feedback, o HUD exibe status e estatísticas reais e PARAR volta ao início. Sem fontes válidas ou com quatro transmissores ativos, a ação de iniciar fica indisponível.

### Requirement: Assistir

As telas 2.1–2.3 e 3.1 SHALL representar presença, negociação, transmissão e erro com dados do app.

#### Scenario: Convite após reinício

- **WHEN** O convite da 1.1 é aberto em outra máquina após reinício do dono
- **THEN** A 2.1 abre direto e passa para 2.2 ao receber presença de transmissão; o progresso vem de sinalização, DTLS e primeiro quadro. Na 2.3 o overlay some após 3 s sem mouse.

#### Scenario: Recuperação visível

- **WHEN** Uma recepção ativa perde a mídia temporariamente ou uma conexão inicial falha
- **THEN** A perda transitória mostra RECONECTANDO sobre o último quadro; falha inicial chega à 3.1 com código e ação TENTAR DE NOVO.

### Requirement: Configurações e áudio por app

A 3.3 SHALL salvar configurações automaticamente e exigir confirmação ao trocar o link. As telas 1.2 e 3.3 SHALL refletir os filtros de áudio da feature 4.1.

#### Scenario: Ajustes durante a transmissão

- **WHEN** O usuário edita configurações e exclui um app de chamada pela interface
- **THEN** A tela confirma o salvamento e o áudio segue a regra sem interromper a faixa Opus. Cancelar a troca do link preserva o convite.

### Requirement: Foco e som

As telas 2.4–2.6 SHALL permitir foco, webcam ampliada, volume por transmissor e exibir a qualidade real.

#### Scenario: Múltiplas fontes

- **WHEN** Há três transmissores e cinco espectadores nas condições de referência e o espectador muda o foco
- **THEN** O foco permanece em 1080p60 no ensaio e a troca leva menos de 1 s. É possível ampliar webcam, voltar à tela e ajustar o ganho por pessoa na 2.6.

### Requirement: Modo Leve

A 3.2 SHALL aparecer apenas quando as reduções de miniaturas forem insuficientes e o foco cair para 360p30, com a decodificação da camada baixa 360p30 confirmada na tela em foco.

#### Scenario: Sobrecarga em etapas

- **WHEN** Um PC fraco ultrapassa o orçamento somado de decodificação
- **THEN** As miniaturas degradam primeiro; apenas no último degrau aparece o cartão 3.2. O botão VOLTAR PARA 1080p60 suspende o automático até a próxima sessão.
