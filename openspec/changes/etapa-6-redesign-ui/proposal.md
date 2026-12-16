Orquestrador: Codex · Revisor: agy

# Proposal

## Why

As jornadas de transmissão e recepção precisam expor sala fixa, qualidade e estados do app nativo com a hierarquia das referências Neon Arena. O tema atual já oferece o ponto de integração em egui.

## What Changes

- Entregar os nove grupos na ordem da seção 6 do plano de UI: tema, roteador, transmissão, recepção, configurações, integração de áudio por app, webcam, várias transmissões e degradação.
- Centralizar Neon Arena em `theme.rs`, reusar egui e usar os pares `screen.png`/`code.html` como referências, com conferência visual em Windows e Linux.
- Integrar o item 6 aos controles da feature 4.1 já planejados separadamente, preservando um único proprietário da captura e da UI de áudio.

## Capabilities

### New Capabilities

- `interface-neon-arena` — Entregar os nove grupos na ordem da seção 6 do plano de UI: tema, roteador, transmissão, recepção, configurações, integração de áudio por app, webcam, várias transmissões e degradação.

### Modified Capabilities

Nenhuma.

## Impact

`src/app/`, fontes OFL em `assets/fonts/`, estados de sessão, mídia e estatísticas. As 12 referências visuais são mapeadas por tela em `tasks.md`.

## Fora de escopo

Port de HTML/Tailwind, substituição de framework, nova lógica de vídeo já atribuída às Etapas 1–3, voz, microfone, chat e social.

## Dependências

Começa por tema e roteador sobre `etapa-0-cortes`. A Etapa 1 abastece os itens 3–5. Itens 4 e 5 usam, respectivamente, os diagnósticos da Etapa 4 e os estados de sala da Etapa 1. O item 4 valida o deep link pelo SO após a Etapa 5. O item 6 usa `audio-por-aplicativo` e pode avançar em paralelo aos itens 3–5. Itens 7–8 exigem Etapa 3 e o item 9 exige Etapas 2–3.

## Perguntas em aberto

- Onde já se esgotou 720p30 das miniaturas, como entregar o degrau de 360p para telas da seção 4 sem adicionar uma terceira camada?
- Qual é a janela/margem para retorno da escada de degradação e como marcar o início da próxima sessão após o override manual?
- A 3.3 prevê “Abrir com o Windows”. Qual comportamento é esperado no Linux (ocultar o campo ou oferecer equivalente)?

## Referências

[Plano de arquitetura](../../../docs/plano-arquitetura.html) (§§5.5, 7.1, 9) · [Plano de UI](../../../docs/plano-implementacao-ui.md) (§§2–7) · [Referências visuais](../../../docs/telas/).
