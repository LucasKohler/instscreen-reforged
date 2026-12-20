# Notas de orquestração: audio-por-aplicativo
Sessão 1 | agy (gemini-4-neon, medium) | 2026-12-20 | ADE: MODO ORCA (run_c6485bf0fb6e) | branch: LucasKohler/audio-por-aplicativo
Próxima tarefa: 1.3 e 1.4 em paralelo (Onda 3, a partir de origin/dev)

## Decisões (com o porquê)
- Proposta aprovada (Trilha Completa, Orquestrador agy, Revisor Codex). Decisões do Lucas: (1) Win legado desliga captura com aviso na 1.2; (2) Migração das 5 variantes; (3) Toggle unificado; (4) 1.2 resumo fixo + lista recolhível Ver apps + aviso âmbar aberto.
- Fatia 1.1+1.2 concluída e mergeada na dev via PR #19 (commit 779258f3, CI dev verde, revisão Codex R1+R2, 5 achados finais R2 corrigidos no commit 294fd9e).
- Tasks Run run_c6485bf0fb6e: 1.1=task_31353b520c0c [x], 1.2=task_a9deb011ff90 [x], 1.3=task_97bd215f8465 (pronta), 1.4=task_25d651b2adc4 (pronta), 2.1=task_61cb040877f1 (dep 1.3, 1.4).
- Validador local Windows (sem just no PATH): cargo fmt --check && cargo clippy --all-targets --locked -- -D warnings && cargo test --locked (avisar workers).
- Na 1.3 (src/audio.rs): resolver multi-árvore WASAPI (Discord + own_pid simultâneos) e fallback legado desligando captura com aviso na 1.2. Na 1.4 (Linux PipeWire): passar PIDs descendentes de own_pid no LinkManager e manter API pública igual ao Windows.

## Preferências e correções do Lucas

## Tentativas rejeitadas (tarefa: motivo)
- 1.2 tentativa 1: default_call_apps, parse duplo, discord:false.

## Pendências e dúvidas abertas
- Lançar 1.3 (Windows WASAPI) e 1.4 (Linux PipeWire) em paralelo a partir de origin/dev (commit 779258f3) em worktrees filhos novos.

## Workers em andamento (dispatch: tarefa)
