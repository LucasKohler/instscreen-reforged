# captura-audio-aplicativos Specification

## Purpose

Compartilhar áudio do PC com regras por aplicativo durante toda a vida da transmissão.

## Requirements

### Requirement: Padrão e migração

A captura SHALL excluir apps de chamada por padrão, reconhecer executáveis sem distinguir caixa, excluir a árvore do instscreen e aceitar modo de inclusão.

#### Scenario: Configuração Auto ou App

- **WHEN** Uma configuração antiga com Auto ou um App é carregada
- **THEN** Auto vira exclusão padrão e App vira inclusão de um executável. O instscreen fica fora em ambos.

#### Scenario: Processo filho e restauração

- **WHEN** Discord PTB ou uma variante Linux prevista usa um processo filho e o usuário restaura o padrão
- **THEN** A chamada continua excluída e a lista volta aos apps de chamada previstos no plano de UI.

### Requirement: Regras atualizadas durante o envio

A captura SHALL aplicar filtro em novas sessões e mudanças das listas sem interromper a faixa Opus.

#### Scenario: Jogo e duas chamadas

- **WHEN** Um jogo e dois apps excluídos produzem áudio e outro app de chamada abre durante a transmissão
- **THEN** O espectador ouve o jogo e nenhuma chamada coberta pela regra; a faixa Opus permanece a mesma.

#### Scenario: Opus recebido na mesma sala

- **WHEN** O transmissor assiste a outra pessoa enquanto compartilha áudio
- **THEN** O som reproduzido pelo próprio instscreen não aparece na sua transmissão.

### Requirement: Controles e aviso

O app SHALL expor modos, lista editável, medidor de nível e resumo da captura nas telas 1.2 e 3.3.

#### Scenario: Chamada ativa fora da exclusão

- **WHEN** Um app de chamada toca e a configuração atual permite capturá-lo
- **THEN** A 1.2 lista os apps ativos, sinaliza o risco e oferece Excluir. A 3.3 exibe apps ativos com atualização de cerca de 2 s e mantém a linha instscreen sem toggle.

#### Scenario: Áudio do PC desligado

- **WHEN** O usuário desliga o áudio do PC
- **THEN** Os controles por app ficam desabilitados.
