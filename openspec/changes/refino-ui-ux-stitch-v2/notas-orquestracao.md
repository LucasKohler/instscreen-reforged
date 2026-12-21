# Notas de orquestração: refino-ui-ux-stitch-v2
Sessão 3 | antigravity (gemini-4-neon, medium) | 2026-12-21 | ADE: MODO ORCA (run_96d0e4fd726e) | branch: LucasKohler/refino-ui-ux-stitch-v2
Próxima tarefa: Rodar Codex R3 no PR #30 (b2c07d2..9247c99, CI ja verde) e Codex R2 no PR #34 (18b6247..563e38b, assim que CI fechar verde) -> merge_seguro na dev -> lancar 2.1.

## Decisões (com o porquê)
- Run Orca: run_96d0e4fd726e. DONE na dev: 0.1 (PR #29, 35352a2b), 1.4 (PR #33, ea54502a), 1.3 (PR #31, c799fdba), 1.2 (PR #32, 5e794f74). Worktrees 0-1, 1-4, 1-3, 1-2 removidos.
- PR #30 (0.2+1.1, refino-ui-ux-stitch-v2-0-2, area sensivel session/rtc/webcam): todos os 6 achados R2 corrigidos (9afa5c8 + 8282ded + 9247c99), CI 100% VERDE (escopo, test, linux, validar) em 9247c99 -> pronto para Codex R3 (b2c07d2..9247c99) -> merge_seguro.
- PR #34 (2.2, refino-ui-ux-stitch-v2-2-2, Telas 08-12 em src/app/watch.rs): R1 Codex em 18b6247 (0A/4M/3B) corrigida em 563e38b (4M+1B, 932 passed); push feito e CI rodando -> pronto para Codex R2 (18b6247..563e38b) assim que CI fechar verde -> merge_seguro.
- Validador MCP eng-fluxo: 3a linha de .agents/validadores.txt (cargo fmt --check && cargo clippy --all-targets --locked -- -D warnings && cargo test --locked). No corpo do PR, usar linha 'Sem prova de falha: <motivo>' sem bullet '- '.

## Preferências e correções do Lucas
- PR #30: Lucas decidiu corrigir os 6 achados da R2 e rodar R3 antes do merge na dev.

## Tentativas rejeitadas (tarefa: motivo)
- 1.1 tentativa 1 (pi ctx_4935bf4a604c): Session::set_webcam_preview reabria camera causando lock exclusivo. Corrigido na tentativa 2 (b588206).

## Pendências e dúvidas abertas
- Rodar Codex R3 no PR #30 (b2c07d2..9247c99, CI ja verde) -> comentar revisao -> merge_seguro na dev -> conferir_dev -> marcar [x] 0.2 e 1.1 -> limpar worktree 0-2.
- Aguardar CI do PR #34 (563e38b) -> rodar Codex R2 (18b6247..563e38b) -> comentar revisao -> merge_seguro na dev -> conferir_dev -> marcar [x] 2.2 -> worker-release ctx_f6b22d4df534 e limpar worktree 2-2.
- Apos PR #30 (1.1) na dev: baixar HTMLs Stitch 01-03 (1831152515243208225) via MCP stitch e lancar 2.1 (src/app/share.rs, src/app/mod.rs).
- Apos 2.1 e 2.2 na dev: Onda 3 (3.1 [codex] validacao visual tela a tela das 12 telas -> docs/evidencias-refino-ui-ux-stitch-v2.md) -> arquivar change.

## Workers em andamento (dispatch: tarefa)
