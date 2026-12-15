# Notas de orquestração: etapa-4-conexao-robusta
Sessão 1 | Codex | 2026-12-15 | ADE: Orca | branch: LucasKohler/etapa-4
Próxima tarefa: 1.1 — conferir tentativa 2, rodar os validadores e aplicar D.3 após o commit de aceite

## Decisões (com o porquê)
- Run do Orca: run_547320085f56. Base origin/master de67170 (PR #6). Artefatos recuperados do checkpoint 889638b do Bootstrap, commit 42f09d6. Validação OpenSpec estrita passou.
- 1.1: preservar candidatos STUN mesmo com mapeamento anunciado. is-0.12.1 calcula a prioridade efetiva usando o número de candidatos anteriores do mesmo tipo e família; inserir mapeados antes dos STUN e testar no SDP, mantendo o socket base.

## Preferências e correções do Lucas
- Pi implementa; agy revisa. Commits locais; publicação só com autorização, PR para master.

## Tentativas rejeitadas (tarefa: motivo)
- 1.1 Pi ctx_9695ca9ec778: arquivos dentro dos alvos, mas exclui STUN na presença de qualquer mapeamento IPv4; aceita TEST-NET em produção; prioridade não testada no SDP negociado. O worker relatou testes sintéticos e ausência de clippy Windows. Código ficou na worktree filha.
- Orca recusou --retry-of para despacho finalizado como succeeded apesar do gate e Task failed. Redispatch via nova Task do mesmo Run, com a mesma worktree e briefing corrigido.

## Pendências e dúvidas abertas
- 1.2 proposta para aprovação: wss://broker.connectmq.com:8084/mqtt. Assinatura pronta e presença cifrada na reserva; negociar após falha de todos os primários ou 5 s sem resposta autenticada. CONNACK anônimo verificado; failover do app não medido.
- 1.3 proposta para aprovação: falha ICE inicial somente a partir de SDP válido e antes do primeiro quadro. Após quadro, reconexão. Espera sem transmissor mantida. Retry indefinido em 2/4/8/16/30 s, ação manual adianta uma tentativa sem paralelismo, reset ao receber quadro.
- 1.4 proposta para aprovação: fixa × fixa de operadoras distintas, fixa × hotspot de terceira operadora, dois acessos em CGNAT sem IPv6 se disponíveis; cinco sessões por sentido em cada par, 60 s até primeiro quadro mais 30 s de estabilidade. Nenhum cenário físico medido.
- just verify e just clippy-windows da implementação ainda pendentes. just.exe funcional localizado no diretório temporário instscreen-bootstrap-windows-gates/cargo/bin; iniciada checagem Windows da base da worktree, sem o código do worker.

## Workers em andamento (dispatch: tarefa)
- 1.1 tentativa 2: Pi ctx_fd8603946886, task_14dc659a3fef, worktree etapa4-1-1. Gate 3 pendente.
