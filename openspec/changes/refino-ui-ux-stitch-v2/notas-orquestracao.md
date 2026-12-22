# Notas de orquestração: refino-ui-ux-stitch-v2
Sessão 7 | antigravity (gemini-4-neon, medium) | 2026-12-22 | ADE: MODO ORCA (run_96d0e4fd726e) | branch: LucasKohler/refino-ui-ux-stitch-v2
Próxima tarefa: Corrigir o 1 achado alto da R5 no PR #35 (src/app/mod.rs:3218, worktree 2-1) -> push -> CI -> R6 Codex -> merge_seguro na dev -> Onda 3 (3.1).

## Decisões (com o porquê)
- Run Orca: run_96d0e4fd726e. DONE na dev: 0.1 (PR #29, 35352a2b), 1.4 (PR #33, ea54502a), 1.3 (PR #31, c799fdba), 1.2 (PR #32, 5e794f74), 2.2 (PR #34, f3ba128f), 0.2+1.1 (PR #30, e225555b, R5 Codex 0A/0M/0B). Worktrees removidos exceto 2-1.
- PR #35 (fatia 2.1, Telas 01-03, worktree refino-ui-ux-stitch-v2-2-1, commit e5a74d6): CI 100% verde de primeira. R5 Codex (127332f..e5a74d6) zerou medios/baixos e deixou apenas 1 achado alto (src/app/mod.rs:3218). Portao gate_82f7ace06a75 RESOLVIDO: Lucas decidiu corrigir o 1 achado alto e fazer R6 antes do merge na dev.
- Validador MCP eng-fluxo: 3a linha de .agents/validadores.txt (cargo fmt --check && cargo clippy --all-targets --locked -- -D warnings && cargo test --locked). No corpo do PR, usar linha 'Sem prova de falha: <motivo>' sem bullet '- '.

## Preferências e correções do Lucas
- PR #30: Lucas decidiu corrigir todos os achados de R2, R3 e R4 antes do merge na dev (fechou 0A/0M/0B na R5).
- PR #34: Lucas decidiu corrigir o overflow do dock em 780 px com ajuste curto e rodar R3 antes do merge na dev (concluido e mergeado).
- PR #35: Lucas decidiu corrigir R2, R3, R4 e o 1 achado alto da R5 (gate_82f7ace06a75) + R6 antes do merge na dev.

## Tentativas rejeitadas (tarefa: motivo)
- 1.1 tentativa 1 (pi ctx_4935bf4a604c): Session::set_webcam_preview reabria camera causando lock exclusivo. Corrigido na tentativa 2 (b588206).
- 2.1-r4-lote tentativa 1 (pi ctx_e47acb89d914): alterou src/signal.rs fora dos ALVOS. Revertido e aceito na tentativa 2 (e5a74d6).

## Pendências e dúvidas abertas
- Corrigir o 1 achado alto da R5 no PR #35 (worktree refino-ui-ux-stitch-v2-2-1, apenas src/app/mod.rs:3218): se Session::start falhar apos encerrar sessao direta !via_owner (ex.: sessao que entrou por convite), preservar a aquisicao/link do convite para o retry (ou restaurar join_link_draft / guardar RoomAcquisition para a proxima tentativa) para que o retry no seletor volte a mesma sala do convite em vez de abrir sala propria; cobrir com teste unitario deterministico.
- Apos ajuste cirurgico -> push PR #35 -> CI verde -> R6 Codex (e5a74d6..HEAD) -> merge_seguro na dev -> marcar 2.1 [x] e remover worktree 2-1 -> Onda 3 (3.1 [codex] -> docs/evidencias-refino-ui-ux-stitch-v2.md) -> arquivar change -> PR final -> retain Hindsight -> avisar fabrica.

## Workers em andamento (dispatch: tarefa)
