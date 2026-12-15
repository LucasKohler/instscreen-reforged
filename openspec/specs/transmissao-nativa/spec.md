# transmissao-nativa Specification

## Purpose

Preservar a transmissão nativa de tela e câmera durante a retirada das superfícies antigas.

## Requirements

### Requirement: Transmissão após os cortes

O app SHALL transmitir e receber tela ou webcam pelo caminho nativo e manter a captura Opus de áudio do PC.

#### Scenario: Sessões nativas independentes

- **WHEN** Um participante seleciona a tela e, em outra sessão, seleciona a webcam no Windows ou Linux
- **THEN** O viewer nativo recebe quadros nas duas sessões e o áudio do PC do compartilhamento de tela chega quando habilitado.

### Requirement: Superfícies descontinuadas

A distribuição SHALL oferecer compartilhamento pelo app nativo e preservar o aviso de licença MIT original.

#### Scenario: Distribuição do fork

- **WHEN** A distribuição e seus pontos de entrada são inspecionados
- **THEN** A distribuição usa o app nativo, com GitHub Pages desativado e sem entradas para chat, voz, PTT, replay ou social. Atualizações e downloads apontam para o GitHub Releases do fork e o aviso MIT de Eduardo Tai permanece no pacote.

### Requirement: Atualização preservada

O atualizador SHALL continuar validando as origens e a integridade dos artefatos do fork após a extração dos helpers.

#### Scenario: Verificação do artefato

- **WHEN** O atualizador recebe um artefato com hash inválido ou redirecionamento para IP não público
- **THEN** A atualização é recusada.
