# Notas de orquestração: etapa-3-varias-telas-webcam
Sessão 3 | Codex gpt-6.2-sol medium | 2026-12-14 | ADE: Orca local — Run run_95940a045892 | branch: LucasKohler/etapa3-varias-telas-webcam
Próxima tarefa: Tratar os dois lotes da revisão R1 de mídia e validar o integrado; depois rodar revisão R2.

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
- Correções persistência/lease em 07282de. D.3 concluído após aceite, evidência local e conferência do delta. Worktree de persistência e branch do worker removidas.
- agy R2 ctx_fdefde75eb6a em 5f4fa29..07282de confirmou 1.1, relatou cinco achados: tentativa expirada reaparece; salto de parede mais reinício torna snapshot obsoleto; âncora ausente invalida vínculo; persistência bloqueia o fail-close do lease; corrida deny/watchdog repete on_lost. Manter 1.2 aberta até os cinco passarem nos gates.
- 2.2 identidade RTP ctx_22b8a2c61cd3: usa timestamp de fio por faixa e trata wrap e perda inicial no loopback str0m. Diff d1f2daf + patch t3 validado em Windows 485/4, Linux 580/12, clippy-windows e GTK. Patch 2-2-t3 SHA256 2778490262587AC4FCF008C28D0C9BBB916FD9D84B8E26D9515EE580D8E9A2B1, logs etapa3-2-2-t3-*.
- 1.2 aceita após R1/R2 agy. Correções da R2 e teste determinístico aceitos: just verify Windows 466/4 e Linux 561/12, clippy-windows, guarda GTK e OpenSpec strict. Asserções dos dez testes 1.1 preservadas. Patch admissao-r2-t2 SHA256 CF212229580405835C83D5C2C30702F9D9242853818C5E6571E8EED7A814DFB8, logs etapa3-admissao-r2-t2-*.
- 7d17e22 aceito. D.3 executado após comparar conteúdo dos quatro arquivos com a entrega e conferir ausência de não rastreados. Orca removeu worktree e branch etapa3-admissao-achados-r2, transcript e patch preservados.
- 2.2 t4 ctx_049a5be32816 aplicada sobre 7d17e22, just verify Windows 509/4 e Linux 604/12, clippy-windows e GTK verdes. Patch 2-2-t4 SHA256 0F566F1FE93C35854978C110EC45B3A15D22D5DD3694E473E712C3C8FCB25BAD, logs etapa3-2-2-t4-*. Aguardar regresso MID de tela para verificar o fluxo completo.
- 2.1 MID ctx_75d26dcbc0f4 aceita isoladamente: 468 Windows/4 ignorados, 563 Linux/12 ignorados, clippy-windows, GTK. O loopback Hub recebeu ambas as faixas. Windows controle 1080p60 e cinco viewers legados simultâneos a 59,7–60,0 fps no segundo 12, todos sem travadas. Uma tela sintética e uma webcam física; o viewer legado recebe apenas tela. Logs etapa3-2-1-mid-*, patch 2-1-mid SHA256 264A41DB02971EA28FDE7E7E1C47DF3E4198A667E99B4B25E72098538A01D5B1.
- D.3 do MID executado após 8ad88b0, conferidos blob src/rtc.rs e zero arquivos não rastreados. Worktree e branch removidas; transcript do Pi e patch preservados.
- 2.2 t5 ctx_d8b8b8ff6b52 corrigiu objeto SDP que o sender espera, sem alterar pending. Integrado sobre 8ad88b0: Windows 515/4, Linux 610/12, clippy-windows, guarda GTK e OpenSpec strict verdes; dez testes 1.1 preservados. Patch integrado SHA256 2AAE38EA6B0B730F3D1CDAE161571AE99F88A2B241758C65851A29A43D56C680, logs etapa3-2-2-t5-*.
- 2.3 parcial Windows NVIDIA: tela sintética mais 1 C920e, cinco espectadores nativos de uma origem, todos com vídeo e zero travadas registradas no segundo 12. Dois em 1080p ~60 fps e três em 720p ~30 fps. Controle de tela 59,9 fps em 1080p aos 8 s. Logs etapa3-2-2-t5-{tela-controle,cinco-viewers}-decode-windows; este smoke não mede cliques nem a matriz.
- ae427bb integra o viewer. Revisão agy gemini-4-neon high em 91af00c...ae427bb, ctx_a048015d5073, task_617b8d18495c. Patch final do filho SHA256 50FE7139FBD15F0854C28C7375F54F5743B47B96BB052126D3773CC2424383DF.
- Foco Windows por chamada de Watch::focus_track em cópia instrumentada, uma tela sintética e C920e: classe imediata 109,1 / 224,4 / 221,9 / 54,4 ms, limitador 455,0 ms, baixa de tela 720p presente na amostra inicial e alta 1080p decodificada após a espera. Logs etapa3-2-2-t5-foco-duas-faixas-decode-windows; harness etapa3-2-3-focus-probe.ps1 em %TEMP%/instscreen-etapa2-implementacao. Sem clique físico nem matriz.
- Windows webcam isolada: C920e e NVIDIA H.264 MFT, viewer nativo DXVA, faixa de tela ausente em todas as amostras, webcam 1920x1080 a 15,2 fps no encerramento após 8 s. Evidência etapa3-2-2-t5-webcam-isolada-decode-windows em %TEMP%/instscreen-etapa2-implementacao; apenas instrumentação CLI em cópia temporária.
- agy R1 mídia ctx_a048015d5073 em 91af00c...ae427bb: 10 achados (6 altos, 3 médios, 1 baixo). 2.1 reaberta pelos encoders Linux/Windows; 2.2 segue em aceite. Lote envio/encoders: baixa durante espera, AU real no ACK, pedido recusado, VA-API Low e telemetria Windows só-Low. Lote recepção/UI: texturas, decode agregado, foco webcam-only, IDs e botão Focar. R2 revisará os commits de correção.

## Preferências e correções do Lucas
- Sem push. Preservar evidências, validar Windows e Linux, revisar com agy, marcar tasks após aceite e D.3 após commits aceitos.

## Tentativas rejeitadas (tarefa: motivo)
- 1.2 ctx_3d9ce453d78a: renovação do dono, HTTP e liberação desancorada. ctx_2fc22ee81147: falha Linux no teste de renovação e falhas de proteção de prazo/snapshot. Patches em %TEMP%/eng-fluxo-briefings.
- 2.1 ctx_009eab13b804: Clippy Linux rejeitou start_inner sem uso no binário. Windows 441/4, guarda GTK e clippy-windows passaram.
- Persistência ctx_8acea2ac98f4: Windows 458/4 e clippy-windows verdes; Linux 552/1/12 (teste MQTT obteve 3 em vez de 4, rerun isolada verde). Janela reiniciada não prova sucessão; primeira criação abriu com marcador best effort. Patch preservado em %TEMP%/eng-fluxo-briefings/etapa-3-varias-telas-webcam-revisao-persistencia-lease.patch SHA256 E2E2969953FCDDB94A278F0F0526B38337BAC980A446371914BFBC0F9E9CC6DF. Logs etapa3-revisao-persistencia-*.
- 2.2 ctx_24f7a8c37cfb: Windows 483/4, Linux 578/12, clippy-windows e GTK verdes. Rejeitada no gate semântico: ACK armazena camada pedida mas não identifica o AU alto decodificado; janela de IDR aberta não prova um quadro decodificável disponível. Patch %TEMP%/eng-fluxo-briefings/etapa-3-varias-telas-webcam-2-2.patch SHA256 69D2032B2ABF70B8FC9EA7A20E6C095A49D9A023024B32D148E1F5CD1322B45D; logs etapa3-2-2-integrado-*.
- 2.2 ctx_136b68c45dfe: Windows 490/4, Linux 585/12 e clippy-windows verdes. Âncoras de primeiro AU divergiam com perda inicial. Patch 2-2-t2 SHA256 38A2EA32F71AA16C41CA88D68C2BB3C5E0C8F39F0FF3AC4C578065D914C700EB e logs etapa3-2-2-t2-integrado-*.
- Admissão R2 ctx_386cf29824b2: Windows 466/4, clippy-windows e OpenSpec strict verdes. Linux 560/1/12: o teste salta ao mesmo instante em que watchdog fecha, antes de confirmar persist bloqueado. Spawn do watchdog ainda precisa falhar fechado. Patch SHA256 A3D17787D19CF38E9C841513EFF76EB2114CD775E9D2878AAC9C1D51A302EE1D. Logs etapa3-admissao-achados-r2-*.
- 2.2 t3 resolve correlação RTP, mas a tarefa segue aberta: a origem antes em foco conserva alta e na sala multi-origem a webcam com tela própria não põe a tela em PiP.
- 2.2 t4 com correção MID: Windows 511/4, Linux 606/12, clippy-windows e GTK verdes, porém sinal real recusou oferta: viewer enviava propriedade sdp como string em vez do objeto SdpOffer. Revertido só o candidato 2.2 para validar MID isolado. Patch midia-integrada SHA256 069A6F5FE20E658CFA98B033A92E14F15CF14C1C94DD29E5F02CF82717000EEC. Logs etapa3-midia-integrada-*.

## Pendências e dúvidas abertas
- 2.2 e 2.3. Windows com RTX 4070 Ti, Intel UHD 770 e uma câmera Logi C920e. Contêiner Linux sem /dev/dri e sem câmera. AMD e PC fraco dependem de bancada; ensaio simultâneo requer segunda webcam.
- Inventário auditável em %TEMP%/instscreen-etapa2-implementacao/etapa3-2-3-inventario-local.log. Matriz 2.3 ainda requer a bancada física definida no OpenSpec.
- 2.3 smoke parcial Windows: uma C920e entregou frames físicos e codificou com NVIDIA H.264 Encoder MFT. Dois testes ignorados executados manualmente, 2/2 aprovados. Log %TEMP%/instscreen-etapa2-implementacao/etapa3-2-3-windows-webcam-smoke.log. Não cobre o cenário de carga.

## Workers em andamento (dispatch: tarefa)
- task_b9b126414182: correções R1, envio e encoders.
- task_361f19322515: correções R1, viewer e UI.
- Filho original da 2.2 preservado até aceite e D.3.
