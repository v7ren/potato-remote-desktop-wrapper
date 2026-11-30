# Solinear's patch to Moonlight

On top of moonlight-qt `v6.2.0` (github.com/moonlight-stream/moonlight-qt). Everything is off unless the
launcher sets `SOLINEAR_CONTROL=1`, so the patched build behaves like stock Moonlight otherwise.

With `SOLINEAR_CONTROL=1`, during `Moonlight stream <address> <app>`:

| Direction | Line | Meaning |
|---|---|---|
| out (stdout) | `stage <name>` | a connection stage started (`launching`: asking the host to start the app) |
| out | `streaming` | every stage done: video is on its way |
| out | `connected` | the stream is up; input reaches the host |
| out | `error <text>` | a launch or stage failure, as Moonlight would show it |
| out | `ok <command>` / `unknown <command>` | reply to each command |
| out | `ended` | the stream is over |
| out | `game on` / `game off` | gaming mode (captured mouse) changed, by key, toolbar or `combo mouse-mode` |
| in (stdin) | `combo <name>` | one of Moonlight's own Ctrl+Alt+Shift actions: `fullscreen`, `mouse-mode`, `stats`, `ungrab`, `minimize`, `paste`, `quit` |
| in | `screen <1-12>` | presses Ctrl+Alt+Shift+F<n> on the host through the stream (Sunshine/Apollo: show display n) |
| in | `quit` | end the stream |
| in | `toolbar <screens> <current>` | turn on the in-stream toolbar: one button per host screen (none if 1), then FULL, GAME, MORE, END |
| out | `toolbar screen <n>` / `toolbar fullscreen` / `toolbar game on\|off` / `toolbar more` | a click on the in-stream toolbar (MORE: the launcher shows its own menu) |

The in-stream toolbar shows for 5 s once the launcher turns it on, then whenever the pointer reaches the top
edge of the stream (or moves up near it: a windowed stream's pointer leaves through the title bar) and hides
2.5 s after it leaves; clicks on it never reach the host. In gaming (relative) mouse mode there is no pointer to hover
with: Ctrl+Alt+Shift+T frees the mouse and shows the toolbar (a click on the stream captures it again). A
fullscreen Mac stream draws it 44 points down, below the notch and the menu bar. Drawn by the D3D11, DXVA2, Vulkan, SDL and Metal renderers
(not the old macOS AVSampleLayer one).

Also with `SOLINEAR_CONTROL=1`: only the address given on the command line is used. Moonlight otherwise
probes every address the host reports (LAN, other networks) and can stream around Solinear's forwarder.

`Moonlight pair <address> --pin <pin>` with `SOLINEAR_CONTROL=1` opens no window: it prints `pairing`, then
`paired` (exit 0) or `error <text>` (exit 1). The launcher enters the PIN on the host itself.

`SOLINEAR_ALT_TAB=<vk>` (e.g. `0xa2`, any `SOLINEAR_CONTROL` setting): Alt+Tab reaches the host as that key + Tab,
its app switcher. A PC streaming a Mac sends Cmd+Tab this way (Ctrl, which the host maps to Cmd, or the Win key).

Leave stderr alone (not redirected): Moonlight then writes its log to a file as usual.

## Build (Windows x64)

Needs Visual Studio 2022+ C++ build tools, Qt 6.11.2 `win64_msvc2022_64` (aqtinstall: use the commit
moonlight-qt's CI pins; the 3.3.0 release can't read Qt's current index) and the prebuilt libraries.

```bat
git clone --depth 1 --branch v6.2.0 --recurse-submodules --shallow-submodules https://github.com/moonlight-stream/moonlight-qt.git moonlight-src
cd moonlight-src && git am ..\solinear\moonlight-patches\*.patch
powershell -ExecutionPolicy Bypass -File setup-deps.ps1
rem in a "x64 Native Tools" prompt with Qt's bin on PATH:
mkdir ..\moonlight-build && cd ..\moonlight-build
qmake ..\moonlight-src\moonlight-qt.pro CONFIG+=release && nmake release
```

Deploy: `app\release\Moonlight.exe`, `moonlight-src\libs\windows\lib\x64\*.dll`, `AntiHooking.dll` from the
build, the VC++ runtime DLLs, then `windeployqt --release --no-compiler-runtime --no-opengl-sw
--no-system-d3d-compiler --qmldir moonlight-src\app\gui Moonlight.exe`.

**0008:** the H.264 SPS fixup (used when the decoder has no reference-frame invalidation) no longer lowers
`num_ref_frames` below what the encoder wrote. A Mac host's VideoToolbox keeps a long-term reference besides the
last frame; clamped to 1, the decoder dropped one and the picture broke into flashing or stripes until a keyframe.
