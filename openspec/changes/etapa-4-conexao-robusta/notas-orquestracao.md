# Notas de orquestração: etapa-4-conexao-robusta
Sessão 1 | Codex | 2026-12-15 | ADE: Orca | branch: LucasKohler/etapa-4
Próxima tarefa: 1.1 — rotas diretas e mapeamento

## Decisões (com o porquê)
- Run do Orca: run_547320085f56. Busca em todos os Runs locais: nenhum Run anterior da etapa 4.
- Base de implementação: origin/master em de67170 (PR #6), na worktree etapa-4.
- Artefatos da change recuperados do checkpoint local 889638b do Bootstrap; tasks.md é idêntico à versão em origin/master. Validação estrita da change passou.
- 1.1 segue o design preservado: IPv6 direto, UPnP-IGD e NAT-PMP/PCP, STUN IPv4 como fallback e ciclo de vida do mapeamento associado ao socket.

## Preferências e correções do Lucas
- Pi implementa; agy revisa independentemente. Commits locais; publicação só com autorização e PR para master.

## Tentativas rejeitadas (tarefa: motivo)

## Pendências e dúvidas abertas
- 1.2: confirmar broker MQTT público e condição de ativação.
- 1.3: confirmar política de retry e transições entre erro inicial e reconexão.
- 1.4: confirmar amostra, operadoras e janela por tentativa. Nenhum cenário real medido.

## Workers em andamento (dispatch: tarefa)
