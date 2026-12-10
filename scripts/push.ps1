[CmdletBinding()]
param([string] $Message)

$ErrorActionPreference = 'Stop'
if ([string]::IsNullOrWhiteSpace($Message)) {
    $Message = "Обновление $(Get-Date -Format 'yyyy-MM-dd HH:mm')"
}

Push-Location -LiteralPath (Split-Path -Parent $PSScriptRoot)
try {
    foreach ($path in 'config/vault.enc', 'logs/app.log', 'cache/transfer.tmp', 'target/artifact', 'release_app/remote-nexus.exe', '.env') {
        git check-ignore --quiet --no-index -- $path
        if ($LASTEXITCODE -ne 0) { throw "Файл $path должен быть исключён из Git." }
    }
    $branch = git branch --show-current
    if ($LASTEXITCODE -ne 0 -or $branch -ne 'main') { throw 'Переключитесь на ветку main.' }
    git add --all
    if ($LASTEXITCODE -ne 0) { throw 'Не удалось добавить изменения в индекс Git.' }
    git diff --cached --quiet
    switch ($LASTEXITCODE) {
        0 { Write-Host 'Новых изменений для коммита нет.' }
        1 {
            git commit -m $Message
            if ($LASTEXITCODE -ne 0) { throw 'Не удалось создать коммит.' }
        }
        default { throw 'Не удалось проверить индекс Git.' }
    }
    git push origin main
    if ($LASTEXITCODE -ne 0) { throw 'Не удалось отправить изменения в origin/main.' }
} finally {
    Pop-Location
}
