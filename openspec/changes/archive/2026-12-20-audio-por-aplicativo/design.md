# Design

## Context

`AudioChoice` tem cinco variantes. `media/audio.rs` concentra regras puras, `mix_frame` e tratamento de processos adotados; o gêmeo Linux usa `LinkManager` com `media/pwmatch.rs`. `app/mod.rs` só condiciona autoexclusão à voz no caminho atual.

## Goals / Non-Goals

**Goals**

Compartilhar áudio do PC com regras por aplicativo durante toda a vida da transmissão.

**Non-Goals**

Microfone e voz, camadas de vídeo, ajuste de volume por streamer do viewer e redesign completo.

## Decisions

- Guardar `audio_excluded_apps: Vec<String>` e `audio_app_mode: Exclude | Include` na configuração, reaproveitando `Apps` para inclusão. Migrar todas as variantes preservando o sentido: `Auto` → `Exclude` (padrão), `App(nome)` → `Include` (`[nome]`), `System` → `Exclude` (`[]`), `Apps(lista)` → `Include` (`lista`), `Off` → desligado mantendo listas/modo. Implementar o mapeamento de executáveis e árvores na lógica pura com casos de maiúsculas e filhos.
- No Windows, usar EXCLUDE da árvore do próprio PID quando a lista adicional estiver vazia. Com exclusões adicionais, enumerar sessões via `IAudioSessionManager2` e receber novas via `IAudioSessionNotification`; abrir INCLUDE por árvore permitida, reaproveitar `adopted()` e misturar com `mix_frame`. Fechar captura expirada. No Windows antigo sem loopback por processo, priorizar a autoexclusão: desligar a captura de áudio do PC na transmissão e exibir aviso na 1.2.
- No Linux, passar nomes e o próprio PID a `Selector::Exclude` e deixar `LinkManager` aplicar a regra aos novos nós. Em ambos, renovar a captura por mudança sem recriar a faixa Opus e aplicar a autoexclusão também no modo Include.
- A 3.3 edita as regras (toggle unificado por executável entre "Tocando agora" e "Apps de chamada"; no modo Include, marcar um app de chamada inclui de propósito), lista sessões ativas e restaura o padrão. A 1.2 mantém resumo fixo + link `Escolher apps`, abre "Tocando agora" em `Ver apps` (recolhível) e exibe o aviso âmbar aberto com botão `Excluir`. Enquanto a UI de destino evolui, integrar pelo estado existente de `app/`, preservando uma origem de configuração e uma implementação por plataforma.

## Risks / Trade-offs

- Processos adotados ou filhos podem escapar da regra → testar árvores sintéticas e chamadas reais no Windows e no Linux.
- Troca de captura pode interromper Opus → verificar continuidade da faixa com exclusão em tempo real.

Decisões de contrato registradas em [Decisões fechadas](proposal.md#decisões-fechadas).
