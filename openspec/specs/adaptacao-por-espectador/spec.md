# adaptacao-por-espectador Specification

## Purpose

Adaptar a entrega de vídeo e manter a qualidade de quem tem banda e capacidade de decodificação.

## Requirements

### Requirement: Camada por espectador

O transmissor SHALL produzir 1080p60 e 720p30 por hardware e selecionar uma camada por espectador com TWCC/BWE, pacer e fila por peer.

#### Scenario: Um espectador limitado

- **WHEN** A banda de um entre vários espectadores cai de forma sustentada
- **THEN** Aquele espectador desce para 720p30 no quadro-chave e os demais continuam em 1080p60; pedidos seguem o limite por camada.

### Requirement: Admissão de upload

A seleção SHALL considerar cerca de 70% do upload medido e preservar a camada dos espectadores já admitidos quando houver orçamento para a baixa.

#### Scenario: Alta esgotada

- **WHEN** Chega um espectador e o restante do orçamento suporta 720p30 mas não 1080p60
- **THEN** O novo inicia na baixa e os espectadores na alta permanecem nela.

### Requirement: Hardware insuficiente

O app SHALL permitir receber e transmitir no perfil 720p30 quando o hardware inviabiliza o perfil alto por decodificação lenta ou falta de encoder de GPU, respectivamente.

#### Scenario: Decodificador sob carga

- **WHEN** A amostra de `WatchStats` excede o orçamento aproximado de 14 ms por quadro
- **THEN** Só o espectador sobrecarregado muda para 720p30 sem travamento e pode voltar com folga sustentada.

#### Scenario: Sobrecarga de decode reincidente após promoção

- **WHEN** O espectador volta a sofrer pressão de decode logo após receber a camada alta em uma tentativa de recuperação
- **THEN** As novas tentativas daquele espectador ficam progressivamente mais espaçadas até um limite, mantendo a recuperação possível quando a folga de decode e de banda e o orçamento de upload permitirem.

#### Scenario: Encoder de GPU indisponível

- **WHEN** O transmissor seleciona uma tela em uma máquina sem encoder de hardware
- **THEN** O encoder em software oferece até 720p30 e a seleção de fonte recebe o estado de aviso.
