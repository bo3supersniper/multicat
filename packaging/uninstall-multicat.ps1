<#
.SYNOPSIS
    Removes multicat from "C:\Program Files\multicat", its Start menu shortcut and the
    MulticatVdev service. Settings in %APPDATA%\OpenWave are kept. Asks for admin rights itself.
#>
$ErrorActionPreference = 'Stop'
$isAdmin = ([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).
    IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
if (-not $isAdmin) {
    $p = Start-Process powershell.exe -Verb RunAs -Wait -PassThru `
        -ArgumentList '-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', "`"$PSCommandPath`""
    exit $p.ExitCode
}

$name = 'MulticatVdev'
$dest = Join-Path $env:ProgramFiles 'multicat'
if (Get-Service $name -ErrorAction SilentlyContinue) {
    Stop-Service $name -Force -ErrorAction SilentlyContinue
    & sc.exe delete $name | Out-Null
}
$holders = Get-Process -ErrorAction SilentlyContinue |
    Where-Object { $_.Path -and $_.Path.StartsWith("$dest\", 'OrdinalIgnoreCase') }
$holders | Stop-Process -Force -ErrorAction SilentlyContinue
$holders | Wait-Process -Timeout 20 -ErrorAction SilentlyContinue
Remove-Item (Join-Path $env:ProgramData 'Microsoft\Windows\Start Menu\Programs\multicat.lnk') -ErrorAction SilentlyContinue
if (Test-Path $dest) { Remove-Item $dest -Recurse -Force }
Write-Host 'multicat removed.'
