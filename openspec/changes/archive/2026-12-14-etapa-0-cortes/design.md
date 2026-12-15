# Design

## Context

`main.rs` liga módulos e CLI. `session.rs` ainda inicializa `signal::HttpServer` para o caminho LAN e gera convites via `relay.rs`. `update.rs` usa `preview::{split_url,is_public_ip,join,header}`, `discord::parse_http` e `community::hex`. `config.rs` usa `community::now_secs`; `ctl.rs` e `portal.rs` escrevem `voice::PTT_HELD`. `justfile` referencia `tests/web_prop.test.mjs`.

## Goals / Non-Goals

**Goals**

Preservar a transmissão nativa de tela e câmera durante a retirada das superfícies antigas.

**Non-Goals**

Sala fixa, novo visual, alterações nos parâmetros de mídia e publicação externa.

## Decisions

- Separar os helpers usados por update, relay e config no menor destino compartilhado. Reapontar os testes de HTTP, hash e relógio que ainda cobrem caminhos ativos. Preservar checagem de IP público, validação de origem e hash do update.
- Remover `PTT_HELD` e os comandos e atalhos de PTT. Remover a cópia para `ReplayBuffer::push`, o módulo de replay e seus pontos de entrada. Preservar `send_video`, a captura de áudio do PC e os controles de captura usados durante a transmissão.
- Retirar as rotas e os assets exclusivos do navegador. Preservar o fluxo nativo de oferta/resposta pelos brokers e o caminho de convite nativo operável nesta etapa, antes da sala fixa. Desativar o GitHub Pages, retirar seu workflow e CNAME e usar o GitHub Releases do fork para atualizações e downloads. O domínio personalizado fica para uma etapa posterior.

## Risks / Trade-offs

- Configuração antiga pode conter chaves de features removidas → validar abertura do arquivo e escolhas ainda suportadas.
- O target `web-test` pode depender dos arquivos retirados → ajustar cobertura só onde ela testa os fluxos removidos e preservar `just verify`.

As decisões de escopo estão na [proposta](proposal.md#decisões).
