# Notas de orquestração: etapa-3-varias-telas-webcam
Sessão 2 | Codex gpt-6.2-sol medium | 2026-12-14 | ADE: Orca local — Run run_95940a045892 | branch: LucasKohler/etapa3-varias-telas-webcam — base código baf91fe (preparo equivalente e27b255 no worker), decisões ded218d; base etapa 2 e0ae5d8
Próxima tarefa: Iniciar 2.1 em novo filho a partir do commit verde de 1.1/1.2. 2.2 depende do contrato de faixas e 2.3 mede o conjunto.

## Decisões (com o porquê)
- Dono ativo autentica a resposta por âncora no convite e concede/renova até quatro vagas; links antigos seguem aptos a assistir. Expiração independe de I/O MQTT; quarentena protege reinício quando a recuperação do snapshot é incerta.
- Latência do clique ao primeiro quadro em alta: IDR disponível e espera do limitador com baixa visível. Ao focar webcam sem tela própria, outros áudios mudos por padrão com ativação manual. PiP automático só com tela da mesma origem.
- 1.1/1.2 aceitas juntas com os dez testes 1.1 textualmente preservados. just verify: Windows 433 passaram/4 ignorados, Linux Arch 528 passaram/12 ignorados; just clippy-windows verde. gtk-guard verde em ambos, OpenSpec strict verde. O comando web do validador alternativo não se aplica: esta árvore não tem web/ nem tests/web_prop.test.mjs.
- Logs %TEMP%/instscreen-etapa2-implementacao/etapa3-admissao-t3-*; candidato aceito %TEMP%/eng-fluxo-briefings/etapa-3-varias-telas-webcam-1-2-tentativa-3.patch SHA256 576513029C1FFB3ABF1DF0F3FEE217D41D79C1AA1BD6B40B215E8269C9767991.
- O MCP não encontrava just no PATH; no Windows foi necessário executar just.exe do shim e incluir o usr/bin do Git no PATH para cygpath. Linux usa contêiner instscreen-bootstrap-gates, git -c core.autocrlf=false archive + patch, CARGO_TARGET_DIR=/tmp/instscreen-target.

## Preferências e correções do Lucas
- Sem push. Preservar evidências, revisão agy no conjunto, tasks apenas após aceite e D.3 após commits aceitos.

## Tentativas rejeitadas (tarefa: motivo)
- 1.2 ctx_3d9ce453d78a: renovação do dono, gate HTTP e release atrasado. Patch tentativa 1 preservado.
- 1.2 ctx_2fc22ee81147: Linux 521/1/12; renovação do dono falhou e revisão identificou dependência de I/O no fechamento e recuperação de snapshot insegura. Patch e log da tentativa 2 preservados.

## Pendências e dúvidas abertas
- Tarefas 2.1, 2.2 e 2.3. GPU desta máquina: NVIDIA RTX 4070 Ti e Intel UHD 770; contêiner Linux sem /dev/dri nem /dev/video detectados; matriz AMD e PC fraco ainda precisa de bancada ou decisão explícita de Lucas.
- Revisão agy depois do conteúdo de mídia. Um release pode aguardar o I/O do broker, mas o watchdog fecha mídia independentemente; a vaga também expira na autoridade.

## Workers em andamento (dispatch: tarefa)
- 1.1 ctx_e6fa49164678 e 1.2 ctx_ad5861a23d64, aceitas. Ambas estão na worktree etapa3-1-1-testes-admissao até D.3.
- 2.1 task_ca35c37c4082 registrada, briefing %TEMP%/eng-fluxo-briefings/etapa-3-varias-telas-webcam-2-1-webcam-independente.md.
