[CmdletBinding()]
param([string] $Message, [string] $Version, [switch] $Preview)

$ErrorActionPreference = 'Stop'
$publish = @{ Release = $true; Preview = $Preview }
if ($Message) { $publish.Message = $Message }
if ($Version) { $publish.Version = $Version }
& (Join-Path $PSScriptRoot 'push.ps1') @publish
