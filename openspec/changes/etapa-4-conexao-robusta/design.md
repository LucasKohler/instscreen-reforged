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

- Reserva (aprovada em 15/12/2026): `wss://broker.connectmq.com:8084/mqtt`, só com presença e sinalização cifradas. Entra quando os três primários falham ou após 5 s sem resposta autenticada. Vale para a lista padrão; lista de brokers editada pelo usuário fica como está.
- Nova tentativa (aprovada em 15/12/2026): falha ICE depois de SDP válido e antes do primeiro quadro é falha inicial; depois do primeiro quadro é reconexão. Espera de 2/4/8/16/30 s e depois a cada 30 s. A ação manual adianta a próxima tentativa, sem paralelismo. Sem transmissor, o app continua em espera, sem erro.
- Medição (aprovada em 15/12/2026, executada depois do código): fixa × fixa de operadoras distintas, fixa × hotspot de terceira operadora e duplo CGNAT sem IPv6 se viável. 5 sessões por sentido, até 60 s para o primeiro quadro e 30 s de vídeo estável.

## Risks / Trade-offs

- CGNAT dos dois lados pode impedir toda rota direta → exercitar a falha e informar motivo e retry.
- Brokers públicos não têm garantia de disponibilidade → medir recuperação parcial e sinalizar ausência total.

## Paralelismo

- **Juntas na onda 1:** 1.1 (rotas), 1.2 (broker), 1.3 (módulo puro) e 1.5 (roteiro). Nenhuma divide arquivo com outra.
- **Arquivo disputado:** a antiga 1.3 mexia em `rtc.rs`, `netcheck.rs` e `viewer.rs`, os mesmos da 1.1. A lógica foi para o módulo novo `src/conexao.rs`, e só a ligação (1.4) espera a 1.1.
- **Sequencial mesmo:** 1.4, porque usa o resultado da 1.1 e da 1.3, e 1.6, que depende de pessoas e redes reais.
