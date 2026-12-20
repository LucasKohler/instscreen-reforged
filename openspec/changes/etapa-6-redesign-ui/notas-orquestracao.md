# Notas de orquestração: etapa-6-redesign-ui
Sessão 2 | agy (gemini-4-neon, medium) | 2026-12-20 | ADE: Orca local / Run run_b51b0c7c5bd0 | branch: LucasKohler/etapa-6-redesign-ui
Próxima tarefa: Retomar 4.1 com Pi na worktree preservada e liberar 5.1 em paralelo. Conferir a adaptação das fatias e dos PRs à dev pelo fluxo vigente.

## Decisões (com o porquê)
- Base 749d05e (PR #13), artefatos de 889638b recuperados em 7a2aa18. Equivalentes ao checkpoint ignorando fim de linha; 27 links locais resolvem, incluindo 12 pares de referência.
- Ondas e alvos replanejados no commit 0c71d56; conferência OK em 6 ondas. Tema escreve tema/widgets/fontes; roteador escreve mod/watch. 4.2 e 9.2 são ensaios do orquestrador, sem editar código.
- Usar COPIAR LINK como primária na 1.1 conforme design. Nas 1.1/2.1 preservar APIs e fluxos existentes durante a migração.
- Windows e Arch em Docker foram usados no lote da Etapa 5. Ajustar a validação manual da amostra debug ao host disponível e registrar evidência por SO.
- 2.1 aceita na segunda tentativa. Em Windows, just verify (698 passaram, 4 ignorados, guarda GTK OK) e just clippy-windows passaram no worktree de integração. O MCP eng-fluxo usa cmd e não encontra o shim shell do just; os mesmos comandos aprovados foram executados pelo Git Bash, sem mudar a lista de validadores.
- Para 1.1, manter a amostra restrita a debug, mas lançável sem abrir sessão de mídia. Autorizar apenas a entrada em App::run de mod.rs e a correção da atribuição OFL no README.
- 1.1 aceita na segunda tentativa. Na integração, just verify (701 passaram, 4 ignorados no Windows; 792 passaram, 12 ignorados no Arch) e just clippy-windows passaram. Margem interna dos botões restaurada e glow restrito à ação primária e ao selo AO VIVO.
- Amostra nativa debug conferida nos dois SOs. Capturas neon-arena-windows.png e neon-arena-linux.png no chat-scratch desta sessão. O Arch foi executado no Docker com Xvfb.
- 3.1 aceita na segunda tentativa. HUD usa bitrate medido, tempo de encode p99, camadas do encoder e espectadores conectados; estado da sinalização vem dos brokers. Ajuste pequeno do orquestrador identificou a série de meta de bitrate.
- Validação da 3.1 na integração: just verify em Windows (708 passaram, 4 ignorados) e Arch (799 passaram, 12 ignorados), mais just clippy-windows. Ensaio com duas máquinas e conferência visual seguem na 4.2.
- Lucas decidiu ocultar o campo Abrir com o Windows no Linux (5.1). Gate resolvido no Orca.
- Lucas decidiu usar a camada baixa existente em 360p30 nas miniaturas de tela, recuperar após 2 avaliações consecutivas em 60% do orçamento e com pelo menos 5 s entre subidas. Override manual até sair de Assistir (9.1). Gate resolvido no Orca.
- Manter o gate de 6.1 até audio-por-aplicativo estar integrado na base com os controles da feature 4.1. Em origin/dev (22debc5), o checklist do change ainda apresenta as tarefas dos controles em aberto.

## Preferências e correções do Lucas
- Pedido atual é iniciar o primeiro lote; avançar trabalho independente. Levar ao Lucas só decisões que bloqueiam as tarefas afetadas.
- Lucas pediu pausar a implementação. Despacho da recepção interrompido no Orca.
- Lucas autorizou a retomada em 20/12/2026. O agy assume a orquestração, Pi mantém a implementação e Codex a revisão.

## Tentativas rejeitadas (tarefa: motivo)
- 2.1, tentativa 1 (ctx_76d9b33bba4d): rota lida antes da barra de navegação e espera derivada de texto. Orca recusou --retry-of de despacho que já tinha reportado sucesso; reabri a mesma tarefa, na mesma worktree, e enviei o briefing de correção ao novo despacho.
- 1.1, tentativa 1 (ctx_a0fb8f2fba4f): amostra exclusiva do teste, sem janela nativa para a inspeção prevista, e glow abaixo de 30–50%. README ainda citava Archivo como fonte embutida.
- 3.1, tentativa 1 (ctx_0a10d1a05bd5): HUD exibia bitrate solicitado como medido, fixava resoluções sem dados reais e inferia conectividade do link. Contagem incluía conexões pendentes e havia função artificial para manter código morto.
- 4.1, tentativa 1 (ctx_463a48ede0fc): Segundo convite Internet podia ser ignorado quando discovery já existia. Falha terminal inicial sem retentativa, overlay persistente com cursor parado na barra, presença Online usada como última transmissão e progresso com latch de quadro anterior.

## Pendências e dúvidas abertas
- 6.1 gate_47114d12c1f6: depende dos controles do change audio-por-aplicativo ainda pendente, além da 5.1 e 7.1.
- OpenSpec ready, 3/11 concluídas. Aceitar só após mudanças integradas, validação e evidência exigida pelo spec.
- 4.1 a retomar a partir da pausa, task_011d3f6ac938, despacho interrompido ctx_b5a75a4a0c9b. Alterações de src/app/watch.rs e src/viewer.rs preservadas na worktree etapa6-recepcao, sem aceite.

## Workers em andamento (dispatch: tarefa)
