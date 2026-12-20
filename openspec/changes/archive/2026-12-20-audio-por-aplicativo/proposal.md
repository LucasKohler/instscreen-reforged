Trilha: Completa
Orquestrador: agy · Revisor: Codex
Dependências novas: nenhuma
Migração: configuração local (config.json — novos campos `audio_excluded_apps` e `audio_app_mode`, migração de `AudioChoice`)

# Proposal

## Why

O áudio de chamada pode voltar para o grupo, e participantes que assistem e transmitem podem reenviar o som que acabaram de receber. A captura precisa aplicar regras por app durante a transmissão.

## What Changes

- Adicionar exclusão editável de apps de chamada e modo de inclusão. Preservar escolhas existentes na migração e manter o instscreen sempre fora da captura.
- Aplicar mudanças e novas sessões de áudio em tempo real, mantendo a faixa Opus. Reusar `mix_frame` no Windows e o seletor de nós PipeWire no Linux.
- Entregar a seção completa de áudio da 3.3 e a lista “Tocando agora”, o resumo e o aviso na 1.2. A lista ativa na 1.2 vem da arquitetura (§2.2). A etapa de redesign integra essas superfícies como item 6.

## Capabilities

### New Capabilities

- `captura-audio-aplicativos` — Adicionar exclusão editável de apps de chamada e modo de inclusão. Preservar escolhas existentes na migração e manter o instscreen sempre fora da captura.

### Modified Capabilities

Nenhuma.

## Impact

`src/config.rs`, `src/media/audio.rs`, `src/audio.rs` e gêmeo Linux (`src/platform/linux/audio.rs`, `src/platform/linux/pw.rs`), `src/media/pwmatch.rs`, `src/app/mod.rs`, `src/app/share.rs`, `src/app/settings.rs`. Referências visuais 1.2 e 3.3 na seção 4 do plano de UI, refinadas pela seção 4.1.

## Fora de escopo

Microfone e voz, camadas de vídeo, ajuste de volume por streamer do viewer e redesign completo.

## Dependências

A integração pós-cortes usa `etapa-0-cortes` para retirar a dependência de `voice`. A lógica de captura/config pode avançar em paralelo. A UI usa os pontos de integração das telas 1.2 e 3.3 e pode avançar junto aos itens 3–5 do redesign, sem depender das Etapas 1–3 de vídeo.

## Decisões fechadas

1. **Windows legado (sem loopback por processo):** priorizar a autoexclusão — desligar a captura do áudio do PC na transmissão e exibir aviso na 1.2 informando que o Windows não separa som por app.
2. **Migração de `AudioChoice`:** preservar o sentido de todas as variantes antigas — `Auto` vira `Exclude` com a lista padrão de apps de chamada; `App(nome)` vira `Include` com `[nome]`; `System` vira `Exclude` com lista vazia (`[]`, excluindo apenas o próprio `instscreen`); `Apps(lista)` vira `Include` com a mesma lista; `Off` permanece desligado preservando `audio_excluded_apps` e `audio_app_mode`.
3. **Toggle unificado ("Tocando agora" vs "Apps de chamada"):** apps presentes nas duas listas compartilham o mesmo estado (por executável, sem distinguir caixa); alternar uma chave atualiza a outra na hora. No modo `Include` ("Só estes apps"), marcar um app de chamada significa incluí-lo de propósito.
4. **Layout da 1.2:** resumo fixo e link `Escolher apps` ficam como na referência; a lista "Tocando agora" é recolhível e abre em `Ver apps`; o aviso âmbar de app de chamada não excluído aparece aberto com botão `Excluir`.

## Referências

[Plano de arquitetura](../../../docs/plano-arquitetura.html) (§§2.2, 9–11) · [Plano de UI](../../../docs/plano-implementacao-ui.md) (§§4.1, 6–7).
