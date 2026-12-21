# Notas de orquestração: refino-ui-ux-stitch-v2
Sessão 2 | antigravity (gemini-4-neon, medium) | 2026-12-21 | ADE: MODO ORCA (run_96d0e4fd726e) | branch: LucasKohler/refino-ui-ux-stitch-v2
Próxima tarefa: Rodar Codex R2 nos PRs #32 (484ee3e..230c074, CI ja verde), #31 (4552a56..833ceea) e #30 (ac0df76..b2c07d2) -> merge_seguro na dev -> lancar Onda 2 (2.1 e 2.2).

## Decisões (com o porquê)
- Run Orca: run_96d0e4fd726e. DONE na dev: 0.1 (PR #29, 35352a2b) e 1.4 (PR #33, ea54502a, R1 Codex 0A/0M/2B, conferir_dev ok).
- PR #32 (1.2, refino-ui-ux-stitch-v2-1-2): R1 Codex em 484ee3e (0A/2M/1B) corrigida em 230c074; CI 100% VERDE -> pronto para Codex R2 (484ee3e..230c074) -> merge_seguro.
- PR #31 (1.3, refino-ui-ux-stitch-v2-1-3): R1 Codex em 4552a56 (0A/2M/1B) corrigida em 833ceea; CI rodando -> Codex R2 (4552a56..833ceea) -> merge_seguro.
- PR #30 (0.2+1.1, refino-ui-ux-stitch-v2-0-2, area sensivel src/session.rs): R1 Codex em ac0df76 (2A/3M/1B) corrigida em b2c07d2 (5 alta+media); CI rodando -> Codex R2 (ac0df76..b2c07d2) -> merge_seguro. (Conferir corpo do PR #30 se linha Sem prova de falha: esta sem bullet '- '.)
- Validador MCP eng-fluxo: 3a linha de .agents/validadores.txt (cargo fmt --check && cargo clippy --all-targets --locked -- -D warnings && cargo test --locked). No corpo do PR, usar linha 'Sem prova de falha: <motivo>' sem bullet '- '.

## Preferências e correções do Lucas

## Tentativas rejeitadas (tarefa: motivo)
- 1.1 tentativa 1 (pi ctx_4935bf4a604c): Session::set_webcam_preview reabria camera causando lock exclusivo. Corrigido na tentativa 2 (b588206).

## Pendências e dúvidas abertas
- Rodar revisoes Codex R2 nos PRs #32 (CI ja verde), #31 e #30 (assim que CIs fecharem verdes) -> comentar 'Revisão: codex <ctx> | commit <sha> | abertos: alta N, média N, baixa N' -> merge_seguro na dev -> conferir_dev -> marcar [x] em 0.2, 1.1, 1.2, 1.3 -> worker-release e orca worktree rm dos worktrees 0-2, 1-2, 1-3.
- Apos PR #30 (1.1) na dev: baixar HTMLs Stitch 01-03 (1831152515243208225) via MCP stitch e lancar 2.1 (src/app/share.rs, src/app/mod.rs).
- Apos PR #31 (1.3) na dev: baixar HTMLs Stitch 08-12 (1831152515243208225) via MCP stitch e lancar 2.2 (src/app/watch.rs).
- Apos 2.1 e 2.2 na dev: Onda 3 (3.1 [codex] validacao visual tela a tela das 12 telas -> docs/evidencias-refino-ui-ux-stitch-v2.md) -> arquivar change.

## Workers em andamento (dispatch: tarefa)
