Orquestrador: Codex · Revisor: agy

# Proposal

## Why

O cliente nativo precisa estar instalado para o convite abrir a sala. A jornada de primeira instalação deve funcionar nos dois papéis sem configuração manual de protocolo.

## What Changes

- Entregar um instalador simples para Windows, compartilhado por quem transmite e por quem assiste. Registrar `instscreen://` e apresentar o link da sala na primeira abertura.
- Validar o deep link na instalação Linux existente e integrar o artefato Windows ao release do fork com aviso MIT preservado.
- Cronometrar a instalação e a primeira transmissão ou recepção por pessoas sem conhecimento técnico.

## Capabilities

### New Capabilities

- `instalacao-e-abertura-de-sala` — Entregar um instalador simples para Windows, compartilhado por quem transmite e por quem assiste. Registrar `instscreen://` e apresentar o link da sala na primeira abertura.

### Modified Capabilities

Nenhuma.

## Impact

Workflow de release, empacotamento Windows, desktop entry Linux, argumentos de `main.rs`, update e entrada nativa no app. A apresentação final do link segue a tela 1.1.

## Fora de escopo

Instalador Linux novo, portal de mídia, lançamento externo e redesenho da primeira abertura.

## Dependências

Depende de `etapa-1-sala-fixa` pelo contrato da URI e de `etapa-0-cortes` pela distribuição do fork, via Etapa 1. O item 4 do redesign usa esta etapa para o teste ponta a ponta de link aberto pelo SO.

## Perguntas em aberto

- Qual formato/ferramenta de instalação e escopo de registro do protocolo são desejados no Windows?
- O fork terá assinatura de código nesta etapa ou o aceite de instalação inclui o aviso SmartScreen?
- O cronômetro de 1 min por pessoa inclui baixar o arquivo e passar pelo SmartScreen? Como medir o tempo de quem assiste quando a sala ainda está aguardando?

## Referências

[Plano de arquitetura](../../../docs/plano-arquitetura.html) (§§4, 9–10) · [Plano de UI](../../../docs/plano-implementacao-ui.md) (§§4, 7).
