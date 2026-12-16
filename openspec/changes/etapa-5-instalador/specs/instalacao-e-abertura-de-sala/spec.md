# Spec Delta

## Purpose

Permitir que pessoas instalem o mesmo cliente e entrem em uma sala a partir do convite.

## ADDED Requirements

### Requirement: Um instalador Windows

A distribuição SHALL oferecer o mesmo instalador Windows a transmissor e espectador, preservar o aviso MIT e registrar a URI para abrir o cliente nativo.

#### Scenario: Máquina Windows limpa

- **WHEN** Uma pessoa instala o app e clica em um `instscreen://sala/…` válido
- **THEN** O SO entrega o convite ao cliente e ele abre diretamente a sala.

### Requirement: Ativação Linux

A instalação Linux existente SHALL encaminhar `instscreen://` ao mesmo fluxo de sala do cliente.

#### Scenario: Desktop entry instalado

- **WHEN** O usuário clica no convite após instalar a integração de desktop Linux
- **THEN** A sala abre no cliente nativo.

### Requirement: Primeira transmissão e recepção

Na primeira abertura o app SHALL mostrar o link fixo para copiar e permitir completar a primeira sessão com a meta de menos de um minuto por papel.

#### Scenario: Duas pessoas leigas

- **WHEN** Um transmissor instala, copia o convite e transmite e um amigo instala e abre o convite em uma sala ao vivo
- **THEN** Cada pessoa completa seu percurso em menos de 1 minuto nas condições de teste acordadas.
