# Stop if vuoom.exe needs a Visual C++ runtime DLL. A clean Windows has none of them, so the
# program would not start there, and no machine with Visual Studio (CI included) would notice.
[CmdletBinding()]
param([Parameter(Mandatory)] [string] $Exe)
$ErrorActionPreference = "Stop"

# Imported DLL names stand in the file as plain text.
$text = [System.Text.Encoding]::Latin1.GetString([System.IO.File]::ReadAllBytes((Resolve-Path $Exe).Path))
$found = [regex]::Matches($text, '(?i)\b(msvcp|vcruntime|vccorlib|concrt|vcomp)\d+(_\w+)?\.dll') |
  ForEach-Object { $_.Value.ToLowerInvariant() } | Sort-Object -Unique
if ($found) { throw "$Exe needs $($found -join ', '), which a clean Windows doesn't have" }
Write-Host "$Exe needs no Visual C++ runtime."
