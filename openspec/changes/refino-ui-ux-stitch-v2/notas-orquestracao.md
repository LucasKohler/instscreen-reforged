# Notas de orquestração: refino-ui-ux-stitch-v2
Sessão 4 | antigravity (gemini-4-neon, medium) | 2026-12-21 | ADE: MODO ORCA (run_96d0e4fd726e) | branch: LucasKohler/refino-ui-ux-stitch-v2
Próxima tarefa: Aplicar decisoes do Lucas nos portoes gate_1d4fdb1081b7 (PR #30) e gate_1a42dfec7228 (PR #34) -> concluir revisoes -> merge_seguro na dev -> lancar 2.1.

## Decisões (com o porquê)
- Run Orca: run_96d0e4fd726e. DONE na dev: 0.1 (PR #29, 35352a2b), 1.4 (PR #33, ea54502a), 1.3 (PR #31, c799fdba), 1.2 (PR #32, 5e794f74). Worktrees 0-1, 1-4, 1-3, 1-2 removidos.
- PR #30 (0.2+1.1, refino-ui-ux-stitch-v2-0-2, area sensivel): R3 Codex (ctx_c2a74ef821fe, b2c07d2..9247c99) apontou 2 altos + 3 medios + 1 baixo. Portao DECISAO gate_1d4fdb1081b7 aberto (fabrica avisada).
- PR #34 (2.2, refino-ui-ux-stitch-v2-2-2, Telas 08-12 em src/app/watch.rs): R2 Codex (ctx_8b0e215d2e95, 18b6247..563e38b) apontou 1 medio (0A/1M/0B: overflow do dock em 780 px com 2+ transmissores). Portao DECISAO gate_1a42dfec7228 aberto (fabrica avisada).
- Validador MCP eng-fluxo: 3a linha de .agents/validadores.txt (cargo fmt --check && cargo clippy --all-targets --locked -- -D warnings && cargo test --locked). No corpo do PR, usar linha 'Sem prova de falha: <motivo>' sem bullet '- '.

## Preferências e correções do Lucas
- PR #30: Lucas decidiu corrigir os 6 achados da R2 e rodar R3 antes do merge na dev.

## Tentativas rejeitadas (tarefa: motivo)
- 1.1 tentativa 1 (pi ctx_4935bf4a604c): Session::set_webcam_preview reabria camera causando lock exclusivo. Corrigido na tentativa 2 (b588206).

## Pendências e dúvidas abertas
- Aguardar decisao do Lucas no portao gate_1d4fdb1081b7 (PR #30: corrigir 5 altos/medios+1 baixo + R4 ou so os 2 altos).
- Aguardar decisao do Lucas no portao gate_1a42dfec7228 (PR #34: corrigir overflow do dock + R3 ou aceitar como follow-up).
- Apos PR #30 (1.1) na dev: baixar HTMLs Stitch 01-03 (1831152515243208225) e lancar 2.1 (src/app/share.rs, src/app/mod.rs).
- Apos 2.1 e 2.2 na dev: Onda 3 (3.1 [codex] validacao visual tela a tela das 12 telas -> docs/evidencias-refino-ui-ux-stitch-v2.md) -> arquivar change.

## Workers em andamento (dispatch: tarefa)
