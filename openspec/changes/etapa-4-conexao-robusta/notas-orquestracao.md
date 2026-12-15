# Notas de orquestração: etapa-4-conexao-robusta
Sessão 1 | Codex | 2026-12-15 | ADE: Orca | branch: LucasKohler/etapa-4
Próxima tarefa: Conferir a correção da 1.2 e iniciar a revisão do broker. Tratar a revisão de 1.3–1.4 e fechar o lote pelo passo F quando os workers terminarem.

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

## Preferências e correções do Lucas
- Pi implementa, agy revisa. Commits locais, sem push ou PR. Ao fechar o lote abrir sucessora Codex pelo passo F, preservando decisões e fila do Run.

## Tentativas rejeitadas (tarefa: motivo)
- 1.1 ctx_9695ca9ec778 suprimia STUN, aceitava TEST-NET e não testava prioridade no SDP.
- 1.1 ctx_fd8603946886 enviava consulta NAT-PMP com quatro bytes e não limitava URLs UPnP ao gateway. Orca não permitiu retry-of de despacho sucedido.
- 1.4 ctx_c479564af02f: End::Dropped com SDP também cobre watchdog com ICE conectado e era rotulado ICE-TIMEOUT; testes da política prévia usavam uma função fora do caminho de produção.
- 1.2 ctx_382ec05b99a6 tratava ConnectMQ explicitamente configurado como reserva implícita, perdia resposta pela reserva quando o primário já tinha entregado a oferta e podia atrasar reserva com aberturas de sockets seriais.

## Pendências e dúvidas abertas
- 1.6 depende de pessoas e operadoras, após o código. As únicas evidências da 1.1 são de simulação, sem roteador físico, rede entre operadoras ou CGNAT real.
- As duas rodadas de revisão da 1.1 foram tratadas. Não solicitar terceira rodada para a 1.1.

## Workers em andamento (dispatch: tarefa)
- 1.2 correção Pi ctx_bbb2cfd2079f / task_9594397daac7, etapa4-1-2 existente. Lista custom literal, resposta reutilizável entre brokers e gatilho que progride com primários lentos.
- Agy ctx_49954a41f63f / task_7218e73301ed, revisão de 1.3–1.4 no intervalo 4f264db...397ce32485574d38560861e445ee7fa78c92c6b7, só conexão/retry e viewer. Fora da revisão da 1.1 e da revisão separada da 1.2.
