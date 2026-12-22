# Notas de orquestração: refino-ui-ux-stitch-v2
Sessão 8 | antigravity (gemini-4-neon, medium) | 2026-12-22 | ADE: MODO ORCA (run_96d0e4fd726e) | branch: LucasKohler/refino-ui-ux-stitch-v2
Próxima tarefa: Sessao 9: conferir resolucao de gate_332c193e0e30 (R9 PR #35: 0A+1M em src/app/mod.rs:2230) -> aplicar decisao -> merge_seguro PR #35 na dev -> Onda 3 (3.1).

## Decisões (com o porquê)
- Run Orca: run_96d0e4fd726e. DONE na dev: 0.1 (PR #29, 35352a2b), 1.4 (PR #33, ea54502a), 1.3 (PR #31, c799fdba), 1.2 (PR #32, 5e794f74), 2.2 (PR #34, f3ba128f), 0.2+1.1 (PR #30, e225555b, R5 Codex 0A/0M/0B). Worktrees removidos exceto 2-1.
- PR #35 (fatia 2.1, Telas 01-03, worktree refino-ui-ux-stitch-v2-2-1, commit 9c551eb): CI 100% verde (1003 passed). R9 Codex (129c597..9c551eb) zerou achados altos e deixou 1 medio em src/app/mod.rs:2230: no_seletor() infere a origem do portal Linux pela tela atual (Gerar novo link -> entrar no seletor -> sair descarta o reinicio). Portao gate_332c193e0e30 aberto. Lote 8 fechado (8 resultados tratados).
- Validador MCP eng-fluxo: 3a linha de .agents/validadores.txt (cargo fmt --check && cargo clippy --all-targets --locked -- -D warnings && cargo test --locked). No corpo do PR, usar linha 'Sem prova de falha: <motivo>' sem bullet '- '.

## Preferências e correções do Lucas
- PR #30: Lucas decidiu corrigir todos os achados de R2, R3 e R4 antes do merge na dev (fechou 0A/0M/0B na R5).
- PR #34: Lucas decidiu corrigir o overflow do dock em 780 px com ajuste curto e rodar R3 antes do merge na dev (concluido e mergeado).
- PR #35: Lucas decidiu corrigir R2, R3, R4, R5, R6, R7 e R8 antes do merge na dev.

## Tentativas rejeitadas (tarefa: motivo)
- 1.1 tentativa 1 (pi ctx_4935bf4a604c): Session::set_webcam_preview reabria camera causando lock exclusivo. Corrigido na tentativa 2 (b588206).
- 2.1-r4-lote tentativa 1 (pi ctx_e47acb89d914): alterou src/signal.rs fora dos ALVOS. Revertido e aceito na tentativa 2 (e5a74d6).

## Pendências e dúvidas abertas
- Portao gate_332c193e0e30 aberto (R9 PR #35, 0A+1M em src/app/mod.rs:2230): aguardando decisao do Lucas (marcar origem do portal na criacao via portal_do_seletor: bool + teste + R10 rapida, ou aceitar como follow-up).
- Apos merge_seguro do PR #35 na dev -> marcar 2.1 [x] e remover worktree 2-1 -> Onda 3 (3.1 [codex] -> docs/evidencias-refino-ui-ux-stitch-v2.md) -> arquivar change -> PR final -> retain Hindsight -> avisar fabrica.

## Workers em andamento (dispatch: tarefa)
