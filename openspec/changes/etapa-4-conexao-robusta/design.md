# Design

## Context

`rtc.rs` reúne candidatos, usa STUN e fornece rótulos de rota. `relay.rs` contém a lista de três brokers públicos. `viewer.rs` e `netcheck.rs` alimentam os estados de conexão.

## Goals / Non-Goals

**Goals**

Aumentar a chance de conexão direta e tornar as falhas de sinalização e ICE acionáveis.

**Non-Goals**

TURN, relay de mídia, servidor próprio, troca de protocolo de sinalização e layout final da 3.1.

## Decisions

- Acrescentar mapeamento de porta com UPnP-IGD e NAT-PMP/PCP conforme as opções `igd-next` e `crab_nat` citadas no plano, com compatibilidade confirmada no apply. Integrar o resultado como candidato ICE com a ordem IPv6, mapeamento, STUN e encerrar o ciclo de vida do mapeamento ao sair.
- Adicionar a reserva ao relay MQTT existente preservando sinalização cifrada e deduplicação. O broker participa da descoberta e do SDP; o caminho de mídia segue no ICE direto.
- Fornecer diagnóstico utilizável na 3.1 a partir de eventos reais do ICE. As métricas distinguem rota, operadora e falha, preservando o segredo do convite.

## Risks / Trade-offs

- CGNAT dos dois lados pode impedir toda rota direta → exercitar a falha e informar motivo e retry.
- Brokers públicos não têm garantia de disponibilidade → medir recuperação parcial e sinalizar ausência total.

Condições que alteram o comportamento estão em [Perguntas em aberto](proposal.md#perguntas-em-aberto).
