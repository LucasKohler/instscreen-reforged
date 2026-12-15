Orquestrador: Codex · Revisor: agy

# Proposal

## Why

A base ainda carrega fluxos web e sociais que a arquitetura do fork retirou. O primeiro change libera a evolução do app nativo preservando a transmissão já disponível.

## What Changes

- **BREAKING** Remover viewer e transmissão pelo navegador, comunidade, voz, chat, arquivos, Discord, previews, replay, sons associados, companion, clipes, imagem da área de transferência e thumbnails dos fluxos cortados.
- Extrair primeiro os utilitários ainda usados. Remover o replay pela ramificação que copia os quadros para clipes. Atualizar as referências do fork e preservar o aviso MIT do Eduardo Tai.
- Validar no app nativo tela, webcam e recepção com áudio do PC após os cortes.

## Capabilities

### New Capabilities

- `transmissao-nativa` — Remover viewer e transmissão pelo navegador, comunidade, voz, chat, arquivos, Discord, previews, replay, sons associados, companion, clipes, imagem da área de transferência e thumbnails dos fluxos cortados.

### Modified Capabilities

Nenhuma.

## Impact

CLI, módulos Rust e seus gêmeos, testes Rust e web, Pages e atualização do fork.

## Fora de escopo

Sala fixa, novo visual, alterações nos parâmetros de mídia, domínio personalizado nesta etapa e publicação externa.

## Dependências

Nenhuma. Precede a sala fixa e a integração do áudio por aplicativo. O viewer nativo precisa continuar funcionando durante a transição.

## Decisões

- Remover o PTT por completo, incluindo `PTT_HELD`, seus comandos e atalhos.
- Remover o replay por completo, incluindo o buffer, a geração de MP4 e os controles do recurso. Preservar a captura, o envio nativo de vídeo ao vivo e o áudio do PC.
- Desativar o GitHub Pages do fork, incluindo o workflow de publicação e o CNAME.
- Definir o domínio personalizado depois. O atualizador e os downloads devem apontar para o GitHub Releases do fork.

## Referências

[Plano de arquitetura](../../../docs/plano-arquitetura.html) (§§8–10) · [Plano de UI](../../../docs/plano-implementacao-ui.md) (§5).
