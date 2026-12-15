# Notas de orquestração: etapa-4-conexao-robusta
Sessão 1 | Codex | 2026-12-15 | ADE: Orca | branch: LucasKohler/etapa-4
Próxima tarefa: 1.1 — receber tentativa 3, conferir gate 3 e rodar validadores

## Decisões (com o porquê)
- Run run_547320085f56. Base origin/master de67170 (PR #6). Artefatos recuperados do checkpoint 889638b do Bootstrap, commit 42f09d6. OpenSpec estrito passou.
- Candidatos STUN permanecem quando há mapeamento. is-0.12.1 reduz a prioridade por candidato anterior do mesmo tipo e família. Inserir mapeados antes de STUN e validar no SDP com as bases preservadas.

## Preferências e correções do Lucas
- Pi implementa. agy revisa. Commits locais e publicação só com autorização, PR para master.

## Tentativas rejeitadas (tarefa: motivo)
- 1.1 ctx_9695ca9ec778 excluía STUN com qualquer mapeamento, aceitava TEST-NET e não verificava prioridade no SDP.
- 1.1 ctx_fd8603946886 enviava consulta NAT-PMP com quatro bytes e não limitava LOCATION/controlURL UPnP ao gateway. just clippy-windows passou. just verify no Windows passou fmt/clippy e 604 testes (4 ignorados), mas gtk-guard parou na ausência de cygpath no PATH. Pi relatou verify e gtk-guard no ambiente dele.
- Orca recusou --retry-of para dispatch finalizado com sucesso. Retentativas usam Task nova do mesmo Run e worktree.

## Pendências e dúvidas abertas
- 1.2 proposta aguardando aprovação: wss://broker.connectmq.com:8084/mqtt, presença cifrada na reserva, ativar na falha dos três primários ou após 5 s sem resposta autenticada. CONNACK anônimo verificado. Failover do app não medido.
- 1.3 proposta aguardando aprovação: distinguir falha ICE inicial a partir de SDP válido e reconexão após primeiro quadro, manter espera sem transmissor, backoff 2/4/8/16/30 s e ação manual adianta tentativa sem paralelismo.
- 1.4 proposta aguardando aprovação: fixa × fixa, fixa × hotspot de terceira operadora, duplo CGNAT sem IPv6 se viável, 5 sessões por sentido, 60 s até quadro + 30 s de estabilidade. Nenhum cenário físico medido.
- Crates igd-next 0.18.0 e crab_nat 0.8.2 acessíveis no host, indisponíveis no worker. igd-next sync usa timeout fixo e busca gateway via HTTP, APIs consultadas de crab_nat usam bind wildcard. Conferir opções que preservem prazo e vínculo à interface.
- Executar validadores na implementação aceita com ferramenta host adequada. Rodar revisão agy, registrar evidência e remover filhos só após commit de aceite.

## Workers em andamento (dispatch: tarefa)
- 1.1 tentativa 3: Pi ctx_d31a670aaa83 / task_4d9dc2b42b44 na worktree etapa4-1-1.
