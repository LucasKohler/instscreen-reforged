# Notas de orquestração: etapa-6-redesign-ui
Sessão 7 | agy (gemini-4-neon, medium) | 2026-12-20 | ADE: Orca local / Run run_b51b0c7c5bd0 | branch: LucasKohler/etapa-6-redesign-ui
Próxima tarefa: Aguardar resolucao do portao gate_6b312cd574fa (4 casos de borda de audio) e seguir no Lote 8 (sessao nova) para corrigir ou mergear PR #25 na dev via merge_seguro.

## Decisões (com o porquê)
- Base 749d05e (PR #13); audio-por-aplicativo (origin/dev 25a05526) integrado em dc1f7a3 junto com 6.1. Change sem linha Trilha: PR #25 aberto para dev.
- gate_bae035ac9215 e gate_334679ab83b0 resolvidos pelo Lucas: manter 2 camadas (1080p60 + 360p30) anunciando 360p30 no cartao 3.2/spec/design e corrigir achados R2.
- gate_b12afd928a35 resolvido: corrigir 1 alta + 5 medias R2; gate_6234fd85820d resolvido: mergear PR #25 na dev apos revisao e fazer ensaios manuais 4.2/9.2 depois.
- Lote 7 (8 resultados): corrigiu mod.rs match_monitor (9a8a1e6), stats/viewer (36c8274), audio/config (3abc390) e 5 bordas de audio em mod.rs/settings.rs (9612f4f). CI #50684167258 verde (894 testes ok).
- Conferencia Codex (ctx_43d09c2e8c2a sobre 3abc390..9612f4f) aprovou stats/viewer/config e apontou 4 casos de borda restantes em audio (1 alta mod.rs:310, 3 medias mod.rs:1973, settings.rs:747, mod.rs:2316) + 1 baixa (mod.rs:4268). Comentario postado no PR #25.

## Preferências e correções do Lucas
- Retomada autorizada em 20/12/2026: agy orquestra, Pi DeepSeek V4.1 Flash max implementa, Codex revisa. Levar ao Lucas so decisoes bloqueantes.

## Tentativas rejeitadas (tarefa: motivo)
- 2.1 t1 (ctx_76d9b33bba4d): rota antes da top_bar e espera derivada de texto.
- 1.1 t1 (ctx_a0fb8f2fba4f): amostra sem janela nativa, glow baixo e README citando Archivo.
- 3.1 t1 (ctx_0a10d1a05bd5): HUD com bitrate solicitado, resolucao fixa, contagem com pendentes e dead code.
- 4.1 t1 (ctx_463a48ede0fc): 2o convite ignorado, falha terminal sem retry, overlay preso, Online como last live, latch 100%. Aceita em t2 (ctx_9737090bbe24).

## Pendências e dúvidas abertas
- Portao DECISAO gate_6b312cd574fa aberto: decidir se corrige os 4 casos de borda restantes de audio (1 alta mod.rs:310 PID Smart Share, 3 medias mod.rs:1973, settings.rs:747, mod.rs:2316) no Lote 8 antes do merge ou aceita como pendencia e autoriza merge na dev.
- Ensaios manuais 4.2 e 9.2 ficam para depois do merge do PR #25 na dev (decisao do Lucas no gate_6234fd85820d).

## Workers em andamento (dispatch: tarefa)
