# Notas de orquestração: etapa-3-varias-telas-webcam
Sessão 2 | Codex gpt-6.2-sol medium | 2026-12-14 | ADE: Orca local — Run run_95940a045892 | branch: LucasKohler/etapa3-varias-telas-webcam
Próxima tarefa: Pedir agy R2 sobre as correções da admissão. 1.2 só volta a ser marcada após aceite. Receber 2.2.

## Decisões (com o porquê)
- Decisões aprovadas em ded218d. Autoridade da instância ativa do dono, convidado ancorado, teto quatro incluindo dono e transmissão bloqueada sem concessão válida. Deadline independe de MQTT; quarentena protege restart; links legados aptos a assistir.
- Latência clique ao primeiro quadro em alta: IDR disponível e espera do limitador com baixa visível. Webcam sem tela própria: outros áudios mudos inicialmente e ativáveis manualmente. PiP automático só com tela da mesma origem.
- 5f4fa29: just verify Windows 433/4 e Linux 528/12, just clippy-windows, guarda GTK e OpenSpec strict. Dez testes 1.1 intactos. D.3 do filho original concluído.
- agy ctx_e967238a42e5 revisou baf91fe...5f4fa29 e registrou oito achados. Reaberta apenas 1.2, com correções divididas em dois lotes.
- Primeiro lote de revisão: Windows 439/4, Linux 534/12 e clippy-windows ok. Logs %TEMP%/instscreen-etapa2-implementacao/etapa3-revisao-protocolo-* e patch %TEMP%/eng-fluxo-briefings/etapa-3-varias-telas-webcam-revisao-protocolo.patch, SHA256 600AC7327EFD3C31E9A7427F57B7B2A63CFF727A3C3F7A575B69C6FE7AA60BE1.
- Windows: just.exe explícito e Git usr/bin no PATH para cygpath. Linux: instscreen-bootstrap-gates, archive autocrlf=false + patch, CARGO_TARGET_DIR=/tmp/instscreen-target. O validador alternativo aponta para arquivo web ausente.
- D.3 do protocolo realizado após 91af00c, diff da worktree comparado com commit e branch do worker excluída. OpenSpec strict verde.
- 2.1 aceita no integrado: Windows 449/4, Linux 544/12, clippy-windows e guarda GTK. Patch %TEMP%/eng-fluxo-briefings/etapa-3-varias-telas-webcam-2-1-t2.patch SHA256 C066772DC6A5D5828404C5C7FD262162F0E965AEF95BDD17DD9249E7E0EBCA65. Logs %TEMP%/instscreen-etapa2-implementacao/etapa3-2-1-integrado-*.
- 2.1 commit d1f2daf. D.3 executado após conferir os 11 arquivos entregues com o commit. Retiradas a worktree e branch da 2.1. OpenSpec strict verde.
- Persistência tentativa 2 aceita no gate integrado: Windows 460/4, Linux 555/12, clippy-windows, GTK e OpenSpec strict. Dez testes originais comparados com patch 1.1 sem alterar asserções. Logs %TEMP%/instscreen-etapa2-implementacao/etapa3-revisao-persistencia-t2-*; patch em %TEMP%/eng-fluxo-briefings/etapa-3-varias-telas-webcam-revisao-persistencia-t2.patch SHA256 94485E6323317E24E17A4F47619F01DA93807F7CF0464CBB8B5805E1652B51E9.

## Preferências e correções do Lucas
- Sem push. Preservar evidências, validar Windows e Linux, revisar com agy, marcar tasks após aceite e D.3 após commits aceitos.

## Tentativas rejeitadas (tarefa: motivo)
- 1.2 ctx_3d9ce453d78a: renovação do dono, HTTP e liberação desancorada. ctx_2fc22ee81147: falha Linux no teste de renovação e falhas de proteção de prazo/snapshot. Patches em %TEMP%/eng-fluxo-briefings.
- 2.1 ctx_009eab13b804: Clippy Linux rejeitou start_inner sem uso no binário. Windows 441/4, guarda GTK e clippy-windows passaram.
- Persistência ctx_8acea2ac98f4: Windows 458/4 e clippy-windows verdes; Linux 552/1/12 (teste MQTT obteve 3 em vez de 4, rerun isolada verde). Janela reiniciada não prova sucessão; primeira criação abriu com marcador best effort. Patch preservado em %TEMP%/eng-fluxo-briefings/etapa-3-varias-telas-webcam-revisao-persistencia-lease.patch SHA256 E2E2969953FCDDB94A278F0F0526B38337BAC980A446371914BFBC0F9E9CC6DF. Logs etapa3-revisao-persistencia-*.

## Pendências e dúvidas abertas
- 1.2 segue aberta até revisão R2 do agy, com relatório R1 em %TEMP%/eng-fluxo-briefings/etapa-3-varias-telas-webcam-admissao-agy-r1.md.
- 2.2 e 2.3. Windows com RTX 4070 Ti, Intel UHD 770 e uma câmera Logi C920e. Contêiner Linux sem /dev/dri e sem câmera. AMD e PC fraco dependem de bancada; ensaio simultâneo requer segunda webcam.
- Inventário auditável em %TEMP%/instscreen-etapa2-implementacao/etapa3-2-3-inventario-local.log. Medições dos dois cenários aguardam a 2.2.

## Workers em andamento (dispatch: tarefa)
- 2.2 task_c16c90bf26f1 / Pi ctx_24f7a8c37cfb na etapa3-2-2-viewer-foco a partir de d1f2daf.
