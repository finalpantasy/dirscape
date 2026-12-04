<#
.SYNOPSIS
  Dirscape vs WizTree on a whole NTFS volume, both on the raw MFT fast path.

.DESCRIPTION
  Run from the repository root:  powershell -ExecutionPolicy Bypass -File tools\bench-vs-wiztree.ps1
  It asks for administrator rights once (both tools read the MFT only when elevated), then runs
  `ds bench <drive>` which times a cold index of the drive (best of 3), search latency, and
  WizTree's scan plus CSV export on the same drive. Results land in bench-results\ as
  bench-wiztree-<drive>.json and .md. Nothing is deleted or changed on the drive.

.PARAMETER Drive
  Volume root to scan. Default C:\
#>
param(
    [string]$Drive = 'C:\',
    [string]$Ds = ''
)
$ErrorActionPreference = 'Stop'
$repo = Split-Path -Parent $PSScriptRoot

# 1. Elevate once. The elevated copy keeps its window open so the result stays readable.
$admin = ([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole(
    [Security.Principal.WindowsBuiltInRole]::Administrator)
if (-not $admin) {
    $argv = @('-NoProfile', '-ExecutionPolicy', 'Bypass', '-NoExit', '-File', "`"$PSCommandPath`"", '-Drive', "`"$Drive`"")
    if ($Ds) { $argv += @('-Ds', "`"$Ds`"") }
    Start-Process powershell.exe -Verb RunAs -ArgumentList $argv -WorkingDirectory $repo
    return
}

# 2. Find ds.exe: -Ds, then a release build in this repo, then PATH.
if (-not $Ds) {
    $built = Join-Path $repo 'target\release\ds.exe'
    if (Test-Path $built) { $Ds = $built }
    elseif (Get-Command ds.exe -ErrorAction SilentlyContinue) { $Ds = (Get-Command ds.exe).Source }
    else { throw 'ds.exe not found: build it with `cargo build --release` or pass -Ds <path>' }
}

# 3. WizTree must be installed (portable or installer build both work).
$wiz = @("$env:ProgramFiles\WizTree\WizTree64.exe", "${env:ProgramFiles(x86)}\WizTree\WizTree64.exe") |
    Where-Object { Test-Path $_ } | Select-Object -First 1
if (-not $wiz -and -not (Get-Command WizTree64.exe -ErrorAction SilentlyContinue)) {
    Write-Host 'WizTree is not installed. Install it, then run this script again:'
    Write-Host '  winget install AntibodySoftware.WizTree'
    return
}

# 4. Run the benchmark at below-normal priority so the PC stays usable.
$out = Join-Path $repo 'bench-results'
$tmp = Join-Path $env:TEMP "dirscape-bench-$PID"
New-Item -ItemType Directory -Force $tmp | Out-Null
Write-Host "Benchmarking $Drive with $Ds (this takes a few minutes)..."
$p = Start-Process -FilePath $Ds -ArgumentList @('bench', "`"$Drive`"", '--runs', '20', '--out', "`"$tmp`"") `
    -NoNewWindow -PassThru
$p.PriorityClass = 'BelowNormal'
$p.WaitForExit()
if ($p.ExitCode -ne 0) { throw "ds bench failed with exit code $($p.ExitCode)" }

# 5. Keep the results under a stable name.
$tag = ($Drive.TrimEnd('\', ':')).ToLower()
New-Item -ItemType Directory -Force $out | Out-Null
foreach ($ext in 'json', 'md') {
    $f = Get-ChildItem $tmp -Filter "bench-*.$ext" | Select-Object -First 1
    if ($f) { Move-Item -Force $f.FullName (Join-Path $out "bench-wiztree-$tag.$ext") }
}
Remove-Item -Recurse -Force $tmp
Write-Host ''
Get-Content (Join-Path $out "bench-wiztree-$tag.md")
Write-Host ''
Write-Host "Done. Results: $out\bench-wiztree-$tag.md"
