# Design

## Context

`viewer.rs` tem um `Watch` com um quadro e estatísticas únicas. A webcam entra hoje como alternativa à tela em `SourceChoice`. `media/webcam.rs` seleciona o modo por `pick_best_mode` e o mini-SFU da Etapa 2 fornece troca no quadro-chave.

## Goals / Non-Goals

**Goals**

Transmitir e assistir a vários participantes em uma sala com foco e uso de recursos controlado.

**Non-Goals**

Implementação da feature 4.1, superfícies Neon Arena e interface de recuperação manual do Modo Leve.

## Decisions

- Estender presença para cada transmissor e vincular faixas à sua origem com identidade estável para a sessão. Cada origem tem um mini-SFU e entrega mídia própria aos peers interessados. A instância ativa do dono arbitra vagas com concessões de prazo renovável. Presença de broker informa disponibilidade, e a admissão exige resposta do dono.
- Manter tela e webcam em faixas identificáveis na negociação e aplicar a cada faixa BWE, IDR, buffer e decoder. Reusar `pick_best_mode`; testar até quatro encoders. Se a GPU recusar a quarta sessão, reduzir a webcam à camada baixa e manter o cálculo de upload combinado.
- Organizar recepção por faixa de vídeo e por origem do Opus de tela. O foco pede alta no quadro-chave, rebaixa o foco anterior e reaproveita o ganho de playback por origem. A soma de `WatchStats` orienta reduzir miniaturas antes do foco; o item 9 do redesign expõe a escada e a intervenção do usuário.

## Risks / Trade-offs

- NVIDIA pode limitar sessões simultâneas → reproduzir o fallback, medir AMD, NVIDIA e Intel.
- Presença eventualmente consistente pode exceder quatro admissões → o teste concorrente precisa cobrir mensagens simultâneas, retenção e partição antes de liberar a etapa.

O ensaio de foco cronometra do clique ao primeiro quadro em alta e separa quadro-chave disponível de espera pelo limitador, mantendo a baixa visível nesse intervalo. A webcam sem tela do mesmo transmissor inicia com os outros áudios mudos e permite ativá-los manualmente. Só a tela do transmissor em foco entra em PiP automático. As [decisões aprovadas](proposal.md#decisões-aprovadas) definem esses cenários.
