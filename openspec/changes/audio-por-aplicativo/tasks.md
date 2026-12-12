# Tasks

Cada grupo cabe em um lote de até cinco tarefas. As decisões em aberto ficam no [proposal.md](proposal.md#perguntas-em-aberto) e precisam ser resolvidas antes das tarefas que delas dependem.

Em cada tarefa que mexe em código, o critério de pronto inclui `just verify` e `just clippy-windows`, API pública igual nos gêmeos Windows/Linux e Linux sem GTK/libappindicator. `[worker]` indica o worker da tabela vigente. Os validadores de cenário seguem a [spec](specs/captura-audio-aplicativos/spec.md).

## 1. Regra e captura

- [ ] 1.1 [worker] ALVOS — Testes de `config.rs`, `media/audio.rs` e `media/pwmatch.rs`. Cobrir migração, padrão, restauração, nomes com caixa variada, processos filhos/adotados e autoexclusão. Entregar casos novos falhando antes da implementação. VALIDADOR — Cenários correspondentes do spec, `just verify` e `just clippy-windows`.
- [ ] 1.2 [worker] ALVOS — `config.rs`, `media/audio.rs` e `app/mod.rs`. Migrar as variantes, aplicar regra de processo compartilhada, excluir sempre o próprio app e preservar escolhas de áudio ainda válidas. Fazer 1.1 passar preservando as asserções. VALIDADOR — Cenários correspondentes do spec, `just verify` e `just clippy-windows`.
- [ ] 1.3 [worker] ALVOS — `audio.rs` e liberação da captura. Implementar WASAPI EXCLUDE do próprio PID ou INCLUDE por árvore ativa autorizada, notificação de novas sessões, expiração, adotados e `mix_frame`. Exercitar todo o ciclo em Windows e a política acordada para o fallback legado. VALIDADOR — Cenários correspondentes do spec, `just verify` e `just clippy-windows`.
- [ ] 1.4 [worker] ALVOS — `platform/linux/audio.rs`, `media/pwmatch.rs`, `src/platform/linux/pw.rs` e pipeline Opus. Aplicar nomes e próprio PID no PipeWire, manter a captura reconfigurável nos dois twins e confirmar Opus contínuo na troca de filtros e chegada de nós. VALIDADOR — Cenários correspondentes do spec, `just verify` e `just clippy-windows`.

## 2. Controles e verificação real

- [ ] 2.1 [worker] ALVOS — `app/settings.rs`, `app/share.rs` e referências 1.2/3.3. Na 3.3, expor modo, lista editável com apps ativos (~2 s) e medidor, lista de chamadas mesmo fechados, adicionar executável, restaurar padrão e instscreen sem toggle. Na 1.2, mostrar apps ativos, resumo e aviso com Excluir. Testar estado desabilitado com áudio do PC desligado. VALIDADOR — Cenários correspondentes do spec, `just verify` e `just clippy-windows`.
- [ ] 2.2 [codex] ALVOS — Windows e Linux com chamada e jogo. Verificar Discord, Zoom/Teams, duas exclusões simultâneas, entrada de app após o início, alteração em transmissão e ausência de reenvio do playback local. Conferir 1.2 e 3.3 nos dois SOs. VALIDADOR — Cenários de integração do spec e evidências dos resultados.

Próximo passo: sessão nova de Codex neste worktree, pedindo: aplicar audio-por-aplicativo.
