# Design

## Context

`.github/workflows/release.yml` publica `instscreen.exe`, tarball Linux e checksums. `update.rs` procura o executável por nome e valida origem e hash. A desktop entry Linux já tem `Exec=instscreen %u` e `x-scheme-handler/instscreen`.

## Goals / Non-Goals

**Goals**

Permitir que pessoas instalem o mesmo cliente e entrem em uma sala a partir do convite.

**Non-Goals**

Instalador Linux novo, portal de mídia, lançamento externo e redesenho da primeira abertura.

## Decisions

- Gerar o instalador `.exe` sem assinatura em `packaging/windows/instscreen.iss` e incluí-lo, com SHA-256, na release do fork. Preservar o contrato do `instscreen.exe` consumido pelo update e incluir o aviso MIT no pacote. Usar o modo não administrativo do Inno Setup. [Documentação do Inno Setup](https://jrsoftware.org/inno-setup/documentation/topic_setup_privilegesrequired.htm)
- Registrar `instscreen://` em `HKCU\Software\Classes\instscreen` com o caminho do binário e o argumento da URI entre aspas. Atualizar o registro em reinstalações e removê-lo ao desinstalar se ainda pertencer a essa instalação. Encaminhar a entrada ao parser da Etapa 1, incluindo instalação com espaços no caminho e cliente em execução. Reusar a integração de desktop Linux. Exibir erro se a URI for inválida.
- Usar a sala persistida na primeira abertura e preservar o fluxo de convite até a interface final da Etapa 6. Validar a jornada em instalações limpas com o mesmo pacote Windows para ambos os papéis.
- A captura Windows já solicita a remoção da borda via `GraphicsCaptureSession.IsBorderRequired`. Verificar o efeito visual em uma sessão nova com a preferência de bordas para aplicativos de desktop do Windows 11 permitida e bloqueada. Manter a indicação do sistema quando o Windows exigir e manter a transmissão funcional nos dois casos. A verificação deve registrar a versão do Windows. [Configurações de privacidade do Windows](https://learn.microsoft.com/windows/apps/develop/launch/launch-settings-app) · [Documentação da borda de captura](https://learn.microsoft.com/en-us/uwp/api/windows.graphics.capture.graphicscapturesession.isborderrequired)

A ativação do convite vem primeiro. O instalador precisa da chamada de linha de comando validada, e a apresentação do convite usa o mesmo fluxo de sala. A verificação integrada vem depois que os dois estiverem prontos.

## Risks / Trade-offs

- Registrar a presença ou ausência de aviso do SmartScreen em cada percurso e contar o tempo de interação, desde o início do download. No percurso de transmissão, parar quando a transmissão começar. No percurso de recepção, parar no primeiro quadro da sala já ao vivo. Em um teste com a sala ainda aguardando, medir a espera à parte.
- Com um participante, usar uma instalação limpa por percurso e preparar o outro lado fora do cronômetro. Registrar a ordem dos percursos, pois o primeiro pode familiarizar a pessoa com o instalador.
- Testar a descoberta do executável da atualização e a verificação de checksum com o instalador presente na release.
