<#
.SYNOPSIS
  Builds the Store (MSIX) package and leaves publish\Liveback-<ver>[-local].msixupload
  (a zip holding the .msix). build.yml's dispatch-only step calls the same script.
  Separate from installer\liveback.nsi, which builds the GitHub release's installer.
.PARAMETER Identity
  auto (default): packaging\identity.toml's [store] when it is complete, else [local] with a warning.
  store: [store], or stop.  local: [local] (a local check only; the Store refuses it).
.PARAMETER SkipBuild
  Skips cargo build and packs the existing target\x86_64-pc-windows-msvc\release\liveback.exe
  and livia_thumb.dll.
.NOTES
  target\msix\layout\ is kept, so a developer-mode PC can register it in place:
    Add-AppxPackage -Register target\msix\layout\AppxManifest.xml
  Kept ASCII-only on purpose: Windows PowerShell 5.1 reads a BOM-less .ps1 as ANSI.
#>
param(
    [ValidateSet('auto', 'store', 'local')] [string]$Identity = 'auto',
    [switch]$SkipBuild
)

$ErrorActionPreference = "Stop"

$repoRoot = Split-Path -Parent $PSScriptRoot
$packaging = Join-Path $repoRoot "packaging"
# .cargo/config.toml pins the target triple, so release output lives under it.
$release = Join-Path $repoRoot "target\x86_64-pc-windows-msvc\release"
$msixDir = Join-Path $repoRoot "target\msix"
$layout = Join-Path $msixDir "layout"
$outDir = Join-Path $repoRoot "publish"

# Version: Cargo.toml's [package] version plus ".0". The Store wants the fourth part to be 0.
$version = (Select-String -Path (Join-Path $repoRoot "Cargo.toml") -Pattern '^version = "(.+)"' |
    Select-Object -First 1).Matches[0].Groups[1].Value
if ($version -notmatch '^\d+\.\d+\.\d+$') { throw "Cannot read the version in Cargo.toml: '$version'" }

# The thumbnail handler's CLSID has one source: the DLL's constant.
$hex = (Select-String -Path (Join-Path $repoRoot "crates\livia-thumb\src\lib.rs") -Pattern 'CLSID_LIVIA_THUMBNAIL: GUID = GUID::from_u128\(0x([0-9a-fA-F_]+)\)' |
    Select-Object -First 1).Matches[0].Groups[1].Value -replace '_', ''
if ($hex.Length -ne 32) { throw "Cannot read CLSID_LIVIA_THUMBNAIL in crates\livia-thumb\src\lib.rs" }
$clsid = '{0}-{1}-{2}-{3}-{4}' -f $hex.Substring(0, 8), $hex.Substring(8, 4), $hex.Substring(12, 4), $hex.Substring(16, 4), $hex.Substring(20)

# identity.toml: only [section] lines and key = "value" lines are read.
$ids = @{}
$section = $null
foreach ($line in Get-Content -Encoding UTF8 (Join-Path $packaging "identity.toml")) {
    if ($line -match '^\s*\[(\w+)\]\s*$') { $section = $Matches[1]; $ids[$section] = @{}; continue }
    if ($section -and $line -match '^\s*(\w+)\s*=\s*"(.*)"\s*$') { $ids[$section][$Matches[1]] = $Matches[2] }
}
function Test-Complete($s) { $s -and $s.name -and $s.publisher -and $s.publisher_display_name }
if ($Identity -eq 'auto') {
    if (Test-Complete $ids['store']) { $Identity = 'store' } else {
        Write-Warning "packaging\identity.toml [store] is incomplete, so this builds with [local]. The Store will not accept the result."
        $Identity = 'local'
    }
}
$id = $ids[$Identity]
if (-not (Test-Complete $id)) { throw "packaging\identity.toml [$Identity] needs name, publisher and publisher_display_name" }
$suffix = if ($Identity -eq 'local') { '-local' } else { '' }
$base = "Liveback-$version$suffix"
Write-Host "Identity: [$Identity] $($id.name) / $($id.publisher) / Version $version.0 / thumbnail CLSID $clsid"

# makeappx.exe and makepri.exe: the newest Windows SDK that has them.
$kits = Join-Path ${env:ProgramFiles(x86)} "Windows Kits\10\bin"
$makeappx = Get-ChildItem -Path $kits -Directory -Filter "10.*" -ErrorAction SilentlyContinue |
    Sort-Object { [version]$_.Name } -Descending |
    ForEach-Object { Join-Path $_.FullName "x64\makeappx.exe" } |
    Where-Object { Test-Path $_ } | Select-Object -First 1
if (-not $makeappx) { throw "makeappx.exe not found under $kits\10.*\x64. Install the Windows SDK." }
$makepri = Join-Path (Split-Path $makeappx) "makepri.exe"
if (-not (Test-Path $makepri)) { throw "makepri.exe not found: $makepri" }
Write-Host "makeappx: $makeappx"

if (-not $SkipBuild) {
    Push-Location $repoRoot
    try {
        # default-members includes crates/livia-thumb, so one build makes the exe and the DLL.
        & cargo build --release --locked
        if ($LASTEXITCODE -ne 0) { throw "cargo build failed" }
    } finally { Pop-Location }
}
$exe = Join-Path $release "liveback.exe"
$dll = Join-Path $release "livia_thumb.dll"
foreach ($f in $exe, $dll) { if (-not (Test-Path $f)) { throw "Build output missing: $f" } }

if (Test-Path $layout) { Remove-Item -Recurse -Force $layout }
New-Item -ItemType Directory -Force -Path (Join-Path $layout "Assets"), $outDir | Out-Null
Copy-Item $exe, $dll $layout
Copy-Item (Join-Path $packaging "Assets\*.png") (Join-Path $layout "Assets")
$manifest = (Get-Content -Raw -Encoding UTF8 (Join-Path $packaging "AppxManifest.xml")).
    Replace('{{NAME}}', $id.name).
    Replace('{{PUBLISHER}}', $id.publisher).
    Replace('{{PUBLISHER_DISPLAY_NAME}}', $id.publisher_display_name).
    Replace('{{VERSION}}', "$version.0").
    Replace('{{THUMB_CLSID}}', $clsid)
if ($manifest -match '\{\{\w+\}\}') { throw "An unfilled mark is left in the manifest: $($Matches[0])" }
[IO.File]::WriteAllText((Join-Path $layout "AppxManifest.xml"), $manifest, (New-Object Text.UTF8Encoding $false))

# resources.pri: without it the targetsize-*_altform-unplated logos are never picked, and the
# taskbar and Start icons sit on an accent-colored plate.
$priconfig = Join-Path $msixDir "priconfig.xml"
& $makepri createconfig /cf $priconfig /dq en-US /pv 10.0.0 /o | Out-Null
if ($LASTEXITCODE -ne 0) { throw "makepri createconfig failed" }
& $makepri new /pr $layout /cf $priconfig /mn (Join-Path $layout "AppxManifest.xml") /of (Join-Path $layout "resources.pri") /o | Out-Null
if ($LASTEXITCODE -ne 0) { throw "makepri new failed" }

$msix = Join-Path $msixDir "$base.msix"
& $makeappx pack /o /d $layout /p $msix
if ($LASTEXITCODE -ne 0) { throw "makeappx pack failed" }

# .msixupload is a zip holding the .msix. Compress-Archive only takes a .zip name, so rename after.
$zip = Join-Path $msixDir "$base.zip"
$upload = Join-Path $outDir "$base.msixupload"
Remove-Item $zip, $upload -ErrorAction SilentlyContinue
Compress-Archive -Path $msix -DestinationPath $zip
Move-Item $zip $upload
Get-Item $upload | ForEach-Object { Write-Host ("{0}  {1:N0} bytes" -f $_.Name, $_.Length) }
