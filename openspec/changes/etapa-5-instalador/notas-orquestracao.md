# Notas de orquestração: etapa-5-instalador
Sessão 2 | Codex | 2026-12-16 | ADE: Orca | branch: LucasKohler/etapa-5-instalador
Próxima tarefa: Conferir correção 1.1 quando reportar. Run Orca run_00a662372c7d.

## Decisões (com o porquê)
- Base cf5eebd, merge do PR #12 que arquivou a etapa 4. Artefatos recuperados do checkpoint Orca 889638b.
- Lucas aprovou Inno Setup .exe por usuário, protocolo por usuário e release sem assinatura de código.
- O cronômetro começa no download, inclui SmartScreen e termina na transmissão ou primeiro quadro em sala já ao vivo. Espera da sala medida à parte.
- 2.1: Windows 11 23H2 (22631.6199), teste sintético de janela com a permissão concedida confirmou ausência visual de borda e quadros chegando. Exigir a borda na sessão fez a borda aparecer e manteve os quadros. O README documenta a configuração e o resultado observado.

## Preferências e correções do Lucas
- Lucas pediu que o compartilhamento de tela no Windows possa ocorrer sem a borda amarela.

## Tentativas rejeitadas (tarefa: motivo)
- 1.1 / ctx_4a7db3753645: erro invisível para URI inválida pelo SO sem terminal e ausência de limite de espera após conectar ao pipe. Validação do worker foi só Windows. Orca recusou --retry-of porque o despacho original estava concluído; a correção seguiu por follow-up no mesmo worktree.

## Pendências e dúvidas abertas
- 2.1 continua aberta. Falta testar captura de monitor e bloquear a permissão de privacidade em Windows descartável, de preferência junto à instalação limpa da 1.4. O teste que exigiu borda na sessão não cobriu essa condição.
- Tarefa Orca original 1.1 (task_799fcd2ca013) permanece failed até o aceite da correção filha task_39c3aed9c105. Atualizar a original ao aceitar e então iniciar 1.2 e 1.3.
- 1.2 (task_d32b7617c59e) e 1.3 (task_2ca3b4f152b0) aguardam aceite de 1.1.
- Verificar Linux nativo com a imagem Arch Linux disponível no Docker. WSL Ubuntu não tem SDK e deps nativas. Clique no desktop ainda requer verificação.
- 1.4: executar em instalações limpas após aceite de 1.1 a 1.3.

## Workers em andamento (dispatch: tarefa)
- ctx_e36819826603: correção de 1.1 (task_39c3aed9c105)
