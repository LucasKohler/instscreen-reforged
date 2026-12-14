# Notas de orquestração: etapa-3-varias-telas-webcam
Sessão 2 | Codex gpt-6.2-sol medium | 2026-12-14 | ADE: Orca local — Run run_95940a045892 | branch: LucasKohler/etapa3-varias-telas-webcam
Próxima tarefa: Lançar persistência/lease e corrigir gate Linux da 2.1. Reaceitar 1.2 após novas validações e agy.

## Decisões (com o porquê)
- Decisões aprovadas em ded218d. Autoridade da instância ativa do dono, convidado ancorado, teto quatro incluindo dono e transmissão bloqueada sem concessão válida. Deadline independe de MQTT; quarentena protege restart; links legados aptos a assistir.
- Latência clique ao primeiro quadro em alta: IDR disponível e espera do limitador com baixa visível. Webcam sem tela própria: outros áudios mudos inicialmente e ativáveis manualmente. PiP automático só com tela da mesma origem.
- 5f4fa29: just verify Windows 433/4 e Linux 528/12, just clippy-windows, guarda GTK e OpenSpec strict. Dez testes 1.1 intactos. D.3 do filho original concluído.
- agy ctx_e967238a42e5 revisou baf91fe...5f4fa29 e registrou oito achados. Reaberta apenas 1.2, com correções divididas em dois lotes.
- Primeiro lote de revisão: Windows 439/4, Linux 534/12 e clippy-windows ok. Logs %TEMP%/instscreen-etapa2-implementacao/etapa3-revisao-protocolo-* e patch %TEMP%/eng-fluxo-briefings/etapa-3-varias-telas-webcam-revisao-protocolo.patch, SHA256 600AC7327EFD3C31E9A7427F57B7B2A63CFF727A3C3F7A575B69C6FE7AA60BE1.
- Windows: just.exe explícito e Git usr/bin no PATH para cygpath. Linux: instscreen-bootstrap-gates, archive autocrlf=false + patch, CARGO_TARGET_DIR=/tmp/instscreen-target. O validador alternativo aponta para arquivo web ausente.

## Preferências e correções do Lucas
- Sem push. Preservar evidências, validar Windows e Linux, revisar com agy, marcar tasks após aceite e D.3 após commits aceitos.

## Tentativas rejeitadas (tarefa: motivo)
- 1.2 ctx_3d9ce453d78a: renovação do dono, HTTP e liberação desancorada. ctx_2fc22ee81147: falha Linux no teste de renovação e falhas de proteção de prazo/snapshot. Patches em %TEMP%/eng-fluxo-briefings.

## Pendências e dúvidas abertas
- Persistência/lease: preservar chaves/marcador em config desatualizada, snapshot por sala e corrida entre fechamento e renovação. Cobrir ainda tentativa antiga inédita entregue fora de ordem contra tentativa ativa.
- 2.1 tentativa inicial falhou no Clippy Linux por start_inner não usado em produção. Patch SHA256 840B8A134CDE5F1C8E60C5A4433645498BF93CE1C63D1048E53982810B3C2EC3, log etapa3-2-1-linux-verify.log.
- 2.2 e 2.3. Windows com RTX 4070 Ti e Intel UHD 770; contêiner Linux sem /dev/dri ou /dev/video. AMD e PC fraco dependem de bancada.

## Workers em andamento (dispatch: tarefa)
- 2.1 task_ca35c37c4082 / Pi ctx_009eab13b804, etapa3-2-1-webcam-independente a partir de 5f4fa29. Aguardando correção Linux.
- Revisão protocolo task_9c6bdaf7e7e6 / Pi ctx_6ce11292ab7e, etapa3-revisao-admissao-protocolo, correções validadas.
- Revisão persistência/lease task_0f398e31b41a, briefing etapa-3-varias-telas-webcam-revisao-admissao-persistencia-lease.md atualizado.
