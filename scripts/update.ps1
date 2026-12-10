[CmdletBinding()]
param([switch] $Build, [ValidateRange(1, 2)] [int] $Jobs = 2)

$ErrorActionPreference = 'Stop'
Push-Location -LiteralPath (Split-Path -Parent $PSScriptRoot)
try {
    $branch = git branch --show-current
    if ($LASTEXITCODE -ne 0 -or $branch -cne 'main') { throw 'Переключитесь на ветку main.' }
    git pull --ff-only origin main
    if ($LASTEXITCODE -ne 0) { throw 'Не удалось обновить код из origin/main.' }
    if ($Build) {
        & (Join-Path $PSScriptRoot 'build.ps1') -Check -Jobs $Jobs
    }
} finally {
    Pop-Location
}
