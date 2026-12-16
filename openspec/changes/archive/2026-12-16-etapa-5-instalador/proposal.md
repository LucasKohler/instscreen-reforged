Orquestrador: Codex · Revisor: agy

# Proposal

## Why

O cliente nativo precisa estar instalado para o convite abrir a sala. A jornada de primeira instalação deve funcionar nos dois papéis sem configuração manual de protocolo.

## What Changes

- Entregar um instalador simples para Windows, compartilhado por quem transmite e por quem assiste. Registrar `instscreen://` e apresentar o link da sala na primeira abertura.
- Validar o deep link na instalação Linux existente e integrar o artefato Windows ao release do fork com aviso MIT preservado.
- Validar a captura de tela sem borda amarela no Windows quando o sistema permitir e orientar o usuário sobre a configuração de privacidade.
- Verificar em produção o tempo da instalação até a primeira transmissão ou recepção.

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

## Decisões aprovadas

- Gerar um instalador `.exe` com Inno Setup. A instalação e o registro de `instscreen://` valem para o usuário atual.
- Distribuir o instalador sem assinatura de código nesta etapa e registrar em produção se o SmartScreen apresentou um aviso.
- Medir menos de um minuto por percurso desde o início do download até o início da transmissão ou o primeiro quadro recebido. Incluir o tempo de interação com o SmartScreen. Testar o percurso do espectador com a sala já ao vivo e medir à parte a espera quando a sala ainda estiver aguardando.
- Encerrar as tarefas com a validação local disponível. A validação complementar dos percursos, do SmartScreen e da captura de monitor com e sem permissão para ocultar a borda fica para produção. O teste com participantes foi dispensado.

## Referências

[Plano de arquitetura](../../../docs/plano-arquitetura.html) (§§4, 9–10) · [Plano de UI](../../../docs/plano-implementacao-ui.md) (§§4, 7).
