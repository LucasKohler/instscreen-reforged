# Tasks

Cada grupo cabe em um lote de até cinco tarefas. As decisões que delimitam o trabalho ficam na [proposta](proposal.md#decisões).

Em cada tarefa que mexe em código, o critério de pronto inclui `just verify` e `just clippy-windows`, API pública igual nos gêmeos Windows/Linux e Linux sem GTK/libappindicator. `[worker]` indica o worker da tabela vigente. Os validadores de cenário seguem a [spec](specs/transmissao-nativa/spec.md).

## 1. Extrair código ainda usado

- [x] 1.1 [worker] ALVOS — `update.rs`, `preview.rs`, `discord.rs`, `relay.rs`, `config.rs`, `platform/clock.rs` e testes existentes. Mover helpers HTTP, `community::hex` e `now_secs` para donos ativos; testar redirects, endereço público, hash e config ilegível com a cobertura preservada. VALIDADOR — Cenários correspondentes do spec, `just verify` e `just clippy-windows`.
- [x] 1.2 [worker] ALVOS — `voice.rs`, `platform/linux/{ctl,portal}.rs`, `replay.rs`, `session.rs`, `config.rs`, `main.rs`, `app/`, `media/encoder.rs`, `platform/paths.rs`, README e testes existentes afetados. Remover PTT e replay por completo, incluindo comandos, atalhos, configuração e o módulo de replay. Preservar a captura de tela, webcam e áudio do PC via Opus. VALIDADOR — Cenários correspondentes do spec, `just verify` e `just clippy-windows`.

## 2. Retirar superfícies e ajustar distribuição

- [x] 2.1 [worker] ALVOS — `main.rs`, `app/`, `media/`, `platform/`, `Cargo.toml` e `src/prop_tests/`. Cortar `community`, `voice`, `voice_host`, `web_bridge`, `files`, `discord`, `preview`, `sounds`, `companion`, `clip`, `clipboard_img`, `thumb`, `app/{chat,server,social,modals,companion,omarchy}`, gêmeos e `platform/secret`; atualizar CLI, dependências e testes exclusivos, mantendo a API dos gêmeos ativos. VALIDADOR — Cenários correspondentes do spec, `just verify` e `just clippy-windows`.
- [x] 2.2 [worker] ALVOS — `web/`, `signal.rs`, `session.rs`, `relay.rs`, `viewer.rs`, `tests/web_prop.test.mjs`, `justfile` e `.github/workflows/pages.yml`. Retirar `index.html`, `servidor.html`, `transmitir.html`, `broadcast.js` e consumidores exclusivos. Retirar o workflow e o CNAME, desativar o GitHub Pages nas configurações do fork e verificar que a publicação foi desativada. Substituir os testes das páginas pelos cenários aplicáveis à sinalização nativa e conferir uma sessão com o convite intermediário no viewer nativo. VALIDADOR — Cenários correspondentes do spec, `just verify` e `just clippy-windows`.
- [x] 2.3 [worker] ALVOS — `update.rs`, `relay.rs`, `signal.rs`, docs e `LICENSE`. Apontar o atualizador e os downloads para o GitHub Releases do fork e retirar referências ao domínio antigo das superfícies que permanecerem. Conferir fixtures, referências aplicáveis e o aviso MIT nos pacotes. VALIDADOR — Cenários correspondentes do spec, `just verify` e `just clippy-windows`.

## 3. Aceite nativo

- [x] 3.1 [codex] Aceite nativo concluído por exceção autorizada por Lucas. No Windows, a tela e a webcam foram recebidas em sessões separadas no viewer nativo, com áudio do PC via Opus no compartilhamento de tela. O aceite presencial em desktop Linux fica dispensado para tarefas deste tipo. No Arch em Docker, foram verificados o viewer nativo com vídeo sintético e o áudio via PipeWire.
