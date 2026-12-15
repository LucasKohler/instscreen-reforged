# Notas de orquestração: etapa-4-conexao-robusta
Sessão 1 | Codex | 2026-12-15 | ADE: Orca | branch: LucasKohler/etapa-4
Próxima tarefa: 1.1 — conferir lote de correções da revisão, executar validadores e rever só o delta

## Decisões (com o porquê)
- Run run_547320085f56, base origin/master de67170 (PR #6). Artefatos recuperados do checkpoint 889638b do Bootstrap, commit 42f09d6. OpenSpec estrito passou.
- Preservar STUN com mapeamento. is-0.12.1 usa ordem por tipo e família; confirmar no SDP com bases corretas.
- Candidato 1.1 em 7357c73. just verify Windows 610 passaram, 4 ignorados. just clippy-windows ok. just verify Linux Arch 707 passaram, 12 ignorados, GTK guard ok nos dois. O just.exe Windows precisa de Git/bin e Git/usr/bin no PATH. O MCP rodar_validador não localiza just no PATH próprio.
- Simulações aprovadas nos testes: roteador com/sem mapeamento, ordem IPv6/mapeado/STUN via SDP, fallback STUN, liberação e renovação. Sem medição física.
- agy primeiro intervalo origin/master...7357c736c4b06b603597eb9d0743276e0499ef17: 7 achados. Dois altos: janela SSDP menor que MX e representação PCP da família externa. Quatro médios: remoção NAT-PMP/PCP, renovar conforme vigência concedida, HTTP chunked, namespace/URLBase/fallback IGD. Um baixo: conflito 718 sem segunda porta. Enviados em lote. O orquestrador provisionou quick-xml e chunked_transfer como dependências diretas na worktree filha, já existentes no lock.

## Preferências e correções do Lucas
- Pi implementa. agy revisa. Commits locais; publicação só com autorização, PR para master.

## Tentativas rejeitadas (tarefa: motivo)
- 1.1 ctx_9695ca9ec778 excluía STUN com qualquer mapeamento, aceitava TEST-NET e não verificava prioridade no SDP.
- 1.1 ctx_fd8603946886 enviava consulta NAT-PMP com quatro bytes e não limitava LOCATION/controlURL UPnP ao gateway.
- Orca recusou --retry-of para dispatch finalizado com sucesso; retentativas usam Task nova do mesmo Run e worktree.

## Pendências e dúvidas abertas
- 1.2 proposta aguardando aprovação: wss://broker.connectmq.com:8084/mqtt, presença cifrada na reserva, ativar na falha dos três primários ou após 5 s sem resposta autenticada. CONNACK anônimo verificado. Failover do app não medido.
- 1.3 proposta aguardando aprovação: distinguir falha ICE inicial a partir de SDP válido e reconexão após primeiro quadro, manter espera sem transmissor, backoff 2/4/8/16/30 s e ação manual adianta tentativa sem paralelismo.
- 1.4 proposta aguardando aprovação: fixa × fixa, fixa × hotspot de terceira operadora, duplo CGNAT sem IPv6 se viável, 5 sessões por sentido, 60 s até quadro + 30 s de estabilidade. Nenhuma sessão física medida.
- igd-next 0.18.0 e crab_nat 0.8.2 acessíveis no host, indisponíveis no worker. igd-next sync usa timeout fixo e descobre via HTTP. As APIs NAT-PMP do crab_nat usam bind wildcard. Pendente validar a solução do Pi sem perder vínculo à interface nem o prazo.
- Repetir just verify Windows/Linux e just clippy-windows no delta, realizar segunda revisão do delta e aplicar D.3 só depois do aceite.

## Workers em andamento (dispatch: tarefa)
- agy ctx_399e08138731 concluiu primeira revisão.
- Pi ctx_c48268771f37 / task_de5f9dd4a3f0 corrige revisão na worktree etapa4-1-1, base 7357c73.
