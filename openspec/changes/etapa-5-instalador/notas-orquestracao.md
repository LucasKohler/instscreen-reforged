# Notas de orquestração: etapa-5-instalador
Sessão 2 | Codex | 2026-12-16 | ADE: Orca | branch: LucasKohler/etapa-5-instalador
Próxima tarefa: Conferir 1.1 quando o worker reportar. Run Orca run_00a662372c7d.

## Decisões (com o porquê)
- Base cf5eebd, merge do PR #12 que arquivou a etapa 4.
- Proposta, design e delta recuperados do checkpoint Orca 889638b.
- Lucas aprovou Inno Setup .exe por usuário e registro do protocolo por usuário, com release sem assinatura de código.
- O cronômetro começa no início do download e inclui interação com o SmartScreen. Termina no início da transmissão ou primeiro quadro da sala já ao vivo. Espera pela sala medida à parte.
- Ondas validadas: a ativação vem antes de empacotamento e UI do convite, que podem rodar em paralelo. A verificação integrada depende das três entregas.

## Preferências e correções do Lucas

## Tentativas rejeitadas (tarefa: motivo)

## Pendências e dúvidas abertas
- 1.2 (task_d32b7617c59e) e 1.3 (task_2ca3b4f152b0) cadastradas no Orca, aguardando aceite de 1.1.
- 1.4: executar com instalações limpas e com evidência de cada percurso após aceite de 1.1 a 1.3.

## Workers em andamento (dispatch: tarefa)
- ctx_4a7db3753645: 1.1 (task_799fcd2ca013)
