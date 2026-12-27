# tela-03-fiel
Trilha: Curta
Orquestrador: agy · Revisor: Codex
## Contrato
Problema: A tela 03 (transmitindo ao vivo, `App::live`) ainda está distante do protótipo aprovado em `docs/telas/1.3_transmitindo_ao_vivo/`, com 3 diferenças altas, 6 médias e 1 baixa (itens exclusivos do app ocupando áreas livres, texto cortado em espectadores, gráficos distorcidos, medidas/cantos/cores divergentes). Precisamos refazer a tela para ficar fiel ao protótipo e à `ficha.md` aprovada pelo Lucas em 27/12/2026, preservando todas as funções existentes.
Cenários:
1. WHEN `cargo test telas_png -- --ignored` gera `target/telas/03.png` (1440x1024) THEN a comparação visual com `docs/telas/1.3_transmitindo_ao_vivo/screen.png`, `code.html` e `ficha.md` não tem nenhuma diferença alta ou média aberta fora das "Diferenças aceitas" da ficha (topo, grade, prévia com etiquetas e faixa de webcam, 4 cartões de telemetria com gráficos/sinais corretos, painel `ASSISTINDO` com linhas de 70 px, avatares/selos/sinais na cor da qualidade e `COPIAR LINK DA SALA` na base, e barra de baixo com cantos e espaçamentos da ficha).
2. WHEN o usuário interage com os itens exclusivos do app ("Só no app" da ficha) THEN nenhuma função é perdida: o selo `SALA PRIVADA`/`SALA PÚBLICA` abre janela com "Quem pode entrar", "Novo link" e "Copiar link da rede local" (e mostra `· N PENDENTE` em lima se houver pedido aguardando); o botão de opções na barra de baixo controla prévia e cursor; `ADICIONAR TELA` fica ao lado de `TROCAR TELA`; `CAM ON` sai; `ASSISTIR` fica no topo à esquerda de `AO VIVO`; sinalização pela internet só aparece fora do estado ok; o `X` de expulsar aparece no hover ou foco sem deslocar o selo nem o sinal; e abas de telas só aparecem com mais de uma transmissão.
3. WHEN a tela entra em estados alternativos (0 espectadores, lista `CONECTANDO (n)`, áudio/webcam desligados, áudio desabilitado sem tela, avisos/erros, foco por teclado, ou janela 780x560) THEN nada fica cortado nem sobreposto, controles desabilitados preservam a dica e `ADICIONAR TELA` recolhe para ícone com dica se a barra de baixo não couber.
4. WHEN a suíte de validação (`cargo fmt --check`, `cargo clippy --all-targets --locked -- -D warnings`, `cargo test --locked`) e a captura (`cargo test telas_png -- --ignored`) são executadas THEN tudo passa sem falhas nem regressões nos testes da tela ao vivo.
Fora de escopo: As outras telas do app, a medição do atraso real (latência até quem assiste), inclusão de fontes ou pesos novos, e mudanças na lógica de captura/rede.
Risco e como desfazer: Baixo; alteração concentrada na UI da tela 03 (`src/app/share.rs`, `src/app/widgets.rs` e ajustes pontuais de topo/layout em `src/app/mod.rs` se necessário, além de `docs/telas/1.3_transmitindo_ao_vivo/{ficha.md,app.png}`). Um `git revert` desfaz completamente.
Dependências novas: nenhuma
Migração: nenhuma
## Notas técnicas
- Uma fatia só: após aprovação, commitar a spec e delegar ao worker Pi no worktree atual (`--worktree current`).
- Referência congelada e ficha já commitadas na branch: `docs/telas/1.3_transmitindo_ao_vivo/{screen.png,code.html,ficha.md}` (ficha aprovada em 27/12/2026).
- O comando de captura `cargo test telas_png -- --ignored` já está liberado em `.agents/validadores.txt`.
- Oportunidade de teste automático: cobrir com testes unitários/egui os novos controles ("Só no app": popover da sala, botão de opções na barra de baixo, `ADICIONAR TELA`, `X` sem deslocar layout, estados de 780x560) e constantes/medidas da ficha onde aplicável.
- Antes do merge na `dev`, parar no portão `DECISÃO:` com `docs/telas/1.3_transmitindo_ao_vivo/app.png`, `docs/telas/1.3_transmitindo_ao_vivo/screen.png` e o link do PR.
