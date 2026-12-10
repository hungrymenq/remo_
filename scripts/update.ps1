$ErrorActionPreference = 'Stop'
Push-Location -LiteralPath (Split-Path -Parent $PSScriptRoot)
try {
    git pull --ff-only origin main
    if ($LASTEXITCODE -ne 0) { throw 'Не удалось обновить код из origin/main.' }
    & (Join-Path $PSScriptRoot 'build.ps1')
} finally {
    Pop-Location
}
