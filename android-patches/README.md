# Solinear for Android

Solinear's phone client: upstream moonlight-android `v12.2` (github.com/moonlight-stream/moonlight-android) plus
the patches here, with Solinear's network helper built into the app as a Go library (`app/helper/mobile`, via
gomobile). No Tailscale app, no VPN slot: the app runs its own tailnet node in-process, like the desktop app's helper.

What the patch adds (`com.solinear.DevicesActivity` is the launcher; the stock PC list stays under
"Moonlight PCs (advanced)"):

1. Starts the node (`com.solinear.mobile.Mobile.start(stateDir, hostname)` → `"<port> <token>"`, the same
   control API as the desktop helper; see "Network helper" in `app/CONTRACT.md`).
2. Not signed in: **Sign in** opens the login URL from `POST /login` in the browser.
3. Signed in: lists the account's online devices whose agent answers `GET /info` (hosts with Solinear hosting on).
4. Tap: `POST /connect` (the host's streaming ports appear on `[::1]`, base port 57989), pairs if needed
   (Moonlight's `PairingManager` with a random PIN while the app posts that PIN to the agent's `/pair`, as
   `app/src-tauri/src/moonlight.rs` `pair()` does; `/cancel` on failure), `POST /keys {"client_os": ""}` for full
   permissions, then starts Moonlight's `Game` on the "Desktop" app. The paired server cert is kept per host IP.

Build changes: applicationId `com.solinear.client` (installs next to real Moonlight), label "Solinear", minSdk 24
(gomobile's minimum), ABIs `arm64-v8a` + `x86_64` only (what the Go library is built for), ndkVersion 28.2 (the
NDK installed here; upstream pins 29.0).

## Build (Windows)

Needs: Android SDK with `platforms;android-37.0` (upstream's compileSdk), NDK 27.1 (gomobile) and 28.2 (app),
JDK 17, Go (`%USERPROFILE%\go-sdk\go\bin`). Keep caches off C: — every command below assumes:

```powershell
$env:GOPATH='E:\solinear-android\go'; $env:GOMODCACHE="$env:GOPATH\mod"; $env:GOCACHE="$env:GOPATH\cache"; $env:GOBIN="$env:GOPATH\bin"
$env:GRADLE_USER_HOME='E:\solinear-android\gradle-home'; $env:TEMP='E:\solinear-android\tmp'; $env:TMP=$env:TEMP
$env:ANDROID_HOME="$env:LOCALAPPDATA\Android\Sdk"; $env:ANDROID_NDK_HOME="$env:ANDROID_HOME\ndk\27.1.12297006"
$env:JAVA_HOME='C:\Program Files\Java\jdk-17'; $env:PATH="$env:USERPROFILE\go-sdk\go\bin;$env:GOBIN;$env:PATH"
```

1. The network library (from `app/helper`; once: `go install golang.org/x/mobile/cmd/gomobile@latest golang.org/x/mobile/cmd/gobind@latest` and `gomobile init`):

   ```powershell
   gomobile bind -target=android/arm64,android/amd64 -androidapi 24 -javapkg com.solinear -trimpath -ldflags='-s -w' -o E:\solinear-android\aar\solinearnet.aar ./mobile
   ```

   Don't `go mod tidy` in `app/helper`: nothing imports `golang.org/x/mobile`, so tidy drops it and `gomobile bind` fails.

2. The app:

   ```powershell
   git clone --recurse-submodules https://github.com/moonlight-stream/moonlight-android E:\solinear-android\moonlight-android
   cd E:\solinear-android\moonlight-android; git checkout -b solinear v12.2
   git am C:\path\to\solinear\android-patches\*.patch
   mkdir app\libs; copy E:\solinear-android\aar\solinearnet.aar app\libs\
   "sdk.dir=$($env:ANDROID_HOME -replace '\\','/')" | Out-File -Encoding ascii local.properties
   .\gradlew.bat --no-daemon assembleNonRootDebug
   ```

   APK: `app\build\outputs\apk\nonRoot\debug\app-nonRoot-debug.apk` (package `com.solinear.client.debug`).

3. Install on a phone with USB debugging on: `adb install -r <apk>` (or copy the APK over and open it).

To change the patch: commit on the `solinear` branch, then `git format-patch v12.2..solinear -o <this folder>`
(author email set to the `example.invalid` placeholder, as in `moonlight-patches/`).

## Android notes

- Android denies apps `net.Interfaces` and `/etc/resolv.conf`; `mobile/android.go` pulls in Tailscale's
  `feature/androidbin` fallback (one synthetic interface + Android DNS). Network changes (Wi-Fi ↔ mobile) are
  noticed late; a Java-backed `netmon.RegisterInterfaceGetter` is the upgrade if that matters.
- Tailscale's logger needs a directory: `mobile.Start` sets `TS_LOGS_DIR` to the state dir.
- The node lives in the app process: it stops when Android kills the app. A foreground service comes with the
  later milestones (controls, files, clipboard).
