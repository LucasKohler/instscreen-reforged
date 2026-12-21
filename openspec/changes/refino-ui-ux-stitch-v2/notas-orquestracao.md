# Notas de orquestração: refino-ui-ux-stitch-v2
Sessão 1 | antigravity (gemini-4-neon, medium) | 2026-12-21 | ADE: MODO ORCA (run_96d0e4fd726e) | branch: LucasKohler/refino-ui-ux-stitch-v2
Próxima tarefa: 1) Acompanhar CI do PR #30 (0.2+1.1) e rodar revisao Codex (area sensivel src/session.rs) -> merge_seguro; 2) Em paralelo, baixar HTMLs Stitch (04, 05-07) e lancar workers 1.2, 1.3 e 1.4 a partir de origin/dev.

## Decisões (com o porquê)
- Run Orca: run_96d0e4fd726e. IDs: 0.1=task_74528a44135b (DONE), 0.2=task_8deeb2c69216 (PR #30), 1.1=task_d8ae6c0584af (PR #30), 1.2=task_2abeec6e8f82, 1.3=task_62c1e0869322, 1.4=task_c9f486a28e71, 2.1=task_ac7b690e07de, 2.2=task_5fd76541b8ec.
- 0.1 CONCLUIDA: PR #29 mergeado na dev (35352a2b), conferir_dev ok, [x] em tasks.md. R1+R2 Codex: 0 alta, 0 media, 5 baixa justificadas. Pasta residual refino-ui-ux-stitch-v2-0-1 ja saiu do git worktree.
- 0.2+1.1 (area sensivel src/session.rs): aceitas em refino-ui-ux-stitch-v2-0-2 (commits 929c760 + b588206, 915 passed), PR #30 aberto e ready para dev (CI rodando). Worker pi ctx_54a91b196afa mantido aberto caso CI/revisao pecam ajuste.
- Validador MCP eng-fluxo: just nao esta no PATH do MCP; usar 3a linha de .agents/validadores.txt (cargo fmt --check && cargo clippy --all-targets --locked -- -D warnings && cargo test --locked).
- Stitch 1831152515243208225: baixar HTMLs das telas 04 (1.2) e 05-07 (1.3) via MCP stitch e passar detalhes/trechos nos briefings antes de lancar 1.2 e 1.3.

## Preferências e correções do Lucas

## Tentativas rejeitadas (tarefa: motivo)
- 1.1 tentativa 1 (pi ctx_4935bf4a604c): Session::set_webcam_preview reabria camera causando lock exclusivo. Corrigido na tentativa 2 (b588206) usando decoder lazy sobre Track::Webcam + nv12_to_rgba.

## Pendências e dúvidas abertas
- PR #30 (0.2+1.1): aguardar CI verde, rodar revisao cruzada Codex (apontando area sensivel src/session.rs), merge_seguro na dev, conferir_dev, marcar [x] em 0.2 e 1.1 e remover worktree 0-2.
- Lancar 1.2 (Tela 04), 1.3 (Telas 05-07) e 1.4 (Icone oficial) em paralelo a partir de origin/dev (que ja tem 0.1).

## Workers em andamento (dispatch: tarefa)
- PR #30 (0.2+1.1) | CI rodando em b588206 | worker pi ctx_54a91b196afa em standby no worktree refino-ui-ux-stitch-v2-0-2
