# Notas de orquestração: etapa-6-redesign-ui
Sessão 8 | agy (gemini-4-neon, medium) | 2026-12-21 | ADE: Orca local / Run run_b51b0c7c5bd0 | branch: LucasKohler/etapa-6-redesign-ui
Próxima tarefa: Commitar registros (proposal.md, tasks.md, notas, log), validar CI, mergear PR #25 na dev via merge_seguro e conferir CI da dev.

## Decisões (com o porquê)
- Base 749d05e (PR #13); audio-por-aplicativo (origin/dev 25a05526) integrado em dc1f7a3 junto com 6.1. PR #25 aberto para dev.
- gate_bae035ac9215, gate_334679ab83b0, gate_b12afd928a35 e gate_6234fd85820d resolvidos pelo Lucas: corrigir achados R2, mergear PR #25 na dev apos revisao e fazer ensaios manuais 4.2/9.2 depois.
- Lote 8 concluido no codigo: f7eccc6 (Pi ctx_372bd488c6a8, 4 bordas), 5ad1a92 (Pi ctx_4cebc24f2b96, 2 medios), 06a5405 (correcao pequena Apps([]) em restoring_from_off). CI #50722764622 verde (904 testes ok). Conferencia Codex final ctx_e5b192c8e8b1: 0 alta, 0 media, 0 baixa.
- gate_25fc44225689 resolvido pelo Lucas ("Corrigir os registros e mergear pelo caminho normal"): adicionada linha Trilha: Completa no proposal.md e movidos ensaios manuais 4.2/9.2 para secao pos-merge no tasks.md.

## Preferências e correções do Lucas
- Retomada autorizada em 20/12/2026: agy orquestra, Pi DeepSeek V4.1 Flash max implementa, Codex revisa.

## Tentativas rejeitadas (tarefa: motivo)
- 2.1 t1 (ctx_76d9b33bba4d): rota antes da top_bar e espera derivada de texto.
- 1.1 t1 (ctx_a0fb8f2fba4f): amostra sem janela nativa, glow baixo e README citando Archivo.
- 3.1 t1 (ctx_0a10d1a05bd5): HUD com bitrate solicitado, resolucao fixa, contagem com pendentes e dead code.
- 4.1 t1 (ctx_463a48ede0fc): 2o convite ignorado, falha terminal sem retry, overlay preso, Online como last live, latch 100%. Aceita em t2 (ctx_9737090bbe24).

## Pendências e dúvidas abertas
- Aguardar CI do commit de registros no PR #25, executar merge_seguro na dev e conferir CI da dev com conferir_dev.
- Ensaios manuais 4.2 e 9.2 ficam para depois do merge do PR #25 na dev (gate_6234fd85820d).

## Workers em andamento (dispatch: tarefa)
