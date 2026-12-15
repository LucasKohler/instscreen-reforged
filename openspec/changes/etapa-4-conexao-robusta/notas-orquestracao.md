# Notas de orquestração: etapa-4-conexao-robusta
Sessão 1 | Codex | 2026-12-15 | ADE: Orca | branch: LucasKohler/etapa-4
Próxima tarefa: lançar já 1.2, 1.3 e 1.5 em paralelo com a 1.1, que está em correção. Não esperar o aceite da 1.1.

## Decisões (com o porquê)
- Run run_547320085f56, base origin/master de67170 (PR #6). Artefatos recuperados do checkpoint 889638b do Bootstrap, commit 42f09d6. OpenSpec estrito passou.
- Manter IPv6 direto, mapeamento IPv4 e STUN com base e prioridade verificadas no SDP. Candidato inicial 7357c73, delta f23f01f.
- Delta f23f01f passou just verify Windows (620 passaram / 4 ignorados), just clippy-windows e just verify Linux Arch (717 passaram / 12 ignorados), gtk-guard e OpenSpec estrito. MCP rodar_validador não encontra just no PATH próprio. Uso do just.exe local com Git/bin e Git/usr/bin.
- R1 agy ctx_399e08138731 no intervalo origin/master...7357c73 reportou 7 problemas. Pi implementou delta usando quick-xml e chunked_transfer, versões já no lock. Codex acrescentou validação pequena de URL e identificador URN.
- R2 agy ctx_9f41536b2001 no intervalo 7357c73..f23f01f confirmou cinco correções e a validação de entrada. Restam entidades XML/CDATA e perda de lease após SOAP 718. Os dois foram para o Pi em um lote, sem terceira rodada de revisão.
- 15/12: replanejado em ondas a pedido do Lucas (design.md, Paralelismo). Numeração nova: 1.3 módulo puro, 1.4 ligação, 1.5 roteiro, 1.6 medição. Preparo do worktree corrigido no orca.yaml (PR 10); no primeiro worker ele tinha falhado por faltar o script no checkout principal.

## Preferências e correções do Lucas
- Pi implementa. agy revisa. Commits locais; publicação só com autorização, destino master.

## Tentativas rejeitadas (tarefa: motivo)
- ctx_9695ca9ec778 suprimia STUN com qualquer mapeamento, aceitava TEST-NET e não verificava prioridade no SDP.
- ctx_fd8603946886 enviava consulta NAT-PMP com quatro bytes e não limitava LOCATION/controlURL ao gateway.
- Orca recusou --retry-of para dispatch finalizado com sucesso. Retentativas usaram Task nova do mesmo Run e worktree.

## Pendências e dúvidas abertas
- 1.2, 1.4 e 1.6: propostas aprovadas pelo Lucas em 15/12 (design.md, Decisions). A medição real (1.6) fica para depois do código e não bloqueia a revisão.
- 1.2 aguardando aprovação: wss://broker.connectmq.com:8084/mqtt, presença cifrada na reserva, ativa na falha dos três primários ou após 5 s sem resposta autenticada. CONNACK anônimo verificado. Failover do app não medido.
- 1.3 aguardando aprovação: falha inicial após SDP válido e antes do primeiro quadro; reconexão após primeiro quadro; espera sem transmissor; backoff 2/4/8/16/30 s e ação manual adianta tentativa sem paralelismo.
- 1.4 aguardando aprovação: fixa × fixa, fixa × hotspot de terceira operadora, duplo CGNAT sem IPv6 quando viável, 5 sessões por sentido, 60 s até quadro + 30 s de estabilidade. Roteador funcional/ausente, IPv6 direto e STUN em simulação. Operadoras, roteadores físicos e CGNAT duplo não medidos.
- Implementação mantém transporte e vínculo ao gateway/interface. igd-next sync tem timeout fixo e descoberta HTTP. APIs NAT-PMP do crab_nat usam bind wildcard. Aprovação da tarefa 1.1 e D.3 pendentes até verificar correções da revisão.

## Workers em andamento (dispatch: tarefa)
- Pi ctx_4776f530463d / task_86881f6de534 corrige os dois achados de R2 na worktree etapa4-1-1, base 60cfa2e.
