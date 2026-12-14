Orquestrador: Codex · Revisor: agy

# Proposal

## Why

A sala precisa reunir várias fontes independentes sem transformar nenhum participante em retransmissor. O foco conserva qualidade onde importa dentro dos limites de upload e decodificação.

## What Changes

- Manter presença por transmissor, admitir no máximo quatro e liberar a vaga quando alguém para. Tela, webcam ou ambas contam como uma vaga.
- Permitir webcam independente, em duas camadas, e somar tela e webcam na admissão de upload. Preservar Opus do PC associado à transmissão de tela e webcam sem microfone.
- Receber múltiplas faixas com foco, PiP e controles por faixa. Somar custos de decodificação e reduzir miniaturas antes da tela em foco.

## Capabilities

### New Capabilities

- `sala-multitransmissor` — Manter presença por transmissor, admitir no máximo quatro e liberar a vaga quando alguém para. Tela, webcam ou ambas contam como uma vaga.

### Modified Capabilities

Nenhuma.

## Impact

`session.rs`, `relay.rs`, `rtc.rs`, `pipeline.rs`, `webcam.rs`, `viewer.rs`, `playback.rs`, estatísticas e gêmeos. Referências de interação nas telas 1.2 e 2.3–2.6.

## Fora de escopo

Implementação da feature 4.1, superfícies Neon Arena e interface de recuperação manual do Modo Leve.

## Dependências

Depende de `etapa-2-mini-sfu` e do contrato de presença de `etapa-1-sala-fixa` por transitividade. O item 8 do redesign exige esta etapa e o item 9 exige as medições das Etapas 2–3. `audio-por-aplicativo` é um change independente.

## Decisões aprovadas

- A instância ativa do dono da sala concede até quatro vagas, com prazo e renovação. Quando ela não responde, novos pedidos aguardam, inclusive com divergência ou partição entre brokers.
- A medição de foco vai do clique ao primeiro quadro em alta. O ensaio separa a disponibilidade imediata de quadro-chave decodificável em alta da espera imposta pelo limitador. Durante a espera, a baixa continua visível.
- Ao focar uma webcam sem tela do mesmo transmissor, os áudios dos outros transmissores ficam mudos por padrão, com ativação manual disponível. O PiP automático só abre quando existe uma tela do mesmo transmissor.

## Referências

[Plano de arquitetura](../../../docs/plano-arquitetura.html) (§§2.1, 5.4–5.5, 9–11) · [Plano de UI](../../../docs/plano-implementacao-ui.md) (§§4, 6–7).
