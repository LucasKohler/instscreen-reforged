# Notas de orquestração: etapa-5-instalador
Sessão 2 | Codex | 2026-12-16 | ADE: Orca | branch: LucasKohler/etapa-5-instalador
Próxima tarefa: Conferir 1.1 e 2.1 quando os workers reportarem. Run Orca run_00a662372c7d.

## Decisões (com o porquê)
- Base cf5eebd, merge do PR #12 que arquivou a etapa 4. Artefatos recuperados do checkpoint Orca 889638b.
- Lucas aprovou Inno Setup .exe por usuário, protocolo por usuário e release sem assinatura de código.
- O cronômetro começa no download, inclui SmartScreen e termina na transmissão ou primeiro quadro em sala já ao vivo. Espera da sala medida à parte.
- O código Windows já pede a supressão da borda de captura. Validar visualmente respeitando a configuração de privacidade do Windows, como tarefa independente 2.1.

## Preferências e correções do Lucas
- Lucas pediu que o compartilhamento de tela no Windows possa ocorrer sem a borda amarela.

## Tentativas rejeitadas (tarefa: motivo)

## Pendências e dúvidas abertas
- 1.2 (task_d32b7617c59e) e 1.3 (task_2ca3b4f152b0) aguardam aceite de 1.1.
- 1.4: executar em instalações limpas após aceite de 1.1 a 1.3.
- 2.1 (task_528b9ea2fd40): validar a borda em Windows 11, em paralelo com 1.1.

## Workers em andamento (dispatch: tarefa)
- ctx_4a7db3753645: 1.1 (task_799fcd2ca013)
