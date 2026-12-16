# Tasks

Cada grupo cabe em um lote de até cinco tarefas. As decisões sobre o instalador e a medição estão na [proposta](proposal.md#decisões-aprovadas).

Em cada tarefa que mexe em código, o critério de pronto inclui `just verify` e `just clippy-windows`, API pública igual nos gêmeos Windows/Linux e Linux sem GTK/libappindicator. `[worker]` indica o worker da tabela vigente. Os validadores de cenário seguem a [spec](specs/instalacao-e-abertura-de-sala/spec.md).

## 1. Distribuição e ativação

- [x] 1.1 [worker] DEPENDE DE — nada. ALVOS — `Cargo.toml`, `src/main.rs`, `src/app/mod.rs`, `src/app/watch.rs`, `src/app/linux_ipc.rs`, `src/platform/linux/ctl.rs`, `src/platform/mod.rs`, `src/platform/windows_activation.rs` e `packaging/linux/instscreen.desktop`. Conectar a URI ao fluxo de sala e à instância em uso. Testar URI inválida e abertura a frio/quente. Conferir o acionamento pelo desktop Linux com o handler instalado. VALIDADOR — Cenários correspondentes do spec, `just verify` e `just clippy-windows`.
- [x] 1.2 [worker] DEPENDE DE — 1.1. ALVOS — `packaging/windows/instscreen.iss`, `.github/workflows/release.yml`, `LICENSE` e `src/update.rs`. Gerar o instalador Inno Setup `.exe` sem assinatura e registrar o protocolo por usuário. Validar instalação em caminho com espaços, atualização do registro e remoção na desinstalação. Conferir pacote, artefato de update e checksum com fixtures. VALIDADOR — Cenários correspondentes do spec, `just verify` e `just clippy-windows`.
- [x] 1.3 [worker] DEPENDE DE — 1.1. ALVOS — `src/app/share.rs` e `src/app/mod.rs`. Mostrar o convite persistido na primeira abertura e permitir copiá-lo para uso na outra máquina. Testar copiar, reabrir e assistir ao acessar o convite. VALIDADOR — Cenários correspondentes do spec, `just verify` e `just clippy-windows`.
- [ ] 1.4 [codex] DEPENDE DE — 1.1, 1.2, 1.3. ALVOS — Instalações Windows limpas e integração de desktop Linux. Cronometrar cada percurso com participante sem conhecimento técnico, usando instalações limpas separadas se a mesma pessoa fizer os dois percursos, do início do download até a transmissão ou o primeiro quadro em sala já ao vivo. Incluir a interação com o SmartScreen e registrar se exibiu aviso. Medir separadamente a espera pela sala. Validar link nativo no Linux após usar a integração existente. VALIDADOR — Cenários de integração do spec e evidências dos resultados.

Próximo passo: validação das instalações limpas e percursos cronometrados (1.4).

## 2. Borda da captura no Windows

- [ ] 2.1 [worker] DEPENDE DE — nada. ALVOS — `src/capture.rs` e `README.md`. Verificar a solicitação existente de captura sem borda no Windows 11 e documentar as condições confirmadas. Cobrir uma nova captura de tela com a permissão do sistema concedida e outra com a permissão bloqueada, em ambiente de teste autorizado. Registrar versão do Windows, estado visual da borda e continuidade da transmissão. Se a solicitação existente falhar, registrar a causa antes de propor alterações de captura ou empacotamento. VALIDADOR — Cenário da spec, `just verify` e `just clippy-windows` se houver mudança de código.
