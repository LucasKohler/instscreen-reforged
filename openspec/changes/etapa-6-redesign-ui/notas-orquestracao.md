# Notas de orquestração: etapa-6-redesign-ui
Sessão 3 | agy (gemini-4-neon, medium) | 2026-12-20 | ADE: Orca local / Run run_b51b0c7c5bd0 | branch: LucasKohler/etapa-6-redesign-ui
Próxima tarefa: Aguardar worker_done de 5.1 (ctx_750ee271bdb1) e 7.1 (etapa6-webcam), conferir no gate 3 e seguir para 8.1/9.1.

## Decisões (com o porquê)
- Base 749d05e (PR #13); origin/dev verde em 22debc54. Change sem linha Trilha: integra na branch LucasKohler/etapa-6-redesign-ui com PR final para dev.
- Ondas conferidas (conferir_ondas OK). 4.2 e 9.2 sao ensaios do orquestrador/revisor sem edicao de codigo.
- 1.1, 2.1, 3.1 e 4.1 aceitas na segunda tentativa e integradas em LucasKohler/etapa-6-redesign-ui (4.1 em 8cf2e04: just verify 716 passed/4 ignored + gtk-guard OK + just clippy-windows OK).
- Lucas decidiu (5.1, gate_d732048be4f1 resolvido): ocultar Abrir com o Windows no Linux.
- Lucas decidiu (9.1, gate_0bbaa598601d resolvido): camada baixa 360p30 nas miniaturas de tela, recuperar apos 2 avaliacoes seguidas em 60% do orcamento com >=5 s entre subidas, override manual ate sair de Assistir.
- Manter gate_47114d12c1f6 (6.1) bloqueado ate audio-por-aplicativo estar integrado na base com os controles da feature 4.1.

## Preferências e correções do Lucas
- Retomada autorizada em 20/12/2026: agy orquestra, Pi DeepSeek V4.1 Flash max implementa, Codex revisa. Levar ao Lucas so decisoes bloqueantes.

## Tentativas rejeitadas (tarefa: motivo)
- 2.1 t1 (ctx_76d9b33bba4d): rota antes da top_bar e espera derivada de texto.
- 1.1 t1 (ctx_a0fb8f2fba4f): amostra sem janela nativa, glow baixo e README citando Archivo.
- 3.1 t1 (ctx_0a10d1a05bd5): HUD com bitrate solicitado, resolucao fixa, contagem com pendentes e dead code.
- 4.1 t1 (ctx_463a48ede0fc): 2o convite ignorado, falha terminal sem retry, overlay preso, Online como last live, latch 100%. Corrigidos e aceitos em t2 (ctx_9737090bbe24).

## Pendências e dúvidas abertas
- 6.1 gate_47114d12c1f6: bloqueada aguardando integracao comprovada de audio-por-aplicativo com controles da feature 4.1 na base, alem de 5.1 e 7.1.
- OpenSpec ready, 4/11 concluidas (1.1, 2.1, 3.1, 4.1). 4.2 (ensaio ativacao duas maquinas) pronta apos 3.1 e 4.1.

## Workers em andamento (dispatch: tarefa)
- pi ctx_750ee271bdb1: 5.1 (etapa6-configuracoes, tentativa 1)
- pi (iniciando): 7.1 (etapa6-webcam, tentativa 1)
