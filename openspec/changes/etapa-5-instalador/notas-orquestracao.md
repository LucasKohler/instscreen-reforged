# Notas de orquestração: etapa-5-instalador
Sessão 2 | Codex | 2026-12-16 | ADE: Orca | branch: LucasKohler/etapa-5-instalador
Próxima tarefa: Validar SmartScreen, percursos cronometrados e captura de monitor nas duas condições de permissão quando houver Windows limpo de teste. Run Orca run_00a662372c7d.

## Decisões (com o porquê)
- Base cf5eebd, merge do PR #12 que arquivou a etapa 4. Artefatos recuperados do checkpoint Orca 889638b.
- Lucas aprovou Inno Setup .exe por usuário, protocolo por usuário e release sem assinatura de código.
- A medição começa no download, inclui SmartScreen e termina no início da transmissão ou no primeiro quadro em sala já ao vivo. Espera da sala medida à parte.
- 1.1: no Windows, just verify passou com 687 testes e 4 ignorados, just clippy-windows e cargo build passaram. Teste com cliente incompleto confirma encerramento em menos de 1 s e reabertura do pipe. Abertura de URI inválida sem console exibiu diálogo nativo sem expor o token fictício e encerrou com código 1.
- 1.1: no Arch Linux em Docker, just verify passou com 779 testes e 12 ignorados, gtk-guard aprovado. desktop-file-validate passou. Em Xvfb/D-Bus, just install-desktop e gio mime instalaram a associação. Dois convites fictícios via gio open preencheram a aba Assistir com os respectivos convites na mesma instância, mantendo o campo de nome vazio.
- 1.3: convite fixo e botão de cópia na tela Transmitir. A suíte cobre egui CopyText, reabertura com o mesmo link, rotação confirmada e aceitação em Assistir. just verify passou no Windows (690 testes, 4 ignorados) e no Linux (782 testes, 12 ignorados), e just clippy-windows passou. Em Xvfb com perfil temporário e broker local de teste, a primeira abertura exibiu o cartão e o clique mudou Copiar para Copiado.
- 2.1: Windows 11 23H2 (22631.6199), teste sintético de janela com permissão confirmou ausência visual da borda e quadros chegando. Exigir a borda na sessão deixou a borda visível e manteve os quadros. README integrado.
- 1.2: ISCC 6.7.4 compilou o binário release nativo no Windows, pacote sem assinatura e SHA-256 6ba277c573769ac4776e55edbf70cdc9f819642fce0c9826c190f8ce1194a561. Wine isolado confirmou dois caminhos com espaços, cópia do executável e licença MIT, atualização de HKCU, preservação do segundo registro ao tirar a primeira instalação e remoção ao desinstalar a segunda. `just verify` passou no Windows (692 testes, 4 ignorados) e Linux (784 testes, 12 ignorados), incluindo fixtures do update. `just clippy-windows` também passou.
- Lucas autorizou dispensar o segundo participante. Uma pessoa sem conhecimento técnico pode fazer os dois percursos em instalações limpas separadas, registrando ordem e participante único; SmartScreen, meta de tempo e espera medida à parte continuam previstos.
- Revisão cruzada cf5eebd...b5bc01d (ctx_1e0a87da87d0): três achados encaminhados, sobre recuperação da escuta local no Windows, convite a quente com nome vazio e nova busca do ISCC após Chocolatey.
- R1 instalador / ctx_fae9703b9485: redetecção do ISCC com verificação de saída do Chocolatey. Em PowerShell, passaram detecção prévia fora de x86, descoberta após instalação simulada, PATH e falha simulada do Chocolatey. just verify no worktree de integração passou com 692 testes e 4 ignorados.
- R1 ativação Windows / ctx_e75de77fc825: rearme em desconexão recuperável com classificação compartilhada entre conexão imediata e overlapped. just clippy-windows e sete testes focados passaram no worktree de integração.
- R1 segundo convite / ctx_a89a37ccea55: abre a janela de adicionar como parte do fluxo existente, preenche o segundo convite e preserva a sessão atual. O fixture de viewer reutilizado só compila para testes. Validação integrada dos três ajustes: just verify Windows 694/4, Arch Linux em Docker 785/12; just clippy-windows e OpenSpec estrito aprovados.
- Instalador regenerado do commit 91812eb por cargo build --release --locked e ISCC 6.7.4. Pacote local sem assinatura, SHA-256 f3f54de59de274523d0a1b1ebfd120f03167c5a984d34355e8c99bc5da4d3099.
- Revisão cruzada R2, b5bc01d..91812eb (ctx_d248d5648723): nenhum achado. Correções dos três achados R1 verificadas e revisão encerrada.

## Preferências e correções do Lucas
- Lucas pediu a possibilidade de compartilhar tela no Windows sem a borda amarela.

## Tentativas rejeitadas (tarefa: motivo)
- 1.1 / ctx_4a7db3753645: URI inválida sem console não dava aviso visível e o cliente podia aguardar indefinidamente o pipe.
- 1.1 / ctx_e36819826603: cliente com prazo e diálogo corrigidos, mas o encerramento da GUI aguardava a leitura síncrona no pipe. A correção de ctx_ef0515b03f97 passou.
- 1.3 / ctx_102baa056abb: texto promete validade perpétua e acesso direto. O teste de cópia verifica o feedback, mas falta conferir o texto enviado à área de transferência.
- R1 ativação / ctx_0e3d6616c0ce: recuperação identifica a desconexão, mas duplica a transição de rearme e distingue artificialmente a classificação da espera. Simplificação solicitada ao mesmo worker.
- R1 segundo convite / ctx_9b000320ee13: fixture reaproveitado exigia src/viewer.rs fora dos alvos originais. Escopo do teste ampliado explicitamente apenas para cfg(test) e solicitada simplificação do diff.

## Pendências e dúvidas abertas
- 1.4 (task_b0bf2e82c8ac): faltam ambiente Windows limpo, observação do SmartScreen e medição dos dois percursos. A abertura Linux por protocolo já passou em Xvfb via GIO.
- 2.1: faltam captura de monitor e teste com permissão bloqueada em um Windows de teste. A máquina atual não tem Windows Sandbox disponível, e a sessão não tem acesso de gerenciamento ao Hyper-V.

## Workers em andamento (dispatch: tarefa)
