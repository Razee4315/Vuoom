# Install a self-signed copy of the package, start it, and check that it stays up and logs
# from inside the container. For a throwaway machine (it trusts a new certificate): CI only.
[CmdletBinding()]
param(
  [Parameter(Mandatory)] [string] $Package,
  [Parameter(Mandatory)] [string] $IdentityName,
  [Parameter(Mandatory)] [string] $Publisher
)
$ErrorActionPreference = "Stop"
if (-not $env:GITHUB_ACTIONS) { throw "this trusts a test certificate machine-wide: run it in CI only" }

$copy = Join-Path $env:RUNNER_TEMP "smoke.msix"
Copy-Item $Package $copy -Force
$cert = New-SelfSignedCertificate -Type Custom -Subject $Publisher -KeyUsage DigitalSignature `
  -CertStoreLocation "Cert:\CurrentUser\My" `
  -TextExtension @("2.5.29.37={text}1.3.6.1.5.5.7.3.3", "2.5.29.19={text}")
$cer = Join-Path $env:RUNNER_TEMP "smoke.cer"
Export-Certificate -Cert $cert -FilePath $cer | Out-Null
Import-Certificate -FilePath $cer -CertStoreLocation "Cert:\LocalMachine\TrustedPeople" | Out-Null

$signtool = Get-ChildItem (Join-Path ${env:ProgramFiles(x86)} "Windows Kits/10/bin") -Recurse -Filter signtool.exe |
  Where-Object { $_.FullName -match '\\x64\\' } | Sort-Object FullName | Select-Object -Last 1
& $signtool.FullName sign /fd SHA256 /sha1 $cert.Thumbprint $copy
if ($LASTEXITCODE -ne 0) { throw "signing the test copy failed" }

# The Appx cmdlets live in Windows PowerShell on some runner images.
powershell -NoProfile -Command "Add-AppxPackage -Path '$copy'"
if ($LASTEXITCODE -ne 0) { throw "the package did not install" }
$family = powershell -NoProfile -Command "(Get-AppxPackage -Name '$IdentityName').PackageFamilyName"
if (-not $family) { throw "the package is not installed" }
Write-Host "Installed $family"

Start-Process "shell:AppsFolder\$family!Vuoom"
$log = Join-Path $env:LOCALAPPDATA "Packages\$family\LocalCache\Local\dev.vuoom.store\logs"
$deadline = (Get-Date).AddSeconds(45)
do {
  Start-Sleep -Milliseconds 500
  $app = Get-Process vuoom -ErrorAction SilentlyContinue
  $files = Get-ChildItem $log -Filter "vuoom.log*" -ErrorAction SilentlyContinue
} until (($app -and $files) -or (Get-Date) -gt $deadline)
if (-not $app) { throw "Vuoom did not start from the package" }
if (-not $files) { throw "Vuoom wrote no log at $log" }

# Up is not enough: a bad container setting tends to end the process a moment later.
Start-Sleep -Seconds 8
$app.Refresh()
if ($app.HasExited) { throw "Vuoom closed right after starting" }
Get-Content $files[0].FullName | Select-Object -First 40
Write-Host "Vuoom runs from the package."
Stop-Process -Id $app.Id
