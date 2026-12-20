# Notas de orquestração: etapa-6-redesign-ui
Sessão 3 | agy (gemini-4-neon, medium) | 2026-12-20 | ADE: Orca local / Run run_b51b0c7c5bd0 | branch: LucasKohler/etapa-6-redesign-ui
Próxima tarefa: 4.2 [codex] (ensaio ativacao 2.1-2.3/3.1) e revisao cruzada Codex das entregas 4.1/5.1/7.1/8.1/9.1 enquanto 6.1 aguarda audio-por-aplicativo na base.

## Decisões (com o porquê)
- Base 749d05e (PR #13); origin/dev verde em 22debc54. Change sem linha Trilha: integra na branch LucasKohler/etapa-6-redesign-ui com PR final para dev.
- Ondas conferidas (conferir_ondas OK). 4.2 e 9.2 sao ensaios sem edicao de codigo.
- Lote 3 fechado com 5 aceites (4.1 em 8cf2e04, 5.1 em 1e07cb9, 7.1 em 40cd52d, 8.1 em dee9a80, 9.1 em cfdfa7f), somando 8/11 concluidas (1.1, 2.1, 3.1, 4.1, 5.1, 7.1, 8.1, 9.1), todas com just verify + gtk-guard + just clippy-windows verdes (750 passed, 4 ignored).
- Lucas decidiu (5.1, gate_d732048be4f1): ocultar Abrir com o Windows no Linux. Aplicado em 1e07cb9.
- Lucas decidiu (9.1, gate_0bbaa598601d): camada baixa 360p30 nas miniaturas de tela, recuperar apos 2 avaliacoes seguidas em <=60% do orcamento com >=5 s entre subidas, override manual ate sair de Assistir. Aplicado em cfdfa7f.
- Manter gate_47114d12c1f6 (6.1) bloqueado ate audio-por-aplicativo estar integrado na base com os controles da feature 4.1.

## Preferências e correções do Lucas
- Retomada autorizada em 20/12/2026: agy orquestra, Pi DeepSeek V4.1 Flash max implementa, Codex revisa. Levar ao Lucas so decisoes bloqueantes.

## Tentativas rejeitadas (tarefa: motivo)
- 2.1 t1 (ctx_76d9b33bba4d): rota antes da top_bar e espera derivada de texto.
- 1.1 t1 (ctx_a0fb8f2fba4f): amostra sem janela nativa, glow baixo e README citando Archivo.
- 3.1 t1 (ctx_0a10d1a05bd5): HUD com bitrate solicitado, resolucao fixa, contagem com pendentes e dead code.
- 4.1 t1 (ctx_463a48ede0fc): 2o convite ignorado, falha terminal sem retry, overlay preso, Online como last live, latch 100%. Aceita em t2 (ctx_9737090bbe24).

## Pendências e dúvidas abertas
- 6.1 gate_47114d12c1f6: bloqueada aguardando integracao comprovada de audio-por-aplicativo com controles da feature 4.1 na base.
- 4.2 [codex]: ensaio de ativacao por convite em duas maquinas (Windows/Linux) e docs/evidencias-etapa-6-ativacao.md (pronta).
- 9.2 [codex]: walkthrough visual das 12 referencias e ensaios de carga em docs/evidencias-etapa-6-redesign-ui.md (aguarda 4.2 e 6.1). Revisao cruzada Codex e PR final para dev ao concluir.

## Workers em andamento (dispatch: tarefa)
