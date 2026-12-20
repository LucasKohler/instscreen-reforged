# Notas de orquestração: etapa-6-redesign-ui
Sessão 5 | agy (gemini-4-neon, medium) | 2026-12-20 | ADE: Orca local / Run run_b51b0c7c5bd0 | branch: LucasKohler/etapa-6-redesign-ui
Próxima tarefa: Rodar revisao cruzada Codex sobre 76bf656..HEAD (6.1 + correcoes R2), abrir/atualizar PR para dev com CI Windows+Linux e tratar portao para 4.2 e 9.2.

## Decisões (com o porquê)
- Base 749d05e (PR #13); audio-por-aplicativo (origin/dev 25a05526) integrado em dc1f7a3 junto com 6.1. Change sem linha Trilha: integra na branch com PR final para dev.
- gate_bae035ac9215 e gate_334679ab83b0 resolvidos pelo Lucas: manter 2 camadas (1080p60 + 360p30) anunciando 360p30 no cartao 3.2/spec/design e corrigir 1 alta + 10 medias da R2.
- Lote 5 concluiu todas as 9 tarefas [worker] (6.1 em dc1f7a3; [x] em tasks.md) e todas as correcoes R2 aprovadas (R2-watch-stats em 1861cee; R2-settings-share-mod em a46b217). Suíte integrada verde na branch: 870 passed, 0 failed, 4 ignored (flake intermitente preexistente em relay::tests::recovered_primary_then_claim_rotation_keeps_reserve_inactive passou limpo na reexecucao).

## Preferências e correções do Lucas
- Retomada autorizada em 20/12/2026: agy orquestra, Pi DeepSeek V4.1 Flash max implementa, Codex revisa. Levar ao Lucas so decisoes bloqueantes.

## Tentativas rejeitadas (tarefa: motivo)
- 2.1 t1 (ctx_76d9b33bba4d): rota antes da top_bar e espera derivada de texto.
- 1.1 t1 (ctx_a0fb8f2fba4f): amostra sem janela nativa, glow baixo e README citando Archivo.
- 3.1 t1 (ctx_0a10d1a05bd5): HUD com bitrate solicitado, resolucao fixa, contagem com pendentes e dead code.
- 4.1 t1 (ctx_463a48ede0fc): 2o convite ignorado, falha terminal sem retry, overlay preso, Online como last live, latch 100%. Aceita em t2 (ctx_9737090bbe24).

## Pendências e dúvidas abertas
- Revisao cruzada Codex sobre o novo delta (76bf656..HEAD: 6.1 + R2 Area 1 + R2 Area 2 + ajuste 360p30) e PR para dev com CI Windows+Linux (inclui testes Linux-only adicionados).
- 4.2 [codex] e 9.2 [codex]: ensaios manuais de ativacao/visuais em duas maquinas (Windows/Linux) e evidencias; apenas host Windows local disponivel no Orca — abrir portao DECISAO apos revisao/CI verde se ainda depender de execucao manual do Lucas.

## Workers em andamento (dispatch: tarefa)
