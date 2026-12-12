# Tasks

Cada grupo cabe em um lote de até cinco tarefas. As decisões em aberto ficam no [proposal.md](proposal.md#perguntas-em-aberto) e precisam ser resolvidas antes das tarefas que delas dependem.

Em cada tarefa que mexe em código, o critério de pronto inclui `just verify` e `just clippy-windows`, API pública igual nos gêmeos Windows/Linux e Linux sem GTK/libappindicator. `[worker]` indica o worker da tabela vigente. Os validadores de cenário seguem a [spec](specs/conexao-direta-resiliente/spec.md).

## 1. Rotas, sinalização e diagnóstico

- [ ] 1.1 [worker] ALVOS — `rtc.rs`, `stun.rs`, `netcheck.rs` e dependências de mapeamento previstas no plano. Integrar UPnP-IGD e NAT-PMP/PCP, anunciar candidatos, encerrar mapeamento ao sair e preservar prioridade IPv6 e fallback STUN. Exercitar roteador disponível, indisponível e IPv6 direto. VALIDADOR — Cenários correspondentes do spec, `just verify` e `just clippy-windows`.
- [ ] 1.2 [worker] ALVOS — `relay.rs`, `signal.rs` e `config.rs`. Acrescentar o broker acordado e preservar presença, dedupe e cifragem. Derrubar os primários em teste e observar sinalização pela reserva com mídia direta. VALIDADOR — Cenários correspondentes do spec, `just verify` e `just clippy-windows`.
- [ ] 1.3 [worker] ALVOS — `viewer.rs`, `rtc.rs`, `netcheck.rs` e `app/watch.rs`. Expor falha ICE, código, tentativas e retry conforme a transição acordada. Simular falta de rota direta e verificar o estado consumido pela 3.1. VALIDADOR — Cenários correspondentes do spec, `just verify` e `just clippy-windows`.
- [ ] 1.4 [codex] ALVOS — Operadoras distintas e dois clientes nativos. Executar a matriz real acordada, registrar tentativas, taxa, rotas e motivo de falhas, incluindo CGNAT duplo quando disponível. VALIDADOR — Cenários de integração do spec e evidências dos resultados.

Próximo passo: sessão nova de Codex neste worktree, pedindo: aplicar etapa-4-conexao-robusta.
