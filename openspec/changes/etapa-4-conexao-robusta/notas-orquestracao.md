# Notas de orquestração: etapa-4-conexao-robusta
Sessão 1 | Codex | 2026-12-15 | ADE: Orca | branch: LucasKohler/etapa-4
Próxima tarefa: Sessão 2: retomar o mesmo Run. Aguardar decisão do Lucas sobre os quatro achados residuais das R2 de 1.2 e 1.3–1.4. A tarefa 1.6 depende da execução física pelo Lucas. Sem push e sem PR.

## Decisões (com o porquê)
- Run run_547320085f56. Base original de67170 (PR #6). Artefatos do Bootstrap em 42f09d6. Branch inclui preparo Orca do PR #10 e planejamento em ondas no 137e9df. conferir_ondas confirmou 6 tarefas em 3 ondas, sem disputa.
- 1.1 aceita em 7e38e69 após duas rodadas do agy e correções do Pi. just verify do delta final Windows: 624 passam / 4 ignorados, gtk-guard OK, just clippy-windows OK e OpenSpec estrito OK. Linux Arch no delta anterior: 717 passam / 12 ignorados. Validador MCP não localiza just no PATH próprio; host rodou just.exe com Git/bin e Git/usr/bin.
- 1.1 resolveu referências XML e CDATA e deixa de remover/recriar lease UPnP após conflito de renovação. Testes loopback. Bibliotecas quick-xml/chunked_transfer já estavam no lock. igd-next sync tem timeout fixo e descoberta HTTP; NAT-PMP do crab_nat usa bind wildcard; transporte atual mantém vínculo ao gateway/interface.
- 1.5 aceita no commit 77339cb. Roteiro em docs/roteiro-conexao-direta.md, 30 linhas para 3 pares com 5 sessões por sentido, 10 campos. Conferidos os prazos, marcação de cenários não executados e ausência de convite/credencial. Removido limiar extra de congelamento e registradas rotas como exibidas.
- 1.3 aceita em 9b8cc43. Módulo puro em src/conexao.rs, 11 testes da máquina de estados. just verify no snapshot integrado: 635 passam / 4 ignorados, gtk-guard OK. just clippy-windows OK. D.3 removeu o worktree. Diagnóstico de timeout indica possibilidades de rede e será ligado na 1.4.
- 1.2 aprovada: ConnectMQ wss://broker.connectmq.com:8084/mqtt, três primários indisponíveis ou 5 s sem resposta autenticada. Config personalizada intacta. CONNACK anônimo do broker confirmado; failover do app ainda não medido.
- Retry aprovado: falha inicial depois de SDP válido e antes do primeiro quadro; reconexão depois do primeiro quadro; aguardar sem transmissor. 2/4/8/16/30 s, teto 30 s e botão manual adianta tentativa sem paralelismo.
- Matriz aprovada para depois do código, sem bloquear revisão: fixa × fixa, fixa × hotspot de terceira operadora e CGNAT duplo sem IPv6 se viável. 5 sessões por sentido, até 60 s ao quadro + 30 s de vídeo estável.
- A integração da seleção de brokers exige ajustar a função signal de src/viewer.rs. Autorizei só esse trecho na 1.2, separado do ciclo ICE da 1.4; conferir os hunks ao integrar.
- 1.4 aceita em 397ce32, D.3 confirmou remoção. SDP válido mais falha real de ICE gera diagnóstico; vídeo congelado e transporte seguem recuperação sem ICE-TIMEOUT; UI usa uma captura. Ajuste pequeno do Codex preservou o End::Ice em LAN antes de conectar. just verify Windows: 646 passam / 4 ignorados, gtk-guard OK. just clippy-windows OK.
- 1.2 aceita em dc1343f. Lista efetiva literal, resposta reaproveitada entre rotas sem reexecutar handler, e abertura paralela no TransmitterClient. just verify no código integrado Windows: 657 passam / 4 ignorados, gtk-guard OK. just clippy-windows e OpenSpec estrito OK. D.3 confirmou remoção do worktree.
- Arch com dc1343f e a correção pontual de inferência de tipo na resolução de entidades XML em src/netcheck.rs: just verify passou, 754 testes aprovados, 12 ignorados e gtk-guard OK. just clippy-windows também passou. Reutilizar container instscreen-etapa4-verificacao para validar snapshot final, se disponível.
- 5 achados R1 de 1.3–1.4 corrigidos em c25c8a6. Ajuste pequeno do Codex mantém espera autenticada com mensagem do host e em BeforeSdp, reservando NoTransmitter ao timeout com RoomDecision::Waiting. just verify Windows 663 passam / 4 ignorados, gtk-guard OK, just clippy-windows OK, D.3 executado.
- 1.2 R1: 4 achados corrigidos pelo Pi ctx_ce58d47fc3f4. Somente src/relay.rs. Timers de admissão exigem envio, primário recuperado limpa histórico, reserva drena presença antes da oferta, release usa reserva já conectada. just verify no Windows: 669 passam / 4 ignorados, gtk-guard OK. just clippy-windows e OpenSpec estrito OK. Commit 8f9ddbc. D.3 confirmou remoção do worktree e da branch filha.
- Fechamento do lote em 2b5e50e: just verify no Arch Linux (Docker) 766 passaram / 12 ignorados, gtk-guard OK; Windows 669 passaram / 4 ignorados em nova execução, gtk-guard OK. Na primeira execução de fechamento, software_mft_encodes_system_frames_as_low_layer falhou na asserção do quadro decodificado (0 vs. 1 em src/encoder.rs:1962). Passou na repetição sem mudança de código. just clippy-windows e OpenSpec estrito OK.

## Preferências e correções do Lucas
- Pi implementa, agy revisa. Commits locais, sem push ou PR. Ao fechar o lote abrir sucessora Codex pelo passo F, preservando decisões e fila do Run.

## Tentativas rejeitadas (tarefa: motivo)
- 1.1 ctx_9695ca9ec778 suprimia STUN, aceitava TEST-NET e não testava prioridade no SDP.
- 1.1 ctx_fd8603946886 enviava consulta NAT-PMP com quatro bytes e não limitava URLs UPnP ao gateway. Orca não permitiu retry-of de despacho sucedido.
- 1.4 ctx_c479564af02f: End::Dropped com SDP também cobre watchdog com ICE conectado e era rotulado ICE-TIMEOUT; testes da política prévia usavam uma função fora do caminho de produção.
- 1.2 ctx_382ec05b99a6 tratava ConnectMQ explicitamente configurado como reserva implícita, perdia resposta pela reserva quando o primário já tinha entregado a oferta e podia atrasar reserva com aberturas de sockets seriais.

## Pendências e dúvidas abertas
- 1.6: nenhum par medido (fixa × fixa, fixa × hotspot e CGNAT duplo). Roteiro pronto em docs/roteiro-conexao-direta.md. Precisa de pessoas e redes físicas; simulações e CONNACK anônimo da reserva não contam como tentativas da matriz.
- As duas rodadas de revisão da 1.1 foram tratadas. Não solicitar terceira rodada para a 1.1.
- R2 de 1.3–1.4 (agy ctx_5873f09e0faf, 199fd58..c25c8a6) achou dois casos: Waiting é o padrão mesmo sem internet ou falha local antes de signal e em origem não-dona sem presença, e pode gerar NoTransmitter errado; a UI de faixa de 92 px ou PiP de 90 px pode recortar o botão Tentar. Passo F e REVIEW.md encaminham achados residuais ao Lucas após a segunda rodada. Recomendado corrigir e validar localmente, sem nova rodada.
- R2 de 1.2 (agy ctx_f1625fe8d7ea, 23aafe8..8f9ddbc) encontrou 2 achados altos em viewer_request_reserve, src/relay.rs: o dreno pré-oferta só publica após uma janela de leitura ociosa de 250 ms e pode expirar com tráfego contínuo; Live recebido primeiro na reserva inativa registra a dica no PresenceGate compartilhado mas silencia o retry dos primários. Decisão do Lucas pendente pelo limite de duas rodadas. Recomendado corrigir ambos no mesmo Pi e validar sem terceira rodada.
- Se Lucas autorizar os quatro achados residuais, delegar em paralelo em dois filhos com preparo normal a partir desta branch, um para src/relay.rs e outro para o diagnóstico/compacto em src/viewer.rs e src/app/watch.rs. Se for necessário mexer no mesmo trecho de sinalização, definir interface e ordenar só a integração. Conferir e rodar validadores antes de aceitar, D.3 depois dos commits.

## Workers em andamento (dispatch: tarefa)
