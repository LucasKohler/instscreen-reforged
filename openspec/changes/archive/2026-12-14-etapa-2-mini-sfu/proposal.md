Orquestrador: Codex · Revisor: agy

# Proposal

## Why

O orçamento comum de bitrate faz um espectador com conexão ruim prejudicar os demais. A seleção de camada por pessoa isola esse efeito e permite assistir em hardware mais fraco.

## What Changes

- Codificar a tela em 1080p60 e 720p30. Usar BWE/TWCC, pacer e fila por peer, com mudança de camada no quadro-chave e IDR deduplicado.
- Admitir novas conexões pela parcela de ~70% do upload medido. Adaptar a camada à banda e à capacidade de decodificação do espectador.
- Oferecer codificação H.264 em software limitada a 720p30 quando falta encoder de hardware, com estado observável para aviso.

## Capabilities

### New Capabilities

- `adaptacao-por-espectador` — Codificar a tela em 1080p60 e 720p30. Usar BWE/TWCC, pacer e fila por peer, com mudança de camada no quadro-chave e IDR deduplicado.

### Modified Capabilities

Nenhuma.

## Impact

`rtc.rs`, `session.rs`, `encoder.rs`, `pipeline.rs`, `viewer.rs`, `stats.rs` e gêmeos. A UI 1.2 consome o estado do encoder e a 1.3 consome estatísticas por espectador.

## Fora de escopo

Webcam simultânea, limite de transmissores, orçamento de várias faixas, terceira camada e interface final.

## Dependências

Depende de `etapa-1-sala-fixa`. É pré-requisito do mini-SFU de cada transmissor em `etapa-3-varias-telas-webcam`.

## Perguntas em aberto

Decisões de comportamento aprovadas pelo Lucas:

- Rede por espectador: baixar após 2 s de banda estimada abaixo do bitrate da alta. Subir somente após sondagem daquele espectador com 25% de folga sobre o bitrate da alta por 10 s.
- Decode por espectador: baixar após 2 s acima de 14 ms por quadro e liberar a subida após 10 s abaixo de 11 ms por quadro. As trocas de camada acontecem no quadro-chave.
- Se uma promoção para a alta voltar rapidamente a sobrecarregar o decode daquele espectador, espaçar progressivamente as próximas tentativas. A subida continua sujeita à recuperação de decode, à folga de banda e ao orçamento de upload.
- Admissão: usar cerca de 70% do upload medido e recusar um novo espectador quando nem 720p30 couber no orçamento restante. Se o upload for desconhecido, admitir em 720p30 até o limite de espectadores e só promover quando houver medição suficiente.

A tarefa 1.1 usa OpenH264 para a codificação H.264 em software no Linux, limitada a 720p30.

Lucas dispensou a bancada Linux desta etapa, inclusive a certificação física VA-API. Os requisitos de funcionamento em Linux continuam no spec. A evidência de compilação e testes sintéticos no Arch obtida anteriormente não certifica o hardware.

Lucas aceitou a bancada Windows de 2.1 com a evidência disponível. O ensaio com atraso injetado em um espectador substitui a bancada em máquina fraca física. A validação em um transmissor Windows sem encoder de GPU físico também fica como exceção.

## Referências

[Plano de arquitetura](../../../docs/plano-arquitetura.html) (§§3, 5.2, 5.4–5.5, 9–10) · [Plano de UI](../../../docs/plano-implementacao-ui.md) (§4, telas 1.2 e 1.3).
