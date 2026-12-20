# Notas de orquestração: audio-por-aplicativo
Sessão 4 | agy (gemini-4-neon, medium) | 2026-12-20 | ADE: MODO ORCA (run_c6485bf0fb6e) | branch: LucasKohler/audio-por-aplicativo
Próxima tarefa: Aguardar decisao do Lucas no portao gate_9b3923249b0c (PR #22); se corrigir, enviar 3 achados a pi ctx_962fd803bd6f, validar CI, comentar revisao e merge_seguro na dev

## Decisões (com o porquê)
- Proposta aprovada (Trilha Completa, Orquestrador agy, Revisor Codex). Decisoes Lucas: (1) Win legado desliga captura com aviso 1.2; (2) Migracao 5 variantes; (3) Toggle unificado; (4) 1.2 resumo fixo + Ver apps recolhivel + aviso ambar aberto.
- Fatias 1.1+1.2 (PR #19), 1.4 PipeWire (PR #20) e 1.3 WASAPI (PR #21) mergeadas na dev com CI verde e worktrees filhos removidos.
- 2.1 (PR #22, worktree audio-por-aplicativo-2-1, commit a2bf30d): CI verde (escopo, linux, test, validar; 789 testes). R1 (codex ctx_4ef973f06949): 8 achados -> 5 corrigidos (pi ctx_962fd803bd6f), 3 justificados (fora do escopo 2.1). R2 (codex ctx_1cd99e83a837, c4a6606..a2bf30d): 3 achados (2 altos em rollback + 1 baixo em rotulo Discord/PTB).

## Preferências e correções do Lucas

## Tentativas rejeitadas (tarefa: motivo)
- 1.2 tentativa 1: default_call_apps, parse duplo, discord:false.

## Pendências e dúvidas abertas
- Portao DECISAO gate_9b3923249b0c aberto para Lucas (PR #22 R2): corrigir-3-no-pr22-e-mergear (recomendado) vs mergear-pr22-como-esta. Fabrica avisada.
- 2.2 [codex]: verificacao manual Windows e Linux apos 2.1 na dev.

## Workers em andamento (dispatch: tarefa)
