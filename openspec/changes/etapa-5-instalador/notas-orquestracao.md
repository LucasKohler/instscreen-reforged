# Notas de orquestração: etapa-5-instalador
Sessão 2 | Codex | 2026-12-16 | ADE: Orca | branch: LucasKohler/etapa-5-instalador
Próxima tarefa: Conferir o desligamento do listener de 1.1 e o diálogo sem console no Windows. Run Orca run_00a662372c7d.

## Decisões (com o porquê)
- Base cf5eebd, merge do PR #12 que arquivou a etapa 4. Artefatos recuperados do checkpoint Orca 889638b.
- Lucas aprovou Inno Setup .exe por usuário, protocolo por usuário e release sem assinatura de código.
- O cronômetro começa no download, inclui SmartScreen e termina na transmissão ou primeiro quadro em sala já ao vivo. Espera da sala medida à parte.
- 2.1: Windows 11 23H2 (22631.6199), teste sintético de janela com permissão confirmou ausência visual da borda e quadros chegando. Exigir a borda na sessão deixou a borda visível e manteve os quadros. README integrado.
- 1.1 no Arch Linux em Docker: `just verify` passou com 779 testes, 12 ignorados e gtk-guard aprovado. `desktop-file-validate` passou. Em sessão Xvfb e D-Bus isolada, `just install-desktop` instalou a entrada e `gio mime` registrou o protocolo. Dois convites fictícios via `gio open` preencheram a aba Assistir com os respectivos convites na mesma instância. A tela preservou o campo de nome vazio.

## Preferências e correções do Lucas
- Lucas pediu a possibilidade de compartilhar tela no Windows sem a borda amarela.

## Tentativas rejeitadas (tarefa: motivo)
- 1.1 / ctx_4a7db3753645: URI inválida sem console não dava aviso visível e o cliente podia aguardar indefinidamente o pipe. Os validadores rodaram só no Windows.
- 1.1 / ctx_e36819826603: cliente com prazo e diálogo nativo corrigidos, mas o encerramento da GUI aguarda a leitura síncrona do servidor no pipe. Follow-up no mesmo worktree.

## Pendências e dúvidas abertas
- 1.1 original (task_799fcd2ca013) e primeira correção (task_39c3aed9c105) permanecem failed até aceitar task_55d406258910. Atualizar estado após os gates. 1.2 (task_d32b7617c59e) e 1.3 (task_2ca3b4f152b0) aguardam aceite de 1.1.
- Para 1.1, diálogo Windows sem console ainda não observado. O teste gráfico Linux usou a associação instalada e abertura via GIO em Xvfb. O fluxo por clique no navegador em um desktop Linux fica para a conferência de instalação.
- 2.1 continua aberta: testar monitor com a permissão concedida e bloqueada em Windows de teste, de preferência com a instalação limpa da 1.4.
- 1.4: executar instalações limpas após aceite de 1.1 a 1.3.

## Workers em andamento (dispatch: tarefa)
- ctx_ef0515b03f97: correção de 1.1 (task_55d406258910)
