Orquestrador: Codex · Revisor: agy

# Proposal

## Why

Rotas diretas podem falhar em redes diferentes e brokers públicos podem sair do ar. Aproveitar mais caminhos diretos e mostrar o motivo da falha reduz tentativas às cegas.

## What Changes

- Priorizar IPv6, tentar porta mapeada via UPnP-IGD ou NAT-PMP/PCP e recorrer ao hole punch IPv4 via STUN.
- Acrescentar um broker público de reserva para sinalização e preservar a cifragem, a presença e a reconexão.
- Expor código ICE, tentativas, motivo e ação de retry. Medir taxa de conexão com pessoas em operadoras diferentes.

## Capabilities

### New Capabilities

- `conexao-direta-resiliente` — Priorizar IPv6, tentar porta mapeada via UPnP-IGD ou NAT-PMP/PCP e recorrer ao hole punch IPv4 via STUN.

### Modified Capabilities

Nenhuma.

## Impact

`rtc.rs`, `stun.rs`, `netcheck.rs`, `relay.rs`, `viewer.rs` e estado consumido pela tela 3.1.

## Fora de escopo

TURN, relay de mídia, servidor próprio, troca de protocolo de sinalização e layout final da 3.1.

## Dependências

Depende de `etapa-1-sala-fixa`. As Etapas 2–3 podem precedê-la na ordem planejada, sem serem dependências técnicas do trabalho de rede. Alimenta os diagnósticos finais do item 4 do redesign.

## Perguntas em aberto

- Qual broker público de reserva será usado e qual evento aciona sua participação?
- Que amostra, distribuição por operadora e prazo de tentativa serão usados na medição? A etapa pede taxa medida e não define meta percentual.
- Como a tela 3.1 com contador e retry manual convive com as novas tentativas automáticas indefinidas? Qual evento diferencia erro inicial de reconexão em andamento?

## Referências

[Plano de arquitetura](../../../docs/plano-arquitetura.html) (§§4, 6–7, 9–10) · [Plano de UI](../../../docs/plano-implementacao-ui.md) (§4, telas 2.2, 2.3 e 3.1).
