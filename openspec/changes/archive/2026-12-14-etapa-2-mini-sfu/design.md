# Design

## Context

`rtc.rs` já guarda BWE por peer, mas `enable_bwe(None)` o desativa e `target_kbps` agrega o pior caso. `session.rs` aciona o pipeline e `WatchStats` ainda serve a uma recepção. As duas plataformas têm gêmeos de encoder e pipeline.

## Goals / Non-Goals

**Goals**

Adaptar a entrega de vídeo e manter a qualidade de quem tem banda e capacidade de decodificação.

**Non-Goals**

Webcam simultânea, limite de transmissores, orçamento de várias faixas, terceira camada e interface final.

## Decisions

- Derivar duas saídas H.264 da mesma captura, com escala para 720p30 no caminho de mídia existente. Manter alta enquanto um peer a usa. Manter o fallback por software com uma saída de 720p30 e indicação de capacidade.
- Habilitar TWCC, NACK/RTX e pacer por peer no str0m. Aplicar troca no quadro-chave e dividir por peer a proteção de descarte até o próximo quadro-chave. Manter o limite de IDR da Etapa 1 por camada.
- Combinar orçamento de upload medido, BWE e pressão de decodificação na decisão por peer. Mede-se ~14 ms/quadro no viewer; após pressão sustentada, pede-se baixa. O comportamento de subida depende da política de sondagem e histerese registrada na proposta.

## Risks / Trade-offs

- Pacer pode voltar a acumular atraso se encoder exceder a estimativa → medir banda restrita, fila e continuidade dos peers saudáveis.
- Software tem custo de CPU → medir o fallback em 720p30 em ambos os SOs.

Condições que alteram o comportamento estão em [Perguntas em aberto](proposal.md#perguntas-em-aberto).
