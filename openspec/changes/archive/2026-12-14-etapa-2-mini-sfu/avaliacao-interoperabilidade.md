# Avaliação de interoperabilidade D3D11–OpenGL

## Evidência de partida

No Bootstrap, o candidato `5df51aa5766e0297b153586d9a523b062e41f555` passou em seis rodadas Windows a 1080p60, com 24 relatórios individuais. O p95 de GPU–RAM chegou a pelo menos 3 ms em 23 relatórios. O intervalo foi de 5,43–8,50 ms com três espectadores e de 2,91–6,40 ms com cinco. Esse resultado atende ao gatilho aprovado na Etapa 1 para avaliar interoperabilidade.

A medição agrupa a cópia para a textura de staging e o `Map` que espera até o quadro ficar disponível à CPU. O renderer ainda carrega os planos Y/UV na GPU depois desse ponto. O p95 ponta a ponta de 57,76–132,54 ms da matriz termina no quadro decodificado, antes de pintar. Os dados justificam testar a remoção do tráfego de ida e volta, mas ainda não estimam o ganho líquido de renderização, pois a sincronização pode mudar de lugar. O controle em software usou outra duração e verificou fallback. A medição VA-API atual mede o mapa do buffer de RAM após o download interno e não serve para comparar o p95 de download com o Windows. Evidências em `%TEMP%/instscreen-etapa-1-lote10/metricas-finais.json`, `matriz-retry-auditoria.json` e `recusa-simulada-7133.json`.

## Caminho a avaliar

- **Windows.** O decoder recebe NV12 por `IMFDXGIBuffer` e respeita o subrecurso do frame. O renderer atual usa eframe/Glow e duas texturas GL de planos em `src/video.rs`. Avaliar primeiro o contexto usado pelo app, o adaptador D3D11 selecionado, a abertura do device e o registro, lock e unlock de uma textura de controle. A máquina lista RTX 4070 Ti e Intel UHD 770, além de adaptadores virtuais. A extensão anunciada e uma textura BGRA funcionando só comprovam o caminho de controle. A saída NV12 real pode ser um subrecurso de textura de decoder com restrições de binding e formato. [Media Foundation e D3D11](https://learn.microsoft.com/en-us/windows/win32/medfound/supporting-direct3d-11-video-decoding-in-media-foundation) · [Flags D3D11](https://learn.microsoft.com/en-us/windows/win32/api/d3d11/ne-d3d11-d3d11_bind_flag) · [WGL_NV_DX_interop2](https://registry.khronos.org/OpenGL/extensions/NV/WGL_NV_DX_interop2.txt)
- **Primeira prova com DXVA real.** Começar por `VideoProcessorBlt` do NV12 decodificado para uma textura BGRA própria, usando o subrecurso e o recorte reais. Obter uma sequência de cores distintas e verificar a leitura GL sob lock, inclusive após trocar a resolução. A amostra do MFT fica viva até o consumo seguro pelo D3D11, com sincronização e ordem no mesmo device. O callback GL recebe a textura BGRA, sem prender o pool do decoder. Um caminho direto com NV12 só ganha crédito se comprovar amostragem dos planos Y e UV do subrecurso real.
- **Se houver protótipo assíncrono.** Usar um ring limitado de texturas próprias. Publicar apenas após a conversão, devolver o slot após unlock e nunca sobrescrever um slot ocupado. Não esperar a UI com os slots do MFT retidos. Após mudança de resolução, minimizar, parar ou cair para staging, retirar a geração antiga da fila, liberar registro WGL no contexto GL dono e só então liberar as texturas registradas. Enquanto o interop estiver indisponível, manter DXVA com cópia. Software continua sendo o fallback para recusa de DXVA.
- **Multi-GPU.** Registrar o LUID do adaptador D3D11 e a identidade do contexto GL. Igualdade de nome é diagnóstico, sem equivaler a uma comparação de LUID. Quando o LUID do GL puder ser consultado por API, validar a igualdade. Sem identificação verificável, não presumir compatibilidade a partir do vendor ou do adaptador padrão. Validar abertura/registro e conteúdo para a combinação usada, mantendo staging se falhar. Intel UHD 770, AMD e o cenário de adaptadores divergentes seguem sem prova.
- **Linux.** O candidato de interoperabilidade é VA-API → DMA-BUF → EGL/GL, condicionado à negociação do FourCC/modificador, strides, offsets e sincronização. As métricas atuais não demonstram um gargalo comparável nem o suporte no hardware alvo. Avaliar em hardware quando houver evidência. [Negociação DMA-BUF em GStreamer](https://gstreamer.freedesktop.org/documentation/additional/design/dmabuf.html)

## Como decidir

1. Comprovar a cadeia de quadros reais antes da bancada. Registrar formato, flags, subrecurso e recorte da amostra, conteúdo efetivamente lido pelo GL, reuso e cleanup. A primeira prova síncrona isola o contrato entre APIs, sem atribuir a ela evidência de cadência ou comportamento da UI.
2. Fazer A/B pareado de staging e interop com a mesma fonte, carga, binário quando possível, driver e configuração do renderer. Medir por ID de quadro, em ambos os caminhos, captura→slot decodificado e captura→retorno do swap de uma janela visível. Uma fence após o draw pode fornecer captura→conclusão GPU como medida separada, sem chamar qualquer desses instantes de exibição física. A referência da Etapa 1 só se compara ao primeiro marco. Registrar p50/p95 dos dois marcos, CPU, quadros novos, pausas e tempo de conversão, lock, draw e swap na thread que os executa. Evitar readback por quadro na medição de desempenho.
3. Propor adoção se houver queda repetível do p95 captura→pós-swap nas rodadas pareadas, acima da variação entre as referências, sem piora repetível da espera na UI nem perda dos critérios de estabilidade da Etapa 1. Testar cor BT.709 e crop, troca real 1080p60↔720p30, janela minimizada, parada/reconexão e recusa de interop com staging funcional. Observar separadamente tempo bruto em `WatchStats` e espera/pressão após slot sob carga de GPU. Verificar descida acima do orçamento aproximado de 14 ms e recuperação com folga sustentada. Se o atrito migrar para o render e ocultar a pressão, manter a integração experimental até acertar o sinal de adaptação, sem somar esperas paralelas como se fossem seriais.
4. Manter a investigação em worktree local. A adoção em produção depende do resultado e de decisão de escopo da proposta da Mini-SFU.

## Prova de capacidade Windows

- O exemplo isolado compilou com MSVC e encerrou com código 0. O contexto eframe/Glow usou WGL e OpenGL 3.3 no driver NVIDIA 621.40. Tanto o renderer GL quanto o device D3D11 usaram a RTX 4070 Ti. O device registrou LUID `0x0:0x00013c22`. O contexto anunciou as duas extensões WGL e abriu o dispositivo de interop.
- D3D11 escreveu a cor da textura BGRA 16×16. O OpenGL, após obter o lock, leu os três pixels de controle como RGBA `[64, 127, 191, 255]`, dentro da tolerância para `[64, 128, 191, 255]`. Unlock, unregister e fechamento do dispositivo passaram. Uma textura NV12 sintética também passou em registro, lock e unlock.
- O resultado confirma a ponte D3D11–OpenGL nesse adaptador e driver. O NV12 sintético ainda deixa em aberto a amostra real do MFT, o subrecurso, a leitura dos dois planos, a cor e o custo da sincronização. A próxima prova deve usar uma amostra real, conservar o caminho de cópia como referência e verificar mudança de resolução.
- A revisão independente confirmou o resultado BGRA estático. O código do resultado primário compara o pixel central; os três pixels coincidem no log. O resultado NV12 vale somente para registro e lock/unlock de uma textura sintética de uma camada. A sonda não amostra os planos e não revela qual bind funcionou. O log desta execução confirma unregister e exclusão GL, embora o veredito NV12 anterior não reflita sozinho todas as falhas de limpeza. A sonda histórica fica preservada. Na próxima prova, falha de limpeza invalida o veredito.
- Fonte em `../etapa2-l1-interop-probe/examples/etapa2_interop_probe.rs` a partir do Bootstrap, SHA-256 `AD64A18287CB75FEA82B7ED28F5862AF1D5406B40BB809817E171668F3CD8A09`. Cópia em `%TEMP%/instscreen-etapa-2-lote1/probe-windows-source.rs`, junto de `probe-windows.out` e `probe-windows-build.log`. Binário SHA-256 `DA5E014717A15051D171D13168AD53D169D1B50F85D145011CBEADF74CD85CA7`.

## Primeira execução com DXVA real

A sonda Windows compilou com MSVC. Na RTX 4070 Ti, o MFT entregou NV12 de 1920×1088 com área visível de 1920×1080, seis elementos de array, flag `BIND_DECODER` e amostras nos subrecursos 1, 3 e 5. O staging de referência distinguiu as cores A/B/A, com diferença de até 2 valores YUV da entrada da fixture. O VideoProcessor aceitou as views diretas e o WGL aceitou registro, lock e unlock em modo READ_ONLY.

Todos os pixels lidos pelo GL vieram zerados. O processo saiu com `0xC0000005` depois da comparação A/B e antes de registrar o retorno de unregister. A execução terminou antes de 720p. A cadeia DXVA→BGRA→GL segue sem aprovação. A prova seguinte vai verificar separadamente o conteúdo BGRA no D3D11, a escrita de controle na textura compartilhada e o ponto da falha de limpeza. O log desta execução está em `%TEMP%/instscreen-etapa-2-lote1/probe-dxva-real-run-attempt2.out` e `.err`.

## Diagnóstico com quatro modos Windows

Na RTX 4070 Ti com driver 621.40, os quatro modos do binário MSVC foram executados em processos separados. Os três controles concluíram com retorno 0.

| Modo | Evidência |
| --- | --- |
| `d3d-only` | O VideoProcessor converteu os subrecursos reais para BGRA, com 3/3 quadros em cada resolução e cor consistente com BT.601. A diferença de até 11 por canal em relação a BT.709 passou pela tolerância anterior. |
| `clear-control` | Cor de controle lida no D3D11 e no GL em 1080p e 720p, com registro após a escrita e limpeza bem-sucedida. |
| `vp-sep` | VP em BGRA própria, CopyResource GPU–GPU para a textura compartilhável, registro READ_ONLY depois da cópia e leitura GL em 6/6 quadros. Houve A/B/A. A sonda conferiu o centro e registrou os outros dois pontos no log. A distinção A/B foi 133 em 1080p e 132 em 720p, ante o mínimo de 40. Unlock, unregister, exclusão GL e fechamento WGL passaram. |
| `real` | A escrita do VP usa uma textura já registrada. Após o primeiro log YUV, o processo encerrou com 0xC0000005 antes de emitir a cor do staging BGRA e sem chegar a unregister. Esse modo adiciona staging na textura registrada e exercita uma sequência diferente da tentativa anterior, que caiu mais tarde. |

A cadeia com uma textura BGRA separada funcionou para DXVA real a 1920×1080 e 1280×720, nessa sequência. O modo aprovado registra por quadro e inclui leitura de controle para a CPU. O resultado comprova o transporte do conteúdo, com custo e estabilidade sob registro persistente ainda em aberto. O caso aprovado mudou a textura de saída do VP e a ordem de registro, além de introduzir duas leituras síncronas D3D11 por staging antes do lock. Os resultados ainda não isolam o efeito dessas mudanças.

Antes de um A/B com renderização, testar o reuso do registro com saída do VP separada e escritas consecutivas sem staging D3D11 antes do lock. Usar controle espacial e sequência DXVA em 1080p→720p→1080p, validar todos os pontos por código e concluir a limpeza em cada formato.

Evidência em `%TEMP%/instscreen-etapa-2-lote1` nos arquivos `probe-dxva-mode-*.out/.err` e `probe-dxva-real-build.log`. Binário `instscreen-probe-dxva-modes.exe`, SHA-256 `D9841444CB07167AB01F6004514AEBF9722CE6CB25F0DBD56BA635408F1ACC21`. Fontes congeladas em `probe-dxva-modes-{main,decoder,etapa2_interop_dxva}.rs`. SHA-256 da sonda `9D6F62F0BAA7903333995BC0F9E1BB8BDCE46FEE697B9D61577504F58A11B927`.

## Revisão independente do diagnóstico

O agy confirmou o transporte 6/6 e registrou nove achados. O campo de cor da sonda selecionou BT.601 e sinalizou xvYCC. A tolerância de ±16 absorveu a diferença para a referência BT.709. A correção deve usar o bit da matriz BT.709 e a faixa 16–235, com saída RGB full. Os valores lidos são consistentes com BT.601. [Campos de cor do VideoProcessor](https://learn.microsoft.com/en-us/windows/win32/api/d3d11/ns-d3d11-d3d11_video_processor_color_space) · [Faixas nominais](https://learn.microsoft.com/en-us/windows/win32/api/d3d11/ne-d3d11-d3d11_video_processor_nominal_range)

O log confirma leituras GL nos seis checkpoints originais. O validador, porém, poderia aprovar um controle GL com pixel de staging após falha de lock, ou completar a sequência com uma mistura de GL e staging. O próximo teste exige sucesso GL por checkpoint, padrão assimétrico para testar recorte e orientação, descritores compatíveis com a dimensão codificada, diagnóstico de offset, verificação do estado GL e marcadores entre operações D3D11 e WGL. Os códigos de saída serão gravados junto da próxima execução. A origem dos crashes anteriores segue indeterminada. Parecer completo em `%TEMP%/instscreen-etapa-2-lote1/agy-revisao-dxva-4modos.md`.

## Prova de registro persistente

No mesmo Windows, RTX 4070 Ti e NVIDIA 621.40, o modo DXVA passou **12/12 quadros e 96/96 pontos** em 1080p→720p→1080p. A sequência alternou dois padrões espaciais, com tolerância de ±5 por canal frente à referência BT.709 limitada. A referência NV12 foi lida em uma passagem separada. O VP usou o subrecurso real e converteu para BGRA própria. A textura compartilhada recebeu a cópia GPU–GPU e permaneceu registrada em READ_ONLY durante os quatro quadros de cada segmento. Houve três registros, 12 locks e unlocks bem-sucedidos, três encerramentos de segmento e fechamento WGL bem-sucedido. O processo saiu com código 0. A fixture demonstrou recorte de 1920×1088 para 1920×1080 com origem (0,0).

O controle D3D11 independente passou 12/12. Nas linhas por segmento desse modo aparece o rótulo genérico de registro READ_ONLY, mas o modo de referência não abre WGL. O controle de padrão D3D11→GL passou 8/8 após corrigir a escrita da textura de upload para `D3D11_MAP_WRITE`. A primeira tentativa do controle havia registrado `FALHOU_PATTERN` apesar do retorno 0. Foram conferidos tanto os vereditos quanto os códigos de saída.

A leitura GL por checkpoint sincroniza a sonda. O resultado comprova reuso em um fluxo síncrono, com a referência D3D11 fora do trecho entre cópia e lock. Ficam em aberto o custo pela UI, a concorrência entre decoder e render, offset de aperture diferente de zero, fallback por cópia intermediária NV12 e outros adaptadores. O caminho segue experimental e a causa das quedas na sonda anterior continua em aberto.

Evidências em `%TEMP%/instscreen-etapa-2-lote1/probe-dxva-persistencia-*`. O JSON `probe-dxva-persistencia-exits.json` arquiva os retornos do binário DXVA/D3D11 SHA-256 `2E9E1F0660C3D3FA255E8A3CD5C9A892C936792A91E587DC19FC06015FB1F696`. O controle corrigido consta em `probe-dxva-persistencia-pattern-retry.*`, binário SHA-256 `31699D672039E0377B67A7CF38D1369FEAA5EEC749BC73B5486FAD4C24B267D6`.

A revisão independente do registro persistente confirmou erro de até 1 por canal frente a BT.709 e igualdade com a referência D3D11 em todos os 96 pontos. O padrão detectou inversão vertical, com rotação de 180° e diferenças cromáticas no padding fora da cobertura. A revisão encontrou sete pontos residuais sem bloquear a bancada. Da sonda para a bancada, o contrato exige interromper reuso se unlock falhar, aguardar conclusão do consumo GL antes de devolver cada slot e sinalizar falhas explicitamente ao processo que coleta o resultado. O parecer está em `%TEMP%/instscreen-etapa-2-lote1/agy-revisao-dxva-persistencia.md`.

## Smoke da bancada com janela visível

O build MSVC de depuração passou sem avisos. A fixture H.264 isolada entregou 60 unidades contínuas, com carimbos monotônicos e IDR inicial. Na RTX 4070 Ti com driver NVIDIA 621.40, rodei staging e interop a 1280×720, 30 fps, dois segundos e checkpoint a cada 15 quadros. Os dois modos apresentaram 60 quadros novos, registraram 60 retornos de swap com a janela visível e passaram nos quatro checkpoints de cor. O staging registrou 60 uploads. O interop registrou 60 locks, 60 unlocks, drenou a geração, desregistrou as três texturas e fechou o dispositivo WGL. Ambos saíram com código 0.

A falha injetada de unlock isolou um slot, drenou a geração e apresentou 58 quadros por staging, com código 10. A falha de registro apresentou 60 quadros por staging e saiu com código 3 por contabilizar uma geração sem registro como drenagem pendente. As falhas injetadas de lock, VP e cópia descartaram um quadro e continuaram no interop, com código 0. Os nomes `registro` e `copia` anunciados no uso foram rejeitados pelo parser, que aceitou `register` e `copy`.

A carga foi gerada separadamente em cada processo a partir do mesmo padrão. A telemetria mediu alimentação da fixture até o slot e até o retorno de `SwapBuffers`. Checkpoints, transição 1080p60↔720p30, minimização e parada/reconexão ainda precisam de verificação antes das rodadas pareadas. Este smoke verifica apresentação e limpeza nos cenários executados. A identidade LUID do contexto GL segue sem prova.

Evidências em `%TEMP%/instscreen-etapa-2-lote1/bancada-ab-{smoke,fallback}-attempt3-*`. O manifesto `bancada-ab-attempt3-hashes.json` registra o SHA-256 do binário e das fontes usadas.

## Fallback, mudança de resolução e janela

A revisão da bancada passou a sequência 1920×1080 a 60 fps, 1280×720 a 30 fps e 1920×1080 a 60 fps. Cada execução alimentou e decodificou 300 quadros. O staging apresentou 297 quadros, o interop apresentou 298, e ambos passaram 19 checkpoints de cor. No interop houve dois reinícios do decoder e duas reaberturas do dispositivo WGL, com as três gerações drenadas sem vazamento e código 0.

Os cinco cenários injetados confirmaram migração para staging com código 10. Registro apresentou 60 quadros por staging, lock, VP e cópia apresentaram 59 cada, e unlock isolou um slot antes de apresentar 58. Nas primeiras execuções de VP e cópia, a janela recebeu o estado de fallback só no resumo final e o veredito saiu 2 apesar dos quadros apresentados. Uma notificação em ordem no canal do decoder corrigiu o contador. As duas execuções seguintes confirmaram a migração e a limpeza.

No cenário de janela a 640×360 e 24 fps, o processo ficou minimizado por 5.015 ms e descartou 120 quadros durante a pausa. Após a restauração, fechou por WM_CLOSE com 94 quadros apresentados e 94 trocas visíveis, uma geração drenada e o dispositivo WGL fechado. Essa execução e as transições acima exercitam parada e reinício locais da bancada.

Evidências em `%TEMP%/instscreen-etapa-2-lote1/bancada-ab-functional1-*`. Para comparar desempenho, falta reproduzir a mesma fixture codificada nos dois caminhos e desativar as leituras de cor em toda a passagem medida.

O `just verify` aprovou a formatação e o Clippy. Nos testes Rust, 261 passaram, um falhou e quatro foram ignorados. O teste de orientação revelou que espelhar P0 produz P1, que o checkpoint também aceita. Os smokes confirmam a apresentação e a limpeza, mas a orientação precisa ser validada de novo com padrões assimétricos. O log completo está em `%TEMP%/instscreen-etapa-2-lote1/bancada-ab-functional1-just-verify.log`.

Com a fixture corrigida, cada fase usa um quadrante marcador no canto superior esquerdo e alterna sua cor a cada quadro. O teste rejeita as inversões horizontal e vertical e a rotação de 180° de ambas as fases. `just verify` passou, com 262 testes Rust aprovados e quatro ignorados. A repetição visível da sequência de resolução passou 10/10 checkpoints no staging e 9/9 no interop. O staging apresentou 300 quadros, o interop apresentou 286 e drenou três gerações. Esses números vêm da passagem de verificação visual. Logs `bancada-ab-orientacao-*` no TEMP da Etapa 2.

## Replay H.264 pareado em janela visível

**Pareamento reprovado na revisão independente.** O shader de interop deixou o uniform `crop` sem atribuição e amostrou apenas o texel `(0,0)` na janela. O checkpoint leu a textura via FBO e deixou passar o erro do desenho. Os números abaixo ficam como registro da execução, com 300 swaps por passagem, sem equivalência visual entre os modos.

No lote 3, a RTX 4070 Ti (driver 621.40) reproduziu 300 AUs a 1280×720, 30 fps, por dez segundos. Usei o mesmo build MSVC de depuração e o mesmo arquivo ISBF para staging (A) e interop (B), na ordem ABBA BAAB. O SHA-256 da fixture, conferido na geração, em cada replay e ao fim, foi `26eed39dacef9ab5b67e9646051754c392a9eeccb6b9f536f6d104bf0df7ea54`.

A passagem funcional registrou 300 swaps e 10/10 checkpoints de cor por modo. No interop, esses checkpoints validaram a textura de entrada do shader. Fixture truncada, largura do arquivo incompatível com o SPS e largura explícita incompatível com o arquivo saíram com código 2 antes da janela. A primeira execução do replay rejeitou o `pic_order_cnt_type=2` emitido pelo encoder. A correção aceitou o tipo 2 e o teste sintético passou a cobri-lo. O `just verify` final passou com 267 testes Rust aprovados e quatro ignorados.

Cada passagem medida apresentou 300 quadros novos com 300 trocas visíveis, zero readbacks, congelamentos, bloqueios de cadência, anel cheio ou canal cheio. Os tempos vêm da alimentação local da AU e terminam no retorno de `SwapBuffers`.

| Par (ordem) | Alimentação → slot p95 A / B (ms) | Slot → swap p95 A / B (ms) | Alimentação → swap p95 A / B (ms) | Queda total B (ms) |
| --- | ---: | ---: | ---: | ---: |
| 1 (AB) | 5,527 / 0,714 | 1,333 / 1,336 | 6,625 / 1,784 | 4,841 |
| 2 (BA) | 7,465 / 0,789 | 1,273 / 1,280 | 8,109 / 2,124 | 5,985 |
| 3 (BA) | 8,680 / 0,722 | 1,143 / 1,274 | 9,543 / 1,768 | 7,775 |
| 4 (AB) | 6,417 / 0,690 | 1,180 / 1,294 | 7,208 / 1,726 | 5,482 |

A menor queda pareada até o swap (4,841 ms) superou a amplitude observada nas referências staging (2,918 ms). O p95 slot → swap subiu de 0,003 a 0,131 ms nos quatro pares. O p95 de cadência variou de 34,507 a 36,323 ms no staging e de 34,379 a 34,517 ms no interop. A CPU máxima amostrada por passagem variou de 0,07% a 0,39% no staging e foi 0,07% nas quatro passagens de interop. No staging, o p95 da transferência GPU–RAM variou de 2,363 a 5,365 ms. No interop, o p95 de VP foi de 0,167 a 0,230 ms e o de lock, de 0,139 a 0,218 ms. As fases individuais têm suas próprias amostras e percentis.

A revisão encontrou também uma corrida no teardown, carimbos de alimentação desvinculados da amostra do MFT, trabalho de GPU pendente depois do swap e realocação por quadro no staging do build de depuração. O parecer enumera 13 achados. A próxima prova depende de validar a cor do back buffer, corrigir ownership e atribuição temporal, e repetir o pareamento em release. A adoção depende ainda da espera sob carga, da adaptação pelo orçamento de 14 ms, de marcos comparáveis à Etapa 1 e do comportamento em outros adaptadores.

Evidências em `%TEMP%/instscreen-etapa-2-lote1/lote3-replay`, incluindo os logs completos, fixture, binário, hashes, `medicoes-resumo.json` e o parecer `agy-revisao-bancada-replay-final.md`. Validador final em `%TEMP%/instscreen-etapa-2-lote1/lote3-replay-attempt3-final-verify.log`.

## Verificação do desenho e encerramento após a correção

A janela de interop passou a aplicar o crop no shader e a verificar a cor no back buffer antes do swap. No replay da mesma fixture a 720p30, staging e interop passaram 10/10 checkpoints e confirmaram a limpeza. A passagem interop sem checkpoints terminou com zero readbacks. A sequência de resolução passou nove checkpoints nas três gerações. A falha injetada de unlock migrou para staging com código 10. Fechar a janela com WM_CLOSE após quatro segundos apresentou 119 quadros antes do fechamento e confirmou a limpeza. Os seis processos abriram janela visível.

O decoder só libera os recursos de GPU após receber confirmação positiva da janela. Em caso de ack negativo, desconexão ou timeout, retém os recursos até a saída do processo e os canais são fechados. Testes unitários exercitam esses desfechos. O `just verify` passou com 270 testes Rust aprovados e quatro ignorados.

Os smokes verificam desenho, fallback e encerramento. O novo pareamento em release depende da atribuição de carimbo pelo MFT e da distinção entre retorno de swap, conclusão de GPU e devolução do slot. Logs, binário, hashes e patches destes smokes ficam em `%TEMP%/instscreen-etapa-2-lote1/lote3-replay/crop-shutdown-v2`.

O parecer formal do agy sobre o snapshot anterior às correções confirmou a reprovação do pareamento com 17 achados (8 altos, 7 médios e 2 baixos). Ainda falta comprovar a drenagem D3D11 e vincular o ack à geração certa durante fallback e troca de resolução, testar o fechamento com quadro pendente e endurecer a validação da fixture e dos argumentos explícitos. O relatório está em `%TEMP%/instscreen-etapa-2-lote1/lote3-replay/agy-revisao-bancada-replay-ctx_aa3d7e2b2bfc.md`.

## Atribuição dos carimbos e fronteiras de medição

O MFT preservou os 300 carimbos submetidos em cada um dos quatro replays visíveis a 720p30, sem saída sem correspondência, duplicata ou entrada sem saída. Staging e interop passaram 10/10 checkpoints nas passagens funcionais. As passagens sem checkpoints terminaram com zero readbacks. A bancada registra o retorno de `SwapBuffers` e, no interop, a devolução do slot após observar a fence GL e confirmar o unlock. O staging inclui o Map síncrono e a cópia de planos antes do slot. Esses marcos medem operações diferentes e nenhum deles comprova apresentação física na tela.

O `just verify` passou com 274 testes aprovados e quatro ignorados. Evidências de smoke em `%TEMP%/instscreen-etapa-2-lote1/lote3-replay/id-fronteiras-v2`. A medição pareada em release segue pendente.

## Drenagem por geração e rollback

Os fallbacks injetados de lock, unlock, VP e cópia passaram com código 10 e confirmação de limpeza. A sequência de resolução drenou 3/3 gerações. Na revisão seguinte, o fallback de registro liberou o anel após rollback confirmado, apresentou 120 quadros por staging e saiu com código 10 sem retenção de recursos. O fechamento por WM_CLOSE durante o replay apresentou 114 quadros até o pedido e drenou a geração com código 0. O descarte com quadro pendente foi exercitado em teste unitário.

O `just verify` passou com 284 testes aprovados e quatro ignorados. Logs, binários e patches em `%TEMP%/instscreen-etapa-2-lote1/lote3-replay/drenagem-v1` e `drenagem-v2`.

### Gate de validação do replay ISBF

- O replay valida o Annex-B de todas as AUs, exige SPS/PPS/IDR na primeira e confronta todos os SPS com a geometria e o formato NV12 progressivo 4:2:0 de 8 bits. Timing VUI fixo precisa corresponder ao FPS inteiro. Timing ausente ou variável em qualquer SPS mantém a cadência como declarada no cabeçalho. Foram necessários ajustes locais de fmt, Clippy e desse último critério.
- O just verify aprovou 295 testes Rust, com 4 ignorados. Staging e interop passaram em janela visível com 300/300 AUs decodificadas em 720p30 e 120/120 em 1080p60. Checkpoints de cor 10/10 por modo na primeira geometria, 4/4 no staging e 3/3 no interop na segunda, onde 1 slot foi descartado. Os quatro encerramentos confirmaram a limpeza.
- Largura explícita ímpar, segmentos explícitos zero, fixture truncada e segunda AU sem start code produziram FALHOU_FIXTURE, exit 2, antes de abrir a janela. Os dois hashes ISBF permaneceram idênticos.
- Logs, binário, fixture 1080p60 e snapshot em %TEMP%/instscreen-etapa-2-lote1/lote3-replay/fixture-gate-v1. Log do gate em %TEMP%/instscreen-etapa-2-lote1/lote3-replay-fixture-gate-final-verify.log. O smoke verificou o replay e o desenho funcional.

### Crop do staging, contexto WGL e adaptador

O recorte NV12 de origem não nula passou nos testes de cópia dos planos Y e UV, incluindo limites de mapeamento e pitch. O just verify passou após ajustes locais de formatação e Clippy, com 303 testes aprovados e quatro ignorados.

Em janela visível, os quatro replays de staging e interop passaram a 720p30 e 1080p60, com os mesmos hashes das fixtures e limpeza confirmada. OpenGL reportou 4.6.0 no driver NVIDIA 621.40, o desenho com GLSL 330 core passou e a consulta à máscara retornou 0x0. A revisão do lote 4 identificou que a chamada FFI passava lista nula ao driver. O rótulo core 3.3 no log ficou sem comprovação. O DXGI reportou a RTX 4070 Ti com LUID 0x0:0x00013c66. A identidade LUID do contexto GL segue sem consulta.

Logs e binário em %TEMP%/instscreen-etapa-2-lote1/lote3-replay/crop-contexto-v1 e log de verificação em %TEMP%/instscreen-etapa-2-lote1/lote3-contexto-final-verify.log. A origem não nula foi exercitada pelo teste de planos NV12. Os replays visíveis usaram as fixtures existentes.

## Pareamento release em janela visível

O lote 4 executou ABBA BAAB em cada geometria (A = staging, B = interop), no mesmo binário MSVC release de `b469067f4175` com o patch `C5609420A4C381C865BF580D044081F72DC67444A47602408743D015C6716BDB`. Cada geometria usou uma fixture ISBF de dez segundos e o mesmo arquivo nas oito passagens. O replay confirmou 300 e 600 AUs e registrou o SHA-256 em cada passagem. As duas fixtures usam a cadência declarada no cabeçalho ISBF, sem confirmação de timing fixo pelo SPS. Os hashes do binário, do patch e das duas fixtures coincidiram no início e no fim.

Os quatro smokes funcionais separados passaram 10/10 checkpoints do back buffer por modo a 720p30. Em 1080p60, staging passou 20/20 com 600 swaps e interop passou 19/19 com 599 swaps. As 24 passagens medidas, incluindo as oito de contenção, tiveram zero readbacks de checkpoints, congelamentos acima de 100 ms e bloqueios acima de 250 ms. Saíram com código 0 e sem fallback, erros de swap ou de atribuição de carimbos MFT. No interop, os swaps contabilizados tiveram lock, unlock e devolução de slot correspondentes, e a geração drenou em cada passagem. A contagem de quadros apresentados precede qualquer interpretação do p95.

| Condição | Geometria | Alimentação→swap p95 staging (ms) | Alimentação→swap p95 interop (ms) | Alimentação→devolução p95 interop (ms) | Diferenças A−B no retorno do swap (ms) |
|---|---|---:|---:|---:|---|
| ABBA BAAB | 720p30 | 3,838–5,540 | 1,697–2,703 | 3,873–5,942 | 3,713 / 1,993 / 1,248 / 3,843 |
| ABBA BAAB | 1080p60 | 6,399–10,003 | 1,618–1,770 | 4,617–7,217 | 6,695 / 4,732 / 6,843 / 8,385 |
| ABBA com contenção | 720p30 | 3,280–4,428 | 1,630–1,753 | 3,158–4,915 | 2,798 / 1,527 |
| ABBA com contenção | 1080p60 | 6,448–6,483 | 1,774–3,377 | 4,853–10,584 | 4,674 / 3,106 |

Sem carga concorrente, staging apresentou todos os quadros. No interop, um replay de 720p30 apresentou 299/300 e dois de 1080p60 apresentaram 599/600, com descarte de quadro antigo. A redução de 1,248 ms coincide com uma dessas rodadas e ficou abaixo da amplitude de 1,702 ms entre as referências staging de 720p30. Em 1080p60, os quatro pares superaram a amplitude de 3,604 ms das referências staging, incluindo os dois pares com um descarte.

Para a passagem de contenção, dois processos interop 1080p60 abriram 500 ms antes de cada processo medido. São replays no mesmo adaptador, com trabalho concorrente de decode e desenho. As medianas por passagem de utilização do decoder, amostradas pelo `nvidia-smi` a cada 500 ms, subiram de 2% para 16–21% nos alvos 720p30 e de 7–13% para 21,5–29% nos alvos 1080p60. As medianas de utilização geral ficaram entre 18% e 32% nas passagens com contenção. Esse cenário exercitou contenção moderada sem saturar a GPU. As duas rodadas interop de 1080p60 sob contenção apresentaram 599 e 598 de 600 quadros. Na segunda, os contadores registraram um descarte de quadro antigo e um anel cheio.

Em 1080p60, o p95 slot→swap foi de 1,257–1,463 ms no staging e 1,183–1,292 ms no interop sem carga concorrente. Sob contenção, as duas passagens interop chegaram a 1,286 e 3,010 ms, com p95 swap→devolução do slot de 9,391 e 1,684 ms, respectivamente. O primeiro marco do staging inclui `Map` síncrono e cópia dos planos. O primeiro marco do interop é a emissão da cópia GPU assíncrona. A devolução do slot após observação da fence GL e unlock confirma a reutilização do recurso. O retorno de `SwapBuffers` tem carimbo próprio. As séries, inclusive conversão, lock, draw, swap, cadência e CPU, estão nos logs por passagem. Cada percentil foi calculado na sua própria série.

O replay local começa na alimentação do MFT. A bancada tem uma janela WGL própria e usa `BenchStats`. A verificação de janela visível usa o estado Win32 e detecta minimização. Esses marcos não demonstram captura→slot, captura→pós-swap, composição física, nem o comportamento sob tráfego WebRTC. O p95 alimentação→devolução do slot chegou a 10,584 ms a 1080p60 sob contenção. Essa amostra é da bancada. O orçamento de aproximadamente 14 ms exige a amostra de decode do viewer em `WatchStats`, acompanhada separadamente da pressão pós-slot. Ainda faltam a queda de camada de um único espectador, a estabilidade dos demais e a recuperação sustentada. Somar percentis de esperas paralelas não forneceria essa medida.

O adaptador D3D11 registrado foi a RTX 4070 Ti com driver 621.40 e LUID 0x0:0x00013c66. O WGL aceitou o intervalo de swap 1. A chamada FFI de criação deixou a lista de atributos nula. A máscara GL retornou 0x0 e o rótulo de perfil core 3.3 ficou sem comprovação. O LUID do contexto GL segue sem consulta. Os resultados cobrem esse caminho nessa máquina. Intel, adaptadores virtuais, execução cruzada entre GPUs e Linux permanecem fora da evidência.

Manter o interop experimental. O menor p95 do replay justifica seguir medindo, mas a pressão no anel, os descartes e o gate de `WatchStats` ainda impedem o aceite em produção. Para decidir adoção, repetir com carimbo real de captura propagado por ID e medir queda e recuperação por espectador sob pressão de decode e render, além do caminho de fallback quando o adaptador não permitir o registro. A implementação do mini-SFU continua dependente das decisões de escopo da proposta.

Evidências em `%TEMP%/instscreen-etapa-2-lote1/lote4-release-20261212-201341`. A pasta contém executável, fixtures, patch, hashes, logs de stdout/stderr, códigos de saída, telemetria NVIDIA, resumo JSON e tabela de fases. Preservar o worktree experimental.


### Parecer independente do release

O agy reviu o snapshot e as evidências e registrou nove achados, quatro altos, três médios e dois baixos. O veredito manteve o replay experimental, com equivalência A/B em aberto, e reprovou a prontidão de produção. Os tempos de alimentação→swap acima descrevem os quadros que chegaram ao swap. O veredito do executável aceitou código 0 com perdas exclusivas do interop. A fence pós-draw foi observada só no interop, onde o carimbo de devolução também inclui a espera até a sondagem e o unlock. O pareamento ainda precisa de uma fronteira comum de conclusão de GPU.

O runner iniciou séries sem aquecimento controlado, com variação de P-state e clocks. Os auxiliares terminaram cerca de 0,3–0,6 s antes do alvo. Isso limita a atribuição de diferenças à contenção. A repetição deve documentar aquecimento e P-state, cobrir toda a janela de medição com a carga concorrente e reprovar o replay medido se houver perdas ou correlação incompleta.

O conversor original sobrescrevia chaves `p95` nas linhas com múltiplas métricas. `medicoes-resumo-corrigido.json` conserva cada p95 sob o nome da sua série, com os percentis pareados e as diferenças da tabela reconferidos nas 44 execuções. O original e os logs brutos ficam preservados. Os contadores de amostras slot→swap da bancada ainda precisam apontar para suas próprias séries.

O parecer integral é `agy-revisao-lote4.md` na pasta de evidências, com SHA-256 `33EE3F60AB3D5D50309612BBE1E3ADA4DC67869B03BD654F46E4EAE76D5DCBD7`. O snapshot do lote 4 permanece congelado.

### Validação dos primeiros ajustes após o parecer

O delta da chamada WGL passou no `just verify` com 303 testes aprovados e quatro ignorados. Quatro smokes release em janela visível confirmaram OpenGL 3.3 core com a máscara 0x1 no driver NVIDIA 621.47. Staging passou nas duas geometrias. Interop confirmou os checkpoints, mas saiu com código 2 nas duas por erros GL na limpeza, apesar dos retornos positivos de unregister. Os resultados deste driver ficam separados da série original e o LUID GL continua sem verificação. Evidências em `wgl-ffi-v1`.

O ajuste de pacing e telemetria foi validado isoladamente sobre a base congelada. O `just verify` passou com 306 testes aprovados e quatro ignorados. Os quatro smokes release apresentaram 300/300 e 600/600 quadros nas duas geometrias e nos dois modos, com todos os checkpoints correspondentes. O replay interop 1080p60 registrou reancoragem após o setup do anel. Na troca 1080p60→720p30→1080p60, o interop apresentou 300 quadros, passou 10/10 checkpoints e drenou 3/3 gerações. As linhas de métricas distinguem os nomes de p50 e p95 e as contagens de slot→swap daquelas que dependem do carimbo de alimentação. A validação isolada usou o contexto do snapshot original. Evidências em `pacing-v1`.

A correção de limpeza evita religar um nome de textura já excluído e preserva a retenção quando unlock ou unregister falha. O conjunto com WGL e pacing passou no `just verify` (307 aprovados, quatro ignorados). Os quatro smokes em OpenGL core 3.3 passaram com 300/300 ou 600/600 trocas visíveis e todos os checkpoints, sem erro GL na limpeza. Registro e unlock injetados usaram staging seguro e saíram 10. A troca de resolução apresentou 300/300 quadros e drenou 3/3 gerações. O snapshot integrado tem commit experimental local `7a7e4fb`, com binário, patch e hashes em `core-pacing-v1`.

O piloto do novo runner em `runner-v2-piloto` verificou o registro de aquecimento e a cobertura da contenção numa passagem staging 1080p60. Os dois replays auxiliares de 24 s já tinham produzido duas linhas de progresso antes da partida do alvo. Ambos chegaram a doze linhas e continuavam ativos ao fim da passagem. Trata-se de uma verificação da execução concorrente. Ainda faltam o gate de perdas, a fronteira de fence simétrica e a nova série pareada.


## Gate estrito de replay ISBF

O commit experimental local `92b9004` usa o total de AUs da fixture validada como denominador e exige a população completa desde a alimentação até o swap visível. A aprovação também exige correspondência única com o feed e amostras correlacionadas nos marcos do caminho escolhido. O `just verify` passou com 314 testes aprovados e quatro ignorados, após dois ajustes de formatação.

No smoke release visível, staging apresentou 300/300 trocas a 720p30 e 600/600 a 1080p60. Interop apresentou 299/300 e 595/600 e saiu 3 nas duas passagens. A primeira teve um descarte de quadro antigo. A segunda teve um descarte de quadro antigo e quatro ocorrências de anel cheio. Todas alimentaram e decodificaram o total de AUs sem erros de correlação do feed. Uma minimização provocada descartou 31 de 300 quadros e saiu 3 com diagnóstico de minimização. A falha de registro injetada manteve o fallback staging seguro e saiu 10. Esses resultados verificam o gate de perdas antes da fence simétrica.

As evidências estão em `%TEMP%/instscreen-etapa-2-lote1/lote5-release-20261213-102001/gate-smoke`. O binário release tem SHA-256 `5CF140C44D584D9EFAA6C8C28C95D37C6E1DBD96029F9D72B3FC5BD3A1C784BC` e o delta sobre `7a7e4fb` tem SHA-256 `6732AF49B31BC65DA9CD41AF542D72E666DF148C059ABFC2590C56921C8102FC`. A auditoria `exits-auditados.csv` corrige a classificação do runner para fallback e minimização. Para esses casos sem contagem esperada, o PowerShell leu a propriedade `Count` da própria tabela. Logs brutos e o CSV original foram preservados.

### Fence pós-draw simétrica

O commit experimental `7cb5ec4` insere a mesma fence após o desenho e antes de `SwapBuffers` nas duas vias. O relógio registra o instante em que a janela observa o sinal. O retorno de `SwapBuffers` e a liberação do slot após unlock conservam seus próprios carimbos. A observação pode ocorrer após o swap e incorpora o intervalo até a próxima sondagem. Ela não é um timestamp de execução da GPU nem da composição física. A falha de criação, `GL_WAIT_FAILED`, um retorno inesperado ou o timeout final invalidam a passagem. O slot interop sem confirmação permanece retido, e a drenagem deixa de desregistrar o recurso inseguro.

A primeira tentativa foi reprovada por tratar `glFinish` sem prazo como confirmação após falha de criação da fence e por poder impedir o unregister do interop por causa de uma falha exclusiva do staging. O delta original foi preservado. Na segunda tentativa, o `just verify` no Windows passou com 323 testes aprovados e quatro ignorados. Os smokes funcionais registraram 300/300 trocas e conclusões GL em 720p30 nos dois caminhos, 600/600 em staging 1080p60 e 595/600 em interop 1080p60. Os checkpoints dos quadros apresentados passaram. Fallbacks de registro e unlock saíram 10. A troca de resolução passou com 300/300 e 3/3 gerações drenadas. A falha real do driver `GL_WAIT_FAILED` não foi provocada nesses smokes. A classificação e o estado terminal têm cobertura de teste.

### Série release ABBA BAAB após os ajustes

O mesmo executável MSVC release de `7cb5ec4` rodou as 32 passagens visíveis, oito por geometria e condição, após quatro passagens de aquecimento fora da medição. As fixtures medidas são as mesmas do lote 4, com 300 AUs em 720p30 e 600 AUs em 1080p60. A carga consistiu em dois replays interop 1080p60 de 24 s. Em 16/16 alvos sob carga, ambos os auxiliares já tinham emitido pelo menos duas linhas de progresso antes do alvo, avançaram durante a passagem e estavam vivos no fim. Cinco dos 32 auxiliares também tiveram perdas e saíram 3. Eles continuaram servindo como carga durante o intervalo registrado. As medianas de uso do decoder por passagem foram de 2–3% sem auxiliares e 17–22,5% com auxiliares em 720p30, e de 8,5–12% e 21–36% em 1080p60. Houve variação de P-state e clock nas duas condições, mesmo após aquecimento.

O staging passou nas 16 passagens. O interop passou em 12 de 16. Saíram 3 por perda de população as passagens interop sem carga de 720p30 (299/300, um descarte antigo) e 1080p60 (595/600, um descarte antigo e quatro ocorrências de anel cheio) e duas sob carga em 720p30 (299/300 e 298/300, um descarte antigo em cada e uma ocorrência de anel cheio na segunda). Nenhuma das 32 registrou falha de fence. As 28 passagens aprovadas tiveram os totais completos de alimentação, decode, correlação, swap visível e observação da conclusão GL. A tabela usa diferenças estágio A menos estágio B, em ms, somente nos pares completos e na ordem da série.

| Condição | Geometria | Pares completos | Diferença p95 alimentação→swap | Diferença p95 alimentação→conclusão GL observada |
|---|---|---:|---|---|
| Sem auxiliares | 720p30 | 3/4 | 3,445 / 2,615 / 3,406 | 1,917 / 1,591 / 2,744 |
| Sem auxiliares | 1080p60 | 3/4 | 4,942 / 6,948 / 3,787 | 3,740 / 4,642 / 2,523 |
| Com auxiliares | 720p30 | 2/4 | 2,813 / 4,909 | 1,070 / 2,604 |
| Com auxiliares | 1080p60 | 4/4 | 3,079 / 4,608 / 3,678 / 5,115 | 1,460 / −0,607 / −0,996 / 3,466 |

O retorno do swap foi mais cedo no interop dos 12 pares completos. A observação da conclusão GL foi mais tarde em dois pares 1080p60 sob carga. Nos pares com vantagem de GL, a diferença por vezes ficou abaixo da amplitude das referências staging da mesma condição. Além disso, uma passagem interop 1080p60 sob carga completou 600/600 com p95 de 4,588 ms até a observação GL e de 15,328 ms até a devolução do slot. A série observou 12,884 ms no p95 entre observação GL e devolução. Cada percentil descreve sua própria distribuição. As perdas, a conclusão GL sem ganho repetível em todos os grupos e a espera de devolução sustentam manter o interop experimental. A revisão agy do commit e da série foi concluída.

O replay começa na alimentação do MFT. A janela WGL confirma visibilidade e retorno do swap em Win32, sem carimbo de captura real, de composição física ou passagem por WebRTC e pelo viewer de produção. O host confirmou OpenGL 3.3 core com máscara 0x1 e renderer NVIDIA, em uma RTX 4070 Ti com driver 621.47. O LUID D3D11 foi registrado e o `GL_LUID` ficou sem consulta. A equivalência de adaptadores, a execução em multi-GPU e outras plataformas seguem fora desta evidência. Os 15,328 ms são de alimentação até devolução do slot na bancada. A validação do orçamento aproximado de 14 ms em `WatchStats` continua exigindo decode do viewer real e pressão pós-slot em séries separadas, com descida isolada de camada e recuperação sustentada.

Logs brutos, ordem de execução, saídas, telemetria e hashes estão em `%TEMP%/instscreen-etapa-2-lote1/lote5-release-20261213-102001`. Os hashes do binário, patch e fixtures coincidem no início e no fim. SHA-256 do executável `D95FC7290005998C8247FDBF29ADFF139B17C1E96559058AA5A0D885011ACE38` e do patch `0D1B0D89478764EB3F4DDA74B8A95358D1E4915306B785F6D5F01E2650DE5F08`. O pareamento original e seu primeiro parecer agy permanecem preservados.

### Revisão independente do lote 5

O agy revisou `7a7e4fb...7cb5ec4`, refez a leitura dos logs e conferiu hashes e blobs. Registrou quatro achados, dois médios e dois baixos, com código aprovado com ressalvas e interop reprovado para produção. Não identificou liberação indevida de slot ou unregister prematuro em falha de fence. O parecer integral `agy-revisao-lote5.md` está na pasta de evidências, SHA-256 `DE7840806D3989EB5567CEA032F86C290CECD4A04BB6A1544B60B8061EB56CFF`.

Os dois achados médios delimitam a interpretação. A janela observa a fence depois de dormir, e o unlock síncrono de um slot interop pode atrasar a sondagem do seguinte. O p95 de 12,884 ms após a observação GL coincidiu com o p95 de unlock na passagem citada. Também houve P8 em 38,5–64,1% das amostras por passagem de base, ante 0–2,5% em 1080p60 sob carga. A série revela esses custos e variações. Uma investigação causal da diferença entre condições exigiria outro protocolo de clock, e uma redução do custo de unlock exigiria uma mudança de execução. A avaliação conserva ambos como limites do resultado experimental.

A primeira revisão registrou dois achados baixos no gate. O teto de 8.192 amostras podia truncar séries de uma fixture longa mesmo com população completa, e uma perda podia receber prioridade de diagnóstico quando também havia correlação inválida. As 32 passagens principais ficaram abaixo do teto e nenhuma registrou erro de correlação.

O commit local `3907caedd167adfa1414422c23cdf4015c2330cc` corrigiu os dois achados baixos. O gate exige o denominador nas séries de fato armazenadas e dá prioridade à correlação inválida (exit 2) sobre perda de população (exit 3). Os testes cobrem ambos os caminhos em 8.192 e 8.193 amostras e a coexistência de perda e correlação inválida. No Windows, `just verify` passou com 325 aprovados e quatro ignorados. Nos quatro smokes visíveis deste binário, staging completou 300/300 e 600/600, interop completou 600/600 em 1080p60 e recebeu exit 3 em 720p30 com 298/300, um descarte antigo e uma ocorrência de anel cheio. Os smokes usaram as fixtures anteriores, sem auxiliares, e seus logs e hashes estão em `gate-final-smoke/`. SHA-256 do executável de smoke `823171F6D05C7E60355DE26C0D2BF483976DA5A8219C25F3EE927798AA80B5BB`. A série pareada continua atribuída ao binário congelado de `7cb5ec4`. A segunda rodada agy revisou o delta do gate e confirmou os dois ajustes, sem novos achados. Parecer integral em `agy-revisao-lote5-r2.md`, SHA-256 `EF0D9F878BFF1DFB3F26188FAA8A2AD07AB8B3504BD2D9CAF23E2D28432A0F08`. O lote 5 encerrou a bancada com interop experimental. As perdas e o tempo de devolução observados desaconselham adoção em produção com a evidência atual.
