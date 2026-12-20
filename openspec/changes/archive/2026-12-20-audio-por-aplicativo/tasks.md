# Tasks

Cada grupo cabe em um lote de até cinco tarefas. As decisões em aberto ficam no [proposal.md](proposal.md#perguntas-em-aberto) e precisam ser resolvidas antes das tarefas que delas dependem.

Em cada tarefa que mexe em código, o critério de pronto inclui `just verify` e `just clippy-windows`, API pública igual nos gêmeos Windows/Linux e Linux sem GTK/libappindicator. `[worker]` indica o worker da tabela vigente. Os validadores de cenário seguem a [spec](specs/captura-audio-aplicativos/spec.md).

## 1. Regra e captura

- [x] 1.1 [worker] DEPENDE DE: nada. ALVOS — `src/config.rs`, `src/media/audio.rs`, `src/media/pwmatch.rs` (somente testes). Cobrir migração, padrão, restauração, nomes com caixa variada, processos filhos/adotados e autoexclusão. Entregar casos novos falhando antes da implementação. VALIDADOR — Cenários correspondentes do spec, `just verify` e `just clippy-windows`.
- [x] 1.2 [worker] DEPENDE DE: 1.1. ALVOS — `src/config.rs`, `src/media/audio.rs`, `src/media/pwmatch.rs`, `src/app/mod.rs`, `src/audio.rs`. Migrar as variantes, aplicar regra de processo compartilhada, excluir sempre o próprio app e preservar escolhas de áudio ainda válidas. Fazer 1.1 passar preservando as asserções. VALIDADOR — Cenários correspondentes do spec, `just verify` e `just clippy-windows`.
- [x] 1.3 [worker] DEPENDE DE: 1.2. ALVOS — `src/audio.rs`. Implementar WASAPI EXCLUDE do próprio PID ou INCLUDE por árvore ativa autorizada, notificação de novas sessões, expiração, adotados e `mix_frame`. Exercitar todo o ciclo em Windows e a política acordada para o fallback legado. VALIDADOR — Cenários correspondentes do spec, `just verify` e `just clippy-windows`.
- [x] 1.4 [worker] DEPENDE DE: 1.2. ALVOS — `src/platform/linux/audio.rs`, `src/media/pwmatch.rs`, `src/platform/linux/pw.rs`. Aplicar nomes e próprio PID no PipeWire, manter a captura reconfigurável nos dois twins e confirmar Opus contínuo na troca de filtros e chegada de nós. VALIDADOR — Cenários correspondentes do spec, `just verify` e `just clippy-windows`.

## 2. Controles e verificação real

- [x] 2.1 [worker] DEPENDE DE: 1.3, 1.4. ALVOS — `src/session.rs`, `src/app/mod.rs`, `src/app/settings.rs`, `src/app/share.rs`. Na 3.3, expor modo, lista editável com apps ativos (~2 s) e medidor, lista de chamadas mesmo fechados, adicionar executável, restaurar padrão e instscreen sem toggle. Na 1.2, mostrar apps ativos, resumo e aviso com Excluir. Testar estado desabilitado com áudio do PC desligado. VALIDADOR — Cenários correspondentes do spec, `just verify` e `just clippy-windows`.
- [x] 2.2 [codex] DEPENDE DE: 2.1. ALVOS — verificação manual Windows e Linux (sem alteração de código). Verificar Discord, Zoom/Teams, duas exclusões simultâneas, entrada de app após o início, alteração em transmissão e ausência de reenvio do playback local. Conferir 1.2 e 3.3 nos dois SOs. VALIDADOR — Cenários de integração do spec e evidências dos resultados. (Dispensada pelo Lucas no portão `gate_fb9444c49c40`.)
