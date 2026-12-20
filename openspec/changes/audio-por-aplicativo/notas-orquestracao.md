# Notas de orquestração: audio-por-aplicativo
Sessão 3 | agy (gemini-4-neon, medium) | 2026-12-20 | ADE: MODO ORCA (run_c6485bf0fb6e) | branch: LucasKohler/audio-por-aplicativo
Próxima tarefa: Aguardar decisoes do Lucas nos portoes gate_46431078730d (PR #20) e gate_28547b9df0a5 (PR #21)

## Decisões (com o porquê)
- Proposta aprovada (Trilha Completa, Orquestrador agy, Revisor Codex). Decisoes Lucas: (1) Win legado desliga captura com aviso 1.2; (2) Migracao 5 variantes; (3) Toggle unificado; (4) 1.2 resumo fixo + Ver apps recolhivel + aviso ambar aberto.
- Fatia 1.1+1.2 mergeada na dev via PR #19 (779258f3, CI dev verde). API publica comum nos twins 1.3/1.4: AudioCapture::{start, reconfigure, is_legacy_fallback}, processes, adopted, endpoints, active_audio_sessions() -> Vec<(String, f32)>. Linux mantem audio_apps().
- Fatia 1.4 (PipeWire, worktree audio-por-aplicativo-1-4) -> PR #20 (commit 6b0d497, CI verde): R1 (5 achados) corrigida; R2 (Codex ctx_fd0505b24faf) deixou 4 achados pontuais (1 alto WEBRTC/Client binary, 2 medios timeout cancel + medidor timer, 1 baixo cache ID). Portao DECISAO gate_46431078730d aberto.
- Fatia 1.3 (WASAPI, worktree audio-por-aplicativo-1-3) -> PR #21 (commit f26d600, CI verde): R1 (9 achados) corrigida em 2 lotes; R2 (Codex ctx_4f398c8ed442, 88b505e..f26d600) deixou 7 achados (2 altos: reconfigure atomico + snapshot processos; 4 medios: callback PID, erro saida secundaria, RTP salto duplo, active_audio_sessions multi-saida; 1 baixo: teste fallback). Portao DECISAO gate_28547b9df0a5 aberto.

## Preferências e correções do Lucas

## Tentativas rejeitadas (tarefa: motivo)
- 1.2 tentativa 1: default_call_apps, parse duplo, discord:false.

## Pendências e dúvidas abertas
- PR #21 (1.3): aguardar decisao do Lucas no gate_28547b9df0a5 (corrigir 7 achados em 2 lotes + CI + merge_seguro ou mergear).
- PR #20 (1.4): aguardar decisao do Lucas no gate_46431078730d (corrigir 4 achados + CI + merge_seguro ou mergear).
- Apos 1.3 e 1.4 na dev (CI dev verde): marcar [x] em tasks.md, limpar worktrees filhos e lancar 2.1 (UI 3.3 e 1.2).

## Workers em andamento (dispatch: tarefa)
