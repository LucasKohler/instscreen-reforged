# Notas de orquestração: etapa-6-redesign-ui
Sessão 7 | agy (gemini-4-neon, medium) | 2026-12-20 | ADE: Orca local / Run run_b51b0c7c5bd0 | branch: LucasKohler/etapa-6-redesign-ui
Próxima tarefa: Corrigir os 4 casos de borda de audio (worker Pi), validar CI, fechar revisao Codex, comentar PR #25, mergear na dev via merge_seguro e conferir CI da dev.

## Decisões (com o porquê)
- Base 749d05e (PR #13); audio-por-aplicativo (origin/dev 25a05526) integrado em dc1f7a3 junto com 6.1. Change sem linha Trilha: PR #25 aberto para dev.
- gate_bae035ac9215, gate_334679ab83b0, gate_b12afd928a35 e gate_6234fd85820d resolvidos pelo Lucas: corrigir achados R2, mergear PR #25 na dev apos revisao e fazer ensaios manuais 4.2/9.2 depois.
- Lote 7 (8 resultados): corrigiu mod.rs match_monitor (9a8a1e6), stats/viewer (36c8274), audio/config (3abc390) e 5 bordas de audio (9612f4f). CI #50684167258 verde (894 testes ok).
- Conferencia Codex (ctx_43d09c2e8c2a sobre 3abc390..9612f4f) apontou 4 bordas em audio (1 alta mod.rs:310, 3 medias mod.rs:1973, settings.rs:747, mod.rs:2316) + 1 baixa (mod.rs:4268). Comentado no PR #25.
- Modo autonomo (ate 21/12 11:37): gate_6b312cd574fa resolvido para corrigir os 4 casos de borda no Lote 8 antes do merge (alternativa descartada: aceitar como pendencia; reversivel via git revert).

## Preferências e correções do Lucas
- Retomada autorizada em 20/12/2026: agy orquestra, Pi DeepSeek V4.1 Flash max implementa, Codex revisa. Modo autonomo ativo ate 21/12 11:37.

## Tentativas rejeitadas (tarefa: motivo)
- 2.1 t1 (ctx_76d9b33bba4d): rota antes da top_bar e espera derivada de texto.
- 1.1 t1 (ctx_a0fb8f2fba4f): amostra sem janela nativa, glow baixo e README citando Archivo.
- 3.1 t1 (ctx_0a10d1a05bd5): HUD com bitrate solicitado, resolucao fixa, contagem com pendentes e dead code.
- 4.1 t1 (ctx_463a48ede0fc): 2o convite ignorado, falha terminal sem retry, overlay preso, Online como last live, latch 100%. Aceita em t2 (ctx_9737090bbe24).

## Pendências e dúvidas abertas
- Lote 8: delegar ao worker Pi a correcao dos 4 casos de borda de audio (mod.rs:310 re-resolver executavel Smart Share ao religar no Windows; mod.rs:1973 voltar de Include vazio para Exclude/Restaurar padrao restaura audio ligado; settings.rs:747 botao Ligar/1.2 respeita audio_include_pending_selection; mod.rs:2316 perfil legado Apps([]) inicia como Off) + teste real de sessao ao vivo (mod.rs:4268).
- Apos correcao e CI verde, rodar conferencia Codex sobre o diff novo, postar comentario Revisao: codex ... no PR #25, mergear na dev via merge_seguro e conferir CI da dev com conferir_dev.
- Ensaios manuais 4.2 e 9.2 ficam para depois do merge do PR #25 na dev (gate_6234fd85820d).

## Workers em andamento (dispatch: tarefa)
