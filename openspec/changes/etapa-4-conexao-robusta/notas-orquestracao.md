# Notas de orquestração: etapa-4-conexao-robusta
Sessão 1 | Codex | 2026-12-15 | ADE: Orca | branch: LucasKohler/etapa-4
Próxima tarefa: A cada worker_done preencher vagas primeiro, depois validar a entrega. Disparar 1.4 quando 1.1 e 1.3 estiverem aceitas e integradas.

## Decisões (com o porquê)
- Run run_547320085f56. Base original de67170 (PR #6), artefatos do Bootstrap no commit 42f09d6. Lucas atualizou a branch com origin/master (PR #10, preparo do Orca) e replanejou as ondas no commit 137e9df. conferir_ondas confirmou 6 tarefas em 3 ondas, sem disputa.
- 1.2 aprovada: ConnectMQ wss://broker.connectmq.com:8084/mqtt, três primários indisponíveis ou 5 s sem resposta autenticada. Config personalizada intacta. CONNACK anônimo do broker confirmado; failover do app ainda não medido.
- Retry aprovado: SDP válido e antes do primeiro quadro é falha inicial, depois é reconexão. Manter espera sem transmissor. Backoff 2/4/8/16/30 s, teto 30 s e retry manual adianta tentativa sem paralelismo.
- Matriz aprovada para depois do código e sem bloquear revisão: fixa × fixa, fixa × hotspot de terceira operadora e CGNAT duplo sem IPv6 se viável. 5 sessões por sentido, até 60 s ao primeiro quadro + 30 s de vídeo estável. Nenhuma sessão física medida.
- 1.1 candidato 7357c73 e delta f23f01f. Delta passou just verify Windows (620 passaram / 4 ignorados), just clippy-windows e just verify Linux Arch (717 passaram / 12 ignorados), gtk-guard e OpenSpec estrito. MCP rodar_validador não encontra just no PATH próprio; just.exe local com Git/bin e Git/usr/bin.
- 1.1 agy R1 ctx_399e08138731 encontrou sete problemas e R2 ctx_9f41536b2001 confirmou cinco correções e a validação de entrada. Pi corrige entidades XML/CDATA e perda de lease após SOAP 718; conferir, validar e aceitar sem terceira rodada.
- 1.1 igd-next sync tem timeout fixo e descoberta HTTP; APIs NAT-PMP do crab_nat usam bind wildcard. Implementação mantém vínculo ao gateway/interface. quick-xml e chunked_transfer viraram deps diretas, versões já no lock.

## Preferências e correções do Lucas
- Pi implementa, agy revisa. Commits locais, sem push ou PR. Ao fechar o lote abrir sucessora Codex pelo passo F, preservando decisões e fila do Run.

## Tentativas rejeitadas (tarefa: motivo)
- 1.1 ctx_9695ca9ec778 suprimia STUN, aceitava TEST-NET e não testava prioridade no SDP.
- 1.1 ctx_fd8603946886 enviava consulta NAT-PMP com quatro bytes e não limitava URLs UPnP ao gateway. Orca não permite retry-of de despacho sucedido; conservou-se a worktree para retentativas.

## Pendências e dúvidas abertas
- Validar entregas e aplicar D.3 só após commits aceitos. Lançamentos da onda 1 feitos em paralelo com preparo normal do Orca.
- Task 1.4 task_ad6d01355774, pendente de 1.1 task_86881f6de534 e 1.3 task_ba5feb554ca1. Mesmo se o Orca mostrar ready após worker_done, lançar só depois dos dois aceites/commits e partir da branch atual.
- 1.6 depende de disponibilidade de pessoas e operadoras. Aguardar roteiro 1.5 e código. Registrar o que não puder ser executado.

## Workers em andamento (dispatch: tarefa)
- 1.1 Pi ctx_4776f530463d / task_86881f6de534, etapa4-1-1. Correções da R2.
- 1.2 Pi ctx_382ec05b99a6 / task_643f5c3c2a32, etapa4-1-2. Reserva ConnectMQ.
- 1.3 Pi ctx_99797f1720cb / task_ba5feb554ca1, etapa4-1-3. Módulo puro.
- 1.5 Pi ctx_4cc3d8ecb50b / task_5f38b7bc5959, etapa4-1-5. Roteiro da medição.
