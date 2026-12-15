# Tasks

Cada grupo cabe em um lote de até cinco tarefas. As decisões estão no [design.md](design.md#decisions), aprovadas pelo Lucas em 15/12/2026.

Em cada tarefa que mexe em código, o critério de pronto inclui `just verify` e `just clippy-windows`, API pública igual nos gêmeos Windows/Linux e Linux sem GTK/libappindicator. `[worker]` indica o worker da tabela vigente. Os validadores de cenário seguem a [spec](specs/conexao-direta-resiliente/spec.md).

## 1. Rotas, sinalização e diagnóstico

### Onda 1 (em paralelo)

- [x] 1.1 [worker] Integrar UPnP-IGD e NAT-PMP/PCP, anunciar candidatos, encerrar o mapeamento ao sair e preservar prioridade IPv6 e fallback STUN. Exercitar roteador disponível, indisponível e IPv6 direto. ALVOS `src/rtc.rs`, `src/stun.rs`, `src/netcheck.rs`, `src/viewer.rs`, `Cargo.toml`, `Cargo.lock`. DEPENDE DE nada. REF cenário "Sem IPv6" do spec. VALIDADOR `just verify` e `just clippy-windows`.
- [x] 1.2 [worker] Acrescentar a reserva `wss://broker.connectmq.com:8084/mqtt`, ativada quando os três primários falham ou após 5 s sem resposta autenticada. Preservar presença, deduplicação e cifragem, e não tocar em lista de brokers editada pelo usuário. Testar com brokers simulados: primários fora, primários mudos por 5 s, primário que volta e aviso duplicado nos dois caminhos. ALVOS `src/relay.rs`, `src/signal.rs`, `src/config.rs`, função `signal` em `src/viewer.rs`. DEPENDE DE nada. REF cenário "Primários indisponíveis" do spec e Decisions do design.md. VALIDADOR `just verify` e `just clippy-windows`.
- [x] 1.3 [worker] Criar o módulo puro de diagnóstico e nova tentativa, sem rede nem tela: tipo da falha (inicial ou reconexão), código ICE, motivo em pt-BR, número da tentativa, espera de 2/4/8/16/30 s e ação manual que só adianta a próxima tentativa. Testes unitários de cada transição no próprio módulo. Até a 1.4 ligar o módulo, `#[allow(dead_code)]` fica na linha do `mod`. ALVOS `src/conexao.rs`, `src/main.rs`. DEPENDE DE nada. REF `internet_reconnect_delay` e `step_watch_internet_retry` em `src/viewer.rs` (só leitura) e cenário "CGNAT dos dois lados" do spec. VALIDADOR `just verify` e `just clippy-windows`.
- [x] 1.5 [worker] Escrever o roteiro da medição real para o Lucas executar: matriz aprovada, passo a passo por par, o que anotar (tentativas, sucesso, rota, código e motivo) e tabela em branco para os resultados. ALVOS `docs/roteiro-conexao-direta.md`. DEPENDE DE nada. REF cenário "Medição em operadoras distintas" do spec e Decisions do design.md. VALIDADOR o arquivo cobre toda a matriz e não traz segredo de convite.

### Onda 2

- [x] 1.4 [worker] Ligar o módulo da 1.3 ao ciclo de conexão: falha ICE depois de SDP válido e antes do primeiro quadro é falha inicial, e depois do primeiro quadro é reconexão. Sem transmissor, continuar em espera. Expor o estado que a tela 3.1 consome e a ação de tentar de novo, sem tentativas paralelas. Simular falta de rota direta. ALVOS `src/viewer.rs`, `src/rtc.rs`, `src/netcheck.rs`, `src/app/watch.rs`, `src/conexao.rs`, `src/main.rs`. DEPENDE DE 1.1, 1.3. REF cenário "CGNAT dos dois lados" do spec. VALIDADOR `just verify` e `just clippy-windows`.

### Depois do código

- [x] 1.6 [codex] Registrar a decisão sobre a matriz real do roteiro da 1.5. DEPENDE DE 1.2, 1.4, 1.5.

**Exceção autorizada pelo Lucas em 15/12/2026.** A etapa pode ser concluída antes da medição em operadoras distintas. A coleta com outras pessoas será feita em produção, seguindo o [roteiro de medição](../../../../docs/roteiro-conexao-direta.md) e mantendo os critérios do cenário "Medição em operadoras distintas" da spec. Nenhuma sessão da matriz foi registrada até o fechamento desta tarefa.
