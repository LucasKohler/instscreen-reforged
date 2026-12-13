# Preparo de worktree nova, rodado pelo Orca (scripts.setup do orca.yaml) a cada worktree criada.
# Instala as dependências a partir dos lockfiles versionados e copia do checkout principal os .env que faltarem
# (só copia o arquivo; ninguém lê o conteúdo). Assim o worker já nasce podendo rodar os testes da tarefa.
$ErrorActionPreference = 'Continue'
$aqui = (Resolve-Path (git rev-parse --show-toplevel).Trim()).Path
$principal = (Resolve-Path (Split-Path (git rev-parse --path-format=absolute --git-common-dir).Trim())).Path
if ($aqui -eq $principal) { 'checkout principal: nada a preparar'; exit 0 }

# .env ignorados pelo git que existem no principal e faltam aqui
$envs = git -C $principal ls-files --others --ignored --exclude-standard -- ':(glob)**/.env' ':(glob)**/.env.*'
foreach ($rel in $envs) {
  if ($rel -match '(^|/)node_modules/' -or $rel -match '\.(example|sample|template)$') { continue }
  $dest = Join-Path $aqui $rel
  if (-not (Test-Path $dest) -and (Test-Path (Split-Path $dest))) { Copy-Item (Join-Path $principal $rel) $dest; "copiado: $rel" }
}

# dependências, por lockfile versionado; pula pasta que já tem as dependências
$falhas = 0
$comandos = [ordered]@{
  'package-lock.json' = { npm ci --prefer-offline --no-audit --no-fund }
  'pnpm-lock.yaml'    = { pnpm install --frozen-lockfile --prefer-offline }
  'yarn.lock'         = { yarn install --frozen-lockfile }
  'go.sum'            = { go mod download }
  'uv.lock'           = { uv sync --frozen }
}
$pronto = @{ 'package-lock.json' = 'node_modules'; 'pnpm-lock.yaml' = 'node_modules'; 'yarn.lock' = 'node_modules'; 'uv.lock' = '.venv' }
foreach ($lock in $comandos.Keys) {
  foreach ($rel in (git -C $aqui ls-files -- ":(glob)**/$lock")) {
    $pasta = Split-Path (Join-Path $aqui $rel)
    if ($pronto[$lock] -and (Test-Path (Join-Path $pasta $pronto[$lock]))) { continue }
    "instalando: $rel"
    Push-Location $pasta
    & $comandos[$lock]
    if ($LASTEXITCODE) { $falhas++; "falhou ($LASTEXITCODE): $rel" }
    Pop-Location
  }
}
if ($falhas) { exit 1 }
'worktree pronta'
