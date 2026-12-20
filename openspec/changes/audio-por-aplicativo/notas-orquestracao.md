# Notas de orquestração: audio-por-aplicativo
Sessão 2 | agy (gemini-4-neon, medium) | 2026-12-20 | ADE: MODO ORCA (run_c6485bf0fb6e) | branch: LucasKohler/audio-por-aplicativo
Próxima tarefa: PR #21 (1.3): CI + R2 Codex (88b505e..f26d600); PR #20 (1.4): aguardar/aplicar gate_46431078730d

## Decisões (com o porquê)
- Proposta aprovada (Trilha Completa, Orquestrador agy, Revisor Codex). Decisoes Lucas: (1) Win legado desliga captura com aviso 1.2; (2) Migracao 5 variantes; (3) Toggle unificado; (4) 1.2 resumo fixo + Ver apps recolhivel + aviso ambar aberto.
- Fatia 1.1+1.2 mergeada na dev via PR #19 (779258f3, CI dev verde). API publica comum nos twins 1.3/1.4: AudioCapture::{start, reconfigure, is_legacy_fallback}, processes, adopted, endpoints, active_audio_sessions() -> Vec<(String, f32)>. Linux mantem audio_apps().
- Fatia 1.4 (PipeWire, worktree audio-por-aplicativo-1-4) -> PR #20 (commit 6b0d497, CI verde): R1 (5 achados) corrigida; R2 (Codex ctx_fd0505b24faf) deixou 4 achados pontuais (1 alto WEBRTC/Client binary, 2 medios timeout cancel + medidor timer, 1 baixo cache ID). Portao DECISAO gate_46431078730d aberto e fabrica avisada.
- Fatia 1.3 (WASAPI, worktree audio-por-aplicativo-1-3) -> PR #21 (commit f26d600, CI em andamento): R1 (9 achados: 2 altos + 6 medios + 1 baixo coberto na 1.4) corrigida em 2 lotes (ctx_85525ffc7f60 + ctx_781d210a7251), validador local ok (728 passed). Falta CI verde + R2 Codex (intervalo 88b505e..f26d600).

## Preferências e correções do Lucas

## Tentativas rejeitadas (tarefa: motivo)
- 1.2 tentativa 1: default_call_apps, parse duplo, discord:false.

## Pendências e dúvidas abertas
- PR #21 (1.3): conferir CI do commit f26d600 e lancar revisao Codex R2 (88b505e..f26d600) no worktree audio-por-aplicativo-1-3; depois merge_seguro na dev.
- PR #20 (1.4): conferir gate_46431078730d (DECISAO R2) em gate-list; aplicar decisao do Lucas (corrigir 4 achados no worker ctx_fe30a33afa83 + CI + merge_seguro ou mergear).
- Apos 1.3 e 1.4 na dev (CI dev verde): marcar [x] em tasks.md, limpar worktrees filhos e lancar 2.1 (UI 3.3 e 1.2).

## Workers em andamento (dispatch: tarefa)
