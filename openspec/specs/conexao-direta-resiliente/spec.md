# Conexão direta resiliente

## Purpose

Aumentar a chance de conexão direta e tornar as falhas de sinalização e ICE acionáveis.

## Requirements

### Requirement: Rotas diretas

O app SHALL priorizar IPv6 direto, usar candidato de porta mapeada quando disponível e recorrer ao hole punch IPv4 por STUN.

#### Scenario: Sem IPv6

- **WHEN** O roteador concede mapeamento por UPnP-IGD ou NAT-PMP/PCP
- **THEN** A porta é anunciada no ICE e o caminho direto pode ser selecionado; se o mapeamento falhar, STUN continua disponível.

### Requirement: Broker de reserva

A descoberta SHALL continuar por MQTT público ao perder brokers e publicar somente sinalização/presença cifradas.

#### Scenario: Primários indisponíveis

- **WHEN** Os brokers principais estão indisponíveis e a reserva está acessível aos participantes
- **THEN** A reserva permite a negociação e o áudio/vídeo segue direto entre os clientes.

### Requirement: Falha direta diagnosticável

O app SHALL expor falha de conexão direta, código ICE, tentativa e ação de tentar novamente.

#### Scenario: CGNAT dos dois lados

- **WHEN** IPv6, portas mapeadas e furação IPv4 são indisponíveis
- **THEN** Uma falha reproduzível informa a limitação da rede e permite tentar de novo.

#### Scenario: Medição em operadoras distintas

- **WHEN** Pares reais tentam conexão em operadoras diferentes
- **THEN** O teste registra total de tentativas, conexões bem-sucedidas, rotas e motivos das falhas.
