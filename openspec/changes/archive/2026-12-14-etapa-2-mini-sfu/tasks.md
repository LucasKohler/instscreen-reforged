# Tasks

Cada grupo cabe em um lote de até cinco tarefas. As decisões em aberto ficam no [proposal.md](proposal.md#perguntas-em-aberto) e precisam ser resolvidas antes das tarefas que delas dependem.

Em cada tarefa que mexe em código, o critério de pronto inclui `just verify` e `just clippy-windows`, API pública igual nos gêmeos Windows/Linux e Linux sem GTK/libappindicator. `[worker]` indica o worker da tabela vigente. Os validadores de cenário seguem a [spec](specs/adaptacao-por-espectador/spec.md).

## 1. Duas camadas e controle por peer

- [x] 1.1 [worker] ALVOS — `encoder.rs`, `pipeline.rs`, `session.rs`, `media/` e gêmeos. Derivar 1080p60 e 720p30 da mesma captura e oferecer fallback em software de 720p30 quando faltar encoder de GPU. Verificar resoluções/fps e estado consumido pela tela 1.2. VALIDADOR — Cenários correspondentes do spec, `just verify` e `just clippy-windows`.
- [x] 1.2 [worker] ALVOS — `rtc.rs`, `signal.rs`, `session.rs` e `viewer.rs`. Ativar estimativa TWCC, pacer e NACK/RTX; selecionar a camada por peer e trocar no quadro-chave preservando dedupe e descarte por peer. Testar queda de banda isolada. VALIDADOR — Cenários correspondentes do spec, `just verify` e `just clippy-windows`.
- [x] 1.3 [worker] ALVOS — `rtc.rs`, `session.rs` e `stats.rs`. Aplicar orçamento de ~70% do upload e colocar novo peer em 720p30 quando só houver capacidade para a baixa. Testar que sessões existentes mantêm a camada. VALIDADOR — Cenários correspondentes do spec, `just verify` e `just clippy-windows`.
- [x] 1.4 [worker] Medir tempo de decode, pedir baixa acima do orçamento de 14 ms/quadro e recuperar com a folga acordada. Espaçar novas promoções por espectador após regressão rápida de decode. VALIDADOR — `just verify` e `just clippy-windows`, isolamento SCTP/DTLS, simulação de 30 min com pressão reincidente e bancada Windows com pressão induzida. Exceção de bancada Linux registrada na proposta.

## 2. Aceite de rede e hardware

- [x] 2.1 [codex] VALIDADOR — Bancada Windows com admissão, recusa, limitação de banda e retorno isolados, mais pressão de decode induzida em um espectador. Lucas aceitou a evidência com exceção para a bancada Linux, a máquina fraca física e o transmissor Windows sem encoder de GPU físico.
