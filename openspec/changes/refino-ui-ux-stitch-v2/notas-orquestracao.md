# Notas de orquestração: refino-ui-ux-stitch-v2
Sessão 6 | antigravity (gemini-4-neon, medium) | 2026-12-22 | ADE: MODO ORCA (run_96d0e4fd726e) | branch: LucasKohler/refino-ui-ux-stitch-v2
Próxima tarefa: Corrigir os 7 achados da R2 do PR #35 (worktree 2-1) em 2 lotes curtos (4A + 3M) -> CI verde -> R3 Codex -> merge_seguro na dev -> Onda 3 (3.1).

## Decisões (com o porquê)
- Run Orca: run_96d0e4fd726e. DONE na dev: 0.1 (PR #29, 35352a2b), 1.4 (PR #33, ea54502a), 1.3 (PR #31, c799fdba), 1.2 (PR #32, 5e794f74), 2.2 (PR #34, f3ba128f), 0.2+1.1 (PR #30, e225555b, R5 Codex 0A/0M/0B). Worktrees removidos exceto 2-1.
- PR #35 (fatia 2.1, Telas 01-03, worktree refino-ui-ux-stitch-v2-2-1, commit dd89d24): CI 100% verde. R2 Codex (e49452b..dd89d24) apontou 4A/3M/0B. Portao gate_cbe756ef2607 RESOLVIDO: Lucas decidiu corrigir os 7 achados (4A+3M) em 2 lotes curtos e fazer R3 antes do merge na dev.
- Validador MCP eng-fluxo: 3a linha de .agents/validadores.txt (cargo fmt --check && cargo clippy --all-targets --locked -- -D warnings && cargo test --locked). No corpo do PR, usar linha 'Sem prova de falha: <motivo>' sem bullet '- '.

## Preferências e correções do Lucas
- PR #30: Lucas decidiu corrigir todos os achados de R2, R3 e R4 antes do merge na dev (fechou 0A/0M/0B na R5).
- PR #34: Lucas decidiu corrigir o overflow do dock em 780 px com ajuste curto e rodar R3 antes do merge na dev (concluido e mergeado).
- PR #35: Lucas decidiu corrigir os 7 achados da R2 (4A+3M) e fazer a R3 antes do merge na dev (gate_cbe756ef2607).

## Tentativas rejeitadas (tarefa: motivo)
- 1.1 tentativa 1 (pi ctx_4935bf4a604c): Session::set_webcam_preview reabria camera causando lock exclusivo. Corrigido na tentativa 2 (b588206).

## Pendências e dúvidas abertas
- Corrigir os 7 achados da R2 no PR #35 (worktree refino-ui-ux-stitch-v2-2-1) em 2 lotes curtos: Lote A (4A: replacing_share usar id estavel/Room em vez de indice volatil; validar e iniciar nova sessao antes de destruir a antiga; troca de sessao fixa via OwnerPresence nunca consumir convite pendente; NOVO LINK nao reativar webcam desligada por WEBCAM OFF) e Lote B (3M: aba JANELAS vazia nao iniciar monitor oculto; teste Linux exercitar limpeza de previa realmente ativa antes de TROCAR TELA; teste 780px verificar bordas/recorte dos cards alem dos rotulos).
- Apos Lote A+B: push no PR #35 -> CI verde -> R3 Codex (dd89d24..HEAD) -> merge_seguro na dev -> marcar 2.1 [x] e remover worktree 2-1 -> Onda 3 (3.1 [codex] -> docs/evidencias-refino-ui-ux-stitch-v2.md) -> arquivar change -> PR final -> retain Hindsight -> avisar fabrica.

## Workers em andamento (dispatch: tarefa)
