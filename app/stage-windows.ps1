# Collects what the Windows installer ships into src-tauri/target/win-stage (see tauri.windows.conf.json):
# the network helper and our patched Apollo and Moonlight from bin/, without anything a run left behind there.
# Never shipped: Moonlight's settings folder (holds this PC's client private key), logs, portable.dat, caches,
# the *-original backups, and bin/tailscale (unused since the helper).
$ErrorActionPreference = 'Stop'
$repo = Split-Path $PSScriptRoot
$stage = Join-Path $PSScriptRoot 'src-tauri\target\win-stage'
if (Test-Path $stage) { Remove-Item -Recurse -Force $stage }
New-Item -ItemType Directory -Force "$stage\bin" | Out-Null

robocopy "$repo\bin\apollo" "$stage\bin\apollo" /E /NFL /NDL /NJH /NJS /XF '*-original.exe' '*.log' 'sunshine.conf' 'sunshine_state.json' 'state.json' '*.pem' | Out-Null
robocopy "$repo\bin\moonlight" "$stage\bin\moonlight" /E /NFL /NDL /NJH /NJS /XF '*.log' 'portable.dat' '*.ini' /XD 'Moonlight Game Streaming Project' 'cache' | Out-Null
if ($LASTEXITCODE -ge 8) { throw "copy failed ($LASTEXITCODE)" }

Push-Location "$PSScriptRoot\helper"
$go = (Get-Command go -ErrorAction SilentlyContinue).Source
if (-not $go) { $go = "$env:USERPROFILE\go-sdk\go\bin\go.exe" }
& $go build -ldflags='-s -w' -o "$stage\solinear-net.exe" .
Pop-Location
if (-not (Test-Path "$stage\solinear-net.exe")) { throw 'helper build failed' }

# a last check: nothing private made it in
$bad = Get-ChildItem -Recurse $stage | Where-Object { $_.Name -match '\.(ini|log|pem)$|portable\.dat|original' }
if ($bad) { throw "private or leftover files staged: $($bad.FullName -join ', ')" }
"staged: $([math]::Round((Get-ChildItem -Recurse $stage | Measure-Object Length -Sum).Sum / 1MB)) MB"
