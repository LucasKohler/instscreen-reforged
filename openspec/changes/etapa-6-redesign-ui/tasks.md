# Tasks

Cada grupo cabe em um lote de até cinco tarefas. As decisões em aberto ficam no [proposal.md](proposal.md#perguntas-em-aberto) e precisam ser resolvidas antes das tarefas que delas dependem.

As Etapas 0–5 já estão na base `749d05e`. As dependências numeradas abaixo são deste change. A 6.1 precisa da integração de áudio por aplicativo disponível na branch base, incluindo os controles da feature 4.1. As referências de `docs/telas/` são insumos de leitura para todas as tarefas.

Em cada tarefa que mexe em código, o critério de pronto inclui `just verify` e `just clippy-windows`, API pública igual nos gêmeos Windows/Linux e Linux sem GTK/libappindicator. `[worker]` indica o worker da tabela vigente. Os validadores de cenário seguem a [spec](specs/interface-neon-arena/spec.md).

## 1. Tema

- [x] 1.1 [worker] ALVOS — `src/app/theme.rs`, `src/app/widgets.rs`, `assets/fonts/Anybody-ExtraBold.ttf`, `assets/fonts/SpaceGrotesk-Regular.ttf`, `assets/fonts/JetBrainsMono-Regular.ttf`, `assets/fonts/Anybody-OFL.txt`, `assets/fonts/SpaceGrotesk-OFL.txt`, `assets/fonts/JetBrainsMono-OFL.txt`, `src/app/mod.rs` (entrada da amostra debug), `README.md` (atribuição OFL). DEPENDE DE — nada. Aplicar tokens, fontes OFL embutidas e widgets `chamfer_button`, `chamfer_frame`, `status_badge` e `hud_stat`. Conferir paleta, foco, 45°, raio, glow e tipografia numa amostra restrita a debug nos dois SOs. VALIDADOR — Cenários correspondentes do spec, `just verify` e `just clippy-windows`.

## 2. Roteador de telas

- [x] 2.1 [worker] ALVOS — `src/app/mod.rs`, `src/app/watch.rs`. DEPENDE DE — nada. Introduzir e usar `Tela` no despacho central com Inicio, Escolher, Transmitindo, Aguardando, Conectando, Assistindo, Erro e Config. Testar rotas, voltar/sair e ausência de navegação para as superfícies cortadas. VALIDADOR — Cenários correspondentes do spec, `just verify` e `just clippy-windows`.

## 3. Fluxo de quem transmite · 1.1–1.3

- [x] 3.1 [worker] ALVOS — `src/app/share.rs`. DEPENDE DE — 1.1, 2.1. Entregar a jornada de um transmissor só de tela. Verificar copiar com feedback ~2 s, selecionar monitor/janela, impedir iniciar sem fonte, mostrar HUD/lista que refletem sessão e parar voltando à 1.1. Ligar aviso do software 720p30 aos estados já integrados da Etapa 2. VALIDADOR — Cenários correspondentes do spec, `just verify` e `just clippy-windows`.

## 4. Fluxo de quem assiste · 2.1–2.3 e 3.1

- [x] 4.1 [worker] ALVOS — `src/app/watch.rs`, `src/viewer.rs`, `src/rtc.rs`, `src/video.rs`. DEPENDE DE — 1.1, 2.1. Ligar espera, conexão por eventos, overlay que some em 3 s, volume/tela cheia/sair, último quadro em perda transitória e erro com retry. Testar transições de presença, negociação e falha com estados das Etapas 1 e 4. VALIDADOR — Cenários correspondentes do spec, `just verify` e `just clippy-windows`.

## 5. Configurações · 3.3

- [x] 5.1 [worker] ALVOS — `src/app/settings.rs`, `src/config.rs`, `src/session.rs`. DEPENDE DE — 1.1, 2.1. Conectar nome, qualidade, áudio do PC, abertura com o Windows (ocultar no Linux), cópia e troca de link. Verificar feedback de autosave e que cancelar mantém o link enquanto confirmar o invalida. VALIDADOR — Cenários correspondentes do spec, `just verify` e `just clippy-windows`.

## 6. Áudio de aplicativos · feature 4.1

- [x] 6.1 [worker] ALVOS — `src/app/settings.rs`, `src/app/share.rs`. DEPENDE DE — 5.1, 7.1. Integrar a seção da 3.3 e os apps ativos, resumo e alerta da 1.2 no layout final. Conferir mesmas regras e valores da feature 4.1 nas duas superfícies e alteração a quente. Aplicar o layout sobre os controles entregues pelo change de áudio, nos pontos já redesenhados pela 5.1 e 7.1. VALIDADOR — Cenários correspondentes do spec, `just verify` e `just clippy-windows`.

## 7. Webcam · 1.2/1.3 e 2.3

- [x] 7.1 [worker] ALVOS — `src/app/share.rs`, `src/app/watch.rs`. DEPENDE DE — 3.1, 4.1. Adicionar seletor, prévia e indicador CAM nas telas do transmissor e faixa de webcam na 2.3. Verificar tela só, câmera só e ambas, além de bloqueio de iniciar para quinto transmissor com mensagem. VALIDADOR — Cenários correspondentes do spec, `just verify` e `just clippy-windows`.

## 8. Várias transmissões · 2.4–2.6

- [x] 8.1 [worker] ALVOS — `src/app/watch.rs`, `src/viewer.rs`, `src/playback.rs`, `src/platform/linux/playback.rs`. DEPENDE DE — 7.1. Montar foco/PiP, miniaturas, webcams, TRANSMITIR TAMBÉM, webcam ampliada e painel de som/qualidade. Exercitar troca <1 s no ensaio, retorno à tela, volume por origem e dados de qualidade reais. VALIDADOR — Cenários correspondentes do spec, `just verify` e `just clippy-windows`.

## 9. Degradação · 3.2

- [x] 9.1 [worker] ALVOS — `src/app/watch.rs`, `src/stats.rs`. DEPENDE DE — 8.1. Ligar escada e histerese ao orçamento somado, exibir aviso na 2.6 nos primeiros degraus e 3.2 só no último. Rebaixar a camada baixa existente das miniaturas de tela para 360p30. Testar ordem, recuperação com 2 avaliações seguidas em 60% do orçamento e pelo menos 5 s entre subidas, e VOLTAR PARA 1080p60 até sair da tela de assistir. VALIDADOR — Cenários correspondentes do spec, `just verify` e `just clippy-windows`.

## Ensaios manuais pós-merge (adiados pelo Lucas em `gate_6234fd85820d` e `gate_25fc44225689`)

- 4.2 [manual/codex] ALVOS — `docs/evidencias-etapa-6-ativacao.md`. DEPENDE DE — 3.1, 4.1. Abrir o convite pelo SO em outra máquina após reiniciar o dono, observar espera e conexão automática. Verificar visualmente 2.1–2.3 e 3.1 em Windows/Linux. VALIDADOR — Cenários de integração do spec e evidências dos resultados.
- 9.2 [manual/codex] ALVOS — `docs/evidencias-etapa-6-redesign-ui.md`. DEPENDE DE — 4.2, 6.1, 9.1. Usar os 12 pares da tabela abaixo. Executar a jornada visual e comparar layout, hierarquia, cores, fontes, chanfro, pt-BR, ação primária e status textual. Registrar capturas e divergências das referências, além dos ensaios de carga do spec. VALIDADOR — Cenários de integração do spec e evidências dos resultados.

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
