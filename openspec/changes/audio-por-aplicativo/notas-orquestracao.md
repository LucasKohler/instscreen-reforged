# Notas de orquestração: audio-por-aplicativo
Sessão 1 | agy (gemini-4-neon, medium) | 2026-12-20 | ADE: MODO ORCA (run_c6485bf0fb6e) | branch: LucasKohler/audio-por-aplicativo
Próxima tarefa: 1.1 em andamento (próxima: 1.2 no mesmo worktree da fatia)

## Decisões (com o porquê)
- Proposta aprovada pelo Lucas (Trilha Completa, Orquestrador agy, Revisor Codex).
- (1) Win legado sem loopback por app: desligar captura de áudio do PC com aviso na 1.2 (prioriza autoexclusão).
- (2) Migração: Auto->Exclude(padrão), System->Exclude([]), App(n)->Include([n]), Apps(l)->Include(l), Off->Off mantendo listas/modo.
- (3) Toggle unificado entre Tocando agora e Apps de chamada; em Include marcar app de chamada inclui de propósito.
- (4) 1.2: resumo fixo + link Escolher apps, Tocando agora recolhível em Ver apps, aviso âmbar aberto com Excluir.
- Tasks no Run run_c6485bf0fb6e: 1.1=task_31353b520c0c, 1.2=task_a9deb011ff90, 1.3=task_97bd215f8465, 1.4=task_25d651b2adc4, 2.1=task_61cb040877f1.

## Preferências e correções do Lucas

## Tentativas rejeitadas (tarefa: motivo)

## Pendências e dúvidas abertas
- Aguardando worker pi (ctx_591bd752fd87) finalizar 1.1 no worktree C:/Users/lucas/orca/workspaces/instscreen-reforged/audio-por-aplicativo-1-1; depois 1.2 rodará no mesmo worktree (área sensível src/config.rs).

## Workers em andamento (dispatch: tarefa)
- 1.1 (task_31353b520c0c) -> pi ctx_591bd752fd87 em C:/Users/lucas/orca/workspaces/instscreen-reforged/audio-por-aplicativo-1-1
