# Spec Delta

## Purpose

Transmitir e assistir a vários participantes em uma sala com foco e uso de recursos controlado.

## ADDED Requirements

### Requirement: Quatro transmissores

A sala SHALL admitir até quatro participantes transmitindo, com uma vaga por participante, e expor o motivo quando estiver cheia.

#### Scenario: Quinta pessoa aguarda

- **WHEN** Há quatro transmissores e um quinto tenta começar
- **THEN** A tentativa é recusada, a 1.2 informa que a sala está cheia e a ação volta a ficar disponível após a saída de um transmissor.

#### Scenario: Disputa pela última vaga

- **WHEN** Duas pessoas tentam iniciar juntas com três vagas ocupadas
- **THEN** No máximo uma tentativa é admitida para a quarta vaga.

### Requirement: Webcam separada

Cada transmissor SHALL enviar diretamente suas próprias faixas, com tela, webcam ou as duas. A webcam SHALL ser uma faixa independente e sem áudio, com alta no melhor modo até 1080p e baixa 360p30.

#### Scenario: Tela e webcam com limite de encoder

- **WHEN** A GPU não suporta as quatro sessões necessárias para as duas fontes em duas camadas
- **THEN** A webcam segue disponível na camada baixa; a admissão usa a soma do upload de tela e webcam.

### Requirement: Foco e áudio

O viewer SHALL pedir qualidade alta para a fonte em foco, manter as demais telas na baixa e as webcams não ampliadas em 360p30. O volume SHALL ser ajustável por transmissor e o áudio da tela em foco toca por padrão.

#### Scenario: Ensaio com cinco espectadores

- **WHEN** Três participantes transmitem tela, dois deles também webcam, e cinco assistem nas condições de referência
- **THEN** A tela em foco mantém 1080p60 sem engasgo e a troca de foco leva menos de 1 s, respeitando o limite de IDR por camada.

#### Scenario: Ampliar webcam

- **WHEN** O espectador foca a webcam de quem também compartilha tela
- **THEN** A webcam pede a camada alta e a tela do mesmo transmissor fica em PiP, com retorno ao foco de tela.

### Requirement: Carga somada

O viewer SHALL somar o custo de decodificação das faixas e reduzir as miniaturas antes da tela em foco.

#### Scenario: PC fraco

- **WHEN** A carga somada ultrapassa o orçamento de decodificação
- **THEN** As miniaturas perdem frames ou pausam primeiro e a tela em foco só desce para 720p30 como último recurso.
