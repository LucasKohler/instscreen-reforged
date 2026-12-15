# Design

## Context

`session.rs` gera sala efêmera, `relay.rs` cifra SDP/ICE e usa três brokers, `viewer.rs` analisa o convite e limita a tentativa, `rtc.rs` encaminha mídia e o decoder Windows entrega quadros em memória ao renderer OpenGL.

## Goals / Non-Goals

**Goals**

Manter convites estáveis para salas nativas e recuperar sessões quando a transmissão volta.

**Non-Goals**

Instalador e registro do protocolo no SO, UI final, mapeamento de porta, segunda camada e interop D3D11–OpenGL.

## Decisions

- Guardar ID e token juntos na configuração existente e concluir a gravação antes de oferecer o convite. Usar `instscreen://sala/<id>#t=<token>` como formato canônico e manter a leitura dos formatos legados. Na troca confirmada, gravar a nova dupla e encerrar o acesso pela antiga, retirando sua presença quando disponível. Cancelar preserva a dupla e a sessão. Usar somente tokens fictícios em testes e manter o token fora dos logs.
- A sala fixa identifica uma transmissão por vez. Enquanto essa transmissão estiver ativa, compartilhamentos adicionais conservam seus convites de sessão independentes. A etapa 3 trata várias fontes na mesma sala.
- Separar presença online da condição ao vivo e reutilizar a cifra do MQTT existente. A presença retida tem validade curta, identificador da instância do dono e revisão de estado. Um LWT afeta só a conexão que o registrou no broker. A confirmação de uma transmissão exige resposta nova e autenticada do dono por qualquer broker. Um aviso antigo ou duplicado não reabre uma sessão. Preservar a mídia enquanto ainda chega, manter o último quadro após perda transitória e tentar recuperar com espera crescente e cancelável.
- Configurar o único encoder da etapa com os valores da seção 5.2. Agregar PLI/FIR e o IDR de segurança numa janela de 1 s por camada, reiniciando o relógio de segurança ao emitir um IDR. Preservar o heartbeat de tela parada e medir primeira imagem, fps e latência com o buffer do viewer.
- Configurar o VBV/CPB de 1–2 quadros no Media Foundation e no VA-API. No Linux sem aceleração de codificação, manter o OpenH264 com controle de taxa e descarte de quadros, pois a API usada não expõe a profundidade do VBV.
- Usar Media Foundation + D3D11 com cópia no Windows e o equivalente VA-API no Linux, com fallback em software e API pública comum. Interop D3D11–OpenGL fica condicionado aos dados de CPU e cópia.

## Risks / Trade-offs

- Retained e LWT podem chegar em ordem diferente entre brokers → testar divergência e aplicar a política acordada na proposta.
- A cópia por quadro pode limitar o ganho → colher métricas separadas de CPU e cópia.

Os parâmetros de aceite e o limiar para avaliar a interoperabilidade estão nas [Decisões aprovadas](proposal.md#decisões-aprovadas).
