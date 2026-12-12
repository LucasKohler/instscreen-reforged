# Tasks

Cada grupo cabe em um lote de até cinco tarefas. As decisões em aberto ficam no [proposal.md](proposal.md#perguntas-em-aberto) e precisam ser resolvidas antes das tarefas que delas dependem.

Em cada tarefa que mexe em código, o critério de pronto inclui `just verify` e `just clippy-windows`, API pública igual nos gêmeos Windows/Linux e Linux sem GTK/libappindicator. `[worker]` indica o worker da tabela vigente. Os validadores de cenário seguem a [spec](specs/interface-neon-arena/spec.md).

## 1. Tema

- [ ] 1.1 [worker] ALVOS — `app/theme.rs`, `app/widgets.rs`, `assets/fonts/` e `docs/telas/DESIGN.md`. Aplicar tokens, fontes OFL embutidas e widgets `chamfer_button`, `chamfer_frame`, `status_badge` e `hud_stat`. Conferir paleta, foco, 45°, raio, glow e tipografia numa amostra restrita a debug nos dois SOs. VALIDADOR — Cenários correspondentes do spec, `just verify` e `just clippy-windows`.

## 2. Roteador de telas

- [ ] 2.1 [worker] ALVOS — `app/mod.rs` e pontos de navegação em `src/app/`. Introduzir `Tela` com Inicio, Escolher, Transmitindo, Aguardando, Conectando, Assistindo, Erro e Config. Testar rotas, voltar/sair e ausência de navegação para as superfícies cortadas. VALIDADOR — Cenários correspondentes do spec, `just verify` e `just clippy-windows`.

## 3. Fluxo de quem transmite · 1.1–1.3

- [ ] 3.1 [worker] ALVOS — `app/share.rs`, `capture.rs` e gêmeo, `session.rs` e Etapa 1. Entregar a jornada de um transmissor só de tela. Verificar copiar com feedback ~2 s, selecionar monitor/janela, impedir iniciar sem fonte, mostrar HUD/lista que refletem sessão e parar voltando à 1.1. Ligar aviso do software 720p30 quando a Etapa 2 estiver disponível. VALIDADOR — Cenários correspondentes do spec, `just verify` e `just clippy-windows`.

## 4. Fluxo de quem assiste · 2.1–2.3 e 3.1

- [ ] 4.1 [worker] ALVOS — `app/watch.rs`, `viewer.rs`, `rtc.rs` e `video.rs`. Ligar espera, conexão por eventos, overlay que some em 3 s, volume/tela cheia/sair, último quadro em perda transitória e erro com retry. Testar transições de presença, negociação e falha com estados das Etapas 1 e 4. VALIDADOR — Cenários correspondentes do spec, `just verify` e `just clippy-windows`.
- [ ] 4.2 [codex] ALVOS — Handler da Etapa 5 e telas 1.1/2.1. Abrir o convite pelo SO em outra máquina após reiniciar o dono, observar espera e conexão automática. Verificar visualmente 2.1–2.3 e 3.1 em Windows/Linux. VALIDADOR — Cenários de integração do spec e evidências dos resultados.

## 5. Configurações · 3.3

- [ ] 5.1 [worker] ALVOS — `app/settings.rs`, `config.rs` e `session.rs`. Conectar nome, qualidade, áudio do PC, abertura com o Windows, cópia e troca de link. Verificar feedback de autosave e que cancelar mantém o link enquanto confirmar o invalida. VALIDADOR — Cenários correspondentes do spec, `just verify` e `just clippy-windows`.

## 6. Áudio de aplicativos · feature 4.1

- [ ] 6.1 [worker] ALVOS — `app/settings.rs` e `app/share.rs` com `audio-por-aplicativo`. Integrar a seção da 3.3 e os apps ativos, resumo e alerta da 1.2 no layout final. Conferir mesmas regras e valores da feature 4.1 nas duas superfícies e alteração a quente. Este grupo pode avançar junto aos itens 3–5. VALIDADOR — Cenários correspondentes do spec, `just verify` e `just clippy-windows`.

## 7. Webcam · 1.2/1.3 e 2.3

- [ ] 7.1 [worker] ALVOS — `app/share.rs`, `app/watch.rs` e faixas da Etapa 3. Adicionar seletor, prévia e indicador CAM nas telas do transmissor e faixa de webcam na 2.3. Verificar tela só, câmera só e ambas, além de bloqueio de iniciar para quinto transmissor com mensagem. VALIDADOR — Cenários correspondentes do spec, `just verify` e `just clippy-windows`.

## 8. Várias transmissões · 2.4–2.6

- [ ] 8.1 [worker] ALVOS — `app/watch.rs`, `viewer.rs`, `playback.rs` e `WatchStats` da Etapa 3. Montar foco/PiP, miniaturas, webcams, TRANSMITIR TAMBÉM, webcam ampliada e painel de som/qualidade. Exercitar troca <1 s no ensaio, retorno à tela, volume por origem e dados de qualidade reais. VALIDADOR — Cenários correspondentes do spec, `just verify` e `just clippy-windows`.

## 9. Degradação · 3.2

- [ ] 9.1 [worker] ALVOS — `app/watch.rs`, `stats.rs` e política das Etapas 2–3. Ligar escada e histerese ao orçamento somado, exibir aviso na 2.6 nos primeiros degraus e 3.2 só no último. Testar ordem, retorno com folga e VOLTAR PARA 1080p60 até a próxima sessão. VALIDADOR — Cenários correspondentes do spec, `just verify` e `just clippy-windows`.
- [ ] 9.2 [codex] ALVOS — 12 pares de referências nas duas plataformas. Executar a jornada visual e comparar layout, hierarquia, cores, fontes, chanfro, pt-BR, ação primária e status textual. Registrar capturas e divergências das referências, além dos ensaios de carga do spec. VALIDADOR — Cenários de integração do spec e evidências dos resultados.

## Referências visuais

| Tela | Referências |
| --- | --- |
| 1.1 | [Imagem](../../../docs/telas/1.1_in_cio_copiar_link/screen.png) · [HTML](../../../docs/telas/1.1_in_cio_copiar_link/code.html) |
| 1.2 | [Imagem](../../../docs/telas/1.2_escolher_tela_webcam/screen.png) · [HTML](../../../docs/telas/1.2_escolher_tela_webcam/code.html) |
| 1.3 | [Imagem](../../../docs/telas/1.3_transmitindo_ao_vivo/screen.png) · [HTML](../../../docs/telas/1.3_transmitindo_ao_vivo/code.html) |
| 2.1 | [Imagem](../../../docs/telas/2.1_aguardando/screen.png) · [HTML](../../../docs/telas/2.1_aguardando/code.html) |
| 2.2 | [Imagem](../../../docs/telas/2.2_conectando/screen.png) · [HTML](../../../docs/telas/2.2_conectando/code.html) |
| 2.3 | [Imagem](../../../docs/telas/2.3_assistindo_1_pessoa/screen.png) · [HTML](../../../docs/telas/2.3_assistindo_1_pessoa/code.html) |
| 2.4 | [Imagem](../../../docs/telas/2.4_v_rias_transmiss_es_at_4/screen.png) · [HTML](../../../docs/telas/2.4_v_rias_transmiss_es_at_4/code.html) |
| 2.5 | [Imagem](../../../docs/telas/2.5_webcam_ampliada/screen.png) · [HTML](../../../docs/telas/2.5_webcam_ampliada/code.html) |
| 2.6 | [Imagem](../../../docs/telas/2.6_udio_e_qualidade/screen.png) · [HTML](../../../docs/telas/2.6_udio_e_qualidade/code.html) |
| 3.1 | [Imagem](../../../docs/telas/3.1_erro_de_conex_o/screen.png) · [HTML](../../../docs/telas/3.1_erro_de_conex_o/code.html) |
| 3.2 | [Imagem](../../../docs/telas/3.2_pc_fraco_ltimo_recurso/screen.png) · [HTML](../../../docs/telas/3.2_pc_fraco_ltimo_recurso/code.html) |
| 3.3 | [Imagem](../../../docs/telas/3.3_configura_es/screen.png) · [HTML](../../../docs/telas/3.3_configura_es/code.html) |

Próximo passo: sessão nova de Codex neste worktree, pedindo: aplicar etapa-6-redesign-ui.
