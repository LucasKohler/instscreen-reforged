# Roteiro de medição de conexão direta

Roteiro para o Lucas executar **depois do código** da etapa 4, com dois clientes nativos do instScreen em redes reais. O objetivo é registrar tentativas, sucessos, rotas, tempo até o primeiro quadro e motivos de falha da matriz aprovada em 15/12/2026. Não há meta percentual: os números são registrados como forem observados.

Este arquivo é só o roteiro e a tabela em branco; não contém resultados.

## Matriz aprovada

| Cenário | Par de redes | Critério para valer como o cenário |
|---|---|---|
| C1 — fixa × fixa de operadoras distintas | Duas redes de internet fixa, em aparelhos diferentes | As duas redes são de operadoras diferentes. Anote as duas operadoras. |
| C2 — fixa × hotspot de terceira operadora | Uma rede de internet fixa e um celular em modo hotspot | A operadora móvel do hotspot é diferente das duas operadoras fixas do C1 (terceira operadora). Se não houver uma terceira operadora disponível, não substitua por uma das fixas: marque o cenário como não executado. |
| C3 — CGNAT duplo sem IPv6 funcional (se viável) | Duas redes diferentes, ambas atrás de CGNAT e sem IPv6 funcional | Os dois lados precisam estar atrás de CGNAT e sem IPv6 funcionando (desligado no roteador/APN ou comprovadamente indisponível na rede). Se não for possível montar essa condição, marque o cenário como não executado. |

Para cada cenário:

- **Dois clientes nativos** (Windows ou Linux), mesma build do app; não use navegador.
- **Dois sentidos:** A transmite → B assiste, e depois B transmite → A assiste. A e B são os dois aparelhos/redes do par; escolha e anote um rótulo fixo para cada lado.
- **5 sessões por sentido**, total de 10 sessões por cenário (30 no total se os três cenários forem executados).
- **60 s até o primeiro quadro** e, depois que ele aparecer, **mais 30 s de vídeo estável**.
- O tempo começa no instante em que você dispara o assistir no cliente que vai assistir (clique em **Assistir** ou comando equivalente com o convite). O primeiro quadro é a primeira imagem de vídeo exibida no cliente que assiste; não conte o selo **AO VIVO**, o aviso de conexão nem o áudio.

## Preparação

1. Use a mesma build do instScreen nos dois aparelhos. Confira que os dois estão despertos, sem suspensão automática, e feche downloads/jogos/streams que disputem banda.
2. No aparelho que transmite, deixe uma tela ou janela com conteúdo em movimento visível (por exemplo, um relógio com segundos). Use uma tela só, sem webcam nem telas extras, e mantenha o preset/qualidade padrão em todas as sessões.
3. Prepare um cronômetro (pode ser no celular). Em cada sessão você vai marcar o tempo até a primeira imagem e, depois, contar 30 s com o vídeo estável.
4. Antes de começar cada cenário, confirme e anote apenas o necessário na coluna de rede: operadora e tipo de rede (fixa ou hotspot) ou um rótulo neutro como “rede A — CGNAT sem IPv6”. **Nunca anote endereço IP, nome de pessoa, endereço residencial, conta ou dado de assinante.**
5. Para o C3, confirme a condição de cada lado sem guardar o endereço: WAN atrás de CGNAT (faixa compartilhada da operadora) e ausência de IPv6 funcional (IPv6 desligado no roteador/APN ou rede sem IPv6). Se as duas condições não valerem ao mesmo tempo, o cenário não é válido.
6. Conecte cada aparelho à rede do par do cenário. Anote nas observações se UPnP-IGD/NAT-PMP/PCP do roteador está ligado ou desligado; não mude essa configuração no meio das sessões.
7. O convite é secreto: veja [Privacidade dos convites](#privacidade-dos-convites). Ele é transferido só diretamente entre A e B; esta tabela e qualquer relatório nunca recebem o convite.

## Passo a passo de uma sessão

Repita os passos abaixo para cada uma das 5 sessões do sentido atual.

1. **Transmitir:** no aparelho que transmite, abra o instScreen, inicie a transmissão da tela com conteúdo em movimento e confirme que ela está no ar.
2. **Passar o convite:** copie o convite no aparelho que transmite e entregue-o somente ao outro aparelho do teste. Não cole o convite em documento, issue, grupo, commit ou captura de tela.
3. **Preparar quem assiste:** no outro aparelho, feche qualquer transmissão de assistir anterior, cole o convite no campo da aba **Assistir** e deixe o cronômetro pronto.
4. **Iniciar a contagem:** dispare **Assistir** no mesmo instante em que zera o cronômetro. Esse é o tempo zero. Não mexa mais no app durante a janela de observação; deixe o app fazer as tentativas automáticas.
5. **Primeiro quadro (até 60 s):** pare o cronômetro quando a primeira imagem de vídeo aparecer de fato no cliente que assiste. Anote o tempo em segundos, com uma casa decimal se possível. Se o app já mostrar o número da tentativa, anote também. Se o app recusar ou encerrar a sessão antes dos 60 s sem mostrar imagem, considere a sessão falha e vá para o registro em **Código/motivo**.
6. **Sem primeiro quadro em 60 s:** a sessão terminou em falha. Anote `—` em **Tempo ao quadro** e registre em **Código/motivo** “sem primeiro quadro em 60 s” mais o código e a mensagem que o app estiver mostrando.
7. **Estabilidade (30 s):** se o primeiro quadro apareceu em até 60 s, conte 30 s a partir dele sem tocar em nada. A sessão é **sucesso** somente se, durante esses 30 s, a imagem permanecer visível e atualizando e a conexão permanecer ativa.
8. **Falha na estabilidade:** se o vídeo deixar de atualizar, cair ou entrar em reconexão antes de completar os 30 s, marque **Não** e anote em **Código/motivo** o que aconteceu e o código/motivo exibido pelo app.
9. **Tentativas:** em **Tentativas**, anote o total de tentativas de conexão que o app fez naquela sessão, contando a inicial como 1 e cada nova tentativa automática como mais 1, até o desfecho (primeiro quadro estável ou falha). Se a tela mostrar o número da tentativa, use-o; se mostrar só os avisos de reconexão, conte os ciclos iniciados.
10. **Rota:** em **Rota**, transcreva a rota exibida pelo app quando o vídeo aparece (por exemplo, `IPv6 direto`, `IPv4 (hole punch)` ou `rede local`). Em sessão sem primeiro quadro, escreva `—`.
11. **Código/motivo:** copie o código ICE (ou o código da falha) e o texto de diagnóstico/motivo em português mostrados pelo app, sem inventar códigos. Se o app distinguir falha inicial e reconexão, registre também essa informação. Se só houver texto, escreva o motivo e “sem código”. Em sucesso sem diagnóstico de falha, escreva `—`.
12. **Fechar a sessão:** pare de assistir/feche a tela do viewer antes da próxima sessão. Espere cerca de 5 s e repita os passos 2 a 12 para completar as 5 sessões. O transmissor pode continuar no ar com o mesmo convite durante essas 5 sessões.
13. **Inverter o sentido:** depois das 5 sessões, pare a transmissão do primeiro aparelho. No segundo aparelho, inicie uma transmissão nova e repita os passos 2 a 12 com os papéis invertidos. Ao terminar o cenário, pare a transmissão e descarte o convite; antes de um novo compartilhamento, gere um novo link no app.

### Observações úteis para preencher

- Anote em **Observações** o número da sessão (`1/5` a `5/5`), qualquer intercorrência (rede caiu, celular esquentou, outro aparelho dormiu) e, no C3, apenas “condição confirmada” ou o motivo de não ter sido possível montar o CGNAT duplo sem IPv6.
- Para o C2, anote as operadoras das duas redes fixas do C1 e a operadora móvel do hotspot; se a móvel for igual a uma delas, o cenário C2 não cumpre a matriz.
- Se um cenário ou sentido não puder nem começar por falta de rede ou aparelho, use a marcação da próxima seção; não force um resultado.

## Cenário não executado, falhas e taxa

### Como marcar cenário não executado

Se o cenário (ou um sentido dele) não puder ser executado porque a rede ou o aparelho não está disponível, escreva na coluna **Sucesso** de cada linha afetada uma das frases exatas:

- `NÃO EXECUTADO — rede indisponível`
- `NÃO EXECUTADO — aparelho indisponível`

Nas colunas de resultado **Operadoras ou identificação da rede**, **Tentativas**, **Tempo ao quadro**, **Rota** e **Código/motivo**, escreva `—`; em **Data**, registre o dia da verificação; em **Observações**, explique brevemente qual rede ou aparelho faltou. Essas linhas **não** contam como sucesso nem como falha e ficam fora do denominador da taxa. Use essa marcação somente para sessão que não chegou a começar; se a sessão começou (o **Assistir** foi disparado) e falhou, ela é uma falha (**Não**) e entra na contagem.

### Como contabilizar

- **Sessão executada** = linha com `Sim` ou `Não` na coluna Sucesso. Linhas `NÃO EXECUTADO` ficam de fora.
- **Sucesso** = `Sim` somente quando o primeiro quadro aparece em até 60 s **e** o vídeo fica estável por 30 s depois dele.
- **Falha** = todo `Não`: primeiro quadro fora do prazo, interrupção do vídeo nos 30 s de observação, recusa ou encerramento pelo app. Conte **uma falha por sessão**, mesmo que o app tenha feito várias tentativas dentro dela; as tentativas vão na coluna **Tentativas**.
- **Taxa de sucesso** = sucessos ÷ (sucessos + falhas) × 100, calculada por cenário, por sentido e no total geral. Informe também os valores absolutos no formato `sucessos/executadas (taxa%)`. Se não houver nenhuma sessão executada, escreva “sem sessões executadas” e não calcule taxa.
- Não há meta percentual nem julgamento de aprovado/reprovado por taxa neste roteiro: reporte apenas o observado.

### Formato do resumo (preencher só depois da coleta)

```text
C1 · A transmite → B assiste: executadas __ | sucessos __ | falhas __ | tentativas __ | taxa __%
C1 · B transmite → A assiste: executadas __ | sucessos __ | falhas __ | tentativas __ | taxa __%
C2 · A transmite → B assiste: executadas __ | sucessos __ | falhas __ | tentativas __ | taxa __%
C2 · B transmite → A assiste: executadas __ | sucessos __ | falhas __ | tentativas __ | taxa __%
C3 · A transmite → B assiste: executadas __ | sucessos __ | falhas __ | tentativas __ | taxa __%
C3 · B transmite → A assiste: executadas __ | sucessos __ | falhas __ | tentativas __ | taxa __%
Total: executadas __ | sucessos __ | falhas __ | tentativas __ | taxa __%
Rotas nas sessões com sucesso: IPv6 direto __ · IPv4 mapeado __ · IPv4 (hole punch/STUN) __ · IPv4 sem distinção no app __ · rede local __ · outra __
Falhas por código/motivo: __
Cenários/sentidos não executados: __
```

## Privacidade dos convites

- **Nunca escreva** nesta tabela, neste arquivo ou em qualquer relatório/issue/commit/grupo: o convite, o link nativo, o código ou segredo da sala, chaves, credenciais, endereços IP ou dados de acesso.
- Transfira o convite somente do aparelho que transmite para o aparelho que assiste, pelo app ou por mensagem direta entre os dois. Não mande para grupos, não deixe em captura de tela e não use o convite em outro teste.
- Se precisar de captura de tela ou gravação para evidência, corte ou cubra o campo do convite e qualquer lugar que mostre o link.
- Ao terminar cada cenário, pare a transmissão e gere um novo link no app antes de compartilhar de novo; o convite anterior fica revogado. Se um convite vazar por engano, gere um novo link imediatamente e não o registre.
- Na coluna de rede use só operadora/tipo de rede ou um rótulo neutro; não registre endereços de pessoas nem dados de conta.

## Tabela de resultados (em branco)

Preencha uma linha por sessão. `A` e `B` são os dois lados do par; registre em “Operadoras ou identificação da rede” qual operadora/rede cada lado usa. A coluna **Sucesso** aceita `Sim`, `Não` ou uma das frases de `NÃO EXECUTADO` acima.

| Data | Cenário | Operadoras ou identificação da rede | Sentido | Tentativas | Sucesso | Tempo ao quadro (s) | Rota | Código/motivo | Observações |
|---|---|---|---|---|---|---|---|---|---|
| | C1 — fixa × fixa | | A transmite → B assiste | | | | | | sessão 1/5 |
| | C1 — fixa × fixa | | A transmite → B assiste | | | | | | sessão 2/5 |
| | C1 — fixa × fixa | | A transmite → B assiste | | | | | | sessão 3/5 |
| | C1 — fixa × fixa | | A transmite → B assiste | | | | | | sessão 4/5 |
| | C1 — fixa × fixa | | A transmite → B assiste | | | | | | sessão 5/5 |
| | C1 — fixa × fixa | | B transmite → A assiste | | | | | | sessão 1/5 |
| | C1 — fixa × fixa | | B transmite → A assiste | | | | | | sessão 2/5 |
| | C1 — fixa × fixa | | B transmite → A assiste | | | | | | sessão 3/5 |
| | C1 — fixa × fixa | | B transmite → A assiste | | | | | | sessão 4/5 |
| | C1 — fixa × fixa | | B transmite → A assiste | | | | | | sessão 5/5 |
| | C2 — fixa × hotspot | | A transmite → B assiste | | | | | | sessão 1/5 |
| | C2 — fixa × hotspot | | A transmite → B assiste | | | | | | sessão 2/5 |
| | C2 — fixa × hotspot | | A transmite → B assiste | | | | | | sessão 3/5 |
| | C2 — fixa × hotspot | | A transmite → B assiste | | | | | | sessão 4/5 |
| | C2 — fixa × hotspot | | A transmite → B assiste | | | | | | sessão 5/5 |
| | C2 — fixa × hotspot | | B transmite → A assiste | | | | | | sessão 1/5 |
| | C2 — fixa × hotspot | | B transmite → A assiste | | | | | | sessão 2/5 |
| | C2 — fixa × hotspot | | B transmite → A assiste | | | | | | sessão 3/5 |
| | C2 — fixa × hotspot | | B transmite → A assiste | | | | | | sessão 4/5 |
| | C2 — fixa × hotspot | | B transmite → A assiste | | | | | | sessão 5/5 |
| | C3 — CGNAT duplo sem IPv6 | | A transmite → B assiste | | | | | | sessão 1/5 |
| | C3 — CGNAT duplo sem IPv6 | | A transmite → B assiste | | | | | | sessão 2/5 |
| | C3 — CGNAT duplo sem IPv6 | | A transmite → B assiste | | | | | | sessão 3/5 |
| | C3 — CGNAT duplo sem IPv6 | | A transmite → B assiste | | | | | | sessão 4/5 |
| | C3 — CGNAT duplo sem IPv6 | | A transmite → B assiste | | | | | | sessão 5/5 |
| | C3 — CGNAT duplo sem IPv6 | | B transmite → A assiste | | | | | | sessão 1/5 |
| | C3 — CGNAT duplo sem IPv6 | | B transmite → A assiste | | | | | | sessão 2/5 |
| | C3 — CGNAT duplo sem IPv6 | | B transmite → A assiste | | | | | | sessão 3/5 |
| | C3 — CGNAT duplo sem IPv6 | | B transmite → A assiste | | | | | | sessão 4/5 |
| | C3 — CGNAT duplo sem IPv6 | | B transmite → A assiste | | | | | | sessão 5/5 |
