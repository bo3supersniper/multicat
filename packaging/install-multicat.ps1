<#
.SYNOPSIS
    Installs multicat to "C:\Program Files\multicat" and registers its virtual audio service.

.DESCRIPTION
    The MulticatVdev service (OpenWave's openwave-vdev-svc, renamed) attaches multicat's virtual
    channel devices without an admin prompt on every launch. It only accepts requests from
    "C:\Program Files\multicat\multicat.exe", a folder only administrators can write to, and its
    pipe is open only to the user who ran this script.

    Run it once; it asks for administrator rights itself. Run it again after rebuilding to update.
    Remove everything with uninstall-multicat.ps1.

.PARAMETER Source
    Folder with the built multicat.exe, openwave-vdev.exe, openwave-vdev-svc.exe and
    openwave-vst-worker.exe (for example <target dir>\release).
#>
param(
    [Parameter(Mandatory)] [string] $Source,
    [string] $OwnerSid
)
$ErrorActionPreference = 'Stop'

$isAdmin = ([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).
    IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
if (-not $isAdmin) {
    # The service pipe is granted to the user who started the install, not the admin account.
    $sid = [Security.Principal.WindowsIdentity]::GetCurrent().User.Value
    $relaunch = @('-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', "`"$PSCommandPath`"",
                  '-Source', "`"$((Resolve-Path $Source).Path)`"", '-OwnerSid', $sid)
    $p = Start-Process powershell.exe -Verb RunAs -ArgumentList $relaunch -Wait -PassThru
    exit $p.ExitCode
}
if (-not $OwnerSid) { $OwnerSid = [Security.Principal.WindowsIdentity]::GetCurrent().User.Value }

$name = 'MulticatVdev'
$dest = Join-Path $env:ProgramFiles 'multicat'
$files = 'multicat.exe', 'openwave-vdev.exe', 'openwave-vdev-svc.exe', 'openwave-vst-worker.exe'
foreach ($f in $files) {
    if (-not (Test-Path (Join-Path $Source $f))) { throw "Missing $f in $Source" }
}

# Stop everything that holds the installed files, and wait until it has really exited:
# Windows keeps an .exe locked until its process is gone.
if (Get-Service $name -ErrorAction SilentlyContinue) {
    Stop-Service $name -Force -ErrorAction SilentlyContinue
}
$holders = Get-Process -ErrorAction SilentlyContinue |
    Where-Object { $_.Path -and $_.Path.StartsWith("$dest\", 'OrdinalIgnoreCase') }
$holders | Stop-Process -Force -ErrorAction SilentlyContinue
$holders | Wait-Process -Timeout 20 -ErrorAction SilentlyContinue

New-Item -ItemType Directory -Force $dest | Out-Null
$copy = @($files | ForEach-Object { Join-Path $Source $_ })
$license = Join-Path $PSScriptRoot '..\LICENSE'
if (Test-Path $license) { $copy += $license }
foreach ($file in $copy) {
    for ($try = 1; ; $try++) {
        try { Copy-Item $file $dest -Force; break }
        catch { if ($try -ge 10) { throw } ; Start-Sleep -Milliseconds 500 }
    }
}

# Register (or re-register) the service only once the new files are in place.
$svc = Join-Path $dest 'openwave-vdev-svc.exe'
$binPath = "`"$svc`" $OwnerSid"
if (Get-Service $name -ErrorAction SilentlyContinue) {
    & sc.exe config $name binPath= $binPath start= auto | Out-Null
} else {
    New-Service -Name $name -DisplayName 'multicat Virtual Audio' `
        -Description 'Attaches multicat virtual audio channels (based on OpenWave).' `
        -BinaryPathName $binPath -StartupType Automatic | Out-Null
}
Start-Service $name

$shortcut = Join-Path $env:ProgramData 'Microsoft\Windows\Start Menu\Programs\multicat.lnk'
$shell = New-Object -ComObject WScript.Shell
$link = $shell.CreateShortcut($shortcut)
$link.TargetPath = Join-Path $dest 'multicat.exe'
$link.WorkingDirectory = $dest
$link.Save()

Write-Host "Installed to $dest; service $name is $((Get-Service $name).Status)."
