# Tasks

Cada grupo cabe em um lote de até cinco tarefas. As decisões em aberto ficam no [proposal.md](proposal.md#perguntas-em-aberto) e precisam ser resolvidas antes das tarefas que delas dependem.

Em cada tarefa que mexe em código, o critério de pronto inclui `just verify` e `just clippy-windows`, API pública igual nos gêmeos Windows/Linux e Linux sem GTK/libappindicator. `[worker]` indica o worker da tabela vigente. Os validadores de cenário seguem a [spec](specs/instalacao-e-abertura-de-sala/spec.md).

## 1. Distribuição e ativação

- [ ] 1.1 [worker] ALVOS — `main.rs`, `app/mod.rs`, integração de instância e `packaging/linux/instscreen.desktop`. Conectar a URI ao fluxo de sala e à instância em uso. Testar URI inválida, abertura a frio/quente e acionamento pelo desktop Linux com o handler instalado. VALIDADOR — Cenários correspondentes do spec, `just verify` e `just clippy-windows`.
- [ ] 1.2 [worker] ALVOS — Empacotamento Windows, `.github/workflows/release.yml`, `LICENSE` e `update.rs`. Montar o instalador acordado, registrar handler, validar instalação em caminho com espaços e remoção do registro na desinstalação. Conferir pacote, artefato de update e checksum com fixtures. VALIDADOR — Cenários correspondentes do spec, `just verify` e `just clippy-windows`.
- [ ] 1.3 [worker] ALVOS — `app/share.rs` e `app/mod.rs`. Mostrar o convite persistido na primeira abertura e permitir copiado para uso na outra máquina. Testar copiar, reabrir e assistir ao acessar o convite. VALIDADOR — Cenários correspondentes do spec, `just verify` e `just clippy-windows`.
- [ ] 1.4 [codex] ALVOS — Instalações Windows limpas e verificação Linux. Cronometrar transmitindo e assistindo com pessoas sem conhecimento técnico e registrar cada percurso e a condição de SmartScreen. Validar link nativo no Linux após usar a integração existente. VALIDADOR — Cenários de integração do spec e evidências dos resultados.

Próximo passo: sessão nova de Codex neste worktree, pedindo: aplicar etapa-5-instalador.
