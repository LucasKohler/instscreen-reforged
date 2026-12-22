# Notas de orquestração: refino-ui-ux-stitch-v2
Sessão 8 | antigravity (gemini-4-neon, medium) | 2026-12-22 | ADE: MODO ORCA (run_96d0e4fd726e) | branch: LucasKohler/refino-ui-ux-stitch-v2
Próxima tarefa: Aguardar decisao no portao gate_b9d1f882f9ee (R6 PR #35: 2A+1M em src/app/mod.rs).

## Decisões (com o porquê)
- Run Orca: run_96d0e4fd726e. DONE na dev: 0.1 (PR #29, 35352a2b), 1.4 (PR #33, ea54502a), 1.3 (PR #31, c799fdba), 1.2 (PR #32, 5e794f74), 2.2 (PR #34, f3ba128f), 0.2+1.1 (PR #30, e225555b, R5 Codex 0A/0M/0B). Worktrees removidos exceto 2-1.
- PR #35 (fatia 2.1, Telas 01-03, worktree refino-ui-ux-stitch-v2-2-1, commit 2793891): CI 100% verde. R6 Codex (e5a74d6..2793891) encontrou 3 achados cirurgicos em src/app/mod.rs (2A+1M): (1) :2936 retry de sala fixa aceitando sala anterior como efemera sem lease/signing key; (2) :3053 atalho global Jogo em foco fora do seletor consumindo replacing_share/retry; (3) :2229 VOLTAR deixando pedido pendente do portal Linux abrir sala propria. Portao gate_b9d1f882f9ee aberto.
- Validador MCP eng-fluxo: 3a linha de .agents/validadores.txt (cargo fmt --check && cargo clippy --all-targets --locked -- -D warnings && cargo test --locked). No corpo do PR, usar linha 'Sem prova de falha: <motivo>' sem bullet '- '.

## Preferências e correções do Lucas
- PR #30: Lucas decidiu corrigir todos os achados de R2, R3 e R4 antes do merge na dev (fechou 0A/0M/0B na R5).
- PR #34: Lucas decidiu corrigir o overflow do dock em 780 px com ajuste curto e rodar R3 antes do merge na dev (concluido e mergeado).
- PR #35: Lucas decidiu corrigir R2, R3, R4 e R5 (gate_82f7ace06a75) antes do merge na dev.

## Tentativas rejeitadas (tarefa: motivo)
- 1.1 tentativa 1 (pi ctx_4935bf4a604c): Session::set_webcam_preview reabria camera causando lock exclusivo. Corrigido na tentativa 2 (b588206).
- 2.1-r4-lote tentativa 1 (pi ctx_e47acb89d914): alterou src/signal.rs fora dos ALVOS. Revertido e aceito na tentativa 2 (e5a74d6).

## Pendências e dúvidas abertas
- Portao gate_b9d1f882f9ee aberto (R6 PR #35, 2A+1M em src/app/mod.rs): aguardando decisao do Lucas (corrigir os 3 achados no mesmo worker pi ctx_d680356474aa + R7 ou aceitar como follow-up).
- Apos merge_seguro do PR #35 na dev -> marcar 2.1 [x] e remover worktree 2-1 -> Onda 3 (3.1 [codex] -> docs/evidencias-refino-ui-ux-stitch-v2.md) -> arquivar change -> PR final -> retain Hindsight -> avisar fabrica.

## Workers em andamento (dispatch: tarefa)
