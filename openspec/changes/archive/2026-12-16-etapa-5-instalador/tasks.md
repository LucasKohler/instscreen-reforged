# Tasks

Cada grupo cabe em um lote de até cinco tarefas. As decisões sobre o instalador e a medição estão na [proposta](proposal.md#decisões-aprovadas).

Em cada tarefa que mexe em código, o critério de pronto inclui `just verify` e `just clippy-windows`, API pública igual nos gêmeos Windows/Linux e Linux sem GTK/libappindicator. `[worker]` indica o worker da tabela vigente. Os validadores de cenário seguem a [spec](specs/instalacao-e-abertura-de-sala/spec.md).

## 1. Distribuição e ativação

- [x] 1.1 [worker] DEPENDE DE — nada. ALVOS — `Cargo.toml`, `src/main.rs`, `src/app/mod.rs`, `src/app/watch.rs`, `src/app/linux_ipc.rs`, `src/platform/linux/ctl.rs`, `src/platform/mod.rs`, `src/platform/windows_activation.rs` e `packaging/linux/instscreen.desktop`. Conectar a URI ao fluxo de sala e à instância em uso. Testar URI inválida e abertura a frio/quente. Conferir o acionamento pelo desktop Linux com o handler instalado. VALIDADOR — Cenários correspondentes do spec, `just verify` e `just clippy-windows`.
- [x] 1.2 [worker] DEPENDE DE — 1.1. ALVOS — `packaging/windows/instscreen.iss`, `.github/workflows/release.yml`, `LICENSE` e `src/update.rs`. Gerar o instalador Inno Setup `.exe` sem assinatura e registrar o protocolo por usuário. Validar instalação em caminho com espaços, atualização do registro e remoção na desinstalação. Conferir pacote, artefato de update e checksum com fixtures. VALIDADOR — Cenários correspondentes do spec, `just verify` e `just clippy-windows`.
- [x] 1.3 [worker] DEPENDE DE — 1.1. ALVOS — `src/app/share.rs` e `src/app/mod.rs`. Mostrar o convite persistido na primeira abertura e permitir copiá-lo para uso na outra máquina. Testar copiar, reabrir e assistir ao acessar o convite. VALIDADOR — Cenários correspondentes do spec, `just verify` e `just clippy-windows`.
- [x] 1.4 [codex] DEPENDE DE — 1.1, 1.2, 1.3. ALVOS — Instalação Windows e integração de desktop Linux. A abertura nativa por convite no Linux foi validada com GIO/Xvfb. Lucas dispensou o teste com participantes e aprovou o encerramento da tarefa. Os tempos dos dois percursos e o comportamento do SmartScreen serão verificados em produção. Esta etapa encerra sem resultados dessas medições.

## 2. Borda da captura no Windows

- [x] 2.1 [worker] DEPENDE DE — nada. ALVOS — `src/capture.rs` e `README.md`. Solicitação de captura sem borda validada em uma janela no Windows 11 23H2 com permissão concedida, com continuidade dos quadros também na sessão em que a borda foi exigida. O README registra a verificação realizada. Lucas aprovou o encerramento da tarefa. A captura de monitor com a permissão concedida e bloqueada será verificada em produção.
