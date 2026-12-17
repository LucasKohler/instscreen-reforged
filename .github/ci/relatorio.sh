#!/usr/bin/env bash
# Relatório de código morto e duplicado, só do que toca os arquivos alterados. Nunca reprova.
# Cópia do modelo do eng-home. Roda depois do escopo.sh.
#   <comando> | relatorio.sh morto <pasta>
#   relatorio.sh duplicado <pasta>
set -uo pipefail

tipo=$1
pasta=${2:-.}
prefixo=""
[ "$pasta" = . ] || prefixo="$pasta/"
alterados="$RUNNER_TEMP/alterados-$tipo.txt"
sed -n "s|^$prefixo||p" "$RUNNER_TEMP/arquivos.txt" > "$alterados"
[ -s "$alterados" ] || exit 0

if [ "$tipo" = morto ]; then
  titulo="Código morto"
  linhas=$(tr '\\' '/' | grep -F -f "$alterados" | tr -s ' ')
else
  titulo="Código duplicado"
  saida=$(mktemp -d)
  (cd "$pasta" && npx --yes jscpd@5.4.3 . --min-tokens 80 --reporters json --output "$saida" --silent \
    --ignore "**/node_modules/**,**/.next/**,**/dist/**,**/target/**,**/openspec/**,**/docs/**,**/*test*/**,**/*_test.go,**/*.test.*,**/*.json,**/*.md,**/*.yml,**/*.yaml,**/*.sql,**/*.html,**/*.css") > /dev/null 2>&1
  linhas=$(node -e '
    const fs = require("fs");
    const alterados = new Set(fs.readFileSync(process.argv[2], "utf8").split("\n").filter(Boolean));
    const lado = (a) => ({ nome: a.name.replace(/\\/g, "/").replace(/^\.\//, ""), texto: `:${a.start}-${a.end}` });
    for (const d of JSON.parse(fs.readFileSync(process.argv[1], "utf8")).duplicates) {
      const [a, b] = [lado(d.firstFile), lado(d.secondFile)];
      if (alterados.has(a.nome) || alterados.has(b.nome)) console.log(a.nome + a.texto + " = " + b.nome + b.texto);
    }' "$saida/jscpd-report.json" "$alterados" 2> /dev/null)
fi

total=$(printf '%s' "$linhas" | grep -c '' || true)
{
  echo "### $titulo em ${pasta}: $total"
  if [ "$total" -gt 0 ]; then printf '```\n%s\n```\n' "$(printf '%s\n' "$linhas" | head -40)"; fi
} | tee -a "$GITHUB_STEP_SUMMARY"
exit 0
