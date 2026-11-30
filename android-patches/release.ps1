# Builds Solinear for Android signed with the release key, and with -Publish puts it on GitHub for the in-app updater.
#   .\release.ps1              build N = (published build + 1), APK at <Root>\release\Solinear.apk
#   .\release.ps1 -Publish     same, then create/update the "android-build" pre-release (asset Solinear.apk)
# Needs the setup in README.md (moonlight-android patched at <Root>\moonlight-android, gomobile in <Root>\go\bin),
# the key in <Root>\keys (solinear-release.jks + password.txt, never in the repo), and `gh` signed in for -Publish.
param([int]$Build = 0, [switch]$Publish, [string]$Root = 'E:\solinear-android')
$ErrorActionPreference = 'Stop'
$repo = 'v7ren/potato-remote-desktop-wrapper'
$tag = 'android-build'

# every cache and temp file on $Root, none on C:
$env:GOPATH = "$Root\go"; $env:GOMODCACHE = "$Root\go\mod"; $env:GOCACHE = "$Root\go\cache"; $env:GOBIN = "$Root\go\bin"
$env:GOTELEMETRY = 'off'; $env:GOFLAGS = '-modcacherw'; $env:GRADLE_USER_HOME = "$Root\gradle-home"; $env:TEMP = "$Root\tmp"; $env:TMP = $env:TEMP
$env:ANDROID_HOME = "$env:LOCALAPPDATA\Android\Sdk"; $env:ANDROID_NDK_HOME = "$env:ANDROID_HOME\ndk\27.1.12297006"
$env:JAVA_HOME = 'C:\Program Files\Java\jdk-17'; $env:PATH = "$env:USERPROFILE\go-sdk\go\bin;$env:GOBIN;$env:PATH"
New-Item -ItemType Directory -Force "$Root\tmp", "$Root\aar", "$Root\release" | Out-Null

$keystore = "$Root\keys\solinear-release.jks"
if (-not (Test-Path $keystore)) { throw "no release key at $keystore" }
$pw = (Get-Content -Raw "$Root\keys\password.txt").Trim()

if ($Build -eq 0) { # next after what's published, so the updater sees it as newer
    $name = gh release view $tag --repo $repo --json name --jq .name 2>$null
    $Build = if ($name -match 'build (\d+)\s*$') { [int]$Matches[1] + 1 } else { 1 }
}
Write-Host "Solinear for Android - build $Build"

# the network library from this repo's helper
Push-Location "$PSScriptRoot\..\app\helper"
gomobile bind '-target=android/arm64,android/amd64' -androidapi 24 -javapkg com.solinear -trimpath -ldflags='-s -w' -o "$Root\aar\solinearnet.aar" ./mobile
if ($LASTEXITCODE) { throw 'gomobile bind failed' }
Pop-Location
Copy-Item "$Root\aar\solinearnet.aar" "$Root\moonlight-android\app\libs\" -Force

# passwords as ORG_GRADLE_PROJECT_* so they don't show on a command line
$env:ORG_GRADLE_PROJECT_solinearKeystorePassword = $pw; $env:ORG_GRADLE_PROJECT_solinearKeyPassword = $pw
Push-Location "$Root\moonlight-android"
.\gradlew.bat --no-daemon "-Djava.io.tmpdir=$Root\tmp" assembleNonRootRelease "-PsolinearBuild=$Build" "-PsolinearKeystore=$keystore" -PsolinearKeyAlias=solinear
$failed = $LASTEXITCODE
Pop-Location
Remove-Item Env:ORG_GRADLE_PROJECT_solinearKeystorePassword, Env:ORG_GRADLE_PROJECT_solinearKeyPassword
if ($failed) { throw 'gradle build failed' }

$apk = "$Root\release\Solinear.apk"
Copy-Item "$Root\moonlight-android\app\build\outputs\apk\nonRoot\release\app-nonRoot-release.apk" $apk -Force
$apksigner = Get-ChildItem "$env:ANDROID_HOME\build-tools\*\apksigner.bat" | Sort-Object FullName | Select-Object -Last 1
& $apksigner.FullName verify --print-certs $apk | Select-String 'Signer #1 certificate (DN|SHA-256)'
if ($LASTEXITCODE) { throw 'the APK is not signed properly' }
Write-Host "Built $apk"

if ($Publish) {
    $title = "Solinear for Android · build $Build"
    gh release view $tag --repo $repo *> $null
    if ($LASTEXITCODE -eq 0) {
        gh release upload $tag $apk --repo $repo --clobber
        gh release edit $tag --repo $repo --title $title
    } else {
        gh release create $tag $apk --repo $repo --prerelease --title $title --notes 'Solinear for Android. The app updates itself from this release.'
    }
    if ($LASTEXITCODE) { throw 'publish failed' }
    Write-Host "Published $title"
}
