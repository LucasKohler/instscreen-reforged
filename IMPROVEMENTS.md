# Backlog de melhorias

Prioridade = impacto × risco × alinhamento com o PRD. Status: feito / aberto / descartado.

| Data | Área | Título | Compl. | Status |
|------|------|--------|--------|--------|
| 2026-11-28 | Servidor / confiabilidade | `servidor.json` ilegível não é mais sobrescrito | P | feito (ver commit "Servidor: não apaga…") |
| 2026-11-28 | Servidor / voz | Salvar o histórico fora da thread de encaminhamento de voz | M | aberto |
| 2026-11-28 | Segurança | Limite de taxa de `post` por membro | P | aberto |
| 2026-11-28 | Servidor / import | Import do Discord que falha no meio deixa canais pela metade | P | aberto |
| 2026-11-28 | Crypto | Ligar o cabeçalho (versão, tipo, sala) ao AEAD como AAD | M | aberto |

## Detalhes

### `servidor.json` ilegível não é mais sobrescrito (feito)
- **Problema:** `Community::load` (`src/community.rs`) caía em `unwrap_or_default()` e chamava `save()` logo depois quando o arquivo não abria: JSON quebrado, DPAPI de outra conta do Windows, leitura bloqueada por antivírus. O resultado era um servidor novo e vazio gravado por cima, com o histórico e o código de convite perdidos.
- **Mudança:** se o arquivo existe mas não abre, ele é renomeado para `servidor.ilegivel-<unix>.json` antes de criar um servidor novo. O parse foi separado em `Community::parse` e ganhou teste.
- **Risco:** nenhum para FPS, P2P ou privacidade. O arquivo guardado só tem caixas cifradas e o token em DPAPI.

### Salvar o histórico fora da thread de voz (aberto, M)
- **Problema:** `Host::request` (`src/voice_host.rs`) chama `Community::handle` → `save()`, que reescreve o JSON inteiro e chama DPAPI. Isso roda na mesma thread UDP que encaminha a voz e segura o lock da comunidade. Com um histórico grande, cada mensagem atrasa a voz de todos por alguns ms.
- **Proposta:** uma flag "sujo" mais uma thread que salva no máximo uma vez por segundo, e salvar também no `Drop` do `VoiceHost`.
- **Benefício:** latência de voz estável. **Risco:** perder até ~1 s de mensagens num crash. Por isso só documentado.

### Limite de taxa de `post` (aberto, P)
- Um membro (ou um navegador via web_bridge) pode inundar `post`. Cada um grava no disco e é repassado a todos. Proposta: no máximo ~5 posts/s por `uid`, contados no `Community`.

### Import do Discord pela metade (aberto, P)
- `discord::import_from` adiciona canais antes de baixar as mensagens. Se der erro no meio, os canais ficam na memória (e vão para o disco no próximo `save`), e tentar de novo os duplica. Proposta: montar tudo num `Community` temporário e só mesclar se der certo.

### Cabeçalho no AEAD (aberto, M)
- `relay::seal` não autentica `[versão][tipo][sala]`. Um membro pode trocar o tipo de um pacote cifrado. Ninguém de fora tem a chave, então o impacto é baixo. Muda o formato no fio e exige versão nova (`VERSION = 2`) para app e página juntos.
- Nonce aleatório de 96 bits com uma chave por sala: o limite de ~2³² pacotes equivale a meses de voz contínua com 25 pessoas. Rotacionar a chave (novo token) resolve se um dia importar.
