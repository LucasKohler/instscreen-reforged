# Notas de orquestração: refino-ui-ux-stitch-v2
Sessão 5 | antigravity (gemini-4-neon, medium) | 2026-12-21 | ADE: MODO ORCA (run_96d0e4fd726e) | branch: LucasKohler/refino-ui-ux-stitch-v2
Próxima tarefa: Corrigir teste da Tela 03 sem GPU no PR #35 (worktree 2-1) -> CI verde -> R1 Codex -> merge_seguro na dev -> 3.1.

## Decisões (com o porquê)
- Run Orca: run_96d0e4fd726e. DONE na dev: 0.1 (PR #29, 35352a2b), 1.4 (PR #33, ea54502a), 1.3 (PR #31, c799fdba), 1.2 (PR #32, 5e794f74), 2.2 (PR #34, f3ba128f), 0.2+1.1 (PR #30, e225555b, R5 Codex 0A/0M/0B). Worktrees removidos exceto 2-1.
- PR #35 (fatia 2.1, Telas 01-03 em src/app/share.rs e src/app/mod.rs, worktree refino-ui-ux-stitch-v2-2-1, commit e511877): Windows 100% verde (971 testes); Linux 1043/1044 passando. Portao gate_fdc44f6818f9 resolvido: Lucas autorizou 3a correcao pontual no teste tela03_pip_espelhado_telemetria_e_toggles_preservam_sala (src/app/share.rs:6941) para nao exigir encoder de GPU no CI Linux (seguir padrao de session_webcam_preview_publishes_and_clears_on_disable_and_exit).
- Validador MCP eng-fluxo: 3a linha de .agents/validadores.txt (cargo fmt --check && cargo clippy --all-targets --locked -- -D warnings && cargo test --locked). No corpo do PR, usar linha 'Sem prova de falha: <motivo>' sem bullet '- '.

## Preferências e correções do Lucas
- PR #30: Lucas decidiu corrigir todos os achados de R2, R3 e R4 antes do merge na dev (fechou 0A/0M/0B na R5).
- PR #34: Lucas decidiu corrigir o overflow do dock em 780 px com ajuste curto e rodar R3 antes do merge na dev (concluido e mergeado).
- PR #35: Lucas decidiu fazer 3a correcao pontual no teste da Tela 03 (sem exigir GPU no CI Linux) e seguir para R1 Codex.

## Tentativas rejeitadas (tarefa: motivo)
- 1.1 tentativa 1 (pi ctx_4935bf4a604c): Session::set_webcam_preview reabria camera causando lock exclusivo. Corrigido na tentativa 2 (b588206).

## Pendências e dúvidas abertas
- Lancar worker pi no worktree refino-ui-ux-stitch-v2-2-1 (follow-up ctx_3b646f310a0c ou nova task) para 3a correcao pontual em src/app/share.rs (teste tela03 sem exigir GPU no CI) -> CI verde -> revisao R1 Codex -> merge_seguro na dev -> marcar 2.1 [x] e remover worktree 2-1.
- Apos 2.1 na dev: Onda 3 (3.1 [codex] validacao visual tela a tela das 12 telas -> docs/evidencias-refino-ui-ux-stitch-v2.md) -> arquivar change -> PR final -> retain Hindsight -> avisar fabrica que terminou.

## Workers em andamento (dispatch: tarefa)
