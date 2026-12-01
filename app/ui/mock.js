// Loaded only when window.__TAURI__ is missing (opening the pages straight in a browser).
(() => {
  const listeners = {};
  let st = { signed_in: false, account: "you@example.com", device_name: "Laptop", is_host: false, can_host: true, mac: false, missing: [], error: null, start_at_login: false };
  let settings = { quality: "auto", display_mode: "borderless", reverse_scroll: false, match_keys: true, ai_control: false, ai_shell: false, privacy_blackout: false, privacy_lock: false, notify_connect: true };
  const hosts = [
    { name: "Gaming-PC", ip: "100.64.0.2", os: "windows", online: true, direct: true, ms: 12, path: "Direct · 12 ms", sleep: 1, this_device: true, share: 1,
      screens: [{ id: "\\\\.\\DISPLAY1", name: "Display 1", w: 2560, h: 1440, primary: true }, { id: "\\\\.\\DISPLAY2", name: "Display 2", w: 1920, h: 1080, primary: false }] },
    { name: "Office PC", ip: "100.64.0.4", os: "windows", online: true, direct: false, ms: 180, build: 40, update: 1, path: "Relayed through Hong Kong · 180 ms", screens: [{ id: "1", name: "Display 1", w: 1920, h: 1080, primary: true }] },
    { name: "Studio Mac", ip: "100.64.0.3", os: "mac", online: false, wakeable: true, direct: false, ms: null, screens: [{ id: "1", name: "Built-in", w: 3024, h: 1964, primary: true }] },
  ];
  const q = new URLSearchParams(location.search);
  const guestMock = { mac: q.has("mac"), guests: [], pending: q.has("ask") ? [{ id: 1, login: "friend@example.com", device: "Pixel 8" }] : [], streaming: null };
  let mockT = 0;
  let adv = q.has("adv") ? { adv_fps: 60, adv_bitrate: 40, adv_codec: "HEVC" } : {};
  if (q.has("signedin")) st.signed_in = true;
  if (q.has("empty")) hosts.length = 0;
  if (q.has("mac")) st.mac = true;
  if (q.has("host")) st.is_host = true;
  const page = q.get("page");   // preview a page: ?signedin&page=thispc
  if (page) addEventListener("load", () => {
    document.querySelector(`.nav[data-page="${page === "advanced" ? "settings" : page}"]`)?.click();
    if (page === "advanced") document.getElementById("advancedBtn").click();
  });
  const wait = (ms, v) => new Promise(r => setTimeout(() => r(v), ms));
  const cmds = {
    state: () => ({ ...st }),
    sign_in: async () => { setTimeout(() => { st.signed_in = true; emit("state-changed"); }, 2500); return { url: "https://login.tailscale.com/a/mock" }; },
    switch_account: async () => { st.signed_in = false; setTimeout(() => { st.signed_in = true; st.account = "other@example.com"; emit("state-changed"); }, 2500); return { url: "https://login.tailscale.com/a/mock2" }; },
    set_hosting: ({ enabled }) => { st.is_host = enabled; return { ...st }; },
    set_autostart: ({ enabled }) => { st.start_at_login = enabled; return { ...st }; },
    hosts: () => (q.has("shared") ? [...hosts, { name: "Friend-PC", ip: "100.64.0.9", os: "windows", online: true, direct: false, ms: 60, shared: true, owner: "friend@example.com", path: "Relayed · 60 ms", screens: [] }] : hosts),
    guests: () => guestMock,
    guest_add: ({ login, name, input, clipboard, files, expires_in, ask }) => { guestMock.guests.push({ login, name: name || login, ask, expires: expires_in ? Date.now() / 1000 + expires_in : null, perms: { view: true, input, clipboard, files }, admitted: false, streaming: false }); return guestMock; },
    guest_remove: ({ login }) => { guestMock.guests = guestMock.guests.filter(g => g.login !== login); return guestMock; },
    guest_answer: () => { guestMock.pending = []; return guestMock; },
    guest_end: () => { guestMock.streaming = null; return guestMock; },
    open_link: () => ({ ok: true }),
    host_action: () => ({ status: true }),
    settings: () => settings,
    save_settings: (s) => (settings = s),
    advanced: () => adv,
    save_advanced: ({ adv: a }) => (adv = a),
  choose_inbox: () => (settings = { ...settings, inbox: "C:\\Users\\me\\Downloads\\Solinear" }),
  pick_and_send: () => ({ ok: true, files: 2 }),
  send_files: () => ({ ok: true, files: 1 }),
  approve_state: () => ({ ask: false, approver: null, enrol: null, pending: [] }),
  set_agent_mode: ({ enabled }) => (settings = { ...settings, agent_mode: enabled, agents: ["Claude"] }),
  set_ai: ({ control, shell }) => (settings = { ...settings, ai_control: control, ai_shell: control && shell }),
    update_check: () => ({ current: 41, available: q.has("update") ? 42 : null, notes: "Update this PC from another device.\nSafer updates: signed files." }),
    update_install: async () => { if (q.has("fail")) { await wait(2500); throw "The signature doesn't match."; } return new Promise(() => {}); },
    update_progress: () => { const t = (mockT ||= Date.now()); const d = Math.min(1, (Date.now() - t) / 8000); return { stage: d < 1 ? "downloading" : "installing", done: d * 43e6, total: 43e6 }; },
    session: () => (q.has("live") ? { ip: "100.64.0.2", name: "Gaming-PC", screen: 2, screens: 2 } : null),
    disconnect: () => ({ ok: true }),
    play: async ({ name }) => { await wait(1500); return name === "Studio Mac" ? { ok: false, error: "Studio Mac isn't reachable." } : { ok: true, error: null }; },
    fwd: ({ name, args }) => (cmds[name] ? cmds[name](args) : null),   // the toolbar process forwards every call
    toolbar_info: () => ({ name: "Gaming-PC", ip: "100.64.0.2", os: new URLSearchParams(location.search).get("os") || "windows", screens: hosts[0].screens, current_screen: "\\\\.\\DISPLAY1",
      opts: { quality: "auto", size: null, fps: null, hdr: false, display_mode: "borderless" } }),
  };
  function emit(name, payload) { (listeners[name] || []).forEach(f => f({ event: name, payload })); }
  window.__mockEmit = emit;
  window.__TAURI__ = {
    core: { invoke: async (c, a) => { console.log("invoke", c, a); await wait(40); return cmds[c] ? cmds[c](a) : null; } },
    event: { listen: async (n, f) => { (listeners[n] ||= []).push(f); return () => {}; } },
  };
})();
