# Notas de orquestração: refino-ui-ux-stitch-v2
Sessão 7 | antigravity (gemini-4-neon, medium) | 2026-12-22 | ADE: MODO ORCA (run_96d0e4fd726e) | branch: LucasKohler/refino-ui-ux-stitch-v2
Próxima tarefa: Aguardar resolucao do portao gate_8cb6a739025c (R3 Codex do PR #35: 5A/3M/0B) -> corrigir em 2 lotes + R4 -> merge_seguro -> Onda 3 (3.1).

## Decisões (com o porquê)
- Run Orca: run_96d0e4fd726e. DONE na dev: 0.1 (PR #29, 35352a2b), 1.4 (PR #33, ea54502a), 1.3 (PR #31, c799fdba), 1.2 (PR #32, 5e794f74), 2.2 (PR #34, f3ba128f), 0.2+1.1 (PR #30, e225555b, R5 Codex 0A/0M/0B). Worktrees removidos exceto 2-1.
- PR #35 (fatia 2.1, Telas 01-03, worktree refino-ui-ux-stitch-v2-2-1, commit e3dec15): Lote A (4A, c9990fe) e Lote B (3M, e3dec15) aceitos, CI 100% verde. R3 Codex (dd89d24..e3dec15) apontou 5A/3M/0B. Portao gate_8cb6a739025c aberto aguardando decisao do Lucas.
- Validador MCP eng-fluxo: 3a linha de .agents/validadores.txt (cargo fmt --check && cargo clippy --all-targets --locked -- -D warnings && cargo test --locked). No corpo do PR, usar linha 'Sem prova de falha: <motivo>' sem bullet '- '.

## Preferências e correções do Lucas
- PR #30: Lucas decidiu corrigir todos os achados de R2, R3 e R4 antes do merge na dev (fechou 0A/0M/0B na R5).
- PR #34: Lucas decidiu corrigir o overflow do dock em 780 px com ajuste curto e rodar R3 antes do merge na dev (concluido e mergeado).
- PR #35: Lucas decidiu corrigir os 7 achados da R2 (4A+3M) e fazer a R3 antes do merge na dev (gate_cbe756ef2607).

## Tentativas rejeitadas (tarefa: motivo)
- 1.1 tentativa 1 (pi ctx_4935bf4a604c): Session::set_webcam_preview reabria camera causando lock exclusivo. Corrigido na tentativa 2 (b588206).

## Pendências e dúvidas abertas
- Portao gate_8cb6a739025c aberto: R3 Codex do PR #35 apontou 5A (Drop fecha gate de midia compartilhado na sala fixa; busca por Room igual com convite duplicado; troca destrutiva no fallback LAN; falha apaga replacing_share mantendo seletor aberto; NOVO LINK na sala do dono le join_link_draft) e 3M (lotacao do convite bloqueia TROCAR TELA; lock exclusivo de webcam na troca staged; teste limpeza previa restrito ao Linux).
- Apos decisao/correcao + R4 -> merge_seguro PR #35 na dev -> marcar 2.1 [x] e remover worktree 2-1 -> Onda 3 (3.1 [codex] -> docs/evidencias-refino-ui-ux-stitch-v2.md) -> arquivar change -> PR final -> retain Hindsight -> avisar fabrica.

## Workers em andamento (dispatch: tarefa)
