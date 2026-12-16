# Spec Delta

## Purpose

Permitir que pessoas instalem o mesmo cliente e entrem em uma sala a partir do convite.

## ADDED Requirements

### Requirement: Um instalador Windows

A distribuição SHALL oferecer o mesmo instalador Windows `.exe` sem assinatura de código a transmissor e espectador, preservar o aviso MIT e instalar o cliente e registrar a URI para o usuário atual.

#### Scenario: Máquina Windows limpa

- **WHEN** Uma pessoa instala o app e clica em um `instscreen://sala/…` válido
- **THEN** O SO entrega o convite ao cliente e ele abre diretamente a sala.

#### Scenario: Atualização e desinstalação

- **WHEN** A pessoa atualiza e depois desinstala o cliente instalado para o usuário atual
- **THEN** A URI abre o cliente atualizado até a desinstalação, que remove o registro pertencente à instalação.

### Requirement: Ativação Linux

A instalação Linux existente SHALL encaminhar `instscreen://` ao mesmo fluxo de sala do cliente.

#### Scenario: Desktop entry instalado

- **WHEN** O usuário clica no convite após instalar a integração de desktop Linux
- **THEN** A sala abre no cliente nativo.

### Requirement: Borda da captura de tela no Windows

Ao compartilhar uma tela no Windows, o app SHALL solicitar captura sem a borda de destaque e respeitar a decisão do sistema operacional.

#### Scenario: Captura com e sem permissão

- **WHEN** O usuário inicia uma captura de tela em uma versão do Windows que permite ocultar a borda para aplicativos de desktop
- **THEN** O compartilhamento segue sem a borda se o sistema autorizar. Se o Windows exigir a borda, o compartilhamento segue com a indicação visível.

### Requirement: Primeira transmissão e recepção

Na primeira abertura o app SHALL mostrar o link fixo para copiar e permitir completar a primeira sessão com a meta de menos de um minuto por papel.

#### Scenario: Percursos de transmissão e recepção

- **WHEN** Um transmissor baixa e instala o app, copia o convite e inicia a transmissão, e um amigo baixa e instala o app e abre o convite em uma sala já ao vivo
- **THEN** O tempo do início do download até o início da transmissão ou o primeiro quadro recebido fica abaixo de um minuto para cada percurso, incluindo qualquer interação com o SmartScreen. O resultado registra se houve aviso.

#### Scenario: Um participante disponível

- **WHEN** Só há uma pessoa sem conhecimento técnico disponível para o teste
- **THEN** Ela pode executar os dois percursos em instalações limpas separadas, com o outro lado preparado fora do cronômetro. O resultado registra a ordem dos percursos e que a mesma pessoa fez ambos.

#### Scenario: Sala ainda aguardando

- **WHEN** Em um teste separado, o espectador abre o convite antes de a sala estar ao vivo
- **THEN** O resultado registra à parte o tempo de espera pela sala.
