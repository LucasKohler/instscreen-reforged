# Notas de orquestração: etapa-6-redesign-ui
Sessão 7 | agy (gemini-4-neon, medium) | 2026-12-20 | ADE: Orca local / Run run_b51b0c7c5bd0 | branch: LucasKohler/etapa-6-redesign-ui
Próxima tarefa: Aguardar resolucao dos portoes gate_b12afd928a35 (achados R2) e gate_6234fd85820d (ensaios manuais 4.2/9.2) pelo Lucas.

## Decisões (com o porquê)
- Base 749d05e (PR #13); audio-por-aplicativo (origin/dev 25a05526) integrado em dc1f7a3 junto com 6.1. Change sem linha Trilha: PR #25 aberto para dev.
- gate_bae035ac9215 e gate_334679ab83b0 resolvidos pelo Lucas: manter 2 camadas (1080p60 + 360p30) anunciando 360p30 no cartao 3.2/spec/design e corrigir achados R2.
- Lote 6 abriu PR #25, corrigiu clippy e 3 testes Linux (84f4abc, 85be427, 9b9abc1), rodou Codex R1 sobre 76bf656..9b9abc1 e integrou 10 correcoes (da77acf, 51e0e68).
- Lote 7 corrigiu mod.rs (source_returned_by_portal via match_monitor) em 9a8a1e6 (Pi ctx_cb069cfa8e3c), CI #50676622274 verde, rodou Codex R2 (ctx_c70134a80a99) sobre 9b9abc1..9a8a1e6 (1 alta, 5 medias, 1 baixa) e comentou revisao no PR #25.
- Achado baixo share.rs:3900 justificado: container CI Linux nao tem daemon PipeWire (AudioCapture::reconfigure ja tem cobertura unitaria em pwmatch/pw).

## Preferências e correções do Lucas
- Retomada autorizada em 20/12/2026: agy orquestra, Pi DeepSeek V4.1 Flash max implementa, Codex revisa. Levar ao Lucas so decisoes bloqueantes.

## Tentativas rejeitadas (tarefa: motivo)
- 2.1 t1 (ctx_76d9b33bba4d): rota antes da top_bar e espera derivada de texto.
- 1.1 t1 (ctx_a0fb8f2fba4f): amostra sem janela nativa, glow baixo e README citando Archivo.
- 3.1 t1 (ctx_0a10d1a05bd5): HUD com bitrate solicitado, resolucao fixa, contagem com pendentes e dead code.
- 4.1 t1 (ctx_463a48ede0fc): 2o convite ignorado, falha terminal sem retry, overlay preso, Online como last live, latch 100%. Aceita em t2 (ctx_9737090bbe24).

## Pendências e dúvidas abertas
- Portao DECISAO gate_b12afd928a35 aberto: decidir sobre os 7 achados da revisao Codex R2 (1 alta mod.rs:412 Smart Share ignora Audio do PC Off; 5 medias stats.rs:2168, viewer.rs:2078, mod.rs:399, mod.rs:401, mod.rs:289; 1 baixa watch.rs:3181).
- Portao DECISAO gate_6234fd85820d aberto: decidir sobre os ensaios manuais 4.2 (docs/evidencias-etapa-6-ativacao.md) e 9.2 (docs/evidencias-etapa-6-redesign-ui.md) antes ou depois do merge do PR #25 na dev.

## Workers em andamento (dispatch: tarefa)
