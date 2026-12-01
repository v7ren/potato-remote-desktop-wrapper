# Builds Solinear for Windows (the .msi) with a build number, signs it, and with -Publish puts it on GitHub for the in-app updater.
#   .\release-windows.ps1 -Key E:\solinear-keys\update.key              build N = (published build + 1), files in src-tauri\target\solinear-release
#   .\release-windows.ps1 -Key E:\solinear-keys\update.key -Publish     same, then create/update the "windows-build" pre-release
# -Key is the private update key (base64 seed, never in the repo). Make a pair once with `cargo run -- sign --new E:\solinear-keys\update.key`
# in app\src-tauri (writes the key and update.key.pub: paste the .pub line into src-tauri\update-key.pub, and the key into the
# GitHub secret UPDATE_SIGNING_KEY for the Mac). Signing is `solinear.exe sign <key> <file>` (updater.rs sign_cli).
# Needs Rust, Go, node (npx), the staged bin\ folders (stage-windows.ps1), and `gh` signed in for -Publish.
param([Parameter(Mandatory)][string]$Key, [int]$Build = 0, [switch]$Publish, [string]$Notes = '')
$ErrorActionPreference = 'Stop'
$repo = 'v7ren/potato-remote-desktop-wrapper'
$tag = 'windows-build'
if (-not (Test-Path $Key)) { throw "no update key at $Key" }

if ($Build -eq 0) { # next after what's published, so the updater sees it as newer
    $name = gh release view $tag --repo $repo --json name --jq .name 2>$null
    $Build = if ($name -match 'build (\d+)\s*$') { [int]$Matches[1] + 1 } else { 1 }
}
Write-Host "Solinear for Windows - build $Build"
if (-not $Notes) { $Notes = "$(git log -1 --pretty=%s). Solinear on Windows updates itself from this release." }

& "$PSScriptRoot\stage-windows.ps1"
$env:SOLINEAR_BUILD = "$Build" # compiled into the app (updater.rs current())
Push-Location $PSScriptRoot
npx --yes '@tauri-apps/cli@2' build --bundles msi
$failed = $LASTEXITCODE
Pop-Location
Remove-Item Env:SOLINEAR_BUILD
if ($failed) { throw 'tauri build failed' }

$out = "$PSScriptRoot\src-tauri\target\solinear-release"
New-Item -ItemType Directory -Force $out | Out-Null
$built = Get-ChildItem "$PSScriptRoot\src-tauri\target\release\bundle\msi\*.msi" | Sort-Object LastWriteTime | Select-Object -Last 1
if (-not $built) { throw 'no .msi was built' }
$msi = "$out\Solinear-windows.msi"
Copy-Item $built.FullName $msi -Force
Remove-Item "$msi.sig" -ErrorAction SilentlyContinue
& "$PSScriptRoot\src-tauri\target\release\solinear.exe" sign $Key $msi | Out-Null # a GUI exe: the pipe makes this wait
if (-not (Test-Path "$msi.sig")) { throw 'signing failed' }
Write-Host "Built and signed $msi"

if ($Publish) {
    $title = "Solinear for Windows · build $Build"
    gh release view $tag --repo $repo *> $null
    if ($LASTEXITCODE -eq 0) {
        gh release upload $tag $msi "$msi.sig" --repo $repo --clobber
        if ($LASTEXITCODE) { throw 'publish failed' }
        gh release edit $tag --repo $repo --title $title --notes $Notes
    } else {
        gh release create $tag $msi "$msi.sig" --repo $repo --prerelease --title $title --notes $Notes
    }
    if ($LASTEXITCODE) { throw 'publish failed' }
    Write-Host "Published $title"
}
