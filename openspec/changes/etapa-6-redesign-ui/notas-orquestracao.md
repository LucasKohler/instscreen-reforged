# Notas de orquestração: etapa-6-redesign-ui
Sessão 6 | agy (gemini-4-neon, medium) | 2026-12-20 | ADE: Orca local / Run run_b51b0c7c5bd0 | branch: LucasKohler/etapa-6-redesign-ui
Próxima tarefa: Corrigir medio restante mod.rs:2084 (worker Pi), validar CI, rodar 2a rodada Codex sobre 9b9abc1..HEAD, comentar revisao no PR #25 e abrir portao DECISAO para 4.2 e 9.2.

## Decisões (com o porquê)
- Base 749d05e (PR #13); audio-por-aplicativo (origin/dev 25a05526) integrado em dc1f7a3 junto com 6.1. Change sem linha Trilha: PR #25 aberto para dev.
- gate_bae035ac9215 e gate_334679ab83b0 resolvidos pelo Lucas: manter 2 camadas (1080p60 + 360p30) anunciando 360p30 no cartao 3.2/spec/design e corrigir achados R2.
- Lote 6 abriu PR #25 para dev, corrigiu clippy e 3 testes Linux (84f4abc, 85be427, 9b9abc1), rodou revisao cruzada Codex R1 sobre 76bf656..9b9abc1 (Area 1 ctx_bb1f621695da: 7 achados; Area 2 ctx_3eadd7c95c4f: 5 achados) e integrou 10 correcoes em paralelo (Area 2 da77acf; Area 1 51e0e68). CI #50675103595 verde (escopo, Windows test, Linux Format+Clippy+Test+GTK guard, validar).
- Achado baixo share.rs:3900 justificado: container CI Linux nao tem daemon PipeWire (AudioCapture::reconfigure ja tem cobertura unitaria em pwmatch/pw).

## Preferências e correções do Lucas
- Retomada autorizada em 20/12/2026: agy orquestra, Pi DeepSeek V4.1 Flash max implementa, Codex revisa. Levar ao Lucas so decisoes bloqueantes.

## Tentativas rejeitadas (tarefa: motivo)
- 2.1 t1 (ctx_76d9b33bba4d): rota antes da top_bar e espera derivada de texto.
- 1.1 t1 (ctx_a0fb8f2fba4f): amostra sem janela nativa, glow baixo e README citando Archivo.
- 3.1 t1 (ctx_0a10d1a05bd5): HUD com bitrate solicitado, resolucao fixa, contagem com pendentes e dead code.
- 4.1 t1 (ctx_463a48ede0fc): 2o convite ignorado, falha terminal sem retry, overlay preso, Online como last live, latch 100%. Aceita em t2 (ctx_9737090bbe24).

## Pendências e dúvidas abertas
- PR #25 (HEAD 51e0e68, CI #50675103595 verde): falta corrigir o 1 achado medio restante da Area 1 (src/app/mod.rs:2084 - identificacao de monitor Linux sem restore_token deve usar stream.position via match_monitor em capture.rs:457).
- Rodar 2a e ultima rodada Codex sobre 9b9abc1..HEAD (Area 1 + Area 2) apos corrigir mod.rs:2084 e validar CI, e postar comentario padrao Revisao: codex ... no PR #25.
- 4.2 [codex] e 9.2 [codex]: ensaios manuais em duas maquinas (Windows/Linux) e evidencias; abrir portao DECISAO apos revisao R2 verde (e avisar fabrica) para decidir execucao manual pelo Lucas ou merge na dev.

## Workers em andamento (dispatch: tarefa)
