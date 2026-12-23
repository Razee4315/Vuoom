# Stage and pack the Microsoft Store (MSIX) build of Vuoom from an already built vuoom.exe.
#
#   ./packaging/msix/build.ps1 -Exe target/release/vuoom.exe -Out out/msix `
#       -IdentityName 12345Name.Vuoom -Publisher "CN=GUID" -PublisherDisplayName "Name"
#
# The package comes out unsigned on purpose: the Store signs it. Needs the Windows SDK
# (makeappx.exe), which GitHub's Windows runners have.
[CmdletBinding()]
param(
  [Parameter(Mandatory)] [string] $Exe,
  [Parameter(Mandatory)] [string] $Out,
  [Parameter(Mandatory)] [string] $IdentityName,
  [Parameter(Mandatory)] [string] $Publisher,
  [Parameter(Mandatory)] [string] $PublisherDisplayName,
  [string] $DisplayName = "Vuoom"
)
$ErrorActionPreference = "Stop"
# .NET calls below don't know PowerShell's current folder.
$Out = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($Out)
$root = (Resolve-Path (Join-Path $PSScriptRoot "../..")).Path

# The Store keeps the fourth number for itself: it has to be 0.
$conf = Get-Content (Join-Path $root "src-tauri/tauri.conf.json") -Raw | ConvertFrom-Json
if ($conf.version -notmatch '^\d+\.\d+\.\d+$') { throw "unexpected version '$($conf.version)'" }
$version = "$($conf.version).0"

& (Join-Path $PSScriptRoot "../check-runtime.ps1") -Exe $Exe

$stage = Join-Path $Out "stage"
if (Test-Path $stage) { Remove-Item $stage -Recurse -Force }
$assets = New-Item -ItemType Directory -Force (Join-Path $stage "Assets")
Copy-Item $Exe (Join-Path $stage "vuoom.exe")
Copy-Item (Join-Path $root "LICENSE"), (Join-Path $root "NOTICE") $stage

$icons = Join-Path $root "src-tauri/icons"
foreach ($name in "StoreLogo", "Square44x44Logo", "Square71x71Logo", "Square150x150Logo", "Square310x310Logo") {
  Copy-Item (Join-Path $icons "$name.png") $assets
}
# The wide tile: the square mark centered on a clear 310x150 canvas.
Add-Type -AssemblyName System.Drawing
$mark = [System.Drawing.Image]::FromFile((Join-Path $icons "Square310x310Logo.png"))
$wide = [System.Drawing.Bitmap]::new(310, 150)
$g = [System.Drawing.Graphics]::FromImage($wide)
$g.InterpolationMode = [System.Drawing.Drawing2D.InterpolationMode]::HighQualityBicubic
$g.PixelOffsetMode = [System.Drawing.Drawing2D.PixelOffsetMode]::HighQuality
$g.DrawImage($mark, 95, 15, 120, 120)
$g.Dispose()
$wide.Save((Join-Path $assets "Wide310x150Logo.png"), [System.Drawing.Imaging.ImageFormat]::Png)
$wide.Dispose(); $mark.Dispose()

$manifest = Get-Content (Join-Path $PSScriptRoot "AppxManifest.xml") -Raw
$values = @{
  IDENTITY_NAME = $IdentityName; PUBLISHER = $Publisher; VERSION = $version
  DISPLAY_NAME = $DisplayName; PUBLISHER_DISPLAY_NAME = $PublisherDisplayName
}
foreach ($key in $values.Keys) {
  $manifest = $manifest.Replace("{{$key}}", [System.Security.SecurityElement]::Escape($values[$key]))
}
# The comments are for people reading the repo; "{{" may only appear there by now.
$body = $manifest -replace '(?s)<!--.*?-->', ''
if ($body.Contains("{{")) { throw "a manifest value was not filled in" }
[System.IO.File]::WriteAllText((Join-Path $stage "AppxManifest.xml"), $body.Trim())

$sdk = Join-Path ${env:ProgramFiles(x86)} "Windows Kits/10/bin"
$makeappx = Get-ChildItem $sdk -Recurse -Filter makeappx.exe |
  Where-Object { $_.FullName -match '\\x64\\' } | Sort-Object FullName | Select-Object -Last 1
if (-not $makeappx) { throw "makeappx.exe not found: install the Windows SDK" }

$package = Join-Path $Out "Vuoom_$($conf.version)_x64.msix"
& $makeappx.FullName pack /d $stage /p $package /o
if ($LASTEXITCODE -ne 0) { throw "makeappx failed ($LASTEXITCODE)" }
Write-Host "Packed $package"
Write-Output (Resolve-Path $package).Path
