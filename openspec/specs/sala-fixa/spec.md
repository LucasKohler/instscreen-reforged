# sala-fixa Specification

## Purpose

Manter convites estáveis para salas nativas e recuperar sessões quando a transmissão volta.

## Requirements

### Requirement: Link fixo e revogação

O app SHALL persistir ID e token, reutilizar o convite entre sessões e permitir invalidá-lo pela rotação da sala. O gerador SHALL emitir `instscreen://sala/<id>#t=<token>` com token alfanumérico de 22 caracteres, e o viewer SHALL aceitar também os formatos de convite legados.

#### Scenario: Reinício do dono

- **WHEN** A aplicação reinicia com a configuração salva e outra máquina usa o convite existente
- **THEN** O convite identifica a mesma sala e abre a espera ou a recepção conforme a presença.

#### Scenario: Troca explicitamente confirmada

- **WHEN** O dono confirma gerar outro link
- **THEN** A sala passa a usar o novo convite e o anterior deixa de dar acesso.

#### Scenario: Troca cancelada

- **WHEN** O dono cancela a geração de outro link
- **THEN** A sessão, a dupla salva e o convite atual permanecem os mesmos.

### Requirement: Presença e recuperação

A sinalização MQTT pública SHALL publicar presença retida e LWT e cifrar os dados de presença e negociação com AES-256-GCM. O viewer SHALL tentar se recuperar com espera crescente enquanto o usuário estiver na sala.

#### Scenario: Ausência, transmissão e retomada

- **WHEN** O espectador entra antes do dono transmitir, o dono entra ao vivo, o app encerra abruptamente e depois retorna
- **THEN** O espectador primeiro aguarda, conecta sem intervenção, reconhece o offline e volta a assistir ao retorno. O usuário pode cancelar as tentativas.

#### Scenario: Brokers divergentes

- **WHEN** Um broker entrega presença retida de uma instância antiga ou informa LWT de uma conexão perdida e outro entrega resposta nova e autenticada do dono
- **THEN** A resposta nova confirma a transmissão atual. O aviso retido orienta a tentativa e o LWT afeta apenas a conexão correspondente. Sem resposta nova e com presença expirada, o viewer aguarda.

### Requirement: Perfil de vídeo e latência

O caminho de tela SHALL configurar H.264 Constrained High nível 4.2 sem B-frames, bitrate de 8–12 Mbps para 1080p60 conforme capacidade e buffer de recepção de 30–50 ms. Os encoders Media Foundation no Windows e VA-API no Linux SHALL configurar VBV (CPB) de 1–2 quadros. O fallback Linux com OpenH264 pode usar o controle de taxa do encoder sem configurar a profundidade do VBV.

#### Scenario: Sessão de referência

- **WHEN** A sessão nativa transmite uma fonte em movimento em 1080p60 com rede adequada, com 3 e depois 5 espectadores, em três rodadas de cinco minutos por configuração
- **THEN** Cada viewer mantém média ≥59 fps, p99 do intervalo entre quadros novos ≤33,4 ms e nenhuma pausa >100 ms na reprodução estável. Registra-se o primeiro quadro com meta <1 s e a latência ponta a ponta com p50 informativo e meta p95 ≤250 ms.

### Requirement: Limite de quadros-chave

O transmissor SHALL agregar pedidos PLI/FIR e compartilhar o limite de um IDR por segundo por camada entre pedidos e segurança periódica. A segurança só solicita IDR após cerca de 10 s sem um IDR emitido.

#### Scenario: Pedidos em rajada

- **WHEN** Vários espectadores pedem recuperação na mesma janela de um segundo
- **THEN** Os pedidos compartilham o limite da camada.

### Requirement: Decodificação por hardware

O viewer SHALL usar aceleração de decodificação quando disponível e retornar ao caminho em software se o driver recusar.

#### Scenario: Inicialização por plataforma

- **WHEN** A sessão inicia com DXVA/D3D11 no Windows ou VA-API no Linux e o driver é exercitado com e sem suporte
- **THEN** O viewer entrega quadros nos dois casos e registra CPU e custo da cópia. No Windows, p95 de cópia GPU–RAM ≥3 ms de forma repetida ou falha de fluidez ou latência atribuída à cópia em comparação controlada justificam avaliar a interoperabilidade.
