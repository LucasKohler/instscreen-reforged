# Notas de orquestração — etapa-0-cortes
Sessão 1 | Codex | 2026-12-11 | ADE: Orca run_45f0e80a4712 | branch: LucasKohler/Bootstrap | base: 384d02b
Etapa concluída: 6/6. Aceite 3.1 encerrado por exceção autorizada por Lucas.

## Decisões
- OpenSpec spec-driven, aplicação liberada em 0/6. O lote começa pela 1.1, com Pi em worktree filho.
- A extração mantém os fluxos atuais. Os donos previstos são update para HTTP, relay para hex e platform/clock para segundos Unix. A comunidade só redireciona usos existentes.
- Os oito changes estão em arquivos novos no Bootstrap. Preservar os outros changes e manter os artefatos de proposta fora de commits, conforme autorização.
- Lucas autorizou remover todo o PTT e desativar o GitHub Pages. O domínio personalizado será definido depois.
- Lucas aprovou retirar todo o replay. A 1.2 remove o buffer, o módulo e seus consumidores exclusivos preservando o envio nativo, a captura de tela e webcam e o áudio do PC.

## Verificação
- Lucas dispensou o aceite presencial em desktop Linux para tarefas deste tipo. Os gates automatizados do projeto continuam aplicáveis.
- O aceite das tarefas de código exige os cenários do spec e os dois gates no Bootstrap. Verificação no Bootstrap: Arch em Docker com fonte somente leitura e target separado para `just verify`. Windows nativo com Rust e just em %TEMP%, usando `just --shell cmd.exe --shell-arg /c clippy-windows` porque sh está ausente.

## Tentativas rejeitadas
- 1.1, tentativa 1: extração recebida e diff limpo, mas faltou teste de recuperação de config no fluxo real. O teste de hash só comparava digests. Pedido de correção no mesmo worktree.
- 1.1, tentativa 2: os dois gates acusaram comparação de AppConfig sem PartialEq. Corrigi só a asserção do teste com valores serializados e usei inicializador compatível com Clippy. Rodei rustfmt nos arquivos afetados.

## Delegações concluídas
- 1.1 — task_0b4df320190b, entrega Pi ctx_b7f44da726f4. Correção: task_887133c62518, despacho Pi ctx_db81cb5ac3ab no mesmo filho etapa-0-utilitarios. Aceita no Bootstrap no commit local 022a26c, somente código e testes. just verify passou (325 testes Rust aprovados, 14 ignorados, 9 testes web aprovados e GTK guard aprovado). just clippy-windows passou.

## Run e próximas delegações
- 1.2 — task_b26289c0ffd4, Pi ctx_dc6c07f43a7e, filho etapa-0-ptt-replay. Entrega integrada. Ajustes locais: exclusão do replay.rs vazio após inspeção, remoção de video_dir sem consumidores nos dois SOs, README e rustfmt. Aceita em 464c916. just verify aprovado (324 Rust, 14 ignorados, 9 web, GTK guard aprovado) e just clippy-windows aprovado.
- 2.1 — task_c0331e6f42cb, Pi ctx_0302db5d8825, filho etapa-0-cortes-nativos, base 464c916. Aceita em 4ab24e3. Coordenador retirou os 27 arquivos vazios, atualizou Cargo.lock sem subir versões, formatou e corrigiu erros de compilação e código órfão dos cortes. just verify passou (209 Rust, 12 ignorados, 9 web, GTK ausente) e just clippy-windows passou.
- 2.2 — task_1e189ac9d884, Pi ctx_6e1939e91000, filho etapa-0-cortes-web, base 4ab24e3. Aceita em 0f2309c. Coordenador excluiu arquivos vazios, aplicou rustfmt e retirou um import sem uso. just verify passou (205 Rust, 12 ignorados, GTK ausente) e just clippy-windows passou.
  - Aceite em Arch Linux no Docker: Session::start publicou fonte sintética 320×180 via broker Mosquitto local com WebSocket; Watch::start abriu o convite instscreen:// gerado, chegou a Live e recebeu um quadro decodificado. Sonda temporária retirada da árvore. Áudio e fontes físicas ficam para a 3.1.
  - Pages do fork confirmado desativado em 2026-12-11 com a conta administradora. REST repos/LucasKohler/instscreen-reforged retornou has_pages=false e o endpoint /pages retornou 404. Nenhuma alteração remota foi necessária.
- 2.3 — task_d3dc46bc291b, Pi ctx_835c2d8276e1, filho etapa-0-distribuicao, base 0f2309c, Run run_45f0e80a4712. Em andamento.
- 2.3, tentativa 1 devolvida após revisão. Restavam instruções de funções retiradas no README e no guia Linux. O executável avulso Windows precisa incluir o aviso MIT original, mantendo o asset usado pelo atualizador.
- 2.3, correção delegada ao mesmo Pi no filho etapa-0-distribuicao, task_66e07cda052a, ctx_3277fe2ded25. Aguardando worker_done.
- 2.3 — aceita em 5beab20 depois do retorno do Pi ctx_3277fe2ded25. just verify passou (205 Rust, 12 ignorados, GTK ausente), just clippy-windows passou. No Linux, o executável compilado imprimiu via --license o LICENSE idêntico byte a byte. As receitas Linux e Arch copiam o mesmo arquivo. O fork ainda não tem release publicada; URL e rejeições do atualizador foram verificadas com fixtures.

## Aceite 3.1 e revisão cruzada
- Windows nativo, KOHLER-PC: Session::start e Watch::start via LAN local em sessões independentes. Monitor 1920×1080 e Logi Webcam C920e entregaram quadros 640×360 via NVIDIA H.264 Encoder MFT. Captura WASAPI do tom reproduzido no PC produziu 11 pacotes Opus não silenciosos decodificados no viewer.
- Arch no Docker: vídeo sintético 320×180 decodificado pelo viewer nativo e 10 pacotes Opus não silenciosos capturados pelo PipeWire no sink virtual. A captura real de tela pelo portal e a webcam física em Linux ficaram dispensadas pela exceção.
- Sondas temporárias removidas antes da revisão. just verify no Arch passou (205 testes, 12 ignorados, GTK ausente) e just clippy-windows passou com o target MSVC. Os executáveis Windows e Linux exibiram pelo --license o aviso MIT original.
- Revisão cruzada rodada 1, Run run_45f0e80a4712, diff local 384d02bb32470d244f1b30bebd750ae53127c3af...5beab2005eb286ce5b175aee46da14ad6e939d60. Caminho nativo: agy gemini-4-neon high, task_c6bde6d5ec62, ctx_c8ba6bb0ac5f. Distribuição e sinalização: mesmo modelo/esforço, task_03f2ac60e9d5, ctx_04d8e68ea7d9. Aguardando os dois retornos.
- Rodada 1, caminho nativo (ctx_c8ba6bb0ac5f): 1 achado alto confirmado. O remapeamento residual de voz em start_source_now substitui System/SystemExcept pelo próprio PID, descartando a exclusão do Discord e acionando outro tipo de loopback. Correção delegada ao Pi task_e55d35bf1661, ctx_5d2341c3e5ff, filho etapa-0-audio-revisao.
- Rodada 1, distribuição (ctx_04d8e68ea7d9): 2 achados confirmados. A source do PKGBUILD precisa do alias instscreen após a troca de repositório e o comentário do atalho ainda anuncia voz. Correção delegada ao Pi task_44697c0d686a, ctx_9e93390dee34, filho etapa-0-pacote-revisao.
- Correções do Pi aceitas em 6d361b6 (áudio) e a05771c (pacote). just verify passou (205 testes, 12 ignorados, GTK ausente) e just clippy-windows passou. Em Arch, makepkg --nobuild --nodeps --noprepare extraiu em src/instscreen um snapshot local de Bootstrap com as correções e tag de teste v0.10.1; conferidos atalho, Cargo.toml e licença. O teste não inclui build do pacote nem publicação.
- Rodada 2 iniciou no Run run_45f0e80a4712 sobre 5beab2005eb286ce5b175aee46da14ad6e939d60..a05771c8e3b12040b7eb6d480d4fe0a0e3fad7c0. Caminho nativo: task_e61912a5ee8c, ctx_6a80bd3f4c86. Distribuição: task_d380e7ecfe47, ctx_99b97dad23c0. Ambos agy gemini-4-neon high, somente leitura.
- Rodada 2, caminho nativo (ctx_6a80bd3f4c86): nenhum achado no intervalo 5beab20..a05771c. Confirmada em 6d361b6 a preservação de AudioMode::System e SystemExcept no início da sessão, inclusive o PID do Discord resolvido pelo modo Auto.
- Rodada 2, distribuição (ctx_99b97dad23c0): nenhum achado em 5beab20..a05771c. Confirmados alias da fonte no PKGBUILD e comentário atualizado no atalho. Revisão cruzada encerrada nas duas áreas.
- 3.1 encerrada no Run run_45f0e80a4712, task_c56669302149. Aceite Windows aprovado e aceite presencial Linux dispensado por Lucas. Os artefatos de proposta e o log ficam fora dos commits.
