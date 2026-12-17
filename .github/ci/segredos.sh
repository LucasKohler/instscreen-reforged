#!/usr/bin/env bash
# Procura segredos nos commits novos. Reprova se achar. Cópia do modelo do eng-home.
# Falso positivo: acrescente a impressão digital (Fingerprint) ao .gitleaksignore.
set -euo pipefail

versao=8.30.1
if [ "$RUNNER_OS" = Windows ]; then
  pacote="gitleaks_${versao}_windows_x64.zip"
  soma=d29144deff3a68aa93ced33dddf84b7fdc26070add4aa0f4513094c8332afc4e
else
  pacote="gitleaks_${versao}_linux_x64.tar.gz"
  soma=551f6fc83ea457d62a0d98237cbad105af8d557003051f41f3e7ca7b3f2470eb
fi
pasta=$(mktemp -d)
curl -fsSL --retry 3 -o "$pasta/$pacote" \
  "https://github.com/gitleaks/gitleaks/releases/download/v$versao/$pacote"
(cd "$pasta" && echo "$soma  $pacote" | sha256sum -c - > /dev/null)
if [ "$RUNNER_OS" = Windows ]; then (cd "$pasta" && /c/Windows/System32/tar.exe -xf "$pacote"); else tar -xzf "$pasta/$pacote" -C "$pasta"; fi

# PR: HEAD é o merge, então o intervalo são os commits do PR. Push: do ponto anterior até aqui.
faixa="HEAD^1..HEAD"
if [ "$GITHUB_EVENT_NAME" = push ] && git cat-file -e "${ANTES:-}^{commit}" 2>/dev/null; then faixa="$ANTES..HEAD"; fi
"$pasta/gitleaks" git --no-banner --redact --log-opts="$faixa" .
