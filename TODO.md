# To-do

## Android

1. **Drag speed slider.** Replace the 4 drag-speed presets (gaming mode, mouse stick) with a slider that snaps to the 4 presets (0.75 / 1.5 / 2.5 / 4) and goes beyond them, up to 2.5× Very fast (10). Very fast is still too slow for some people.
2. **Bitrate slider.** A Mbps slider (like Moonlight's video bitrate setting) in Solinear's own controls, so the bitrate can be set without digging into Moonlight's settings.

## All apps (Android, Windows, Mac)

3. **Settings page, with Advanced inside it.** A normal Settings page for Solinear's own options (privacy mode below, etc.). Inside it, an **Advanced** page for the normal Moonlight settings (resolution, frame rate, bitrate, codec, HDR, audio, etc.) in our UI, instead of opening Moonlight's settings.

4. **Guest access** (built on lane/guest; see app/CONTRACT.md "Guests"; untested with a real second account). Share a host with someone on another Tailscale account (Tailscale device sharing), with host-side allow list, per-guest limits (Apollo client permissions), expiry, approve-on-connect and revoke. No server.

5. **Privacy mode: two separate toggles**, set in the Settings page (item 3):
   - **Black out**: the host's real monitors go black while someone is connected.
   - **Lock**: the host locks when the stream ends.
6. **Auto-reconnect.** On a disconnect caused by an error, retry up to 3 times. Quitting the stream on purpose never triggers it.

## Android (more)

7. **App language.** Let the app be shown in languages other than English, with a **System** option that follows the phone's language when we support it.
8. **Switch the host's input language.** A button on the game bar and on the keyboard's extra buttons that switches the *host's* input language (e.g. English ⇄ Chinese input). It should detect which input languages the host has installed and switch between those (Windows: Win+Space; Mac: Ctrl+Space or the host's own shortcut).
9. **Windows key icon.** The Windows key on the Android keyboard bar doesn't look like the Windows logo; use the real 4-pane logo.
10. **Clipboard both ways.** Text copied on the host lands on Android's clipboard, and text copied on Android can be pasted on the host.

## All apps (more)

11. **Better computer-use MCP on the host.** The current MCP (`screenshot`, `act`, `run`) clicks by pixel position, which misses. Put a fuller computer-use server on each host, reachable through Solinear like the current one, that clicks more reliably:
    - read the screen's accessibility tree (Windows UI Automation, Mac Accessibility) and click or type into an element by name or id instead of by pixel;
    - find text or an element and return its position; wait for an element to appear;
    - zoom on a region, scroll, drag, key combos, open an app, read and set the clipboard;
    - screenshots at the true screen scale, so positions match on high-DPI screens.
    Same switches as now: off by default, per machine, commands on a separate switch.

## Updates (plan: docs/updates-plan.html)

12. **Updater on every app.** Windows gets one (new `windows-build` release, .msi with `msiexec /passive`); every Mac build gets a build number so the .dmg updates too; signed update files checked against a built-in public key; never install mid-stream; no downgrades. Later: a host's version badge and "Update this PC" from another device; optional auto-update for hosts nobody sits at.
13. **Android update strip.** Move the update button out of the title row into a strip above the bottom buttons (Available / Downloading / Installing / Failed), so it stops squeezing SOLINEAR. Same strip on the desktop sidebar.

## Picked from Fable's one-of-a-kind list (2026-12-02)

14. **Restart and shut down from the phone.** On the device list (no stream needed): a PC's menu has Restart and Shut down, with a confirm step. The in-stream menu gets them too.
15. **Waker senses the room.** The dongle tells whether the PC is really on, asleep or unplugged (LAN ping, ARP, USB power), so the device list shows the true state instead of "offline".
16. **Honest connection line.** Plain words instead of raw stats: "Direct, 14 ms" or "Relayed through Hong Kong, that's why it's soft", plus a "Why is it laggy?" tap that names the cause (relay, Wi-Fi, encoder, decoder).
17. **Fleet tasks for the AI.** MCP tools that work across all hosts at once: "install this on all three PCs and show which failed", "find that PDF on any of my machines".
18. **Phone as a desk controller.** Sitting at the PC with no stream: the phone is a trackpad, numpad or macro pad, reusing the game pad layouts. Plus a Steam Deck-style controller mode (two trackpads, sticks, gyro aim, back buttons).
19. **Phone as the PC's webcam and mic.** For calls on the PC. Needs a virtual camera and mic driver on Windows and Mac.
20. **Phone approves the scary stuff.** When the AI wants to run a command, or a guest connects, the phone shows exactly what's about to happen. A switch turns this on or off. Fingerprint once per session; after that, plain Allow / Deny.
21. **Autocorrect from the phone keyboard.** Typing on the host with the phone's own keyboard keeps autocorrect, suggestions and swipe typing, and sends the finished words (not raw key presses).

## Agent mode (ACP) — for people who don't game

22. **Ask an agent on the host, from the phone.** A "Do it for me" box: pick a host, type or speak a task ("rename these photos by date", "send the PDF from Downloads to my phone"). The host's Solinear starts an AI agent the user already has (Claude Code, Codex, Gemini CLI… over ACP), hands it Solinear's computer-use MCP, and streams the chat, tool steps and screenshots back to the phone over the tailnet. Approvals use item 20 (fingerprint once, then Allow/Deny). **Built (lane/acp): host Agent mode switch, `/agent/*`, `solinear mcp --self`, Android AgentActivity; item 20 hook is a TODO in `acp/task.rs`; Potato-on-host listing not done.** "Watch" opens the live stream to see it work.
    - Reuse Potato Workspace's Rust ACP client (`D:\pm-workspace\packages\app\src-tauri\src\acp`, MIT) in the host app.
    - If Potato Workspace runs on that host, also list its agents and panes, so its phone access can go over Solinear's tailnet instead of a tunnel.
    - Zero-server holds: the AI is the user's own agent subscription, all traffic stays on the tailnet.

## Host awareness

23. **"Someone just connected" popup on the host.** When a stream starts, the host shows a notification: "Pixel 8 (you@example.com) is now streaming this PC", with **End** and (later, for guests) **Block**. Also when an AI session starts (the AI toast exists already) and when a file arrives. Windows: system toast from the app; Mac: notification centre. A small "connected" badge in the tray while a stream is live. Setting to turn the popup off (on by default).
    - Who connected: the agent sees the device's tailnet name and login when it pairs/starts the stream (WhoIs); Apollo/Sunshine log the client name on connect.
    - Later, the same line on the Waker screen (Fable idea: "REN-PC: phone connected 12 min").

## Later

24. **Pad presets.** Save, name and switch between several layouts for the game pad and the macro pad (e.g. "Minecraft", "Valorant", "Media keys"), in the stream and on the controller screen. Export/import a preset as a file to share it.
