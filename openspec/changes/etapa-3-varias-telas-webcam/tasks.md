# Tasks

Cada grupo cabe em um lote de até cinco tarefas. As políticas de admissão, medição de foco e áudio/PiP estão no [proposal.md](proposal.md#decisões-aprovadas).

Em cada tarefa que mexe em código, o critério de pronto inclui `just verify` e `just clippy-windows`, API pública igual nos gêmeos Windows/Linux e Linux sem GTK/libappindicator. `[worker]` indica o worker da tabela vigente. Os validadores de cenário seguem a [spec](specs/sala-multitransmissor/spec.md).

## 1. Presença e admissão

- [x] 1.1 [worker] ALVOS — Testes perto de `relay.rs` e `session.rs`. Cobrir quatro vagas, quinta recusa, liberação e dois pedidos simultâneos em presença divergente conforme a política da proposta; reproduzir a falta de arbitragem antes da implementação. VALIDADOR — Cenários correspondentes do spec, `just verify` e `just clippy-windows`.
- [ ] 1.2 [worker] ALVOS — `relay.rs`, `session.rs` e `app/share.rs`. Implementar presença e admissão por transmissor. Verificar 1.1 com asserções preservadas e comunicar sala cheia ao chamador da UI. VALIDADOR — Cenários correspondentes do spec, `just verify` e `just clippy-windows`.

## 2. Faixas de mídia e viewer

- [x] 2.1 [worker] ALVOS — `webcam.rs`, `media/webcam.rs`, `pipeline.rs`, `encoder.rs`, `rtc.rs`, `session.rs` e gêmeos. Negociar webcam independente, oferecer modo alto e 360p30, fallback de webcam só na baixa e contabilizar upload de ambas as fontes. Testar tela, webcam isolada e fontes juntas sem entrada de microfone. VALIDADOR — Cenários correspondentes do spec, `just verify` e `just clippy-windows`.
- [ ] 2.2 [worker] ALVOS — `viewer.rs`, `rtc.rs`, `playback.rs`, `stats.rs` e `app/watch.rs`. Receber faixas por transmissor, trocar foco/camada, expor PiP e ganho de Opus por origem. Testar quadro-chave na troca, áudio em foco e orçamento de decode somado degradando primeiro miniaturas. VALIDADOR — Cenários correspondentes do spec, `just verify` e `just clippy-windows`.
- [ ] 2.3 [codex] ALVOS — Windows/Linux, AMD, NVIDIA, Intel e PC fraco. Rodar cenário de três telas, duas webcams, cinco espectadores, foco 1080p60 e medição da troca nos dois cenários de quadro-chave, com meta <1 s quando o quadro-chave em alta está disponível. Registrar limite de sessões, fallback e ordem de degradação. VALIDADOR — Cenários de integração do spec e evidências dos resultados.

Próximo passo: sessão nova de Codex neste worktree, pedindo: aplicar etapa-3-varias-telas-webcam.
