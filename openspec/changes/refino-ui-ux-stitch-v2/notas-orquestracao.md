# Notas de orquestração: refino-ui-ux-stitch-v2
Sessão 7 | antigravity (gemini-4-neon, medium) | 2026-12-22 | ADE: MODO ORCA (run_96d0e4fd726e) | branch: LucasKohler/refino-ui-ux-stitch-v2
Próxima tarefa: Aguardar resolucao do portao gate_82dd2a76424c (R4 Codex do PR #35: 2A/2M/0B em src/app/mod.rs) -> corrigir em 1 lote curto + R5 -> merge_seguro -> Onda 3 (3.1).

## Decisões (com o porquê)
- Run Orca: run_96d0e4fd726e. DONE na dev: 0.1 (PR #29, 35352a2b), 1.4 (PR #33, ea54502a), 1.3 (PR #31, c799fdba), 1.2 (PR #32, 5e794f74), 2.2 (PR #34, f3ba128f), 0.2+1.1 (PR #30, e225555b, R5 Codex 0A/0M/0B). Worktrees removidos exceto 2-1.
- PR #35 (fatia 2.1, Telas 01-03, worktree refino-ui-ux-stitch-v2-2-1, commit 127332f): R3-A (0a43a14) e R3-B (127332f) aceitos, CI 100% verde. R4 Codex (e3dec15..127332f) reduziu de 8 para 4 achados (2A/2M/0B), todos em src/app/mod.rs. Portao gate_82dd2a76424c aberto.
- Validador MCP eng-fluxo: 3a linha de .agents/validadores.txt (cargo fmt --check && cargo clippy --all-targets --locked -- -D warnings && cargo test --locked). No corpo do PR, usar linha 'Sem prova de falha: <motivo>' sem bullet '- '.

## Preferências e correções do Lucas
- PR #30: Lucas decidiu corrigir todos os achados de R2, R3 e R4 antes do merge na dev (fechou 0A/0M/0B na R5).
- PR #34: Lucas decidiu corrigir o overflow do dock em 780 px com ajuste curto e rodar R3 antes do merge na dev (concluido e mergeado).
- PR #35: Lucas decidiu corrigir R2 (gate_cbe756ef2607) e R3 (gate_8cb6a739025c) antes do merge na dev.

## Tentativas rejeitadas (tarefa: motivo)
- 1.1 tentativa 1 (pi ctx_4935bf4a604c): Session::set_webcam_preview reabria camera causando lock exclusivo. Corrigido na tentativa 2 (b588206).

## Pendências e dúvidas abertas
- Portao gate_82dd2a76424c aberto: R4 Codex do PR #35 apontou 2A (src/app/mod.rs:1546 troca libera lease fixo antes de restaurar na falha; src/app/mod.rs:3260 troca staged sem OwnerPresence muda porta LAN 8787->8788 invalidando link LAN) e 2M (src/app/mod.rs:1666 troca reabre webcam exclusiva quando antiga e so-webcam e recusa pausar; src/app/mod.rs:1671 falha ao restaurar webcam descartada sem reportar).
- Apos decisao: corrigir 4 achados em src/app/mod.rs -> push -> CI -> R5 Codex -> merge_seguro PR #35 na dev -> marcar 2.1 [x] e remover worktree 2-1 -> Onda 3 (3.1 [codex] -> docs/evidencias-refino-ui-ux-stitch-v2.md) -> arquivar change -> PR final -> retain Hindsight -> avisar fabrica.

## Workers em andamento (dispatch: tarefa)
