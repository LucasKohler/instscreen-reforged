# Notas de orquestração: audio-por-aplicativo
Sessão 3 | agy (gemini-4-neon, medium) | 2026-12-20 | ADE: MODO ORCA (run_c6485bf0fb6e) | branch: LucasKohler/audio-por-aplicativo
Próxima tarefa: 2.1 [worker] — UI 3.3 e 1.2 (src/app/settings.rs, src/app/share.rs) a partir de origin/dev

## Decisões (com o porquê)
- Proposta aprovada (Trilha Completa, Orquestrador agy, Revisor Codex). Decisoes Lucas: (1) Win legado desliga captura com aviso 1.2; (2) Migracao 5 variantes; (3) Toggle unificado; (4) 1.2 resumo fixo + Ver apps recolhivel + aviso ambar aberto.
- Fatia 1.1+1.2 mergeada na dev via PR #19 (779258f3, CI dev verde). API publica comum nos twins 1.3/1.4: AudioCapture::{start, reconfigure, is_legacy_fallback}, processes, adopted, endpoints, active_audio_sessions() -> Vec<(String, f32)>. Linux mantem audio_apps().
- Fatia 1.4 (PipeWire) mergeada na dev via PR #20 (d3ef0e45, CI dev verde, conferir_dev ok). Marcada [x] em tasks.md e worktree filho audio-por-aplicativo-1-4 removido.
- Fatia 1.3 (WASAPI) mergeada na dev via PR #21 (d2a7d00b, CI dev verde, conferir_dev ok). Marcada [x] em tasks.md e worktree filho audio-por-aplicativo-1-3 removido.

## Preferências e correções do Lucas

## Tentativas rejeitadas (tarefa: motivo)
- 1.2 tentativa 1: default_call_apps, parse duplo, discord:false.

## Pendências e dúvidas abertas
- 2.1 [worker] (UI 3.3 e 1.2 em src/app/settings.rs e src/app/share.rs): pronta para lancar em worktree filho a partir de origin/dev (ja contem 1.1, 1.2, 1.3 e 1.4). Observar regra de tamanho (dividir em 2 lotes se passar de ~100 chamadas, ou 1 componente por tarefa: 3.3 e 1.2).
- 2.2 [codex]: verificacao manual Windows e Linux apos 2.1 na dev.

## Workers em andamento (dispatch: tarefa)
