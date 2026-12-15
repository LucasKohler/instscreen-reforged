Orquestrador: Codex · Revisor: agy

# Proposal

## Why

Os convites atuais mudam por sessão, e o viewer tem um limite de tempo para tentar novamente. O link fixo precisa sobreviver ao reinício, e esta etapa estabelece a base de latência do viewer nativo.

## What Changes

- Persistir ID e token da sala e produzir o link estável `instscreen://sala/<id>#t=<token>`. Reutilizar os três brokers públicos com presença retida, Last Will e sinalização cifrada.
- Esperar quando não há transmissão, conectar automaticamente e retomar com espera crescente após interrupções.
- Ajustar H.264, bitrate, VBV, IDR e buffer. Experimentar decodificação por GPU com DXVA no Windows e VA-API no Linux, fallback em software e medição da cópia.

## Capabilities

### New Capabilities

- `sala-fixa` — Persistir ID e token da sala e produzir um link estável `instscreen://sala/…`. Reutilizar os três brokers públicos com presença retida, Last Will e sinalização cifrada.

### Modified Capabilities

Nenhuma.

## Impact

`config.rs`, `session.rs`, `relay.rs`, `signal.rs`, `viewer.rs`, `rtc.rs`, `stats.rs`, `encoder.rs` e `decoder.rs`, incluindo os gêmeos de plataforma. Estados consumidos pelas telas 2.1–2.3 do plano de UI.

## Fora de escopo

Instalador e registro do protocolo no SO, UI final, mapeamento de porta, segunda camada e interop D3D11–OpenGL.

## Dependências

Depende de `etapa-0-cortes`. Entrega o contrato do link para `etapa-5-instalador`, presença/reconexão para `etapa-4-conexao-robusta` e o caminho de mídia base para `etapa-2-mini-sfu`.

## Decisões aprovadas

- O convite mantém o segredo no fragmento `#t=<token>`, com o token alfanumérico de 22 caracteres do gerador atual. O viewer continua aceitando os formatos legados. A rotação confirmada revoga o convite anterior.
- Uma resposta nova e autenticada do dono por qualquer broker basta para confirmar a transmissão. Presença retida orienta a tentativa. O LWT indica a perda da conexão com o broker que o publicou. Com validade expirada e sem resposta, o viewer volta a aguardar. Identificadores de instância e revisão impedem a reaplicação de estados antigos.
- A recuperação sob pedido e o IDR de segurança compartilham o limite de um IDR por segundo por camada. A segurança só pede um quadro após cerca de 10 s sem emissão de IDR.
- Manter o OpenH264 como fallback de codificação no Linux sem aceleração. O controle de taxa e o descarte de quadros preservam a transmissão, com possível variação maior de latência. A exigência de VBV de 1–2 quadros permanece para Media Foundation e VA-API.
- Medir com 3 e 5 espectadores, fonte em movimento e rede adequada, em três rodadas de cinco minutos por configuração. Por espectador, exigir média ≥59 fps, p99 entre quadros novos ≤33,4 ms e nenhuma pausa >100 ms durante a reprodução estável. A meta de latência ponta a ponta é p95 ≤250 ms. Registrar a mediana e o tempo até a primeira imagem, com meta <1 s para a primeira imagem.
- Avaliar a interoperabilidade D3D11–OpenGL se o p95 da cópia GPU–RAM chegar repetidamente a 3 ms ou se uma comparação controlada atribuir à cópia o descumprimento de uma meta de fluidez ou latência.

## Referências

[Plano de arquitetura](../../../docs/plano-arquitetura.html) (§§3–5.5, 7.1, 9–10) · [Plano de UI](../../../docs/plano-implementacao-ui.md) (§§4, 7).
