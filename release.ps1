<#
Makes a new version of multicat that running copies can update to.

  .\release.ps1 -Version 0.3.0            makes it, ready to look at
  .\release.ps1 -Version 0.3.0 -Publish   also puts it on GitHub

Write the new version's part of CHANGELOG.md first. Its bold lines are the key features multicat
shows after updating. This tests, builds, packs and signs everything into the "release" folder.
Nothing is put online without -Publish, which needs the GitHub CLI (gh).
#>
param(
  [Parameter(Mandatory)][string]$Version, [switch]$Publish,
  [string]$KeyFile = (Join-Path $env:USERPROFILE '.perch\signing-key.json') # the maker's key, shared with Perch
)
$ErrorActionPreference = 'Stop'
Set-Location $PSScriptRoot
$utf8 = New-Object Text.UTF8Encoding $false
function Stop-Release($m) { Write-Host $m -ForegroundColor Red; exit 1 }
function ConvertTo-HexText($b) { -join ($b | ForEach-Object { $_.ToString('x2') }) }
function ConvertFrom-HexText($s) { ,[byte[]]@(for ($i = 0; $i -lt $s.Length; $i += 2) { [Convert]::ToByte($s.Substring($i, 2), 16) }) }

# ---- Checks before the slow part
if ($Version -notmatch '^\d+\.\d+\.\d+$') { Stop-Release 'Give a version like 0.3.0.' }
if (-not (Test-Path $KeyFile)) { Stop-Release "The signing key is missing: $KeyFile. Restore it from your backup." }
$k = Get-Content $KeyFile -Raw | ConvertFrom-Json
if (($k.x + $k.y) -ne (Get-Content 'update\public-key.txt' | Where-Object { $_ -and -not $_.StartsWith('#') } | Select-Object -First 1)) { Stop-Release 'This key is not the one multicat trusts, so nobody would get the update.' }
$log = [regex]::Match([IO.File]::ReadAllText("$PSScriptRoot\CHANGELOG.md").Replace("`r", ''), "(?ms)^## $([regex]::Escape($Version))\b.*?`n(.*?)(?=^## |\z)").Groups[1].Value.Trim()
if (-not $log) { Stop-Release "Write what changed in $Version in CHANGELOG.md first." }
$notes = ([regex]::Matches($log, '(?m)^- \*\*(.+?)\.?\*\*') | ForEach-Object { $_.Groups[1].Value }) -join "`n"
$toml = [IO.File]::ReadAllText("$PSScriptRoot\Cargo.toml")
$old = [regex]::Match($toml, '(?m)^version = "([^"]+)"').Groups[1].Value
if ([version]$Version -lt [version]$old) { Stop-Release "The current version is $old. The new one has to be higher." }

# ---- Test and build
[IO.File]::WriteAllText("$PSScriptRoot\Cargo.toml", ([regex]'(?m)^version = "[^"]+"').Replace($toml, "version = `"$Version`"", 1), $utf8)
$ErrorActionPreference = 'Continue' # cargo reports progress on the error stream
cargo test --quiet; $ok = $LASTEXITCODE -eq 0
# The C runtime goes in, so it runs on any PC. Build paths would put your Windows user name inside a public download.
$env:CARGO_ENCODED_RUSTFLAGS = "-C", "target-feature=+crt-static", "--remap-path-prefix=$env:USERPROFILE=~", "--remap-path-prefix=$PSScriptRoot=multicat" -join [char]0x1f
if ($ok) { cargo build --release --bins --quiet; $ok = $LASTEXITCODE -eq 0 }
Remove-Item Env:CARGO_ENCODED_RUSTFLAGS
$ErrorActionPreference = 'Stop'
if (-not $ok) { [IO.File]::WriteAllText("$PSScriptRoot\Cargo.toml", $toml, $utf8); Stop-Release 'Tests or the build failed, so nothing was released.' }
$target = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { Join-Path $PSScriptRoot 'target' }

# ---- Pack
$out = Join-Path $PSScriptRoot 'release'
$app = Join-Path $out 'multicat'
New-Item -ItemType Directory -Force "$app\setup" | Out-Null
foreach ($f in 'multicat.exe', 'openwave-vdev.exe', 'openwave-vdev-svc.exe', 'openwave-vst-worker.exe') {
  $bytes = [IO.File]::ReadAllBytes("$target\release\$f")
  foreach ($e in [Text.Encoding]::GetEncoding(28591), [Text.Encoding]::Unicode) {
    foreach ($p in $env:USERPROFILE, $env:USERPROFILE.Replace('\', '/')) {
      if ($e.GetString($bytes).IndexOf($p, [StringComparison]::OrdinalIgnoreCase) -ge 0) { Stop-Release "$f contains your user folder path, so it was not packed." }
    }
  }
  Copy-Item "$target\release\$f" $app -Force
}
Copy-Item LICENSE $app -Force
Copy-Item 'packaging\Install multicat.cmd', 'packaging\README.txt' $app -Force
Copy-Item 'packaging\install-multicat.ps1', 'packaging\uninstall-multicat.ps1' "$app\setup" -Force
# The license of everything built in.
$meta = cargo metadata --locked --format-version 1 --filter-platform x86_64-pc-windows-msvc | ConvertFrom-Json
$text = New-Object Text.StringBuilder
[void]$text.AppendLine('multicat is built with these projects.')
foreach ($p in $meta.packages | Where-Object { $_.id -in $meta.resolve.nodes.id -and $_.id -ne $meta.resolve.root } | Sort-Object name, version) {
  [void]$text.AppendLine("`r`n==== $($p.name) $($p.version) | $($p.license) | $($p.repository)")
  Get-ChildItem (Split-Path $p.manifest_path) -File | Where-Object Name -match '^(LICEN[CS]E|COPYING|NOTICE|UNLICENSE|COPYRIGHT)' | ForEach-Object { [void]$text.AppendLine([IO.File]::ReadAllText($_.FullName)) }
}
foreach ($f in 'ui\fonts\Inter-OFL.txt', 'ui\icons\LICENSE') { [void]$text.AppendLine("`r`n==== $f"); [void]$text.AppendLine([IO.File]::ReadAllText("$PSScriptRoot\$f")) }
[IO.File]::WriteAllText("$app\THIRD-PARTY-NOTICES.txt", $text.ToString(), $utf8)

$zip = "$out\multicat-windows-x64.zip"
Compress-Archive $app $zip -Force
# The one file people download: it holds the zip and installs it.
$setup = [IO.File]::ReadAllText("$PSScriptRoot\setup\Cargo.toml")
[IO.File]::WriteAllText("$PSScriptRoot\setup\Cargo.toml", ([regex]'(?m)^version = "[^"]+"').Replace($setup, "version = `"$Version`"", 1), $utf8)
$env:MULTICAT_ZIP = $zip
$env:CARGO_ENCODED_RUSTFLAGS = "-C", "target-feature=+crt-static", "--remap-path-prefix=$env:USERPROFILE=~" -join [char]0x1f
$ErrorActionPreference = 'Continue'
cargo build --release --quiet --manifest-path setup\Cargo.toml --target-dir "$target\setup"; $ok = $LASTEXITCODE -eq 0
$ErrorActionPreference = 'Stop'
Remove-Item Env:CARGO_ENCODED_RUSTFLAGS, Env:MULTICAT_ZIP
if (-not $ok) { Stop-Release 'The setup file could not be built, so nothing was released.' }
Copy-Item "$target\setup\release\multicat-setup.exe" $out -Force

$info = [ordered]@{ app = 'multicat'; version = $Version; file = 'multicat-windows-x64.zip'; sha256 = (Get-FileHash $zip -Algorithm SHA256).Hash.ToLower(); size = (Get-Item $zip).Length; notes = $notes; published = (Get-Date -Format 'yyyy-MM-dd') } | ConvertTo-Json
[IO.File]::WriteAllText("$out\latest.json", $info, $utf8)
$p = New-Object Security.Cryptography.ECParameters
$p.Curve = [Security.Cryptography.ECCurve+NamedCurves]::nistP256
$q = New-Object Security.Cryptography.ECPoint; $q.X = ConvertFrom-HexText $k.x; $q.Y = ConvertFrom-HexText $k.y; $p.Q = $q; $p.D = ConvertFrom-HexText $k.d
$sig = [Security.Cryptography.ECDsa]::Create($p).SignData([IO.File]::ReadAllBytes("$out\latest.json"), [Security.Cryptography.HashAlgorithmName]::SHA256)
[IO.File]::WriteAllText("$out\latest.json.sig", (ConvertTo-HexText $sig), $utf8)
[IO.File]::WriteAllText("$out\notes.md", "$log`n", $utf8)
$files = 'multicat-setup.exe', 'multicat-windows-x64.zip', 'latest.json', 'latest.json.sig' | ForEach-Object { "$out\$_" }
if ($Publish) {
  $gh = "$env:ProgramFiles\GitHub CLI\gh.exe"
  if (-not (Test-Path $gh)) { Stop-Release 'Install the GitHub CLI first: winget install GitHub.cli' }
  & $gh release create "v$Version" @files --repo bo3supersniper/multicat --title "multicat $Version" --notes-file "$out\notes.md"
  if ($LASTEXITCODE -ne 0) { Stop-Release 'GitHub did not accept the release.' }
  Write-Host "multicat $Version is published." -ForegroundColor Green
  exit 0
}
Write-Host "multicat $Version is ready. Upload these to https://github.com/bo3supersniper/multicat/releases/new?tag=v$Version" -ForegroundColor Green
$files | ForEach-Object { Write-Host "  $_" }
