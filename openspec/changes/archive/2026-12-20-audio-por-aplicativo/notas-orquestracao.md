# Notas de orquestração: audio-por-aplicativo
Sessão 4 | agy (gemini-4-neon, medium) | 2026-12-20 | ADE: MODO ORCA (run_c6485bf0fb6e) | branch: LucasKohler/audio-por-aplicativo
Próxima tarefa: Concluido — change arquivado e PR final de estado para dev

## Decisões (com o porquê)
- Proposta aprovada (Trilha Completa, Orquestrador agy, Revisor Codex). Decisoes Lucas: (1) Win legado desliga captura com aviso 1.2; (2) Migracao 5 variantes; (3) Toggle unificado; (4) 1.2 resumo fixo + Ver apps recolhivel + aviso ambar aberto.
- Todas as fatias de codigo mergeadas na dev com CI verde e worktrees filhos removidos: 1.1+1.2 (PR #19, 779258f3), 1.4 PipeWire (PR #20, d3ef0e45), 1.3 WASAPI (PR #21, d2a7d00b), 2.1 UI 3.3+1.2+reconfigure (PR #22, 138f2955, 791 testes).
- 2.2 (verificacao manual Windows/Linux) dispensada pelo Lucas em gate_fb9444c49c40; change arquivado e PR final de estado aberto para dev.

## Preferências e correções do Lucas

## Tentativas rejeitadas (tarefa: motivo)
- 1.2 tentativa 1: default_call_apps, parse duplo, discord:false.

## Pendências e dúvidas abertas

## Workers em andamento (dispatch: tarefa)
