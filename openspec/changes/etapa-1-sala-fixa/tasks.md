# Tasks

Cada grupo cabe em um lote de até cinco tarefas. As decisões aprovadas estão no [proposal.md](proposal.md#decisões-aprovadas).

Em cada tarefa que mexe em código, o critério de pronto inclui `just verify` e `just clippy-windows`, API pública igual nos gêmeos Windows/Linux e Linux sem GTK/libappindicator. `[worker]` indica o worker da tabela vigente. Os validadores de cenário seguem a [spec](specs/sala-fixa/spec.md).

## 1. Contrato de sala e presença

- [x] 1.1 [worker] ALVOS — Testes de configuração, sessão, gerador, parser e confirmação do app nativo. Criar casos de reinício, parsing e rejeição, rotação confirmada/cancelada e revogação com dados sintéticos. Entregar os casos de mudança falhando antes da implementação. VALIDADOR — Cenários correspondentes do spec, `just verify` e `just clippy-windows`.
- [x] 1.2 [worker] ALVOS — `config.rs`, `session.rs`, `relay.rs`, `viewer.rs` e os pontos que montam a sessão em `app/mod.rs`, `app/linux_ipc.rs` e `main.rs`. Incluir a confirmação no fluxo de compartilhamento em `app/share.rs` e adequar as dicas de colagem em `app/watch.rs`. Persistir ID e token, gerar e aceitar o mesmo convite e implementar rotação após confirmação. Fazer 1.1 passar preservando as asserções. VALIDADOR — Cenários correspondentes do spec, `just verify` e `just clippy-windows`.
- [x] 1.3 [worker] ALVOS — `relay.rs`, `signal.rs`, `session.rs` e `viewer.rs`. Publicar presença retida/LWT separando online e ao vivo; testar offline abrupto, retenção, duplicatas e divergência entre brokers com a política acordada. VALIDADOR — Cenários correspondentes do spec, `just verify` e `just clippy-windows`.
- [x] 1.4 [worker] ALVOS — `viewer.rs`, `app/watch.rs` e `stats.rs`. Implementar espera e reconexão cancelável com atraso crescente e medir a primeira imagem; testar perda transitória e retorno após o dono encerrar e reabrir. VALIDADOR — Cenários correspondentes do spec, `just verify` e `just clippy-windows`.

## 2. Perfil, buffer e decodificação

- [x] 2.1 [worker] ALVOS — `rtc.rs`, `session.rs`, `encoder.rs`, `pipeline.rs`, `viewer.rs` e gêmeos. Ajustar perfil/nível, bitrate, VBV, IDR global da camada e buffer de 30–50 ms; exercitar rajada de PLI/FIR, heartbeat e variação de chegada de frames. VALIDADOR — Cenários correspondentes do spec, `just verify` e `just clippy-windows`.
- [x] 2.2 [worker] ALVOS — `decoder.rs`, `platform/linux/decoder.rs`, `viewer.rs` e `stats.rs`. Implementar DXVA com cópia e equivalente VA-API com retorno a software; testar suporte e recusa do driver e registrar CPU e custo da cópia. VALIDADOR — Cenários correspondentes do spec, `just verify` e `just clippy-windows`.
- [x] 2.3 [codex] ALVOS — Caminho nativo de mídia em Windows e Linux. Medir primeira imagem, 1080p60 com 3–5 espectadores, latência ponta a ponta e engasgos. Reportar CPU e cópia para a decisão do passo 2. VALIDADOR — Cenários de integração do spec e evidências dos resultados.

