# Notas de orquestração: refino-ui-ux-stitch-v2
Sessão 6 | antigravity (gemini-4-neon, medium) | 2026-12-21 | ADE: MODO ORCA (run_96d0e4fd726e) | branch: LucasKohler/refino-ui-ux-stitch-v2
Próxima tarefa: Aguardar decisao do portao gate_cbe756ef2607 sobre R2 do PR #35 (4A/3M), corrigir em 2 lotes + R3 -> merge_seguro na dev -> Onda 3 (3.1).

## Decisões (com o porquê)
- Run Orca: run_96d0e4fd726e. DONE na dev: 0.1 (PR #29, 35352a2b), 1.4 (PR #33, ea54502a), 1.3 (PR #31, c799fdba), 1.2 (PR #32, 5e794f74), 2.2 (PR #34, f3ba128f), 0.2+1.1 (PR #30, e225555b, R5 Codex 0A/0M/0B). Worktrees removidos exceto 2-1.
- PR #35 (fatia 2.1, Telas 01-03, worktree refino-ui-ux-stitch-v2-2-1, commit dd89d24): CI 100% verde (escopo, linux, test, validar). R1 Codex (e225555..e49452b) teve 3A/6M corrigidos em Lote A (3ce6065) e Lote B (b986919) + fix CI (dd89d24). R2 Codex (e49452b..dd89d24) apontou 4A/3M/0B; portao gate_cbe756ef2607 aberto.
- Validador MCP eng-fluxo: 3a linha de .agents/validadores.txt (cargo fmt --check && cargo clippy --all-targets --locked -- -D warnings && cargo test --locked). No corpo do PR, usar linha 'Sem prova de falha: <motivo>' sem bullet '- '.

## Preferências e correções do Lucas
- PR #30: Lucas decidiu corrigir todos os achados de R2, R3 e R4 antes do merge na dev (fechou 0A/0M/0B na R5).
- PR #34: Lucas decidiu corrigir o overflow do dock em 780 px com ajuste curto e rodar R3 antes do merge na dev (concluido e mergeado).
- PR #35: Lucas autorizou 3a correcao pontual no teste Linux da Tela 03 (gate_fdc44f6818f9).

## Tentativas rejeitadas (tarefa: motivo)
- 1.1 tentativa 1 (pi ctx_4935bf4a604c): Session::set_webcam_preview reabria camera causando lock exclusivo. Corrigido na tentativa 2 (b588206).

## Pendências e dúvidas abertas
- Portao gate_cbe756ef2607 (task_eadbff6b481f): decidir sobre os 7 achados da R2 do PR #35 (4A: indice volatil em replacing_share, destruir sessao antes de validar nova, troca de sessao fixa usando convite, NOVO LINK religando webcam desligada; 3M: aba JANELAS vazia iniciando monitor oculto, teste Linux checando limpeza ja vazia, teste 780px medindo so rotulos).
- Apos decisao do portao: corrigir achados no PR #35 (2 lotes + R3) -> CI verde -> merge_seguro na dev -> marcar 2.1 [x] e remover worktree 2-1 -> Onda 3 (3.1 [codex] -> docs/evidencias-refino-ui-ux-stitch-v2.md) -> arquivar change -> PR final -> retain Hindsight -> avisar fabrica.

## Workers em andamento (dispatch: tarefa)
