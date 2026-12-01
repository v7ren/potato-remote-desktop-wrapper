const { invoke } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;
const $ = (id) => document.getElementById(id);

// tiny DOM builder: h("div.cls", {attr}, ...children). Text goes in as text nodes, never HTML.
function h(tag, attrs, ...kids) {
  const [t, ...cls] = tag.split(".");
  const el = document.createElement(t);
  if (cls.length) el.className = cls.join(" ");
  for (const [k, v] of Object.entries(attrs || {})) {
    if (k.startsWith("on")) el.addEventListener(k.slice(2), v);
    else if (v === true) el.setAttribute(k, "");
    else if (v !== false && v != null) el.setAttribute(k, v);
  }
  for (const c of kids.flat()) if (c != null && c !== false) el.append(c);
  return el;
}
const icon = (id) => { const s = document.createElementNS("http://www.w3.org/2000/svg", "svg"); s.innerHTML = `<use href="#${id}"/>`; s.setAttribute("aria-hidden", "true"); return s; };
const pad2 = (n) => String(n).padStart(2, "0");

function toast(msg) {
  const t = h("div.toast", {}, h("span.led.on"), String(msg));
  $("toasts").append(t);
  setTimeout(() => t.remove(), 4500);
}
function banner(msg) { $("bannerText").textContent = msg; $("banner").hidden = !msg; }
$("bannerX").onclick = () => banner("");

let S = null;                 // last state
let hostUi = new Map();       // ip -> {screen, busy, error}: survives re-renders
let hostSig = "";
let live = null;              // {ip, name, screen, stage} of the stream this device is playing, or null
let signing = false;          // waiting for the browser sign-in
let pollTimer = null;

// ---------- pages ----------
function go(page) {
  for (const b of document.querySelectorAll(".nav"))
    b.dataset.page === (page === "advanced" ? "settings" : page) ? b.setAttribute("aria-current", "page") : b.removeAttribute("aria-current");
  for (const s of document.querySelectorAll(".page")) s.hidden = s.id !== "page-" + page;
}
for (const b of document.querySelectorAll(".nav")) b.onclick = () => go(b.dataset.page);

// ---------- state ----------
async function refresh() {
  try { S = await invoke("state"); } catch (e) { toast("Couldn't read state: " + e); return; }
  if (S.error) banner(S.error);
  const needs = S.missing && S.missing.length;
  const signedIn = S.signed_in && !needs;
  if (signedIn) signing = false;
  $("welcome").hidden = signedIn;
  $("app").hidden = !signedIn;
  if (!signedIn) {
    $("welcomeText").textContent = needs ? `Install ${S.missing.join(" and ")} first, then reopen Solinear.`
      : "Sign in once, then use the same account on every device.";
    $("signinBtn").hidden = !!needs;
    $("signinBtn").disabled = signing;
    $("signinHint").hidden = !signing;
    return;
  }
  const acct = S.account || "Signed in";
  $("acct").textContent = acct;
  $("acct").title = acct;
  $("avatar").textContent = acct.replace(/[^a-z0-9]/gi, "").slice(0, 2).toUpperCase() || "··";
  $("mod").textContent = S.mac ? "Ctrl+Option+Shift" : "Ctrl+Alt+Shift";
  renderThisPc();
  loadHosts();
}

function renderThisPc() {
  const kind = S.mac ? "Mac" : "PC";
  $("navThis").textContent = `This ${kind}`;
  $("thisTitle").textContent = `THIS ${kind.toUpperCase()}`;
  $("hostTitle").textContent = `Let my other devices stream this ${kind}`;
  $("deviceName").textContent = S.device_name || "";
  const sw = $("hostSwitch");
  sw.setAttribute("aria-checked", String(!!S.is_host));
  const on = !!S.is_host;
  const perms = S.perms || {};
  // a Mac can only start hosting once both permissions are on (turning it off always works)
  const needPerms = S.mac && S.can_host && !on && (perms.screen === false || perms.input === false);
  sw.disabled = !S.can_host || needPerms;
  $("hostStatus").textContent = !S.can_host ? "Not available" : on ? "Ready" : "Off";
  $("hostLed").className = "led" + (on ? " red pulse" : "");
  $("navLed").className = "led" + (on ? " red pulse" : "");
  const note = $("hostNote");
  note.hidden = false;
  if (!S.can_host) note.textContent = S.mac
    ? "To stream this Mac, install Sunshine (brew tap LizardByte/homebrew && brew install sunshine) and reopen Solinear."
    : "Streaming from this PC isn't available yet.";
  else if (needPerms) note.textContent = "Allow Screen Recording and Accessibility below to turn this on.";
  else if (on && !S.mac) note.textContent = "Solinear runs as admin while hosting, so your input reaches games that run as admin.";
  else if (!on && !S.mac) note.textContent = "Turning this on asks Windows for admin: games that run as admin only take input from an admin app.";
  else note.hidden = true;
  $("macPerms").hidden = !(S.mac && S.can_host);
  for (const [k, txt, btn] of [["screen", "permScreen", "allowScreen"], ["input", "permInput", "allowInput"]]) {
    $(txt).textContent = perms[k] === false ? "OFF" : "ON";
    $(btn).hidden = perms[k] !== false;
  }
  // hosting with a permission missing: say so once per run (the stream would be black, or clicks/keys ignored)
  const missing = S.mac && on && (perms.screen === false ? "Screen Recording" : perms.input === false ? "Accessibility" : null);
  if (missing && !window.__permWarned) { window.__permWarned = true; toast(`macOS has ${missing} off for Solinear: open This Mac and click Allow…`); }
  $("loginSwitch").setAttribute("aria-checked", String(!!S.start_at_login));
}

$("loginSwitch").onclick = async (e) => {
  const sw = e.currentTarget, want = sw.getAttribute("aria-checked") !== "true";
  sw.disabled = true; sw.setAttribute("aria-checked", String(want));
  try { S = await invoke("set_autostart", { enabled: want }); }
  catch (err) { banner("Start at login: " + err); }
  sw.disabled = false;
  refresh();
};

$("hostSwitch").onclick = async (e) => {
  const sw = e.currentTarget, want = sw.getAttribute("aria-checked") !== "true";
  sw.disabled = true; sw.setAttribute("aria-checked", String(want));
  try { S = await invoke("set_hosting", { enabled: want }); }
  catch (err) { banner("Setup failed: " + err); }
  refresh();
};

// ---------- sign in / switch ----------
// the system opens the link in the default browser's last profile, which may be the wrong one
const showLink = (r) => ($("signinUrl").value = (r && r.url) || "");
$("copyUrl").onclick = async () => {
  try { await navigator.clipboard.writeText($("signinUrl").value); $("copyUrl").textContent = "Copied"; }
  catch { $("signinUrl").select(); }
};
function waitForSignIn() {
  signing = true;
  refresh();
  clearInterval(pollTimer);
  pollTimer = setInterval(async () => { await refresh(); if (!signing) clearInterval(pollTimer); }, 1500);
}
$("signinBtn").onclick = async () => {
  $("signinBtn").disabled = true;
  try { showLink(await invoke("sign_in")); waitForSignIn(); }
  catch (e) { toast("Sign-in failed: " + e); $("signinBtn").disabled = false; }
};
$("switchBtn").onclick = async () => {
  try { showLink(await invoke("switch_account")); hostSig = ""; waitForSignIn(); }
  catch (e) { toast("Couldn't switch account: " + e); }
};

// ---------- devices ----------
async function loadHosts(force) {
  let list;
  try { list = await invoke("hosts"); live = await invoke("session"); } catch (e) { return; }
  for (const [ip, r] of restarts) {
    const up = list.some(x => x.ip === ip && x.online);
    if (!up) r.down = true;
    else if (r.down || Date.now() - r.at > 300000) restarts.delete(ip);  // answers again (or gave up waiting)
  }
  const sig = JSON.stringify([list, live, [...restarts.keys()], latestBuild()]);
  if (sig === hostSig && !force) return;   // don't rebuild (and steal focus) when nothing changed
  hostSig = sig;
  $("navCount").textContent = pad2(list.length);
  const box = $("hosts");
  box.replaceChildren();
  if (!list.length) {
    box.append(h("div.card.empty", {}, h("div.os", {}, icon("i-off")),
      h("div.dot", {}, "NO DEVICES FOUND"),
      h("p", {}, "Install Solinear on your other PC, sign in with the same account and turn on hosting under This PC.")));
    return;
  }
  for (const host of list.filter(x => !x.shared)) box.append(hostCard(host));
  const shared = list.filter(x => x.shared);
  if (shared.length) box.append(h("h2.shared-h.mono", {}, "SHARED WITH YOU"));
  for (const host of shared) box.append(hostCard(host));
}
$("scanBtn").onclick = async (e) => {
  const b = e.currentTarget; b.disabled = true;
  await loadHosts(true);
  b.disabled = false;
};

// ip -> {down}: hosts we restarted, shown as "Restarting…" until they have gone down and answer again
const restarts = new Map();
const behind = (host) => latestBuild() > 0 && !host.this_device && (host.build || 0) < latestBuild();  // runs an older Solinear
const hostMenu = (host) => {
  const items = [["restart", "Restart"], ["shutdown", "Shut down"], ...(host.sleep === 1 ? [["sleep", "Sleep"]] : []),
    ...(host.update === 1 && behind(host) ? [["update", "Update this PC"]] : [])];
  const pop = h("div.menu", { hidden: true }, items.map(([act, label]) =>
    Object.assign(h("button", { role: "menuitem" }, label), { onclick: () => { pop.hidden = true; confirmAct(host, act, label); } })));
  const b = h("button.kebab", { "aria-label": `${host.name} actions`, "aria-haspopup": "menu", title: "Restart, shut down" }, "⋮");
  b.onclick = (e) => { e.stopPropagation(); const open = pop.hidden; closeMenus(); pop.hidden = !open; };
  return h("div.kebab-wrap", {}, b, pop);
};
const closeMenus = () => { for (const m of document.querySelectorAll(".menu")) m.hidden = true; };
addEventListener("click", closeMenus);
function confirmAct(host, act, label) {
  const close = () => back.remove();
  const yes = h("button.btn", {}, label.toUpperCase());
  const back = h("div.modal", {}, h("div.dlg", { role: "alertdialog", "aria-label": `${label} ${host.name}` },
    h("p", {}, `${label} ${host.name}?`),
    h("p.muted.tiny", {}, act === "update" ? `Installs build ${latestBuild()} and restarts Solinear there. It waits if someone is streaming it.` : act === "restart" ? "Anything unsaved on it may be lost." : act === "shutdown" ? "You can wake it again from here if you have a Waker." : "It wakes again from here."),
    h("div.row", {}, Object.assign(h("button.btn-line", {}, "Cancel"), { onclick: close }), yes)));
  yes.onclick = async () => {
    close();
    try {
      await invoke("host_action", { ip: host.ip, name: act });
      if (act === "restart" || act === "update") restarts.set(host.ip, { down: false, at: Date.now() });
      toast(act === "restart" ? `Restarting ${host.name}…` : act === "update" ? `Updating ${host.name}…` : `${label} sent to ${host.name}.`);
      loadHosts(true);
    } catch (e) { toast(`Couldn't ${label.toLowerCase()} ${host.name}: ${e}`); }
  };
  back.onclick = (e) => e.target === back && close();
  document.body.append(back);
  yes.focus();
}

function hostCard(host) {
  const ui = hostUi.get(host.ip) || {};
  hostUi.set(host.ip, ui);
  const screens = host.screens || [];
  if (!ui.screen || !screens.some(s => s.id === ui.screen)) ui.screen = (screens.find(s => s.primary) || screens[0] || {}).id ?? null;
  const streaming = live && live.ip === host.ip;
  if (streaming && live.screen && screens[live.screen - 1]) ui.screen = screens[live.screen - 1].id;  // show what's on screen

  const restarting = restarts.has(host.ip);
  const badge = restarting ? "Restarting…" : host.online ? (host.path || `${host.direct ? "Direct" : "Relayed"}${host.ms != null ? ` · ${host.ms} ms` : ""}`) : host.wakeable ? "Asleep" : "Offline";
  const pick = host.shared ? h("span.single", {}, `Shared by ${host.owner || "someone"}`)
    : screens.length > 1
    ? h("div.seg.sm", { role: "group", "aria-label": "Screen" }, screens.map((s, i) => {
        const b = h("button", { "aria-pressed": String(s.id === ui.screen), title: `${s.w}×${s.h}${s.primary ? " · main" : ""}` }, `Screen ${i + 1}`);
        b.onclick = () => { ui.screen = s.id; for (const x of b.parentNode.children) x.setAttribute("aria-pressed", String(x === b)); };
        return b;
      }))
    : h("span.single", {}, "Single display");
  const err = h("div.err", { role: "alert", hidden: !ui.error }, h("span.led.red"), h("span", {}, ui.error || ""));
  const stage = h("div.stage", { "aria-live": "polite", hidden: true }, h("span.spin"), h("span", {}, ""));
  // send files: buttons, or drop files/folders on the card (see the drag-drop listener below)
  const xfer = h("div.stage", { "aria-live": "polite", hidden: true }, h("span.spin"), h("span", {}, ""));
  const send = (folder) => invoke("pick_and_send", { ip: host.ip, name: host.name, folder }).catch((e) => toast("Couldn't send: " + e));
  const sendRow = host.online && host.share
    ? h("div.files", {},
        h("span.mono.tiny", {}, "FILES"),
        Object.assign(h("button.btn-line", { title: `Pick files to send to ${host.name}` }, "Send files"), { onclick: () => send(false) }),
        Object.assign(h("button.btn-line", { title: `Pick a folder to send to ${host.name}` }, "Send folder"), { onclick: () => send(true) }),
        h("span.muted.tiny.hint", {}, "or drop them here"))
    : null;
  ui.transfer = (done, total) => {
    xfer.hidden = !total;
    xfer.lastChild.textContent = total ? `Sending… ${Math.floor((done / total) * 100)}% of ${mb(total)}` : "";
  };
  ui.repaint = () => paint();
  const btn = h("button.btn" + (streaming ? ".stop" : ""), {});
  const menu = host.online && !restarting && !host.shared ? hostMenu(host) : null;  // a PC shared with you has no power menu
  const wake = !host.online && host.wakeable;  // asleep, and a Solinear Waker is home to wake it
  const paint = () => {
    btn.disabled = !streaming && ((!host.online && !wake) || !!ui.busy || restarting);
    btn.replaceChildren(...(streaming ? ["DISCONNECT"] : ui.busy ? [h("span.spin"), wake ? "WAKING" : "CONNECTING"]
      : wake ? [icon("i-play"), "WAKE"] : [icon("i-play"), "PLAY"]));
    const step = streaming ? live.stage : ui.busy ? ui.stage : null;  // what the connection is doing right now
    stage.hidden = !step; stage.lastChild.textContent = step ? step + "…" : "";
    err.hidden = !ui.error; err.lastChild.textContent = ui.error || "";
  };
  btn.onclick = async () => {
    if (streaming) {
      btn.disabled = true;
      try { await invoke("disconnect"); } catch (e) { toast("Couldn't disconnect: " + e); }
      return loadHosts(true);
    }
    ui.busy = true; ui.error = null; ui.stage = null; paint();
    if (wake) {
      ui.stage = "Waking it up (can take a minute)";
      paint();
      try { await invoke("wake", { ip: host.ip }); } catch (e) { ui.error = String(e); }
      ui.busy = false; ui.stage = null;
      return ui.error ? paint() : loadHosts(true);
    }
    try {
      const r = await invoke("play", { ip: host.ip, name: host.name, screen: screens.length > 1 ? ui.screen : null });
      if (!r.ok) ui.error = r.error || "Couldn't start the stream.";
    } catch (e) { ui.error = "Couldn't start the stream: " + e; }
    ui.busy = false; paint();
  };
  paint();
  return h("div.card.host" + (host.online ? "" : ".off"), { "data-ip": host.share && host.online ? host.ip : null, "data-name": host.name },
    h("div.top", {},
      h("div.os", {}, icon(host.os === "mac" ? "i-mac" : "i-win")),
      h("div.grow", {},
        h("div.nm", {}, h("span.led" + (streaming ? ".red.pulse" : host.online ? ".on" : ""), { title: streaming ? "Streaming" : host.online ? "Online" : "Offline" }), h("b", { title: host.name }, host.name),
          streaming && h("span.tag.live", {}, live.stage ? "CONNECTING" : "STREAMING"),
          host.shared && h("span.tag", { title: `Shared with you by ${host.owner || "its owner"}. You can stream it; the owner decides the rest.` }, "SHARED"),
          host.this_device && h("span.tag", { title: "The PC you're using now. Streaming it shows a screen inside a screen: handy only for testing." }, "THIS DEVICE")),
        h("span.badge", {}, badge),
        !restarting && host.online && behind(host) && h("span.badge.behind", { title: `Runs an older Solinear than build ${latestBuild()}` }, host.build ? `build ${host.build}` : "old build")),
      menu),
    h("div.bottom", {}, pick, btn),
    stage,
    sendRow,
    xfer,
    err);
}
const mb = (n) => n >= 1 << 30 ? (n / (1 << 30)).toFixed(1) + " GB" : n >= 1 << 20 ? (n / (1 << 20)).toFixed(1) + " MB" : Math.max(1, Math.round(n / 1024)) + " KB";

// files dropped on a device card go to that device (where the OS lets them in: an app running as administrator
// on Windows gets no drops from normal windows, so there it's the buttons)
try {
  window.__TAURI__.webview.getCurrentWebview().onDragDropEvent((e) => {
    const p = e.payload;
    const at = (pos) => pos && document.elementFromPoint(pos.x / devicePixelRatio, pos.y / devicePixelRatio)?.closest(".card.host[data-ip]");
    for (const c of document.querySelectorAll(".card.drop")) c.classList.remove("drop");
    if (p.type === "over" || p.type === "enter") at(p.position)?.classList.add("drop");
    if (p.type === "drop") {
      const card = at(p.position);
      if (!card) return toast("Drop files on a device to send them there.");
      invoke("send_files", { ip: card.dataset.ip, name: card.dataset.name, paths: p.paths }).catch((err) => toast("Couldn't send: " + err));
    }
  });
} catch (e) { /* the browser mock: no drops */ }
listen("transfer", (e) => hostUi.get(e.payload.ip)?.transfer?.(e.payload.done, e.payload.total));

// ---------- settings ----------
let settings = {};
const save = async () => {
  try { settings = await invoke("save_settings", settings); } catch (e) { toast("Couldn't save settings: " + e); }
};
function paintSettings() {
  for (const seg of document.querySelectorAll("#page-settings .seg"))
    for (const b of seg.children) b.setAttribute("aria-pressed", String(settings[seg.dataset.key] === b.dataset.v));
  for (const id of ["reverse_scroll", "match_keys", "ai_control", "ai_shell", "agent_mode", "privacy_blackout", "privacy_lock", "notify_connect"]) $(id).setAttribute("aria-checked", String(!!settings[id]));
  $("ai_shell").disabled = !settings.ai_control;
  $("agentsFound").textContent = (settings.agents || []).length ? "Found here: " + settings.agents.join(", ") : "No agent found yet. Install Claude Code, Codex or Gemini CLI and sign in to it.";
  $("inbox").value = settings.inbox || "";
}
$("allowScreen").onclick = () => invoke("allow", { kind: "screen" });
$("allowInput").onclick = () => invoke("allow", { kind: "input" });
$("inboxBtn").onclick = async () => {
  try { settings = await invoke("choose_inbox"); paintSettings(); } catch (e) { toast("Couldn't change the folder: " + e); }
};
for (const seg of document.querySelectorAll("#page-settings .seg"))
  for (const b of seg.children) b.onclick = () => { settings[seg.dataset.key] = b.dataset.v; paintSettings(); save(); };
for (const id of ["reverse_scroll", "match_keys", "privacy_blackout", "privacy_lock", "notify_connect"]) $(id).onclick = () => { settings[id] = !settings[id]; paintSettings(); save(); };
for (const id of ["ai_control", "ai_shell"]) $(id).onclick = async () => {
  const want = { control: !!settings.ai_control, shell: !!settings.ai_shell };
  want[id === "ai_control" ? "control" : "shell"] = !settings[id];
  try { settings = await invoke("set_ai", want); paintSettings(); } catch (e) { toast("Couldn't save: " + e); }
};
// ---------- "Ask my phone first": the switch, the phone, and the questions that wait (host's own window only) ----------
let appr = { ask: false, approver: null, enrol: null, pending: [] };
function paintApprover() {
  $("approve_ask").setAttribute("aria-checked", String(!!appr.ask));
  $("approverRow").hidden = !appr.approver;
  if (appr.approver) $("approverName").textContent = `Approver: ${appr.approver.device} (key ${appr.approver.fingerprint})`;
}
$("approve_ask").onclick = async () => {
  try { appr = await invoke("approve_set", { ask: !appr.ask }); paintApprover(); } catch (e) { toast("Couldn't save: " + e); }
};
$("approverRemove").onclick = () => {
  if (!confirm(`Stop using ${appr.approver.device} to approve? AI actions will then wait for you here.`)) return;
  invoke("approve_remove").then((a) => { appr = a; paintApprover(); }).catch((e) => toast("Couldn't remove: " + e));
};
let askDlg = null, askKey = "";
async function pollApprovals() {
  try { appr = await invoke("approve_state"); } catch (e) { return; }
  paintApprover();
  const e = appr.enrol, p = appr.pending[0];
  const key = e ? "e" + e.fingerprint : p ? "p" + p.id : "";
  if (key === askKey) return;
  askKey = key;
  askDlg?.remove(); askDlg = null;
  if (!key) return;
  const answer = (fn) => () => { fn().then((a) => { appr = a; paintApprover(); }).catch((x) => toast(String(x))); };
  const buttons = e
    ? [["Don't allow", () => invoke("approve_enrol", { accept: false })], ["Use this phone", () => invoke("approve_enrol", { accept: true })]]
    : [["Deny", () => invoke("approve_decide", { id: p.id, allow: false })], ["Allow", () => invoke("approve_decide", { id: p.id, allow: true })]];
  const body = e
    ? [h("p", {}, `Use ${e.device} to approve AI actions${appr.approver ? ", instead of " + appr.approver.device : ""}?`),
       h("p.muted.tiny", {}, `Its key is ${e.fingerprint}. It must show the same code. If you didn't just start this on your phone, don't allow it.`)]
    : [h("p", {}, p.kind === "command" ? `An AI agent (${p.from}) wants to run:` : `An AI agent (${p.from}) wants to use this computer.`),
       p.kind === "command" ? h("pre.mono", { style: "white-space:pre-wrap;max-height:40vh;overflow:auto" }, p.summary) : "",
       h("p.muted.tiny", {}, "No answer in a minute counts as Deny. You can also answer on your phone.")];
  askDlg = h("div.modal", {}, h("div.dlg", { role: "alertdialog", "aria-label": "AI approval" }, ...body,
    h("div.row", {}, ...buttons.map(([t, f], i) => Object.assign(h(i ? "button.btn" : "button.btn-line", {}, t), { onclick: answer(f) })))));
  document.body.append(askDlg);
}
setInterval(pollApprovals, 2000);
pollApprovals();
$("agent_mode").onclick = async () => {
  try { settings = await invoke("set_agent_mode", { enabled: !settings.agent_mode }); paintSettings(); } catch (e) { toast("Couldn't save: " + e); }
};
async function loadSettings() {
  try { settings = await invoke("settings"); paintSettings(); } catch (e) { toast("Couldn't load settings: " + e); }
}

// ---------- advanced (Moonlight's own options; a missing key = Auto / default) ----------
let adv = {};
const ADV_SWITCH = { adv_hdr: false, adv_audio_host: false, adv_pacing: false, adv_vsync: true };  // shown when unset
const advSave = async () => {
  try { adv = await invoke("save_advanced", { adv }); } catch (e) { toast("Couldn't save: " + e); }
  paintAdv();
};
function paintAdv() {
  for (const seg of document.querySelectorAll("#page-advanced .seg"))
    for (const b of seg.children) b.setAttribute("aria-pressed", String(String(adv[seg.dataset.adv] ?? "") === b.dataset.v));
  for (const [id, d] of Object.entries(ADV_SWITCH)) $(id).setAttribute("aria-checked", String(adv[id] ?? d));
  $("adv_bitrate").value = adv.adv_bitrate || 20;
  $("bitrateVal").textContent = adv.adv_bitrate ? adv.adv_bitrate + " Mbps" : "· AUTO";
  $("bitrateAuto").hidden = !adv.adv_bitrate;
}
for (const seg of document.querySelectorAll("#page-advanced .seg"))
  for (const b of seg.children) b.onclick = () => {
    const k = seg.dataset.adv;
    if (b.dataset.v) adv[k] = k === "adv_fps" ? Number(b.dataset.v) : b.dataset.v; else delete adv[k];
    advSave();
  };
for (const id of Object.keys(ADV_SWITCH)) $(id).onclick = () => { adv[id] = !(adv[id] ?? ADV_SWITCH[id]); advSave(); };
$("adv_bitrate").oninput = (e) => { $("bitrateVal").textContent = e.target.value + " Mbps"; };
$("adv_bitrate").onchange = (e) => { adv.adv_bitrate = Number(e.target.value); advSave(); };
$("bitrateAuto").onclick = () => { delete adv.adv_bitrate; advSave(); };
$("advReset").onclick = () => { adv = {}; advSave(); };
$("advancedBtn").onclick = () => go("advanced");
$("advBack").onclick = () => go("settings");
async function loadAdvanced() {
  try { adv = await invoke("advanced"); paintAdv(); } catch (e) { toast("Couldn't load settings: " + e); }
}

// ---------- boot ----------
listen("toast", (e) => toast(e.payload));
listen("state-changed", () => { hostSig = ""; refresh(); });
listen("session-changed", () => loadHosts(true).then(paintStrip));
listen("play-stage", (e) => {
  const ui = hostUi.get(e.payload.ip);
  if (ui) { ui.stage = e.payload.text; ui.repaint?.(); }
});
// ---------- guests (This PC): people on other Tailscale accounts ----------
let guestState = { guests: [], pending: [], streaming: null, mac: false };
const asked = new Set();   // request ids already shown as a dialog
const EXPIRY = [["1 hour", 3600], ["1 day", 86400], ["1 week", 604800], ["No limit", null]];
const left = (t) => { const s = t - Date.now() / 1000; return s <= 0 ? "expired" : s < 5400 ? `${Math.ceil(s / 60)} min left` : s < 172800 ? `${Math.ceil(s / 3600)} h left` : `${Math.ceil(s / 86400)} days left`; };
function paintGuests() {
  const g = guestState, box = $("guestList");
  box.replaceChildren(...g.guests.map((x) => {
    const chips = [["VIEW", true], ["INPUT", x.perms.input], ["CLIPBOARD", x.perms.clipboard], ["FILES", x.perms.files]].filter(c => c[1]).map(c => h("span.tag", {}, c[0]));
    return h("div.guest-row", {},
      h("div.grow", {}, h("div.nm", {}, h("b", {}, x.name), x.name !== x.login && h("span.muted.small", {}, "  " + x.login)),
        h("div.chips", {}, chips, h("span.mono.tiny.muted", {}, x.expires ? left(x.expires) : "no time limit"), !x.ask && h("span.mono.tiny.muted", {}, "· no asking"))),
      x.streaming && h("span.tag.live", {}, "STREAMING"),
      Object.assign(h("button.btn-line", { "aria-label": `Remove ${x.login}` }, "Remove"), { onclick: () => removeGuest(x) }));
  }));
  $("guestMacNote").hidden = !g.mac;
  $("guestBar").hidden = !g.streaming;
  if (g.streaming) $("guestBarText").textContent = `${g.streaming.client || "A device"} (${g.streaming.login}, guest) is streaming this ${S?.mac ? "Mac" : "PC"}`;
  for (const p of g.pending) if (!asked.has(p.id)) { asked.add(p.id); askDialog(p); }
}
async function loadGuests() {
  try { guestState = await invoke("guests"); paintGuests(); } catch (e) { /* not hosting: nothing to show */ }
}
function askDialog(p) {
  const kind = S?.mac ? "Mac" : "PC";
  const close = () => { back.remove(); clearTimeout(timer); };
  const answer = async (allow) => { close(); try { guestState = await invoke("guest_answer", { id: p.id, allow }); paintGuests(); } catch (e) { toast("Couldn't answer: " + e); } };
  const back = h("div.modal", { "data-ask": p.id }, h("div.dlg", { role: "alertdialog", "aria-label": `${p.login} wants to stream this ${kind}` },
    h("p", {}, h("b", {}, p.login), ` wants to stream this ${kind}`),
    h("p.muted.tiny", {}, `From ${p.device || "a device"}. No answer in a minute counts as Deny.`),
    h("div.row", {}, Object.assign(h("button.btn-line", {}, "Deny"), { onclick: () => answer(false) }), Object.assign(h("button.btn", {}, "ALLOW"), { onclick: () => answer(true) }))));
  const timer = setTimeout(close, 60000);
  document.body.append(back);
}
function removeGuest(x) {
  const close = () => back.remove();
  const back = h("div.modal", {}, h("div.dlg", { role: "alertdialog", "aria-label": `Remove ${x.login}` },
    h("p", {}, `Remove ${x.login}?`),
    h("p.muted.tiny", {}, "Their stream ends now and they can't connect again until you add them back."),
    h("div.row", {}, Object.assign(h("button.btn-line", {}, "Cancel"), { onclick: close }),
      Object.assign(h("button.btn", {}, "REMOVE"), { onclick: async () => { close(); try { guestState = await invoke("guest_remove", { login: x.login }); paintGuests(); } catch (e) { toast("Couldn't remove: " + e); } } }))));
  back.onclick = (e) => e.target === back && close();
  document.body.append(back);
}
$("guestAdd").onclick = () => {
  const mac = guestState.mac;
  const login = h("input", { type: "text", placeholder: "friend@example.com", "aria-label": "Guest's Tailscale login", autocomplete: "off" });
  const name = h("input", { type: "text", placeholder: "Name (optional)", "aria-label": "Name" });
  const box = (label, on) => { const i = h("input", { type: "checkbox" }); i.checked = on; i.disabled = mac; return [i, h("label.opt", {}, i, label)]; };
  const [input, inputL] = box("Mouse, keyboard and game controller", true), [clip, clipL] = box("Clipboard", false), [files, filesL] = box("Send and receive files", false);
  const ask = h("input", { type: "checkbox" }); ask.checked = true;
  let expiry = 86400;
  const seg = h("div.seg.sm", { role: "group", "aria-label": "Access lasts" }, EXPIRY.map(([label, secs]) => {
    const b = h("button", { "aria-pressed": String(secs === expiry) }, label);
    b.onclick = () => { expiry = secs; for (const x of seg.children) x.setAttribute("aria-pressed", String(x === b)); };
    return b;
  }));
  const err = h("p.muted.tiny", { role: "alert" }, "");
  const close = () => back.remove();
  const go = Object.assign(h("button.btn", {}, "ADD"), { onclick: async () => {
    try {
      guestState = await invoke("guest_add", { login: login.value, name: name.value, input: input.checked, clipboard: clip.checked, files: files.checked, expires_in: expiry, ask: ask.checked });
      close(); paintGuests();
    } catch (e) { err.textContent = String(e); }
  } });
  const back = h("div.modal", {}, h("div.dlg", { role: "dialog", "aria-label": "Add guest" },
    h("p", {}, h("b", {}, "Add guest")),
    login, name,
    h("p.muted.tiny", {}, "They can always watch and control the screen" + (mac ? ". On a Mac they get full control." : ". Also allow:")),
    inputL, clipL, filesL,
    h("p.muted.tiny", {}, "Access lasts"), seg,
    h("label.opt", {}, ask, "Ask me each time they connect"),
    err,
    h("div.row", {}, Object.assign(h("button.btn-line", {}, "Cancel"), { onclick: close }), go)));
  back.onclick = (e) => e.target === back && close();
  document.body.append(back);
  login.focus();
};
$("guestEnd").onclick = async () => { try { guestState = await invoke("guest_end"); paintGuests(); } catch (e) { toast("Couldn't end it: " + e); } };
$("tsShare").onclick = () => invoke("open_link", { url: "https://login.tailscale.com/admin/machines" }).catch(() => {});
listen("guest-request", () => loadGuests());
listen("guests-changed", () => loadGuests());
listen("guest-stream", () => loadGuests());
setInterval(() => { if (S?.is_host) loadGuests(); }, 5000);   // time left, and a request that arrived while the window was away
loadGuests();

// ---------- updates (builds from GitHub): the strip at the bottom of the sidebar ----------
// state: ready (Build N is ready) | dl (downloading, installing) | err (failed, Retry)
const upd = { current: null, build: null, notes: "", state: "ready", err: "", p: null, dismissed: null };
const latestBuild = () => Math.max(upd.current || 0, upd.build || 0);  // what the devices should be running
function paintStrip() {
  const strip = $("strip"), installing = upd.state === "dl" && upd.p?.stage === "installing";
  strip.hidden = !upd.build || upd.dismissed === upd.build;
  if (strip.hidden) return;
  const dl = upd.state === "dl", err = upd.state === "err", p = upd.p || {};
  const waits = !dl && !err && live;  // never mid-stream: the button waits for the stream to end
  $("sTitle").textContent = err ? "Update failed" : installing ? `Installing build ${upd.build}` : dl ? `Downloading build ${upd.build}` : `Build ${upd.build} is ready`;
  $("sSub").textContent = err ? upd.err : installing ? "Solinear restarts by itself" : dl ? (p.total ? `${mb(p.done)} of ${mb(p.total)}` : "Starting…")
    : waits ? "Waits until you stop streaming" : `You have build ${upd.current}`;
  $("sNew").hidden = dl || err || !upd.notes;
  $("sBtn").hidden = installing; $("sBtn").textContent = err ? "Retry" : "Update"; $("sBtn").disabled = dl || waits;
  $("sBar").hidden = !dl; $("sFill").style.width = (installing || !p.total ? 100 : (p.done / p.total) * 100) + "%";
  $("sX").hidden = installing; strip.classList.toggle("err", err);
  $("sNotes").hidden = $("sNotes").hidden || dl || err; $("sNotes").textContent = upd.notes;
}
async function checkUpdate() {
  let u;
  try { u = await invoke("update_check"); } catch (e) { return; }
  if (u.current != null && !$("version").textContent.includes("build")) $("version").textContent += " · build " + u.current;
  if (upd.state === "dl") return;
  const changed = latestBuild();
  Object.assign(upd, { current: u.current, build: u.available, notes: u.notes || "" });
  paintStrip();
  if (latestBuild() !== changed) { hostSig = ""; loadHosts(); }  // device badges compare with it
}
$("sNew").onclick = () => { $("sNotes").hidden = !$("sNotes").hidden; };
$("sX").onclick = () => { upd.dismissed = upd.build; paintStrip(); };
$("sBtn").onclick = async () => {
  upd.state = "dl"; upd.err = ""; upd.p = null; paintStrip();
  const poll = setInterval(async () => { try { upd.p = await invoke("update_progress"); paintStrip(); } catch {} }, 500);
  try { await invoke("update_install"); }  // the app quits and reopens as the new build
  catch (e) { upd.state = "err"; upd.err = String(e); }
  clearInterval(poll); paintStrip();
};
checkUpdate();
setInterval(checkUpdate, 6 * 3600 * 1000);
window.__TAURI__.app?.getVersion?.().then(v => ($("version").textContent = "v" + v)).catch(() => {});
go("devices");
loadSettings();
loadAdvanced();
refresh();
setInterval(() => { if (!signing) refresh(); }, 15000);
window.addEventListener("focus", () => { if (!signing) refresh(); }); // pick up permissions allowed in System Settings
