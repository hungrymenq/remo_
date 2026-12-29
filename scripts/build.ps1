[CmdletBinding()]
param(
    [ValidateRange(1, 2)] [int] $Jobs = 2,
    [switch] $Check
)

$ErrorActionPreference = 'Stop'
$projectRoot = Split-Path -Parent $PSScriptRoot
$tempRoot = [IO.Path]::GetFullPath([IO.Path]::GetTempPath()).TrimEnd([IO.Path]::DirectorySeparatorChar)
$buildName = 'remote-nexus-build-' + [Guid]::NewGuid().ToString('N')
$buildDirectory = [IO.Path]::GetFullPath((Join-Path $tempRoot $buildName))
$artifact = if ([Environment]::OSVersion.Platform -eq [PlatformID]::Win32NT) { 'remote-nexus.exe' } else { 'remote-nexus' }
$previousTarget = $env:CARGO_TARGET_DIR

function Invoke-Cargo {
    param([Parameter(Mandatory)] [string[]] $CargoArgs)
    & cargo @CargoArgs
    if ($LASTEXITCODE -ne 0) {
        throw "Команда Cargo завершилась с кодом $LASTEXITCODE ($($CargoArgs[0]))."
    }
}

Push-Location -LiteralPath $projectRoot
try {
    New-Item -ItemType Directory -Path $buildDirectory | Out-Null
    $env:CARGO_TARGET_DIR = $buildDirectory
    if ($Check) {
        Write-Host 'Проверка форматирования и предупреждений.'
        Invoke-Cargo -CargoArgs @('fmt', '--all', '--', '--check')
        Invoke-Cargo -CargoArgs @('clippy', '--release', '--locked', '--jobs', $Jobs, '--', '-D', 'warnings')
        Write-Host 'Последовательный запуск тестов.'
        Invoke-Cargo -CargoArgs @('test', '--release', '--locked', '--jobs', $Jobs, '--', '--test-threads=1')
    }
    Write-Host "Сборка remote-nexus с числом задач Cargo до $Jobs."
    Invoke-Cargo -CargoArgs @('build', '--release', '--locked', '--jobs', $Jobs)
    $releaseDirectory = Join-Path $projectRoot 'release_app/sidebar'
    $workingApp = Join-Path $releaseDirectory $artifact
    if (Get-Process -Name 'remote-nexus' -ErrorAction SilentlyContinue | Where-Object { $_.Path -eq $workingApp }) {
        $releaseDirectory = Join-Path $projectRoot 'release_app/checked'
        Write-Host 'Приложение запущено. Сохраняю сборку отдельно от рабочего профиля.'
    }
    New-Item -ItemType Directory -Path $releaseDirectory -Force | Out-Null
    $destination = Join-Path $releaseDirectory $artifact
    Copy-Item -LiteralPath (Join-Path $buildDirectory "release/$artifact") -Destination $destination -Force
    Write-Host "Готово. $destination"
} finally {
    $env:CARGO_TARGET_DIR = $previousTarget
    Pop-Location
    if (Test-Path -LiteralPath $buildDirectory) {
        $actual = (Resolve-Path -LiteralPath $buildDirectory).ProviderPath
        if ([IO.Path]::GetDirectoryName($actual) -ne $tempRoot -or [IO.Path]::GetFileName($actual) -ne $buildName) {
            throw 'Путь временного каталога сборки изменился.'
        }
        Remove-Item -LiteralPath $actual -Recurse -Force
        Write-Host 'Временный кэш сборки удалён.'
    }
}
