# Notas de orquestração: refino-ui-ux-stitch-v2
Sessão 5 | antigravity (gemini-4-neon, medium) | 2026-12-21 | ADE: MODO ORCA (run_96d0e4fd726e) | branch: LucasKohler/refino-ui-ux-stitch-v2
Próxima tarefa: Aplicar decisao do Lucas no portao gate_fdc44f6818f9 (PR #35) -> CI verde -> R1 Codex -> merge_seguro na dev -> 3.1.

## Decisões (com o porquê)
- Run Orca: run_96d0e4fd726e. DONE na dev: 0.1 (PR #29, 35352a2b), 1.4 (PR #33, ea54502a), 1.3 (PR #31, c799fdba), 1.2 (PR #32, 5e794f74), 2.2 (PR #34, f3ba128f), 0.2+1.1 (PR #30, e225555b, R5 Codex 0A/0M/0B). Worktrees removidos exceto 2-1.
- PR #35 (fatia 2.1, Telas 01-03 em src/app/share.rs e src/app/mod.rs, commit e511877): Windows 100% verde (971 testes); Linux 1043/1044 passando apos 2 correcoes de CI. Unica falha: novo teste tela03_pip_espelhado_telemetria_e_toggles_preservam_sala exige encoder de GPU no container Linux sem GPU. Portao DECISAO gate_fdc44f6818f9 aberto.
- Validador MCP eng-fluxo: 3a linha de .agents/validadores.txt (cargo fmt --check && cargo clippy --all-targets --locked -- -D warnings && cargo test --locked). No corpo do PR, usar linha 'Sem prova de falha: <motivo>' sem bullet '- '.

## Preferências e correções do Lucas
- PR #30: Lucas decidiu corrigir todos os achados de R2, R3 e R4 antes do merge na dev (fechou 0A/0M/0B na R5).
- PR #34: Lucas decidiu corrigir o overflow do dock em 780 px com ajuste curto e rodar R3 antes do merge na dev (concluido e mergeado).

## Tentativas rejeitadas (tarefa: motivo)
- 1.1 tentativa 1 (pi ctx_4935bf4a604c): Session::set_webcam_preview reabria camera causando lock exclusivo. Corrigido na tentativa 2 (b588206).

## Pendências e dúvidas abertas
- Aguardar decisao do Lucas no portao gate_fdc44f6818f9 (PR #35: 3a correcao pontual no teste da Tela 03 em src/app/share.rs sem exigir GPU no CI -> CI verde -> revisao Codex -> merge_seguro na dev).
- Apos 2.1 na dev: Onda 3 (3.1 [codex] validacao visual tela a tela das 12 telas -> docs/evidencias-refino-ui-ux-stitch-v2.md) -> arquivar change.

## Workers em andamento (dispatch: tarefa)
