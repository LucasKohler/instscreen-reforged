# Notas de orquestração: etapa-6-redesign-ui
Sessão 4 | agy (gemini-4-neon, medium) | 2026-12-20 | ADE: Orca local / Run run_b51b0c7c5bd0 | branch: LucasKohler/etapa-6-redesign-ui
Próxima tarefa: Aguardar resolucao dos portoes gate_bae035ac9215 e gate_334679ab83b0 (e gate_47114d12c1f6 para 6.1); aplicar decisoes na Sessao 5.

## Decisões (com o porquê)
- Base 749d05e (PR #13); origin/dev tem PR #19 (audio 1.1+1.2), PRs #20/#21 abertos e UI 2.1 pendente. Change sem linha Trilha: integra na branch LucasKohler/etapa-6-redesign-ui com PR final para dev.
- Lote 3 concluiu 8/11 tarefas (1.1, 2.1, 3.1, 4.1, 5.1, 7.1, 8.1, 9.1) em 80bec10. Lote 4 executou revisao cruzada Codex R1 (20 achados), 4 workers Pi paralelos de correcao (30002e5 R1-C, 9d78a9c R1-A, 1b9fade R1-B, 76bf656 R1-D; 765 passed, 0 failed) e revisao Codex R2 (80bec10..76bf656).
- Revisao R2 deixou 15 achados (2 altos, 10 medios, 3 baixos): Area 1 (ctx_4abceca64fab) 8 achados (6 medios, 2 baixos); Area 2 (ctx_935c86e4433d) 7 achados (2 altos, 4 medios, 1 baixo). Conforme REVIEW.md (max 2 rodadas), abertos portoes DECISAO gate_bae035ac9215 e gate_334679ab83b0.
- Em share.rs:416 e :745, mantidos rotulos honestos (taxa do encoder e CAMERA PRONTA), pois nova telemetria RTC e readback GPU de previa de webcam estao fora do escopo do redesign UI.

## Preferências e correções do Lucas
- Retomada autorizada em 20/12/2026: agy orquestra, Pi DeepSeek V4.1 Flash max implementa, Codex revisa. Levar ao Lucas so decisoes bloqueantes.

## Tentativas rejeitadas (tarefa: motivo)
- 2.1 t1 (ctx_76d9b33bba4d): rota antes da top_bar e espera derivada de texto.
- 1.1 t1 (ctx_a0fb8f2fba4f): amostra sem janela nativa, glow baixo e README citando Archivo.
- 3.1 t1 (ctx_0a10d1a05bd5): HUD com bitrate solicitado, resolucao fixa, contagem com pendentes e dead code.
- 4.1 t1 (ctx_463a48ede0fc): 2o convite ignorado, falha terminal sem retry, overlay preso, Online como last live, latch 100%. Aceita em t2 (ctx_9737090bbe24).

## Pendências e dúvidas abertas
- gate_bae035ac9215 (DECISAO): Modo Leve com 2 camadas (High 1080p60 + Low 360p30) faz o foco cair a 360p30 no ultimo degrau enquanto cartao 3.2 anuncia 720p30. Decidir entre ajustar 3.2 para 360p30, voltar Low para 720p30 ou criar 3a camada.
- gate_334679ab83b0 (DECISAO): R2 deixou 1 alto real (stats.rs:2222/viewer.rs:4438 — webcam pausada mantem FPS antigo em producao) e 10 medios residuais (settings.rs:485/521/545, share.rs:1047, mod.rs:1406/1605, pipeline.rs:209, watch.rs:773, viewer.rs:3605/2232). Decidir se corrige tudo agora ou so o alto.
- gate_47114d12c1f6 (6.1): bloqueada aguardando integracao completa de audio-por-aplicativo (incluindo UI/controles da feature 4.1) na base.
- 4.2 [codex] e 9.2 [codex]: ensaios de ativacao/visuais em duas maquinas (Windows/Linux) e evidencias; apenas host Windows local disponivel no Orca.

## Workers em andamento (dispatch: tarefa)
