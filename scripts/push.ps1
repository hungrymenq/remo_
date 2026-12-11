[CmdletBinding()]
param(
    [string] $Message,
    [switch] $Preview,
    [switch] $Release,
    [ValidatePattern('^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$')] [string] $Version
)

$ErrorActionPreference = 'Stop'
if ($Version -and !$Release) { throw 'Параметр Version задаёт версию релиза.' }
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
        if ($path -notmatch '^(?:AGENTS\.md|DECISIONS\.md|PROJECT_INDEX\.md|README\.md|Cargo\.toml|Cargo\.lock|build\.rs|\.gitignore|\.gitattributes|\.cargo/config\.toml|\.github/workflows/[\w.-]+\.ya?ml|scripts/[\w.-]+\.(?:ps1|bat)|assets/(?:[\w.-]+\.(?:md|txt|rgba|ttf)|scrcpy-server-v3\.3\.4\.jar)|src/(?:[\w.-]+/)*[\w.-]+\.rs)$') {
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
    $tag = $null
    if ($Release) {
        $manifestPath = Join-Path $root 'Cargo.toml'
        $lockPath = Join-Path $root 'Cargo.lock'
        $manifest = [IO.File]::ReadAllText($manifestPath)
        $lock = [IO.File]::ReadAllText($lockPath)
        $manifestVersion = [regex]::Match($manifest, '(?m)^version\s*=\s*"(?<number>[0-9]+\.[0-9]+\.[0-9]+)"').Groups['number']
        $lockVersion = [regex]::Match($lock, '(?m)^name = "remote-nexus"\r?\nversion = "(?<number>[0-9]+\.[0-9]+\.[0-9]+)"').Groups['number']
        if (!$manifestVersion.Success -or !$lockVersion.Success -or $manifestVersion.Value -cne $lockVersion.Value) {
            throw 'Синхронизируйте версию remote-nexus в Cargo.toml и Cargo.lock.'
        }
        $current = [version] $manifestVersion.Value
        if (!$Version) {
            $Version = $current.ToString()
            $published = Invoke-Git -Arguments @('ls-remote', '--refs', '--tags', 'origin', "refs/tags/v$Version")
            if ($published) { $Version = "$($current.Major).$($current.Minor).$($current.Build + 1)" }
        }
        if ([version] $Version -lt $current) { throw 'Версия релиза должна быть не ниже версии в Cargo.toml.' }
        $tag = "v$Version"
        if (Invoke-Git -Arguments @('ls-remote', '--refs', '--tags', 'origin', "refs/tags/$tag")) {
            throw "Тег $tag уже опубликован. Укажите следующую версию."
        }
        if ($Version -cne $manifestVersion.Value) {
            $work += @('Cargo.toml', 'Cargo.lock')
        }
    }
    $changed = @($staged + $work | Sort-Object -Unique)
    Assert-Publishable -Paths $changed
    if ($Preview) {
        if ($tag) { Write-Host "Запланированный тег $tag" }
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

    if ($tag -and $Version -cne $manifestVersion.Value) {
        $utf8 = [Text.UTF8Encoding]::new($false)
        [IO.File]::WriteAllText($manifestPath, $manifest.Remove($manifestVersion.Index, $manifestVersion.Length).Insert($manifestVersion.Index, $Version), $utf8)
        [IO.File]::WriteAllText($lockPath, $lock.Remove($lockVersion.Index, $lockVersion.Length).Insert($lockVersion.Index, $Version), $utf8)
    }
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
    if (!$tag) {
        Invoke-Git -Arguments @('push', '--no-follow-tags', 'origin', 'HEAD:refs/heads/main')
        Write-Host 'Исходники отправлены в hungrymenq/remo_:main.'
        return
    }

    $tagRef = "refs/tags/$tag"
    $created = !(Invoke-Git -Arguments @('tag', '--list', $tag))
    if ($created) {
        Invoke-Git -Arguments @('tag', '-a', $tag, '-m', "Выпуск remote-nexus $Version")
    } elseif ((Invoke-Git -Arguments @('rev-parse', "$tagRef^{commit}")) -cne (Invoke-Git -Arguments @('rev-parse', 'HEAD'))) {
        throw "Локальный тег $tag указывает на другой коммит. Выберите свободную версию."
    }
    try {
        Invoke-Git -Arguments @('push', '--atomic', '--no-follow-tags', 'origin', 'HEAD:refs/heads/main', $tagRef)
    } catch {
        if ($created) {
            & git tag -d $tag
            if ($LASTEXITCODE -ne 0) { Write-Warning "Временный тег $tag остался локально." }
        }
        throw
    }
    Write-Host "Код и тег $tag отправлены. Архивы собирает GitHub Actions."
} finally {
    [Console]::OutputEncoding = $encoding
    Pop-Location
}
