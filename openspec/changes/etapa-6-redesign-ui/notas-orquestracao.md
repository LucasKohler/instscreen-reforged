# Notas de orquestração: etapa-6-redesign-ui
Sessão 4 | agy (gemini-4-neon, medium) | 2026-12-20 | ADE: Orca local / Run run_b51b0c7c5bd0 | branch: LucasKohler/etapa-6-redesign-ui
Próxima tarefa: Trazer origin/dev (25a05526) para a branch e delegar 6.1 [worker] (audio por aplicativo nas telas 3.3 e 1.2).

## Decisões (com o porquê)
- Base 749d05e (PR #13); audio-por-aplicativo integrado na origin/dev em 25a05526 (PRs #19-#23, CI verde). Change sem linha Trilha: integra na branch LucasKohler/etapa-6-redesign-ui com PR final para dev.
- Lote 3 concluiu 8/11 tarefas em 80bec10. Lote 4 executou revisao Codex R1 (20 achados), 4 workers Pi de correcao (30002e5, 9d78a9c, 1b9fade, 76bf656; 765 passed) e revisao Codex R2 (80bec10..76bf656).
- Revisao R2 deixou 15 achados (2 altos, 10 medios, 3 baixos): abertos portoes DECISAO gate_bae035ac9215 e gate_334679ab83b0.
- gate_47114d12c1f6 (6.1) resolvido: Lucas/Fabrica liberaram 6.1 apos integracao completa de audio-por-aplicativo na dev (25a05526). Na Sessao 5, atualizar a branch com origin/dev (merge) e delegar 6.1 ao worker Pi.

## Preferências e correções do Lucas
- Retomada autorizada em 20/12/2026: agy orquestra, Pi DeepSeek V4.1 Flash max implementa, Codex revisa. Levar ao Lucas so decisoes bloqueantes.

## Tentativas rejeitadas (tarefa: motivo)
- 2.1 t1 (ctx_76d9b33bba4d): rota antes da top_bar e espera derivada de texto.
- 1.1 t1 (ctx_a0fb8f2fba4f): amostra sem janela nativa, glow baixo e README citando Archivo.
- 3.1 t1 (ctx_0a10d1a05bd5): HUD com bitrate solicitado, resolucao fixa, contagem com pendentes e dead code.
- 4.1 t1 (ctx_463a48ede0fc): 2o convite ignorado, falha terminal sem retry, overlay preso, Online como last live, latch 100%. Aceita em t2 (ctx_9737090bbe24).

## Pendências e dúvidas abertas
- 6.1 [worker] LIBERADA: trazer origin/dev (25a05526, audio-por-aplicativo) para LucasKohler/etapa-6-redesign-ui e implementar integracao do layout Neon Arena sobre os controles da feature 4.1 em src/app/settings.rs e src/app/share.rs.
- gate_bae035ac9215 (DECISAO): Modo Leve com 2 camadas (High 1080p60 + Low 360p30) faz o foco cair a 360p30 no ultimo degrau enquanto cartao 3.2 anuncia 720p30.
- gate_334679ab83b0 (DECISAO): R2 deixou 1 alto real (stats.rs:2222/viewer.rs:4438 — webcam pausada mantem FPS antigo em producao) e 10 medios residuais.
- 4.2 [codex] e 9.2 [codex]: ensaios de ativacao/visuais em duas maquinas (Windows/Linux) e evidencias; apenas host Windows local disponivel no Orca.

## Workers em andamento (dispatch: tarefa)
