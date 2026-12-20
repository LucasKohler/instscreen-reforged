# Notas de orquestração: audio-por-aplicativo
Sessão 4 | agy (gemini-4-neon, medium) | 2026-12-20 | ADE: MODO ORCA (run_c6485bf0fb6e) | branch: LucasKohler/audio-por-aplicativo
Próxima tarefa: 2.2 [codex] — aguardar resposta do Lucas no portao gate_fb9444c49c40 (evidencias de verificacao manual Windows/Linux ou dispensa) para marcar [x], arquivar o change, abrir PR final de estado e encerrar

## Decisões (com o porquê)
- Proposta aprovada (Trilha Completa, Orquestrador agy, Revisor Codex). Decisoes Lucas: (1) Win legado desliga captura com aviso 1.2; (2) Migracao 5 variantes; (3) Toggle unificado; (4) 1.2 resumo fixo + Ver apps recolhivel + aviso ambar aberto.
- Fatias 1.1+1.2 (PR #19), 1.4 PipeWire (PR #20) e 1.3 WASAPI (PR #21) mergeadas na dev com CI verde e worktrees filhos removidos.
- Fatia 2.1 (UI 3.3 e 1.2 + reconfigure live) mergeada na dev via PR #22 (138f2955, CI dev verde, conferir_dev ok, 791 testes). R1 (codex ctx_4ef973f06949): 5 corrigidos + 3 justificados. R2 (codex ctx_1cd99e83a837): 3 achados corrigidos apos decisao do Lucas em gate_9b3923249b0c (pi ctx_1c496d114677). Marcada [x] em tasks.md e worktree filho audio-por-aplicativo-2-1 removido.

## Preferências e correções do Lucas

## Tentativas rejeitadas (tarefa: motivo)
- 1.2 tentativa 1: default_call_apps, parse duplo, discord:false.

## Pendências e dúvidas abertas
- Portao DECISAO gate_fb9444c49c40 aberto para Lucas sobre 2.2 (verificacao manual Windows e Linux): aguardar-verificacao-manual (recomendado) vs dispensar-2.2-e-arquivar-agora. Fabrica avisada.

## Workers em andamento (dispatch: tarefa)
