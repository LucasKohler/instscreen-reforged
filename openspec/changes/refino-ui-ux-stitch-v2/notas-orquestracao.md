# Notas de orquestração: refino-ui-ux-stitch-v2
Sessão 7 | antigravity (gemini-4-neon, medium) | 2026-12-22 | ADE: MODO ORCA (run_96d0e4fd726e) | branch: LucasKohler/refino-ui-ux-stitch-v2
Próxima tarefa: Aguardar resolucao do portao gate_82f7ace06a75 (1 achado alto na R5 do PR #35 em src/app/mod.rs:3218) -> abrir Sessao 8 para ajuste cirurgico + R6 + merge_seguro + Onda 3 (3.1).

## Decisões (com o porquê)
- Run Orca: run_96d0e4fd726e. DONE na dev: 0.1 (PR #29, 35352a2b), 1.4 (PR #33, ea54502a), 1.3 (PR #31, c799fdba), 1.2 (PR #32, 5e794f74), 2.2 (PR #34, f3ba128f), 0.2+1.1 (PR #30, e225555b, R5 Codex 0A/0M/0B). Worktrees removidos exceto 2-1.
- PR #35 (fatia 2.1, Telas 01-03, worktree refino-ui-ux-stitch-v2-2-1, commit e5a74d6): CI 100% verde de primeira. R5 Codex (127332f..e5a74d6) zerou medios/baixos e deixou apenas 1 achado alto (src/app/mod.rs:3218). Portao gate_82f7ace06a75 aberto. Lote 7 atingiu 8 resultados tratados.
- Validador MCP eng-fluxo: 3a linha de .agents/validadores.txt (cargo fmt --check && cargo clippy --all-targets --locked -- -D warnings && cargo test --locked). No corpo do PR, usar linha 'Sem prova de falha: <motivo>' sem bullet '- '.

## Preferências e correções do Lucas
- PR #30: Lucas decidiu corrigir todos os achados de R2, R3 e R4 antes do merge na dev (fechou 0A/0M/0B na R5).
- PR #34: Lucas decidiu corrigir o overflow do dock em 780 px com ajuste curto e rodar R3 antes do merge na dev (concluido e mergeado).
- PR #35: Lucas decidiu corrigir R2 (gate_cbe756ef2607), R3 (gate_8cb6a739025c) e R4 (gate_82dd2a76424c) antes do merge na dev.

## Tentativas rejeitadas (tarefa: motivo)
- 1.1 tentativa 1 (pi ctx_4935bf4a604c): Session::set_webcam_preview reabria camera causando lock exclusivo. Corrigido na tentativa 2 (b588206).
- 2.1-r4-lote tentativa 1 (pi ctx_e47acb89d914): alterou src/signal.rs fora dos ALVOS. Revertido e aceito na tentativa 2 (e5a74d6).

## Pendências e dúvidas abertas
- Portao gate_82f7ace06a75 aberto: 1 achado alto na R5 do PR #35 (src/app/mod.rs:3218 — se Session::start falhar apos encerrar sessao direta !via_owner que entrou por convite, o retry no seletor perde a aquisicao/ID da sala anterior e abre sala propria em vez de voltar a sala do convite).
- Apos decisao do Lucas (em Sessao 8 nova): corrigir 1 achado alto em src/app/mod.rs -> push PR #35 -> CI -> R6 Codex -> merge_seguro na dev -> marcar 2.1 [x] e remover worktree 2-1 -> Onda 3 (3.1 [codex] -> docs/evidencias-refino-ui-ux-stitch-v2.md) -> arquivar change -> PR final -> retain Hindsight -> avisar fabrica.

## Workers em andamento (dispatch: tarefa)
