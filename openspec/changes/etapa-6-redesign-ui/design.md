# Design

## Context

`app/theme.rs` já fornece Visuals e fontes; `app/widgets.rs` concentra widgets. Os fluxos atuais vivem em `app/{mod,share,watch,settings}.rs`. As interfaces dependem dos estados produzidos pelos changes de sala, mídia, áudio, rede e instalação.

## Goals / Non-Goals

**Goals**

Oferecer jornadas de transmissão e visualização nativas consistentes com o design Neon Arena.

**Non-Goals**

Port de HTML/Tailwind, substituição de framework, nova lógica de vídeo já atribuída às Etapas 1–3, voz, microfone, chat e social.

## Decisions

- Trocar o tema existente por Neon Arena e centralizar cores, fontes e componentes. Em egui, desenhar chanfros a 45° com `Painter` e sombra em ações primárias e ao vivo. Embutir fontes OFL e manter a estratégia de ícones existente. Os HTMLs Stitch guiam hierarquia e texto.
- Usar `Tela` no roteamento, com 2.4–2.6 como estados e painéis da recepção. Derivar o progresso dos eventos de sinalização, DTLS e quadro decodificado; derivar HUD e status dos estados reais do app.
- Ligar os controles da 1.2 e 3.3 após a integração do change `audio-por-aplicativo` na branch base, incluindo os controles da feature 4.1. Ocultar “Abrir com o Windows” na 3.3 do Linux.
- Usar as saídas das Etapas 2–3 para foco e orçamento somado. A escada rebaixa a camada baixa existente das miniaturas de tela a 360p30, depois pausa as webcams das miniaturas e só no último degrau muda o foco para a camada baixa 360p30; o cartão 3.2 anuncia 360p30 e só aparece depois de confirmar a decodificação 360p30 na tela em foco. Para subir, exigir duas avaliações consecutivas em 60% do orçamento e pelo menos 5 s desde a subida anterior. “Voltar para 1080p60” suspende o automático até sair da tela de assistir.
- Aplicar a escada após a interface de foco, miniaturas e painel de som/qualidade da 8.1, onde os estados de redução aparecem. Executar a verificação visual e de carga final após a integração de áudio, a escada e o ensaio de ativação.

## Risks / Trade-offs

- Mockup e plano escrito divergem na hierarquia da 1.1 → seguir `COPIAR LINK` como ação principal conforme a seção 4 do plano de UI, registrando a diferença em relação ao Stitch.
- Rótulo fixo pode mostrar qualidade incorreta → verificar os rótulos com fallback, bitrate baixo e perda de conexão reais. Em remetente sem GPU a única camada baixa fica em 720p30; o aviso e o painel de qualidade das miniaturas usam a resolução real entregue em vez de anunciar 360p30.

Condições que alteram o comportamento estão em [Perguntas em aberto](proposal.md#perguntas-em-aberto).
