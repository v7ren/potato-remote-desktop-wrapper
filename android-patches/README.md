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

On the stream (`com.solinear.stream`, only for streams started from the device list; stock Moonlight launches are
unchanged):

The approved mock is `spec/stream-controls-mock.html` (open it in a browser; it is interactive).

- **Ring mouse** (`VirtualMouseView`, view logic in `Viewport`): the host pointer's tip is fixed to the grey mouse's
  top-left corner (sent as absolute positions). Drag the centre pad to move it; left/right arcs = tap to click, hold or
  drag = drag with that button; hold the top dot and circle it = scroll (clockwise down, 15° a notch), tap = middle
  click; bottom striped dot = menu; padlock pins it; × shrinks it to a circle docked to the left/right edge (drag it,
  tap to bring the mouse back). Near the right/bottom edge the picture slides the other way so the pointer reaches the
  host's last pixel with the mouse still on screen. Holding a drag at or past the phone's edge keeps the pointer moving that
  way (faster the deeper and longer); moving back inward or lifting stops it. Pinch zooms 1×–4×; zoomed, the view follows the mouse.
- With the mouse shrunk or off, or in Touch mode: Moonlight's touch gestures (tap = click there, drag = pointer
  follows, 2-finger tap = right click, 2-finger swipe = scroll, 3-finger tap = keyboard) plus pinch = zoom.
- **Menu button** (•••, just above the keyboard button) and the phone's Back gesture open the menu, so it is reachable
  with the mouse shrunk or off. Back first closes an open menu, keyboard or game pad; a real mouse's right-click
  (which Android also reports as Back) stays a right-click.
- **Mac host:** the bar reads ⌃ ⌥ ⌘ ⇧ (Control, Option, Command, Shift) on the same codes (the host maps Win to
  Command, Alt to Option); Mac shortcuts (⌘C, ⌘Tab, ⌘Space, ⌃↑, ⇧⌘3/4, ⌥⌘Esc…); Return and ⌦; no PrtScr/ScrLk/Pause/Ins;
  the menu's Desktop is F11 and C+A+Del becomes Force quit. Debug: add `--es demo_os mac` to the demo command.
- **Keyboard** (`KeyBarView`): the phone's keyboard (any language, sent as text) with
  Solinear's bar on top (Custom, Shortcut, Ctrl, Shift, Alt, Win, •••, ✕). Any bar key swaps in Solinear's own
  keyboard (real key down/up, multi-touch); a tapped Ctrl/Shift/Alt/Win stays held until tapped again or ✕; with
  nothing held (and not on •••) the phone keyboard comes back. ••• = F-keys, Esc/Tab/PrtScr/ScrLk/Pause, arrows,
  Ins/Home/End/PgUp/PgDn/Del, symbols.
- **Game pad** (`GamePadView`): stick = WASD, A/B/X/Y = Space/E/R/F.
- **Menu** (`StreamControls`): Quit, Screen, Record (not yet), Screenshot (to Photos), Sound on/off, Desktop (Win+D),
  Lock, Rotate (auto / upright / sideways), Shut down and Restart (confirmed), Settings / Task Mgr / Files (the
  agent's `/action` control, taskmgr, explorer), Send files (`/file/put`, into the host's Files folder),
  Ctrl+Alt+Del; Cursor/Touch, Virtual mouse, Gaming mode, Lock zoom and position; Keyboard, Custom, Game pad;
  quality, resolution and fps (these reconnect), stream stats; Hide wallpaper and Black out the host's screen are
  placeholders until the host supports them.

Look: Solinear's desktop design (`com.solinear.ui.Sol`: near-black, 1px borders, white primary buttons, red accent,
JetBrains Mono from `res/font`, OFL notice in `assets/`). Icon: Solinear's mark as an adaptive vector icon
(`drawable/ic_solinear_foreground.xml`, from `app/ui/icons/logo.svg`) plus legacy PNGs from `src-tauri/icons/icon.png`.

Updater (`com.solinear.Updater`, like the Mac's `updater.rs`): reads the `android-build` release of
v7ren/potato-remote-desktop-wrapper ("Solinear for Android · build N", asset `Solinear.apk`, github.com URLs only);
when N is above this build's `BuildConfig.SOLINEAR_BUILD` the device list shows UPDATE, which downloads the APK and
installs it with `PackageInstaller` (Android asks once to allow installs from Solinear). Build 0 (debug/local)
never updates. Updates only install over an APK signed with the same key.

Debug builds only: `adb shell am start -n com.solinear.client.debug/com.solinear.DevicesActivity --es demo_stream 100.64.0.1`
opens the stream screen without connecting: a fake 1920×1080 desktop is drawn and every input is logged
(`adb logcat -s SolinearInput`) instead of sent.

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
   gomobile bind '-target=android/arm64,android/amd64' -androidapi 24 -javapkg com.solinear -trimpath -ldflags='-s -w' -o E:\solinear-android\aar\solinearnet.aar ./mobile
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

Release (package `com.solinear.client`, versionCode 400000+N, signed with the release key):

```powershell
.\release.ps1            # build N = published build + 1 -> E:\solinear-android\release\Solinear.apk
.\release.ps1 -Publish   # same, then create/update the android-build pre-release the app updates from
```

It rebuilds the network library, builds `assembleNonRootRelease` with the key, and checks the signature. The key is
`E:\solinear-android\keys\solinear-release.jks` (+ `password.txt`), made once with keytool, never in the repo or on
GitHub: **back that folder up**. Losing it means every phone has to uninstall once to take a build with a new key.
A debug build (`com.solinear.client.debug`) and the release install side by side.

To change the patch: commit on the `solinear` branch, then `git format-patch --binary v12.2..solinear -o <this folder>`
(author email set to the `example.invalid` placeholder, as in `moonlight-patches/`).

## Android notes

- Android denies apps `net.Interfaces` and `/etc/resolv.conf`; `mobile/android.go` pulls in Tailscale's
  `feature/androidbin` fallback (one synthetic interface + Android DNS). Network changes (Wi-Fi ↔ mobile) are
  noticed late; a Java-backed `netmon.RegisterInterfaceGetter` is the upgrade if that matters.
- Tailscale's logger needs a directory: `mobile.Start` sets `TS_LOGS_DIR` to the state dir.
- The node lives in the app process: it stops when Android kills the app. A foreground service comes with the
  later milestones (controls, files, clipboard).
