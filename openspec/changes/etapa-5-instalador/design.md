# Design

## Context

`.github/workflows/release.yml` publica `instscreen.exe`, tarball Linux e checksums. `update.rs` procura o executável por nome e valida origem e hash. A desktop entry Linux já tem `Exec=instscreen %u` e `x-scheme-handler/instscreen`.

## Goals / Non-Goals

**Goals**

Permitir que pessoas instalem o mesmo cliente e entrem em uma sala a partir do convite.

**Non-Goals**

Instalador Linux novo, portal de mídia, lançamento externo e redesenho da primeira abertura.

## Decisions

- Adicionar o instalador Windows como artefato de release do fork e manter o contrato do binário consumido pelo update. Incluir aviso MIT e cobertura de instalação, atualização e desinstalação para o registro do protocolo. O formato e o escopo de registro dependem da decisão da proposta.
- Registrar a URI para chamar o binário instalado com um argumento e encaminhar a entrada ao parser da Etapa 1, incluindo instalação com espaços no caminho e cliente em execução. Reusar desktop entry e integração Linux; uma URI inválida deve produzir erro sem abrir uma sala errada.
- Usar a sala persistida na primeira abertura e preservar o fluxo de convite até a interface final da Etapa 6. Validar a jornada em instalações limpas com o mesmo pacote Windows para ambos os papéis.

A ativação do convite vem primeiro. O instalador precisa da chamada de linha de comando validada, e a apresentação do convite usa o mesmo fluxo de sala. A verificação integrada vem depois que os dois estiverem prontos.

## Risks / Trade-offs

- SmartScreen pode acrescentar passos → medir a jornada na condição de assinatura escolhida.
- Mudança no release pode quebrar atualização → testar descoberta de artefato e checksum com fixtures.

Condições que alteram o comportamento estão em [Perguntas em aberto](proposal.md#perguntas-em-aberto).
