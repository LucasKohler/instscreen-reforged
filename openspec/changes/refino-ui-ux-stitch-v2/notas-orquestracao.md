# Notas de orquestração: refino-ui-ux-stitch-v2
Sessão 4 | antigravity (gemini-4-neon, medium) | 2026-12-21 | ADE: MODO ORCA (run_96d0e4fd726e) | branch: LucasKohler/refino-ui-ux-stitch-v2
Próxima tarefa: Aplicar decisao do Lucas no portao gate_242929209c47 (PR #30) -> merge_seguro na dev -> lancar 2.1.

## Decisões (com o porquê)
- Run Orca: run_96d0e4fd726e. DONE na dev: 0.1 (PR #29, 35352a2b), 1.4 (PR #33, ea54502a), 1.3 (PR #31, c799fdba), 1.2 (PR #32, 5e794f74), 2.2 (PR #34, f3ba128f). Worktrees 0-1, 1-4, 1-3, 1-2, 2-2 removidos.
- PR #30 (0.2+1.1, refino-ui-ux-stitch-v2-0-2): R4 Codex (ctx_3d9cad9b8de7, 9247c99..a7b7f18) zerou altos/baixos (0A/2M/0B: 2 edge cases de reavaliacao de webcam em rtc.rs). Portao DECISAO gate_242929209c47 aberto (fabrica avisada).
- Validador MCP eng-fluxo: 3a linha de .agents/validadores.txt (cargo fmt --check && cargo clippy --all-targets --locked -- -D warnings && cargo test --locked). No corpo do PR, usar linha 'Sem prova de falha: <motivo>' sem bullet '- '.

## Preferências e correções do Lucas
- PR #30: Lucas decidiu corrigir os 6 achados da R2 e R3 antes do merge na dev.
- PR #34: Lucas decidiu corrigir o overflow do dock em 780 px com ajuste curto e rodar R3 antes do merge na dev (concluido e mergeado).

## Tentativas rejeitadas (tarefa: motivo)
- 1.1 tentativa 1 (pi ctx_4935bf4a604c): Session::set_webcam_preview reabria camera causando lock exclusivo. Corrigido na tentativa 2 (b588206).

## Pendências e dúvidas abertas
- Aguardar decisao do Lucas no portao gate_242929209c47 (PR #30: corrigir 2 edge cases medios em rtc.rs para 0A/0M ou aceitar como follow-up).
- Apos PR #30 (1.1) na dev: baixar HTMLs Stitch 01-03 (1831152515243208225) e lancar 2.1 (src/app/share.rs, src/app/mod.rs).
- Apos 2.1 na dev: Onda 3 (3.1 [codex] validacao visual tela a tela das 12 telas -> docs/evidencias-refino-ui-ux-stitch-v2.md) -> arquivar change.

## Workers em andamento (dispatch: tarefa)
