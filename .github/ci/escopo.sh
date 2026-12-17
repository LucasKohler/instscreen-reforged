#!/usr/bin/env bash
# Decide o que o CI roda. Cópia do modelo do eng-home (skill novo-projeto, modelos/ci).
# Uso: escopo.sh nome=regex ...   Cada nome vira uma saída true ou false.
#   tudo=regex   caminhos que ligam todas as áreas
#   nada=regex   caminhos que não ligam nenhuma (documentação)
# Arquivo que não casa com nada liga tudo. Precisa de checkout com fetch-depth: 0.
set -euo pipefail

lista="$RUNNER_TEMP/arquivos.txt"
principal='^(main|master)$'
todas=false
motivo="só as áreas alteradas"

ja_testado() { # o mesmo código já passou no CI do PR que acabou de entrar?
  local cabeca arvore verdes
  cabeca=$(gh api "repos/$GITHUB_REPOSITORY/commits/$GITHUB_SHA/pulls" \
    --jq "[.[] | select(.merge_commit_sha == \"$GITHUB_SHA\")][0].head.sha // empty") || return 1
  [ -n "$cabeca" ] || return 1
  arvore=$(gh api "repos/$GITHUB_REPOSITORY/git/commits/$cabeca" --jq .tree.sha) || return 1
  [ "$arvore" = "$(git rev-parse 'HEAD^{tree}')" ] || return 1
  verdes=$(gh api "repos/$GITHUB_REPOSITORY/commits/$cabeca/check-runs?check_name=validar" \
    --jq '[.check_runs[] | select(.conclusion == "success")] | length') || return 1
  [ "$verdes" -gt 0 ]
}

pulado=false
if [ "$GITHUB_EVENT_NAME" = pull_request ]; then
  # HEAD é o merge do PR com a base; o primeiro pai é a base.
  git diff --name-only --no-renames HEAD^1 HEAD > "$lista"
  if [[ "$GITHUB_BASE_REF" =~ $principal ]]; then todas=true; motivo="entrega para a $GITHUB_BASE_REF"; fi
elif ja_testado; then
  : > "$lista"; pulado=true; motivo="mesmo código já testado no PR"
else
  git diff --name-only --no-renames HEAD^1 HEAD > "$lista" 2>/dev/null || git ls-files > "$lista"
  todas=true; motivo="push sem teste igual no PR"
fi

conhecidos='^$'
for par in "$@"; do conhecidos="$conhecidos|${par#*=}"; done
for par in "$@"; do
  [ "${par%%=*}" = tudo ] || continue
  if grep -qE "${par#*=}" "$lista"; then todas=true; motivo="mudou arquivo que vale para tudo"; fi
done
if grep -qvE "$conhecidos" "$lista"; then todas=true; motivo="mudou arquivo sem área definida"; fi

resumo=""
for par in "$@"; do
  nome=${par%%=*}
  case "$nome" in tudo | nada) continue ;; esac
  valor=$todas
  if grep -qE "${par#*=}" "$lista"; then valor=true; fi
  echo "$nome=$valor" >> "$GITHUB_OUTPUT"
  resumo="$resumo $nome=$valor"
done
echo "pulado=$pulado" >> "$GITHUB_OUTPUT"
echo "Escopo:$resumo ($motivo)" | tee -a "$GITHUB_STEP_SUMMARY"
