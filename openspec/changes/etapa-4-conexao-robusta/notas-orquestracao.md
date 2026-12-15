# Notas de orquestração: etapa-4-conexao-robusta
Sessão 1 | Codex | 2026-12-15 | ADE: Orca | branch: LucasKohler/etapa-4
Próxima tarefa: 1.1 — coletar revisão do delta e decidir aceite antes de marcar e remover a worktree do Pi

## Decisões (com o porquê)
- Run run_547320085f56, base origin/master de67170 (PR #6). Artefatos recuperados do checkpoint 889638b do Bootstrap, commit 42f09d6. OpenSpec estrito passou.
- Manter IPv6 direto, mapeamento IPv4 e STUN com base e prioridade verificadas no SDP. Candidato inicial em 7357c73, delta corrigido em f23f01f.
- Delta passou just verify Windows (620 passaram / 4 ignorados), just clippy-windows e just verify Linux Arch (717 passaram / 12 ignorados), GTK guard OK e OpenSpec estrito OK. MCP rodar_validador não encontra just no PATH; usado just.exe local e Git/bin + Git/usr/bin. Rodada concorrente no Windows travou exe (LNK1104); repetição serial passou.
- agy R1 no intervalo origin/master...7357c73 encontrou 7 problemas: janela SSDP, família de PCP, remoção NAT-PMP/PCP, prazo de renovação, HTTP chunked, namespace/URLBase/fallback IGD, conflito 718. Pi tratou os sete com testes loopback no delta f23f01f. quick-xml e chunked_transfer viraram deps diretas, versões já presentes no lockfile.
- Codex fez correção pequena nos campos URL e tipo de serviço usados em requisições HTTP/SOAP, com asserts de regressão e validadores no commit f23f01f.

## Preferências e correções do Lucas
- Pi implementa. agy revisa. Commits locais; publicação só com autorização, destino master.

## Tentativas rejeitadas (tarefa: motivo)
- ctx_9695ca9ec778 excluía STUN com qualquer mapping, aceitava TEST-NET e não verificava prioridade no SDP.
- ctx_fd8603946886 enviava consulta NAT-PMP com quatro bytes e não limitava LOCATION/controlURL ao gateway.
- Orca recusou --retry-of para dispatch finalizado com sucesso; retentativas usaram Task nova do mesmo Run e worktree.

## Pendências e dúvidas abertas
- 1.2 proposta aguardando aprovação: wss://broker.connectmq.com:8084/mqtt, presença cifrada na reserva, ativar na falha dos três primários ou após 5 s sem resposta autenticada. CONNACK anônimo verificado. Failover do app não medido.
- 1.3 proposta aguardando aprovação: distinguir falha ICE inicial a partir de SDP válido e reconexão após primeiro quadro, manter espera sem transmissor, backoff 2/4/8/16/30 s e ação manual adianta tentativa sem paralelismo.
- 1.4 proposta aguardando aprovação: fixa × fixa, fixa × hotspot de terceira operadora, duplo CGNAT sem IPv6 se viável, 5 sessões por sentido, 60 s até quadro + 30 s de estabilidade. Roteador funcional/ausente, IPv6 direto e STUN exercitados em simulação. Operadoras, roteadores físicos e CGNAT duplo ainda não medidos.
- Desvio da opção de crates de mapeamento: igd-next sync tem timeout fixo e descoberta HTTP. APIs NAT-PMP do crab_nat usam bind wildcard. Implementação preserva deadline e seleção de gateway/interface. Aguardar segunda revisão do delta e aplicar D.3 só depois do aceite.

## Workers em andamento (dispatch: tarefa)
- Pi ctx_c48268771f37 entregou o delta. Worktree etapa4-1-1 preservada até aceite.
- agy revisão do delta ctx_9f41536b2001 / task_8fd8b1ddaee7, intervalo 7357c73..f23f01f.
