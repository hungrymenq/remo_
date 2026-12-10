[CmdletBinding()]
param([string] $Message, [switch] $Preview)

$ErrorActionPreference = 'Stop'
if ([string]::IsNullOrWhiteSpace($Message)) {
    $Message = "Обновление $(Get-Date -Format 'yyyy-MM-dd HH:mm')"
}

function Invoke-Git {
    param([Parameter(Mandatory)] [string[]] $Arguments)
    & git -c core.quotepath=false @Arguments
    if ($LASTEXITCODE -ne 0) {
        throw "Команда Git «$($Arguments[0])» завершилась с кодом $LASTEXITCODE."
    }
}

function Assert-Publishable {
    param([AllowEmptyCollection()] [string[]] $Paths)
    foreach ($path in $Paths) {
        if ($path -notmatch '^(?:AGENTS\.md|DECISIONS\.md|PROJECT_INDEX\.md|README\.md|Cargo\.toml|Cargo\.lock|build\.rs|\.gitignore|\.gitattributes|\.cargo/config\.toml|\.github/workflows/[\w.-]+\.ya?ml|scripts/[\w.-]+\.(?:ps1|bat)|assets/[\w.-]+\.(?:md|txt|rgba|ttf)|src/(?:[\w.-]+/)*[\w.-]+\.rs)$') {
            throw "Файл не входит в список публикации: $path. Проверьте, не содержит ли он личные данные."
        }
    }
}

function Assert-NoSecrets {
    param([AllowEmptyCollection()] [string[]] $Lines)
    $pattern = '^\+(?!\+)(?:.*(?:-----BEGIN [A-Z ]*PRIVATE KEY-----|gh[pousr]_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,}|AKIA[0-9A-Z]{16}))'
    if ($Lines -match $pattern) {
        throw 'В публикуемых строках обнаружен возможный секрет. Проверьте изменения локально.'
    }
}

$root = (Resolve-Path -LiteralPath (Split-Path -Parent $PSScriptRoot)).ProviderPath
$encoding = [Console]::OutputEncoding
Push-Location -LiteralPath $root
try {
    [Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)
    $gitRoot = Invoke-Git -Arguments @('rev-parse', '--show-toplevel')
    if ((Resolve-Path -LiteralPath $gitRoot).ProviderPath -ne $root) {
        throw 'Скрипт должен находиться в каталоге scripts репозитория Remote Nexus.'
    }
    $allowedOrigin = '^(?:https://github\.com/|git@github\.com:|ssh://git@github\.com/)hungrymenq/remo_(?:\.git)?$'
    foreach ($arguments in @(@('remote', 'get-url', '--all', 'origin'), @('remote', 'get-url', '--push', '--all', 'origin'))) {
        $urls = @(Invoke-Git -Arguments $arguments)
        if ($urls.Count -ne 1 -or $urls[0] -notmatch $allowedOrigin) {
            throw 'Адрес origin должен указывать только на GitHub: hungrymenq/remo_.'
        }
    }
    if ((Invoke-Git -Arguments @('branch', '--show-current')) -cne 'main') {
        throw 'Переключитесь на ветку main.'
    }
    if ((Invoke-Git -Arguments @('ls-files', '--unmerged'))) {
        throw 'Сначала разрешите конфликты Git.'
    }
    foreach ($state in 'MERGE_HEAD', 'CHERRY_PICK_HEAD', 'REVERT_HEAD', 'rebase-apply', 'rebase-merge', 'sequencer') {
        $statePath = Invoke-Git -Arguments @('rev-parse', '--git-path', $state)
        if (Test-Path -LiteralPath $statePath) {
            throw 'Сначала завершите текущую операцию Git.'
        }
    }

    $staged = @(Invoke-Git -Arguments @('diff', '--cached', '--name-only', '--no-renames'))
    $work = @(Invoke-Git -Arguments @('ls-files', '--modified', '--deleted', '--others', '--exclude-standard'))
    $changed = @($staged + $work | Sort-Object -Unique)
    Assert-Publishable -Paths $changed
    if ($Preview) {
        if ($changed.Count) {
            Write-Host 'Файлы для коммита (локально; GitHub не изменён):'
            $changed | ForEach-Object { Write-Host "  $_" }
        } else {
            Write-Host 'Новых файлов для коммита нет.'
        }
        return
    }

    Invoke-Git -Arguments @('fetch', '--no-tags', 'origin', 'refs/heads/main:refs/remotes/origin/main')
    & git merge-base --is-ancestor refs/remotes/origin/main HEAD
    if ($LASTEXITCODE -ne 0) {
        throw 'В origin/main есть новые изменения. Сначала обновите код и проверьте его.'
    }
    $range = 'refs/remotes/origin/main..HEAD'
    Assert-Publishable -Paths @(Invoke-Git -Arguments @('log', '-m', '--format=', '--name-only', '--no-renames', $range) | Where-Object { $_ })
    Assert-NoSecrets -Lines @(Invoke-Git -Arguments @('log', '-m', '-p', '--format=', '--no-color', '--no-ext-diff', '--no-textconv', '--unified=0', $range))

    if ($work.Count) {
        Invoke-Git -Arguments (@('--literal-pathspecs', 'add', '--') + @($work | Sort-Object -Unique))
    }
    Assert-Publishable -Paths @(Invoke-Git -Arguments @('diff', '--cached', '--name-only', '--no-renames'))
    Assert-NoSecrets -Lines @(Invoke-Git -Arguments @('diff', '--cached', '--no-color', '--no-ext-diff', '--no-textconv', '--unified=0'))
    Invoke-Git -Arguments @('diff', '--cached', '--check')
    if ((Invoke-Git -Arguments @('diff', '--cached', '--name-only'))) {
        Invoke-Git -Arguments @('commit', '-m', $Message)
    } else {
        Write-Host 'Новых изменений для коммита нет.'
    }
    Invoke-Git -Arguments @('push', '--no-follow-tags', 'origin', 'HEAD:refs/heads/main')
    Write-Host 'Исходники отправлены в hungrymenq/remo_:main.'
} finally {
    [Console]::OutputEncoding = $encoding
    Pop-Location
}
