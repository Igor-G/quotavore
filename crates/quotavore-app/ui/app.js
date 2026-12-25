// Quotavore popover. Plain JS, no build step: the Rust side does the work,
// this file renders its JSON.
"use strict";

const T = window.__TAURI__;
const invoke = (cmd, args) => T.core.invoke(cmd, args);
const $ = (s) => document.querySelector(s);

if (/Mac/.test(navigator.userAgent)) document.documentElement.classList.add("vibrant");

const ORIGINS = [
  ["you", "You", "--s1"],
  ["subagents", "Subagents", "--s2"],
  ["other_sessions", "Other sessions", "--s3"],
  ["background_tasks", "Background tasks", "--s4"],
  ["scheduled", "Scheduled", "--s5"],
  ["headless", "Headless (-p / SDK)", "--s6"],
];

// tab: now | limit | fixes, or a page under Settings: settings | machines | storage | advanced
const state = { errors: {}, usedOffer: null, starting: null, setupError: null, renaming: null, renameTo: "", tab: "now", alertOpen: false, focus: null, window: "5h", period: { "5h": null, week: null }, hist: {}, snap: null, recs: null, open: new Set(), confirm: null, busy: false, at: 0,
  doctor: null, doctorAt: 0, prefs: null, back: "now",
  relay: null, relayBusy: false, relayConfirm: null, lastJoin: null,
  pair: { name: "", host: "", custom: false, customHost: "", code: null, short: null, joinCode: "", joining: false, known: [], joined: null } };

// ---- formatting -------------------------------------------------------------------
const esc = (s) => String(s ?? "").replace(/[&<>"']/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" })[c]);
function money(x) {
  if (x == null) return "–";
  if (x < 100) return "$" + x.toFixed(2);
  return "$" + Math.round(x).toLocaleString("en-US");
}
const smoney = (x) => (x < 0 ? "−" + money(-x) : money(x));
const pts = (p) => (p == null ? "" : p < 0.1 && p > 0 ? "<0.1" : p.toFixed(1));
function dur(s) {
  s = Math.max(0, Math.round(s));
  if (s < 60) return s + "s";
  const m = Math.floor(s / 60);
  if (m < 60) return m + "m";
  const h = Math.floor(m / 60);
  if (h < 48) return h + "h " + (m % 60) + "m";
  return Math.floor(h / 24) + "d";
}
const ago = (s) => (s == null ? "" : s < 45 ? "just now" : dur(s) + " ago");
function clock(epoch) {
  const d = new Date(epoch * 1000), now = new Date();
  const t = d.toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" });
  if (d.toDateString() === now.toDateString()) return t;
  return d.toLocaleDateString([], { weekday: "short" }) + " " + t;
}
// A reset or other moment: the time today, weekday within a day, the date beyond that.
function when(epoch, now) {
  if (Math.abs(epoch - now) < 20 * 3600) return clock(epoch);
  const d = new Date(epoch * 1000);
  return d.toLocaleDateString([], { weekday: "short", day: "numeric", month: "short" }) + ", " + d.toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" });
}
function model(m) {
  if (!m) return "";
  const r = /claude-([a-z]+)-(\d+)(?:-(\d+))?/.exec(m);
  return r ? r[1][0].toUpperCase() + r[1].slice(1) + " " + r[2] + (r[3] && r[3].length < 3 ? "." + r[3] : "") : m;
}
const home = (p) => (p || "").replace(/^\/(Users|home)\/[^/]+/, "~");

let toastTimer;
function toast(msg) {
  const t = $("#toast");
  t.textContent = msg;
  t.classList.add("show");
  clearTimeout(toastTimer);
  toastTimer = setTimeout(() => t.classList.remove("show"), Math.max(3200, msg.length * 55));
}

// A reset or other moment, short: the time today, the weekday within the week, else the date.
function short(epoch, now) {
  const d = new Date(epoch * 1000);
  const t = d.toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" });
  if (d.toDateString() === new Date(now * 1000).toDateString()) return t;
  if (Math.abs(epoch - now) < 6.5 * 86400) return d.toLocaleDateString([], { weekday: "short" }) + " " + t;
  return d.toLocaleDateString([], { day: "numeric", month: "short" }) + " " + t;
}

// Remembered per viewer: a closed warning stays closed until a different one comes.
const store = {
  get(k) { try { return localStorage.getItem("quotavore." + k); } catch (e) { return null; } },
  set(k, v) { try { v == null ? localStorage.removeItem("quotavore." + k) : localStorage.setItem("quotavore." + k, v); } catch (e) { /* private mode */ } },
};

// The 5 s refresh writes a part of the page only when it changed, and puts the keyboard focus (and
// what was being typed) back where it was.
function focusKey(el) {
  const a = document.activeElement;
  if (!a || a === el || !el.contains(a)) return null;
  const by = (x) => { const d = [...x.attributes].find((t) => t.name.startsWith("data-")); return d ? `[${d.name}="${CSS.escape(d.value)}"]` : null; };
  let sel = a.id ? "#" + CSS.escape(a.id) : by(a);
  if (!sel) { const p = a.parentElement && by(a.parentElement); if (!p) return null; sel = `${p} > ${a.tagName.toLowerCase()}${a.getAttribute("role") ? "[role]" : ""}`; }
  const typed = a.tagName === "INPUT";
  return { sel, i: Math.max(0, [...el.querySelectorAll(sel)].indexOf(a)), value: typed ? a.value : null, at: typed && a.type !== "number" ? [a.selectionStart, a.selectionEnd] : null };
}
function put(el, html, before) {
  if (el._html === html) return;
  const k = focusKey(el);
  el.innerHTML = html;
  el._html = html;
  if (before) before();
  const all = k ? el.querySelectorAll(k.sel) : [], to = all[k && k.i] || all[0];
  if (!to) return;
  if (k.value != null && to.value !== k.value) to.value = k.value;
  to.focus({ preventScroll: true });
  if (k.at) to.setSelectionRange(k.at[0], k.at[1]);
}

// ---- meters -----------------------------------------------------------------------
// Each limit says one thing in words: when it runs out, or where it lands, and when it resets.
// The finer numbers (what 1% is worth, the share from outside Claude Code) live in Usage.
function renderMeters(s) {
  const names = { "5h": "5-hour limit", week: "Weekly limit" };
  const by = Object.fromEntries((s.meter || []).map((m) => [m.name, m]));
  const boost = (s.offers || []).find((o) => o.kind === "boost");
  const times = boost ? ` <small class="times" title="${esc(boost.title)}">${esc(boost.times)}x</small>` : "";
  const stale = s.meter_age_s != null && s.meter_age_s > 1800 ? ` · reading from ${ago(s.meter_age_s)}` : "";
  // API billing (and Bedrock, Vertex) has no plan limits: Claude Code never reports any there
  const none = s.claude_code === false ? ["Claude Code not found", "Install it and send a message"]
    : s.statusline_installed && s.week_usd > 0 && !by.week && !by["5h"] ? ["No limits reported yet", "None come with API billing: see Usage for dollars"]
    : ["No reading yet", "Send a message in Claude Code"];
  put($("#meters"), ["5h", "week"].map((k) => {
    const m = by[k];
    if (!m && k === "5h" && s.no_five) {
      return `<div class="meter"><span class="name">${names[k]}</span><span class="pct">–</span>
        <div class="bar"></div><span class="line">No 5-hour limit</span><span class="sub">Your plan has only the weekly limit</span></div>`;
    }
    if (!m) {
      return `<div class="meter"><span class="name">${names[k]}</span><span class="pct">–</span>
        <div class="bar"></div><span class="line">${none[0]}</span><span class="sub">${none[1]}</span></div>`;
    }
    const p = m.projected_pct != null ? Math.min(m.projected_pct, 999) : null;
    // the bar's colour agrees with its words: where it is heading, not only where it is
    const full = m.pct >= 100;
    const lvl = m.limit_at || m.pct >= 85 ? "crit" : m.pct >= 60 || (p != null && p >= 90) ? "warn" : "";
    let line = "";
    if (full) line = `<span class="status crit">Limit reached</span>`;
    else if (m.limit_at) line = `<span class="status crit">Runs out ~${clock(m.limit_at)}</span>`;
    else if (p != null && p >= 90) line = `<span class="status warn">On pace for ${Math.round(p)}%</span>`;
    else if (p != null) line = `On pace for ${Math.round(p)}%`;
    // the plan's limits changed inside this window (an upgrade): it counts from then
    const resets = `resets ${short(m.resets_at, s.now)}${m.changed_at ? ` · limits changed ${short(m.changed_at, s.now)}` : ""}`;
    const detail = [`resets in ${dur(m.resets_at - s.now)}`, m.usd_per_pct ? `1% ≈ ${money(m.usd_per_pct)} at list price` : "",
      m.untracked_pct >= 1 ? `≈${Math.round(m.untracked_pct)}% from outside Claude Code` : ""].filter(Boolean).join(" · ");
    const proj = p != null && !m.limit_at && !full ? `<div class="proj" style="left:calc(${Math.min(p, 100)}% - 1px)"></div>` : "";
    return `<div class="meter" title="${esc(detail)}">
      <span class="name">${names[k]}${times}</span><span class="pct">${Math.round(m.pct)}<small>%</small></span>
      <div class="bar" role="meter" aria-valuenow="${m.pct}" aria-valuemin="0" aria-valuemax="100" aria-label="${names[k]}"><div class="fill ${lvl}" style="width:${Math.min(m.pct, 100)}%"></div>${proj}</div>
      <span class="line">${line}</span><span class="sub">${resets}${stale}</span></div>`;
  }).join(""));
}

// Anthropic's temporary offers: what holds now and until when, a line each. What to do about it
// opens with a click, and by itself when it's time to act.
// An opened warning folds them: with both open there's no room left for the page below.
const offerOpen = (o) => (state.offers && o.id in state.offers ? state.offers[o.id] : o.urgent && !state.alertOpen);
function renderOffers(s) {
  const closed = (store.get("offer.closed") || "").split(" ");
  const icon = (d) => `<svg viewBox="0 0 16 16" width="12" height="12" aria-hidden="true"><path d="${d}" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round"/></svg>`;
  const rows = (s.offers || []).filter((o) => !closed.includes(o.id)).map((o) => {
    const reset = o.kind === "reset", open = offerOpen(o), id = esc(o.id);
    return `<div class="offer${o.urgent ? " now" : ""}"><button class="head" data-offerfold="${id}" aria-expanded="${open}"><b>${esc(o.title)}</b><span class="until">${reset ? "use by" : "until"} ${esc(when(o.until, s.now))}</span>${icon(open ? "M4 10l4-4 4 4" : "M4 6l4 4 4-4")}</button>
      ${open ? `<div class="body">${esc(o.advice)}</div><div class="acts">${reset ? `<button class="btn" data-offeropen>Open Claude's usage page</button><button class="btn" data-offerused="${id}">I've used it</button>`
        : `<button class="btn" data-offerclose="${id}">Hide</button>`}</div>` : ""}</div>`;
  });
  if (state.usedOffer) rows.unshift(`<div class="offer"><div class="head"><b>Marked as used</b><span class="until">${esc(state.usedOffer.title)}</span><button class="link" data-offerundo>Undo</button></div></div>`);
  put($("#offers"), rows.length ? `<div class="offers">${rows.join("")}</div>` : "");
}

function renderBanner(s) {
  let b = "";
  const go = (step, label) => state.starting === step ? `<button class="btn primary" disabled>${label === "Start" ? "Starting…" : "Setting up…"}</button>` : `<button class="btn primary" data-setup="${step}">${label}</button>`;
  const F = state.setupError;
  if (F && (F.step === "agent" ? !s.agent_running : !s.statusline_installed)) {
    const cmd = F.missing ? "curl -fsSL https://github.com/Igor-G/quotavore/releases/latest/download/install.sh | sh" : F.step === "agent" ? "quotavore agent install" : "quotavore setup";
    b = `<div class="banner failed" role="alert"><div class="txt"><b>${F.missing ? "The quotavore command line isn't installed." : "That didn't work."}</b> ${F.missing ? "The app needs it. Install it in Terminal:" : `${esc(F.text.replace(/[.\s]*$/, "."))} In Terminal, this may say more:`}</div>
      <div class="cmd"><code>${esc(cmd)}</code><button class="btn" data-copy="${esc(cmd)}">Copy</button></div>
      <div class="acts">${go(F.step, "Try again")}</div></div>`;
  } else if (state.loadError) {
    b = `<div class="banner"><div class="txt"><b>Couldn't refresh.</b> ${esc(state.loadError)}</div><button class="btn" data-refresh>Try again</button></div>`;
  } else if (!s.agent_running) {
    b = `<div class="banner"><div class="txt"><b>Not collecting.</b> The background agent isn't running. It reads Claude Code's files and starts at login.</div>
      ${go("agent", "Start")}</div>`;
  } else if (!s.statusline_installed && !(s.meter || []).length) {
    b = `<div class="banner"><div class="txt"><b>No plan meter yet.</b> Quotavore reads your limits from Claude Code's status line. Your settings are backed up first.</div>
      ${go("statusline", "Set up")}</div>`;
  } else if (s.alert && store.get("alert.closed") !== s.alert.id) {
    // The meter already says when it runs out. The warning adds who is using it and what to
    // do, folded to one line until opened, and it can be closed.
    const a = s.alert, c = (a.culprits || [])[0];
    const live = c && s.live.some((l) => l.session_id === c.session_id);
    const head = c && c.share >= 0.4 ? `<b>${esc(c.label)}</b> is using most of it` : `<b>${esc(a.title)}</b>`;
    const open = state.alertOpen;
    b = `<div class="banner guard ${a.level === "pace" ? "warn" : "crit"}${open ? " open" : ""}" role="alert">
      <div class="head"><span class="pip"></span><button class="txt" data-alertfold aria-expanded="${open}">${head}</button>
        <button class="icon-btn" data-alertfold aria-label="${open ? "Fold" : "More"}"><svg viewBox="0 0 16 16" width="12" height="12" aria-hidden="true"><path d="${open ? "M4 10l4-4 4 4" : "M4 6l4 4 4-4"}" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round"/></svg></button>
        <button class="icon-btn" data-alertclose aria-label="Close"><svg viewBox="0 0 16 16" width="12" height="12" aria-hidden="true"><path d="M4.5 4.5l7 7M11.5 4.5l-7 7" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round"/></svg></button></div>
      ${open ? `<div class="body">${esc(a.title)}. ${esc(a.body)}</div>
      <div class="acts">${live ? `<button class="btn" data-showsess="${esc(c.session_id)}">Show ${esc(c.label)}</button>` : ""}${a.fix ? `<button class="btn" data-gofix="${esc(a.fix)}">See the fix</button>` : ""}<button class="btn" data-win-show="${esc(a.window)}">Who used it</button></div>` : ""}</div>`;
  } else if (newRelease(s) && store.get("update.closed") !== s.updates.latest) {
    const U = s.updates;
    b = `<div class="banner"><div class="txt"><b>Quotavore ${esc(U.latest)} is out.</b> This Mac has ${esc(U.current)}.${U.auto ? " It installs by itself within a day." : ""}</div>
      ${updateBtn(s)}<button class="icon-btn" data-updateclose aria-label="Not now"><svg viewBox="0 0 16 16" width="12" height="12" aria-hidden="true"><path d="M4.5 4.5l7 7M11.5 4.5l-7 7" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round"/></svg></button></div>`;
  } else if (diskNote(s)) {
    const D = diskNote(s);
    b = `<div class="banner"><div class="txt">${D.low ? `<b>${bytes(D.free)} free on this disk.</b> ${bytes(D.can)} of Claude Code's data can go.`
      : `<b>${bytes(D.can)} of Claude Code's data can go.</b> From sessions that ended.`}</div>
      <button class="btn" data-diskopen>Review</button><button class="icon-btn" data-diskclose aria-label="Not now"><svg viewBox="0 0 16 16" width="12" height="12" aria-hidden="true"><path d="M4.5 4.5l7 7M11.5 4.5l-7 7" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round"/></svg></button></div>`;
  }
  put($("#banner"), b);
}

// ---- updates ------------------------------------------------------------------------
const newRelease = (s) => !!(s.updates && s.updates.latest && verNewer(s.updates.latest, s.updates.current));
function verNewer(a, b) {
  const p = (v) => String(v || "").replace(/^v/, "").split(".").map(Number);
  const x = p(a), y = p(b);
  if (x.length !== 3 || y.length !== 3 || x.concat(y).some(isNaN)) return false;
  for (let i = 0; i < 3; i++) if (x[i] !== y[i]) return x[i] > y[i];
  return false;
}
const updateBtn = (s) => state.updating ? `<button class="btn" disabled>Updating…</button>` : `<button class="btn primary" data-update>Update</button>`;
const pluginBehind = (m) => (m.behind || []).some((l) => l.startsWith("the Claude Code plugin"));
const quotavoreBehind = (m) => (m.behind || []).some((l) => l.startsWith("Quotavore"));
// another machine's Update button: asked already (and not failed) shows that instead
function machineUpdateBtn(s, m) {
  if (m.this || !quotavoreBehind(m) || !m.asks) return "";
  if (m.update && !m.update.why) return `<button class="btn" disabled>Updating…</button>`;
  return `<button class="btn primary" data-updatemachine="${esc(m.name)}">${m.update ? "Try again" : "Update"}</button>`;
}
// a machine that's behind: what's out, and what to do there
function behindLines(s, m) {
  const tok = m.behind.some((l) => l.startsWith("Quotavore")), plug = m.behind.some((l) => l.startsWith("the Claude Code plugin"));
  // installed and current: the sessions running now started before it
  const restart = m.plugin_next && !plug
    ? `<span class="meta wrap">Plugin ${esc(m.plugin_next)} is installed${m.this ? "" : " there"}: Claude Code uses it from its next start</span>` : "";
  if (!tok && !plug) return restart;
  const latest = s.updates.latest, target = tok ? latest : m.version;
  const out = [tok ? `Quotavore ${latest}` : "", plug ? `plugin ${target}` : ""].filter(Boolean).join(" and ");
  const how = [];
  if (tok && !m.this) {
    if (m.update && m.update.why) return `<span class="meta warn">Couldn't install Quotavore ${esc(m.update.to)}</span><span class="meta wrap">${esc(cap(m.update.why))}</span>`;
    if (m.update) return `<span class="meta wrap">Installing Quotavore ${esc(m.update.to)}, asked ${esc(ago(s.now - m.update.at))}: it starts once ${esc(m.name)} next hears from this Mac, within the hour</span>`;
    how.push(m.os === "windows" ? "run quotavore update there (Windows doesn't update itself yet)"
      : !m.asks ? "updating it from here needs 0.10.12 there: run quotavore update there once (or turn on Update automatically)"
      : s.updates.auto ? "it updates by itself within a day, or Update does it now" : "Update installs it there");
  }
  if (plug) how.push(m.this ? `Update ${tok ? "brings the plugin along" : "updates it"}; Claude Code uses it once restarted` : "/plugin in Claude Code there, then restart it");
  return `<span class="meta warn">${esc(out)} ${tok && plug ? "are" : "is"} out</span>${how.length ? `<span class="meta wrap">${esc(cap(how.join("; ")))}</span>` : ""}`;
}

// ---- tabs -------------------------------------------------------------------------
const folder = (p) => (p || "").replace(/[\\/]+$/, "").split(/[\\/]/).pop();
const since = (iso, now) => (iso ? ago(now - Date.parse(iso) / 1000) : "");

// Where a session runs / what drives it: a badge in front of every session name.
const KINDS = {
  terminal: ["Terminal", "You, in a terminal (claude)"],
  ide: ["IDE", "Claude Code inside an editor"],
  desktop: ["Desktop", "The Claude desktop app"],
  cloud: ["Cloud", "Claude Code on the web / remote"],
  headless: ["Headless", "claude -p or the Agent SDK: a script or tool runs it, nobody is typing"],
  scheduled: ["Scheduled", "Started by a scheduled task"],
  background: ["Background", "A background session"],
};
// Which machine a session runs on, when more than one reports here: a pill in the machine's own
// colour (this Mac's is plain), so a glance down the list tells them apart.
const MACHINE_ICON = `<svg viewBox="0 0 16 16" aria-hidden="true"><rect x="2" y="3" width="12" height="8" rx="1.5" fill="none" stroke="currentColor" stroke-width="1.6"/><path d="M5.5 13.5h5" stroke="currentColor" stroke-width="1.6" stroke-linecap="round"/></svg>`;
function machineTag(s, name, show = s.machines.length > 1) {
  if (!name || !show) return "";
  const me = s.machines.some((m) => m.this && m.name === name);
  return `<span class="mtag ${me ? "me" : ""}" style="--h:${hue("machine:" + name)}" title="On ${esc(me ? "this Mac" : name)}">${MACHINE_ICON}<span>${esc(me ? "This Mac" : name)}</span></span>`;
}

function kindBadge(i) {
  const [name, tip] = KINDS[i && i.kind] || KINDS.terminal;
  return `<span class="kind k-${esc(i && i.kind || "terminal")}" title="${esc(tip)}">${name}</span>`;
}

// Generated title under a name that doesn't say what the session is about.
function subtitle(label, i) {
  return i.ai_title && i.ai_title.toLowerCase() !== String(label).toLowerCase() ? i.ai_title : "";
}

// Expanded: what it was asked last, what it just did, where it lives, how to get back in.
function tipsBlock(tips) {
  if (!tips || !tips.length) return "";
  return `<div class="label">Tips for this session</div>` + tips.map((t) => {
    const a = t.action || "";
    const fix = a.startsWith("quotavore apply ") ? a.slice(15) : null;
    const cmd = !fix && (a.startsWith("quotavore ") || a.startsWith("/"));
    return `<div class="tip">${esc(t.text)}${a && !cmd && !fix ? ` · ${esc(a)}` : ""}</div>` +
      (fix ? `<div class="acts"><button class="btn" data-gofix="${esc(fix)}">See the fix</button></div>` : "") +
      (cmd ? `<div class="cmd"><code>${esc(a)}</code><button class="btn" data-copy="${esc(a)}">Copy</button></div>` : "");
  }).join("");
}

function sessionDetail(sid, i, project, machine, now, extra = "", label = "") {
  const facts = [i.started ? "started " + since(i.started, now) : "", i.prompts ? i.prompts + (i.prompts === 1 ? " prompt" : " prompts") : "",
    i.subagents ? i.subagents + (i.subagents === 1 ? " subagent" : " subagents") + " working" : ""].filter(Boolean).join(" · ");
  const about = subtitle(label, i);
  return `<div class="detail">${extra}${tipsBlock(i.tips)}
    ${about ? `<div class="label">About</div><div class="prompt">${kindBadge(i)}${esc(about)}</div>` : ""}
    ${i.context ? `<div class="label">Working on</div><div class="prompt">${esc(i.context)}</div>` : ""}
    ${i.prompt ? `<div class="label">Last prompt</div><div class="prompt">${esc(i.prompt)}</div>` : ""}
    ${i.recent && i.recent.length ? `<div class="label">Recent steps</div><div class="steps">${i.recent.map((r) => `<span>${esc(r)}</span>`).join("")}</div>` : ""}
    ${facts ? `<div class="facts">${esc(facts)}</div>` : ""}
    <div class="path">${esc(home(project))}${i.branch ? " · " + esc(i.branch) : ""}${machine ? " · " + esc(machine) : ""}</div>
    ${plainId(sid) ? `<div class="cmd"><code>claude --resume ${esc(sid)}</code><button class="btn" data-copy="claude --resume ${esc(sid)}">Copy</button></div>` : ""}
  </div>`;
}

// Only a plain session ID goes into a command someone will paste into a shell (Quotavore refuses
// others when it reads transcripts; this keeps an older database's rows out too).
function plainId(sid) {
  return typeof sid === "string" && /^[0-9A-Za-z_-]{1,64}$/.test(sid);
}

// A session's own soft colour, the same everywhere it shows: hues that don't read as a state.
const HUES = [212, 262, 330, 190, 290, 28, 168, 236];
function hue(name) {
  let h = 0;
  for (const ch of String(name || "")) h = (h * 31 + ch.codePointAt(0)) >>> 0;
  return HUES[h % HUES.length];
}
const initial = (name) => (String(name || "?").match(/[\p{L}\p{N}]/u) || ["?"])[0];

// The part of a row that opens it, for the keyboard and screen readers too.
const opens = (open) => `role="button" tabindex="0" aria-expanded="${!!open}"`;

// Two lines per session: its name and cost, then what it is doing. The rest opens in place.
function liveItem(l, s) {
  const i = l.info || {};
  const elsewhere = s.machines.length > 1 || !s.machines.some((m) => m.this && m.name === l.machine);
  const mtag = machineTag(s, l.machine, elsewhere);
  const busy = l.status === "busy";
  const doing = busy && i.recent && i.recent.length ? i.recent[0] + (i.subagents ? ` · ${i.subagents} subagent${i.subagents > 1 ? "s" : ""}` : "")
    : busy ? "working" : ago(l.last_activity_s);
  const meta = [doing, model(l.model)].filter(Boolean).join(" · ");
  const badge = i.kind && i.kind !== "terminal" ? kindBadge(i) : "";
  const right = l.burn_usd_h >= 0.01 ? `${money(l.burn_usd_h)}<small>/h</small>` : l.usd_5h > 0 ? (l.pts_5h != null ? pts(l.pts_5h) + "%" : money(l.usd_5h)) : "";
  const key = "live:" + l.session_id;
  // a session untouched for a day has no cache to lose and nothing running: no nudges.
  // The limit tip is the warning above, so it isn't repeated under every session.
  const stale = (l.last_activity_s ?? 0) >= 86400 && !busy;
  const tips = stale ? [] : (l.tips || []).filter((t) => t.id !== "limit");
  const top = tips[0];
  const fk = l.fork;
  const fkTxt = fk ? `${fk.outputs} old tool output${fk.outputs === 1 ? "" : "s"} (≈${Math.round(fk.tokens / 1000)}k tokens) can go` : "";
  const tipLine = top && top.usd >= 5 ? `<div class="tipline">${esc(top.text)}</div>` : fk ? `<div class="tipline">✂ ${esc(fkTxt)}</div>` : "";
  // idle, cache expired, on this machine: a trimmed copy costs no more than sending now would
  const forkBlock = fk ? `<div class="label">Trimmed copy</div>
    <div class="tip">${esc(fkTxt)}: ${fk.by_haiku ? "Claude Haiku marked them as no longer needed" : "they were re-read or re-run later"}. A copy without them keeps everything else word for word, with no summary. It opens in a new Terminal window; this session stays as it is, so close its window once the copy is open.</div>
    <div class="acts"><button class="btn" data-fork="${esc(l.session_id)}">✂ Trim and reopen</button></div>` : "";
  const spent = l.usd_5h > 0 ? `<div class="facts">${l.pts_5h != null ? pts(l.pts_5h) + "% of the 5-hour limit · " : ""}${money(l.usd_5h)} this window</div>` : "";
  return `<div class="use sess ${state.open.has(key) ? "open" : ""}" data-sid="${esc(key)}">
    <div class="row" ${opens(state.open.has(key))}><span class="av" style="--h:${hue(l.label)}">${esc(initial(l.label))}<span class="dot ${esc(l.status)}"></span></span>
      <div class="body"><div class="title" title="${esc(l.label)}">${esc(l.label)}</div><div class="meta">${mtag}${badge}${esc(meta)}</div>${tipLine}</div>
      <div class="right">${right}</div></div>
    ${sessionDetail(l.session_id, { ...i, tips }, l.project, elsewhere ? l.machine : "", s.now, spent + forkBlock, l.label)}</div>`;
}

function renderNow(s) {
  // with the agent stopped, "busy" is only what it last saw
  const working = s.live.filter((l) => (l.status === "busy" && s.agent_running) || (l.last_activity_s ?? 1e9) < 900);
  const rest = s.live.filter((l) => !working.includes(l));
  const idle = rest.filter((l) => (l.last_activity_s ?? 0) < 86400);
  const old = rest.filter((l) => !idle.includes(l));
  let h = savingsLine() + `<h3>Working now</h3>`;
  h += working.length ? `<div class="list">${working.map((l) => liveItem(l, s)).join("")}</div>`
    : `<div class="list"><div class="empty">Nothing running right now.</div></div>`;
  if (rest.length) {
    h += `<details class="more" data-k="idle"><summary>${rest.length} more open, idle</summary>
      ${idle.length ? `<div class="list">${idle.map((l) => liveItem(l, s)).join("")}</div>` : ""}
      ${old.length ? `<h3>Untouched for a day or more</h3><p class="note pad">They cost nothing while they sit there.</p>
      <div class="list">${old.map((l) => liveItem(l, s)).join("")}</div>` : ""}</details>`;
  }
  return h;
}

// What there is to save: a figure and two lines, for the tile on Now and the top of Savings.
function saveSummary() {
  const R = state.recs;
  if (!R) return null;
  const g = R.given_back, p = R.potential;
  const fig = (x) => x.pct_week != null ? `${x.pct_week < 1 ? "<1" : Math.round(x.pct_week)}%` : `≈${money(x.usd_week)}`;
  const of = (x, what) => x.pct_week != null ? `of your weekly limit ${what}` : `a week ${what}`;
  if (g && g.usd_week > 0) {
    return { fig: fig(g), label: of(g, "given back"), meta: `${money(g.usd_week)}/wk, measured since each change` + (p ? ` · up to ${fig(p)} more to save` : "") };
  }
  if (p) return { fig: fig(p), label: of(p, "to save"), meta: `${p.fixes} change${p.fixes === 1 ? "" : "s"} · ≈${money(p.usd_week)}/wk at list price` };
  return null;
}

function savingsLine() {
  const S = saveSummary();
  if (!S) return "";
  return `<div class="promo" data-tab="fixes" role="button" tabindex="0"><span class="fig">${S.fig}</span>
    <span class="txt"><b>${S.label}</b><small>${S.meta}</small></span><span class="chev">›</span></div>`;
}

// A window that already reset: "Mon 12:00 – 17:00" or "24 Nov – 1 Dec".
function periodLabel(name, start, end) {
  if (name === "week") {
    const d = (e) => new Date(e * 1000).toLocaleDateString([], { day: "numeric", month: "short" });
    return d(start) + " – " + d(end);
  }
  const t = new Date(end * 1000).toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" });
  return clock(start) + " – " + t;
}

// The selected window: the current one from the snapshot, or a past one fetched on demand.
function limitView(s) {
  const w = state.window, past = (s.history && s.history[w]) || [], sel = state.period[w];
  const idx = sel == null ? -1 : past.findIndex((p) => p.end === sel);
  const nav = { older: past[idx + 1], newer: idx > 0 ? past[idx - 1] : idx === 0 ? "now" : null, past };
  if (sel == null || idx < 0) {
    const m = (s.meter || []).find((x) => x.name === w);
    return { ...nav, rows: s.top[w] || [], m, current: true, start: m && m.starts_at };
  }
  const v = state.hist[w + ":" + sel];
  const p = past[idx];
  return { ...nav, rows: v ? v.rows : null, m: v && v.pct != null ? v : v ? { ...v, pct: null } : null, p, start: p.start, end: p.end };
}

function renderLimit(s) {
  const w = state.window, V = limitView(s), rows = V.rows || [], m = V.m;
  // a session's share of the limit when 1% has a price, else its share of tracked spend
  const unit = (r) => (r.pts != null ? pts(r.pts) + "%" : money(r.usd));
  // step back through windows that already reset
  const when = V.current
    ? (m ? `Since ${short(m.starts_at, s.now)}` : "Last " + (w === "5h" ? "5 hours" : "7 days"))
    : periodLabel(w, V.start, V.end);
  const pctTxt = V.current ? "" : V.p.pct != null ? `${Math.round(V.p.pct)}%` : "no reading";
  let h = `<div class="winnav">
    <button class="icon-btn" data-period="${V.older ? V.older.end : ""}" ${V.older ? "" : "disabled"} aria-label="Earlier window" title="Earlier window">‹</button>
    <span class="when">${esc(when)}${pctTxt ? ` <span class="tot">· ${pctTxt}</span>` : ""}</span>
    <button class="icon-btn" data-period="${V.newer === "now" ? "now" : V.newer ? V.newer.end : ""}" ${V.newer ? "" : "disabled"} aria-label="Later window" title="Later window">›</button>
    <span class="seg"><button data-win="5h" aria-pressed="${w === "5h"}" class="${w === "5h" ? "on" : ""}">5h</button><button data-win="week" aria-pressed="${w === "week"}" class="${w === "week" ? "on" : ""}">Week</button></span></div>`;
  if (V.rows == null) return h + `<div class="list"><div class="empty">Loading…</div></div>`;
  const kinds = ORIGINS.filter(([k]) => rows.some((r) => r.origins[k] > 0));
  if (kinds.length > 1) h += `<div class="legend">${kinds.map(([, n, c]) => `<span style="--c:var(${c})">${n}</span>`).join("")}</div>`;
  // meter points the tracked sessions don't explain: claude.ai chat, the apps, unpaired machines
  const out = m && m.untracked_pct != null && m.usd_per_pct ? m.untracked_pct : null;
  const outUsd = out != null ? out * m.usd_per_pct : 0;
  const showOut = out != null && out >= 1;
  const total = V.current ? (m ? m.tracked_usd : null) : V.p.usd;
  const spendLine = total != null ? `<p class="note pad">${money(total)} in this window at list price${V.current ? ` · ${money(s.today_usd)} today` : ""}. Not a bill: your plan is a flat price.</p>` : "";
  if (!rows.length && !showOut) {
    const prev = V.current && V.past[0];
    const msg = prev
      ? `The limit reset ${m ? "at " + clock(m.starts_at) : "recently"}. Nothing used since.<br>
         <button class="link" data-period="${prev.end}">See the window before${prev.pct != null ? ` (${Math.round(prev.pct)}%)` : ""}</button>`
      : V.current ? "No usage in this window yet." : "Nothing tracked in this window.";
    return h + `<div class="list"><div class="empty">${msg}</div></div>`;
  }
  const max = Math.max(...rows.map((r) => r.usd), showOut ? outUsd : 0, 0.0001);
  h += `<div class="list">` + rows.map((r) => {
    const width = (r.usd / max) * 100;
    const segs = ORIGINS.filter(([k]) => r.origins[k] > 0.0001)
      .map(([k, n, c]) => `<i style="flex:${r.origins[k]};background:var(${c})" title="${n}: ${money(r.origins[k])}"></i>`).join("");
    const parts = ORIGINS.filter(([k]) => r.origins[k] > 0.005);
    const detail = parts
      .map(([k, n, c]) => `<tr><td><span class="sw" style="--c:var(${c})"></span>${n}</td><td>${money(r.origins[k])} · ${Math.round((r.origins[k] / r.usd) * 100)}%</td></tr>`).join("");
    const open = state.open.has(r.session_id) ? "open" : "";
    const i = r.info || {};
    const where = [money(r.usd) + " at list price", r.model ? model(r.model) : "", r.live ? "open (" + r.live + ")" : "last used " + since(r.last_ts, s.now)].filter(Boolean).join(" · ");
    return `<div class="use ${open}" data-sid="${esc(r.session_id)}">
      <div class="head" ${opens(open)}><span class="title" title="${esc(r.label)}">${esc(r.label)}</span>${machineTag(s, r.machine)}<span class="pts">${unit(r)}</span></div>
      <div class="stack" style="width:${Math.max(width, 2)}%">${segs}</div>
      ${sessionDetail(r.session_id, i, r.project, r.machine, s.now, `<div class="facts">${esc(where)}</div>${parts.length > 1 ? `<table>${detail}</table>` : ""}`, r.label)}</div>`;
  }).join("");
  // the list holds the biggest sessions: what the others spent, so it adds up
  const rest = total != null ? total - rows.reduce((a, r) => a + r.usd, 0) : 0;
  if (rows.length >= 12 && rest >= 0.01) {
    const share = V.current && m && m.usd_per_pct ? pts(rest / m.usd_per_pct) + "%" : money(rest);
    h += `<div class="use plain"><div class="head"><span class="title">All other sessions</span><span class="pts">${share}</span></div>
      <div class="stack" style="width:${Math.max(Math.min((rest / max) * 100, 100), 2)}%"><i style="flex:1;background:var(--text-3)"></i></div></div>`;
  }
  if (showOut) {
    h += `<div class="use out ${state.open.has("out") ? "open" : ""}" data-sid="out">
      <div class="head" ${opens(state.open.has("out"))}><span class="title">Outside Claude Code</span><span class="pts">≈${pts(out)}%</span></div>
      <div class="stack" style="width:${Math.max((outUsd / max) * 100, 2)}%"><i class="untracked"></i></div>
      <div class="detail">claude.ai chat, the desktop and mobile apps, and machines that aren't paired. Nothing on this Mac records that use,
        so it's estimated: the meter shows ${Math.round(m.pct)}%, and the sessions above explain ${pts(m.pct - out)}% of it at ${money(m.usd_per_pct)} per 1%.
        Pair other machines (Settings › Machines) to move their share into the list.</div></div>`;
  }
  h += `</div>` + spendLine;
  const how = m && m.calibrated
    ? `<p class="note">1% of the limit ≈ ${money(m.usd_per_pct)} at list price, learned from your past windows.${m.pct == null ? " No meter reading for this week: shares are estimated from spend." : !showOut ? " Nothing noticeable came from outside Claude Code (claude.ai chat, the apps, unpaired machines) in this window." : ""}</p>`
    : m && m.pct == null ? `<p class="note">No plan reading for this week (it's from before Quotavore read your limits), so sessions show what they spent.</p>`
    : `<p class="note">Shares are an upper bound: tracked spend ÷ what 1% is worth here. Chat on claude.ai and machines that aren't paired also use the limit; that share shows up here once a few windows have been seen.</p>`;
  return h + `<details class="more" data-k="how"><summary>How this is counted</summary><div class="list calib">${how}${calibrationTable(s, w)}</div></details>` + subagentBlock();
}

// What subagents did and cost over the recommendations' period (computed with them).
function subagentBlock() {
  const p = state.recs && state.recs.subagents;
  if (!p || !p.runs) return "";
  const row = (g) => `<tr><td>${esc(g.name)}</td><td class="num">${g.runs}</td><td class="num">${money(g.usd)}</td><td class="num">${money(g.median_usd)}</td></tr>`;
  const table = (title, gs) => `<table><tr><th>${title}</th><th class="num">Runs</th><th class="num">Spend</th><th class="num">Median</th></tr>${gs.map(row).join("")}</table>`;
  const top = (p.top || []).slice(0, 3).map((r) => `<li>${esc(r.description || r.agent_type)}: ${money(r.usd)}, ${r.requests} requests, peak ${Math.round(r.peak_ctx / 1000)}k</li>`).join("");
  return `<details class="more" data-k="subagents"><summary>Subagents, last ${state.recs.days} days: ${p.runs} runs, ${money(p.usd)}</summary>
    <div class="list calib">${table("What they did", p.by_purpose)}${table("Type", p.by_type)}
    <p class="note">Context peaks at ${Math.round(p.peak_ctx_median / 1000)}k tokens at the median (${Math.round(p.peak_ctx_p90 / 1000)}k for the biggest tenth); re-reading past 100k cost ${money(p.over_100k_usd)}.
    ${p.nested_runs ? `${p.nested_runs} runs were started by another subagent (${money(p.nested_usd)}).` : ""}</p>
    ${top ? `<p class="note">Costliest:</p><ul class="runs">${top}</ul>` : ""}</div></details>`;
}

// What a point costs for each kind of work: the plan meter doesn't charge a headless
// (claude -p) dollar like a typed one, so each is priced on its own once the data shows it.
function calibrationTable(s, w) {
  const c = s.calibration;
  if (!c || !c.segs.length) return "";
  const per = (g) => (w === "week" ? g.week_usd_per_pct : g.usd_per_pct);
  const shown = c.segs.filter((g) => g.learned || g.share >= 0.01);
  const rows = shown.map((g) => `<tr><td>${esc(g.label)}</td><td class="num">${per(g) != null ? money(per(g)) : "–"}</td>
    <td>${g.learned ? `learned · ${g.stretches} stretches` : "shared price"}</td></tr>`).join("");
  const others = c.segs.length - shown.length;
  return `<table><tr><th>Kind of work</th><th class="num">1%</th><th></th></tr>${rows}</table>
    <p class="note">The plan doesn't count every dollar alike (a script's run costs it less than a typed one), so each kind of work gets its own price once stretches of 5%+ show it. The rest use the shared price, ${money(w === "week" ? c.week : c.five)}${others ? `, as do ${others} kinds under 1% of your spend` : ""}.</p>`;
}

// Titles carry their amount ("…: $360/week"); the row shows it in its own column.
const plainTitle = (t) => String(t || "").replace(/:\s*≈?\$[\d,.]+.*$/, "");
const WHAT = { auto: "safe change", review: "changes a setting", advice: "a habit to change" };

// One row per suggestion: what it is and what it saves; why and the buttons open in place.
function recRow(r) {
  const key = "rec:" + r.id;
  const habit = !(r.changes && r.changes.length);
  const saves = r.saving_usd_week != null;
  // a change with no saving estimate shows no figure: the spend it touches isn't a saving
  const big = saves ? (r.saving_pts != null ? pts(r.saving_pts) + "%" : `≈${money(r.saving_usd_week)}/wk`) : habit && r.impact_usd_week ? `${money(r.impact_usd_week)}/wk` : "";
  const what = r.applied ? `<span class="status good">${habit ? "Tracking" : "Applied"}</span>` : esc(WHAT[r.tier_label] || "");
  const meta = saves ? `≈${money(r.saving_usd_week)}/wk · ${what}`
    : !habit ? ["saving not estimated", r.impact_usd_week ? `touches ${money(r.impact_usd_week)}/wk` : "", what].filter(Boolean).join(" · ")
    : r.applied ? what : "where the money goes";
  const basis = saves
    ? [r.basis === "measured" ? "Measured on your requests" : "Estimated", r.impact_usd_week ? `from ${money(r.impact_usd_week)}/wk it touches` : "",
       r.saving_pts != null ? `up to ${pts(r.saving_pts)}% of your weekly limit` : ""].filter(Boolean).join(", ") + "."
    : !habit ? "No saving estimated: how much it gives back depends on how you work, so it's measured after you apply it."
    : "No saving estimated: it depends on how you work.";
  // which machine it comes from, when more than one reports here: the largest first
  const snap = state.snap;
  const many = !!(snap && snap.machines.length > 1 && r.by_machine && r.by_machine.length);
  const top = many ? r.by_machine[0] : null;
  const label = (m) => snap.machines.some((x) => x.this && x.name === m) ? "this Mac" : m;
  const where = !many ? "" : r.by_machine.length === 1 ? `only on ${label(top.machine)}` : `mostly on ${label(top.machine)}`;
  const whereList = many ? `<div class="label">Where it comes from</div><ul class="where">${r.by_machine.map((b) =>
    `<li>${machineTag(snap, b.machine, true)}<span>${money(b.usd_week)}/wk</span></li>`).join("")}</ul>` : "";
  // a fix applied here changes this Mac only: say which other machines it shows on too
  const others = many ? r.by_machine.filter((b) => label(b.machine) !== "this Mac").map((b) => b.machine) : [];
  const alsoThere = others.length ? `<p class="note">Applying changes this Mac only. It also shows on ${others.map(esc).join(", ")}: apply it there too.</p>` : "";
  const hide = `<button class="link quiet" data-hide="${esc(r.id)}" title="Don't show this again (Settings › Advanced brings it back)">Hide</button>`;
  let acts;
  if (r.applied) {
    acts = `<div class="acts"><button class="btn" data-undo="${esc(r.applied)}">${habit ? "Stop tracking" : "Undo"}</button><span class="note">${habit ? "Measured day by day under Applied." : "Takes effect in new sessions."}</span></div>`;
  } else if (!habit && r.elsewhere) {
    const on = r.elsewhere.length ? r.elsewhere.map(esc).join(", ") : "the machines it comes from";
    acts = `<div class="acts"><span class="note">Comes from sessions on ${on}. Apply it there: it changes files on that machine.</span>${hide}</div>`;
  } else if (!habit) {
    acts = state.confirm === r.id
      ? `<div class="preview">${r.preview.map((p) => `<p>${esc(home(p.replace(/^would (set|create|edit) /, "$1 ")))}</p>`).join("")}<p class="note">A backup is made first. Undo restores it exactly.</p></div>
        <div class="acts"><button class="btn primary" data-apply="${esc(r.id)}">Apply</button><button class="btn" data-cancel>Cancel</button></div>`
      : `<div class="acts"><button class="btn primary" data-confirm="${esc(r.id)}">Apply…</button>${hide}</div>${alsoThere}`;
  } else if (r.metric && r.metric.kind !== "none") {
    acts = `<div class="acts"><button class="btn" data-track="${esc(r.id)}" title="Measure it day by day while you change how you work">Track it</button>${hide}</div>`;
  } else {
    acts = `<div class="acts">${hide}</div>`;
  }
  return `<div class="use rec ${state.open.has(key) ? "open" : ""}${state.focus === r.id ? " focus" : ""}" data-sid="${esc(key)}" id="fix-${esc(r.id)}">
    <div class="head" ${opens(state.open.has(key))}><span class="title">${esc(plainTitle(r.title))}</span><span class="pts">${big}</span></div>
    <div class="meta">${meta}${where ? ` · ${esc(where)}` : ""}</div>
    <div class="detail"><p class="note">${esc(basis)}</p>${acts}${whereList}
      <div class="label">What to do</div><p class="fix">${esc(home(r.fix))}</p>
      <div class="label">What it's based on</div><ul>${r.evidence.map((e) => `<li>${esc(home(e))}</li>`).join("")}</ul></div></div>`;
}

function renderFixes(s) {
  const R = state.recs;
  if (!R) return `<div class="empty">${state.recsError ? `Couldn't work out the savings: ${esc(state.recsError)}` : "Looking for savings…"}</div>`;
  // everything you can apply is a fix, estimated or not; the rest explains where the spend goes
  const isFix = (r) => r.saving_usd_week != null || (r.changes && r.changes.length);
  const fixes = R.recs.filter(isFix);
  const know = R.recs.filter((r) => !isFix(r));
  const S = saveSummary();
  let h = S ? `<div class="hero"><span class="fig">${S.fig}</span><span class="txt"><b>${S.label}</b><small>${S.meta}</small></span></div>` : "";
  h += fixes.length ? `<div class="list">${fixes.map(recRow).join("")}</div>` : `<div class="list"><div class="empty">Nothing worth changing right now.</div></div>`;
  if (know.length) h += `<details class="more" data-k="know"><summary>Where the rest goes (${know.length})</summary><div class="list">${know.map(recRow).join("")}</div></details>`;
  const live = R.applied.filter((a) => !a.undone_at), past = R.applied.filter((a) => a.undone_at);
  if (live.length) h += `<h3>Applied</h3><div class="list">${live.map(trackedRow).join("")}</div>`;
  if (past.length) h += `<details class="more" data-k="past"><summary>Undone (${past.length})</summary><div class="list">` + past.map((a) =>
    `<div class="item"><span></span><span class="title">${esc(plainTitle(a.title))}</span>
      <span class="meta">${esc(new Date(a.applied_at).toLocaleDateString())} to ${esc(new Date(a.undone_at).toLocaleDateString())}${a.reverted ? " · undone automatically: " + esc(a.reverted) : ""}</span></div>`).join("") + `</div></details>`;
  return h + `<p class="note pad">From your last ${R.days} days at list prices (${money(R.total_usd)}). Shares of the limit are upper bounds.</p>`;
}

// ---- tracking ---------------------------------------------------------------------
const ADOPT = { in_effect: ["In effect", "good"], not_working: ["Not in effect", "crit"], waiting: ["Not used yet", "dim"], habit: ["Tracking", ""] };

// One bar per day: the metric's share of that day's spend; after the change in accent.
function spark(points) {
  const v = points.map((p) => (p.spend >= 0.5 && p.share != null ? p.share : null));
  const max = Math.max(...v.filter((x) => x != null), 0);
  if (!max || points.length < 2) return "";
  const W = 320, H = 40, n = points.length, bw = W / n;
  let bars = "", mark = null;
  points.forEach((p, i) => {
    if (p.after && mark == null) mark = i * bw;
    if (v[i] == null) return;
    const h = Math.max(1.5, (v[i] / max) * (H - 4));
    bars += `<rect x="${(i * bw + 1).toFixed(1)}" y="${(H - h).toFixed(1)}" width="${Math.max(1, bw - 2).toFixed(1)}" height="${h.toFixed(1)}" rx="1.5" class="${p.after ? "a" : "b"}"><title>${esc(p.day)}: ${(v[i] * 100).toFixed(1)}%</title></rect>`;
  });
  const m = mark != null ? `<line x1="${mark.toFixed(1)}" x2="${mark.toFixed(1)}" y1="0" y2="${H}" class="m"/>` : "";
  return `<svg class="spark" viewBox="0 0 ${W} ${H}" preserveAspectRatio="none" role="img" aria-label="Share of spend per day, before and after">${bars}${m}</svg>`;
}

// An applied change: how it is doing in one row; the day-by-day chart and Undo open in place.
const VERDICT = { worked: "Worked", partial: "Partly worked", "no effect": "No effect", "costs more": "Costs more", unclear: "Too early to tell", "cheaper, more rework": "Cheaper, more rework" };
function trackedRow(a) {
  const o = a.outcome, t = a.tracking || {}, ad = t.adoption || {};
  const habit = !a.changes.length;
  const key = "applied:" + a.id;
  let state_ = "", cls = "", res = "";
  if (o.state === "measured") {
    state_ = (VERDICT[o.verdict] || o.verdict) + (o.confident || o.verdict === "unclear" ? "" : " (early)");
    cls = o.verdict === "worked" || o.verdict === "partial" ? "good" : o.verdict === "unclear" ? "" : "warn";
    const pct = o.saving_pct_week != null ? ` · ${Math.abs(o.saving_pct_week).toFixed(1)}% of your week` : "";
    res = `<p>${o.saving_usd_week >= 0 ? "Saving" : "Costing"} ≈${money(Math.abs(o.saving_usd_week))}/wk${pct} (range ${smoney(o.low_usd_week)} to ${smoney(o.high_usd_week)})${a.estimated_saving_usd_week ? `; expected ≈${money(a.estimated_saving_usd_week)}` : ""}.</p>
      <p>${esc(a.measures)}: ${(o.before * 100).toFixed(1)}% of spend before, ${(o.after * 100).toFixed(1)}% after, over ${o.days.toFixed(1)} days.</p>`;
  } else if (o.state === "measuring") {
    state_ = "Measuring";
    res = `<p>${esc(a.measures)} was ${(o.before * 100).toFixed(1)}% of spend before. A first result after a day of use.</p>`;
  }
  const [alabel, acls] = ADOPT[ad.state] || ["", ""];
  if (ad.state === "not_working" || ad.state === "waiting") { state_ = alabel; cls = acls; }
  const guards = (t.guardrails || []).filter((g) => Math.abs(g.change) >= 0.1);
  const g = guards.length ? `<ul class="guards">${guards.map((x) => `<li class="${x.worse ? "warn" : ""}">${esc(x.label)} ${x.change > 0 ? "+" : ""}${Math.round(x.change * 100)}%</li>`).join("")}</ul>` : "";
  // why a change in place isn't showing yet, on the row itself rather than only when opened
  let why = "";
  if (ad.state === "waiting") {
    why = " · " + ((ad.detail || "").split("; ")[0] || "nothing has used it yet");
  }
  // the first reason is already on the row
  const adetail = (ad.detail || "").split("; ").filter((x) => !(why && why.endsWith(x))).join("; ");
  const meta = `since ${esc(new Date(a.applied_at).toLocaleDateString([], { day: "numeric", month: "short" }))}${a.auto ? " · applied by itself" : ""}${esc(why)}`;
  return `<div class="use ${state.open.has(key) ? "open" : ""}" data-sid="${esc(key)}">
    <div class="head" ${opens(state.open.has(key))}><span class="title">${esc(plainTitle(a.title))}</span><span class="state status ${cls}">${esc(state_)}</span></div>
    <div class="meta">${meta}</div>
    <div class="detail">${adetail ? `<p>${esc(adetail)}</p>` : ""}${spark(t.series || [])}${res}${g}
      <div class="acts"><button class="btn" data-undo="${esc(a.id)}">${habit ? "Stop tracking" : "Undo"}</button></div></div></div>`;
}

// ---- settings ---------------------------------------------------------------------
function prefValue(p) {
  if (p.kind === "num") return Number(p.value).toLocaleString("en-US");
  if (p.kind === "list") return (p.value || []).join(", ");
  return String(p.value);
}

// One line for the Machines row: where this Mac's usage goes, or who reports here, and the relay.
function machinesLine(s, n) {
  const R = state.relay;
  if (R && R.sends) {
    const L = R.sends.last || {};
    return L.error ? `Sends to ${esc(R.sends.hub || "the main machine")} · ⚠ not getting through` : `Sends to ${esc(R.sends.hub || "the main machine")}${L.sent_at ? " · " + ago(s.now - L.sent_at) : ""}`;
  }
  const base = n > 1 ? `${n} machines report here` : s.hub_port || (R && R.relay) ? "Only this Mac so far · ready for others" : "Only this Mac · add another to see its usage here";
  if (!R || !R.relay) return base;
  const inv = R.invite;
  if (inv && inv.on_account === false) return base + " · ⚠ one step left: the invite";
  return base + (R.relay.live && R.relay.live.live ? " · relay on" : " · relay on (checking)");
}

// Settings: the two switches people look for, then pages for the rest.
function renderSettingsHome(s) {
  const n = s.machines.length;
  const hidden = ((state.prefs || []).find((p) => p.key === "advise.hidden") || {}).value || [];
  const sw = (label, help, on, attr) => `<div class="toggle"><div class="txt">${label}<small>${help}</small></div>
    <button class="switch" role="switch" aria-checked="${!!on}" ${attr} aria-label="${label}"></button></div>`;
  const go = (label, help, sub) => `<button class="nav-row" data-sub="${sub}"><span class="txt">${label}<small>${help}</small></span><span class="chev">›</span></button>`;
  return `<div class="list">${sw("Warn me before a limit runs out", "A notification, and a line in Claude Code's status bar saying what is using it", s.alerts_on, "data-alerts")}
      ${sw("Apply safe changes by itself", "Only changes that affect cost and nothing else. Each is measured, and undone by itself if it saves nothing.", s.auto_apply, "data-auto")}</div>
    ${renderUpdates(s, sw)}
    <div class="list">${go("Machines", machinesLine(s, n), "machines")}
      ${go("Storage", storageLine(s), "storage")}
      ${go("Advanced", `Thresholds, tips and measuring${hidden.length ? ` · ${hidden.length} hidden suggestion${hidden.length > 1 ? "s" : ""}` : ""}`, "advanced")}</div>
    <div class="foot"><span id="updated"></span><button class="link" data-refresh>Refresh</button><button class="link" data-quit>Quit Quotavore</button></div>`;
}

// ---- storage ----------------------------------------------------------------------
function bytes(b) {
  if (b == null) return "";
  if (b >= 1e9) return (b / 1e9).toFixed(1) + " GB";
  if (b >= 1e6) return Math.round(b / 1e6) + " MB";
  if (b >= 1e3) return Math.round(b / 1e3) + " KB";
  return b + " B";
}
// what could go: leftovers and big finished sessions (machines before 0.10.2 send leftovers only)
const canGo = (S) => S.reclaimable ?? S.cleanable ?? 0;
// little space left: under 20 GB or a tenth of the disk free
const diskLow = (free, total) => free != null && !!total && (free < 20e9 || free / total < 0.1);
function storageOf(m) {
  const S = m.storage;
  if (!S) return "";
  return `Claude Code data ${bytes(S.claude)}${canGo(S) ? ` · ${bytes(canGo(S))} can go` : ""} · Quotavore ${bytes(S.quotavore)}${S.free != null ? ` · ${bytes(S.free)} free` : ""}`;
}
function storageLine(s) {
  const me = s.machines.find((m) => m.this);
  const S = me && me.storage;
  return S ? `${bytes(S.claude)} of Claude Code data${canGo(S) ? ` · ${bytes(canGo(S))} can go` : " · nothing left over"}${diskLow(S.free, S.disk) ? ` · ${bytes(S.free)} free` : ""}` : "What Claude Code keeps on this Mac, and its leftovers";
}
// The main screen speaks up only when cleaning would be worth it: a gigabyte or more could go,
// or the disk has little space left and 100 MB could. Closed, it waits until twice as much could go.
function diskNote(s) {
  const me = s.machines.find((m) => m.this);
  const S = me && me.storage;
  if (!S) return null;
  const can = canGo(S), low = diskLow(S.free, S.disk);
  if (!(can >= 1e9 || (low && can >= 100e6))) return null;
  const closed = Number(store.get("disk.closed")) || 0;
  if (closed && can < closed * 2) return null;
  return { can, low, free: S.free };
}

function renderStorage(s) {
  const R = state.storage;
  if (!R) return `<div class="list">${waiting("storage", "Measuring…")}</div>`;
  const C = state.storageConfirm;
  const cleanBtn = (key, n, label = "Clean", size = "") => !n ? "" : C === key
    ? `<button class="btn primary" data-sclean="${esc(key)}">Move ${size ? size + " " : ""}to trash</button> <button class="link" data-scancel>Cancel</button>`
    : `<button class="btn" data-sclean="${esc(key)}">${label}</button>`;
  const left = R.groups.filter((g) => g.kind !== "old-sessions");
  const old = R.groups.find((g) => g.kind === "old-sessions");
  const leftBytes = left.reduce((a, g) => a + g.bytes, 0);
  const leftN = left.reduce((a, g) => a + g.items.length, 0);
  const row = (g) => `<div class="item"><span class="dot ${g.items.length ? "active" : ""}"></span><span class="title">${esc(g.label)}</span>
      <span class="right" style="grid-row:span 2">${g.items.length ? bytes(g.bytes) + " " : ""}${cleanBtn(g.kind, g.items.length)}</span>
      <span class="meta wrap">${esc(g.help)} ${g.items.length ? `${g.items.length} unchanged for ${g.days}+ days.` : `None unchanged for ${g.days}+ days.`}</span></div>`;
  const low = diskLow(R.disk_free, R.disk_total);
  let h = `<div class="list">${R.disk_free != null ? `<div class="item"><span class="dot ${low ? "warn" : ""}"></span><span class="title">Free on this disk</span><span class="right">${bytes(R.disk_free)}</span>
      <span class="meta wrap">of ${bytes(R.disk_total)}${low ? ` (${Math.round(100 * R.disk_free / R.disk_total)}%). Cleaning below frees space once the trash is emptied.` : ""}</span></div>` : ""}
    <div class="item"><span class="dot"></span><span class="title">Claude Code's data</span><span class="right">${bytes(R.claude_bytes)}</span>
      <span class="meta">${esc(home(R.claude_dir))}</span></div>
    <div class="item"><span class="dot"></span><span class="title">Can go</span><span class="right">${bytes(R.reclaimable_bytes ?? R.cleanable_bytes)}</span>
      <span class="meta wrap">${R.finished && R.finished.length ? `Leftovers ${bytes(R.cleanable_bytes)}, and ${R.finished.length} big session${R.finished.length > 1 ? "s" : ""} not used for 3+ days. ` : "Left over from sessions that ended. "}Running sessions are never touched.</span></div>
    <div class="item"><span class="dot"></span><span class="title">Quotavore's own data</span><span class="right">${bytes(R.quotavore_bytes)}</span>
      <span class="meta wrap">Tidied by itself once a day: old meter readings thinned out, the database compacted.</span></div></div>`;
  h += renderBigSessions(R, s, "finished");
  h += `<h3>Leftovers <span class="aside">${leftN ? cleanBtn("leftovers", leftN, "Clean all " + bytes(leftBytes), bytes(leftBytes)) : ""}</span></h3><div class="list">${left.map(row).join("")}</div>`;
  if (old) h += `<h3>Whole sessions</h3><div class="list">${row(old)}</div>`;
  if (C === "old-sessions") h += `<p class="note pad">Old sessions can't be resumed with /resume once they're gone. Quotavore keeps their usage either way.</p>`;
  h += renderBigSessions(R, s);
  if (R.held) h += `<p class="note pad">${R.held} left alone: Quotavore hasn't finished reading ${R.held > 1 ? "them" : "it"} yet.</p>`;
  if (R.trash.length) {
    h += `<h3>In the trash <span class="aside">${C === "empty" ? `<button class="btn primary" data-sempty>Delete for good</button> <button class="link" data-scancel>Cancel</button>` : `<button class="link" data-sempty>Empty now</button>`}</span></h3><div class="list">` +
      R.trash.map((t) => `<div class="item"><span class="dot"></span><span class="title">${t.items} item${t.items > 1 ? "s" : ""}, ${bytes(t.bytes)}</span>
        <span class="right" style="grid-row:span 2"><button class="btn" data-sundo="${esc(t.id)}">Undo</button></span>
        <span class="meta wrap">Cleaned ${ago(s.now - t.at)} · deleted for good on ${when(t.at + 7 * 86400, s.now)}</span></div>`).join("") + `</div>`;
  }
  h += `<p class="note pad">Cleaned items wait in the trash for 7 days, then they're deleted. Until then, Undo puts them back. Claude Code itself deletes transcripts after ${R.cleanup_period_days ?? 30} days (cleanupPeriodDays${R.cleanup_period_days == null ? ", its default" : ""}).</p>`;
  return h;
}

const HOLD = { running: "Running now: end it to clean it", "just-used": "Used in the last 10 minutes", unread: "Quotavore hasn't finished reading it yet" };
function sessionParts(x) {
  return [["transcript", x.transcript], ["subagents", x.subagents], ["tool outputs", x.outputs], ["checkpoints", x.checkpoints]]
    .filter((p) => p[1] >= 1e6).map(([k, b]) => `${k} ${bytes(b)}`).join(" · ");
}
function sessionName(x) {
  return x.title || x.project || x.id.slice(0, 8);
}
// part "finished": the big sessions that could go, shown first; otherwise the biggest of the rest
function renderBigSessions(R, s, part) {
  const C = state.storageConfirm;
  const fin = new Set(R.finished || []);
  const done = R.sessions.filter((x) => fin.has(x.id));
  const rest = R.sessions.filter((x) => !fin.has(x.id));
  const shown = state.storageAll ? rest : rest.slice(0, 8);
  const total = rest.reduce((a, x) => a + x.total, 0);
  const sessRow = (x) => {
    const key = "s:" + x.id;
    const btn = x.hold ? "" : C === key
      ? `<button class="btn primary" data-ssess="${esc(x.id)}">Move to trash</button> <button class="link" data-scancel>Cancel</button>`
      : `<button class="btn" data-ssess="${esc(x.id)}">Clean</button>`;
    const when = x.running ? "running" : `used ${ago(s.now - x.used)}`;
    return `<div class="item"><span class="dot ${x.running ? "busy" : ""}"></span><span class="title">${esc(sessionName(x))}</span>
      <span class="right" style="grid-row:span 2">${bytes(x.total)} ${btn}</span>
      <span class="meta wrap">${esc([x.title && x.project, when, sessionParts(x)].filter(Boolean).join(" · "))}${x.hold && x.hold !== "running" ? `<br>${esc(HOLD[x.hold] || "")}` : ""}${C === key ? "<br>It can't be resumed once it's gone. Quotavore keeps its usage." : ""}</span></div>`;
  };
  if (part === "finished") return done.length ? `<h3>Finished sessions <span class="aside">${bytes(R.finished_bytes)}</span></h3>
    <p class="note pad">Big sessions not used for 3 days or more. Clean the ones you won't resume.</p><div class="list">${done.map(sessRow).join("")}</div>` : "";
  let h = `<h3>Biggest sessions <span class="aside">${bytes(total)} in the ${rest.length} biggest</span></h3><div class="list">` + shown.map(sessRow).join("")
    + (rest.length > shown.length ? `<button class="nav-row" data-sall><span class="txt">Show all ${rest.length}</span><span class="chev">›</span></button>` : "") + `</div>`;
  if (R.sessions.some((x) => x.running && x.total >= 500e6)) {
    h += `<p class="note pad">A running session can't be cleaned: Claude Code is still writing to it. Once it's ended, it can.</p>`;
  }
  for (const m of s.machines.filter((m) => !m.this && m.storage && (m.storage.sessions || []).length)) {
    h += `<h3>${esc(m.name)} <span class="aside">measured ${ago(s.now - m.storage.at)}</span></h3><div class="list">` +
      m.storage.sessions.slice(0, 8).map((x) => `<div class="item"><span class="dot ${x.running ? "busy" : ""}"></span><span class="title">${esc(sessionName(x))}</span>
        <span class="right">${bytes(x.total)}</span>
        <span class="meta wrap">${esc([x.title && x.project, x.running ? "running" : `used ${ago(s.now - x.used)}`, sessionParts(x)].filter(Boolean).join(" · "))}</span></div>`).join("") +
      `</div><p class="note pad">Cleaning happens only on the machine itself: there, run <code>quotavore clean session ${esc(m.storage.sessions[0].id.slice(0, 8))}</code> or open Quotavore › Storage.</p>`;
  }
  return h;
}

// A page still waiting for its numbers, or why they didn't come.
const waiting = (what, words) => state.errors[what]
  ? `<div class="empty">${esc(state.errors[what])}<br><button class="btn" data-again="${what}">Try again</button></div>` : `<div class="empty">${words}</div>`;
async function loadStorage() {
  try { state.storage = await invoke("storage"); state.errors.storage = null; } catch (e) { state.errors.storage = String(e); if (state.storage) toast(String(e)); }
  render();
}

function renderUpdates(s, sw) {
  const U = s.updates;
  if (!U) return "";
  const behind = s.machines.filter((m) => !m.this && m.behind.length).length;
  const where = behind ? ` · ${behind} other${behind > 1 ? "s" : ""} behind` : "";
  const failed = U.failed && U.failed.version === U.latest ? `<span class="meta warn">The last try didn't install: ${esc(U.failed.error)}</span>` : "";
  const line = newRelease(s) ? `<div class="item"><span class="dot"></span><span class="title">Quotavore ${esc(U.latest)} is out</span>
        <span class="right" style="grid-row:span 2">${updateBtn(s)}</span><span class="meta wrap">This Mac has ${esc(U.current)}${where}</span>${failed}</div>`
    : `<div class="item"><span class="dot busy"></span><span class="title">Quotavore ${esc(U.current)}</span><span class="right" style="grid-row:span 2">${U.asks ? (state.checking ? `<button class="btn" disabled>Checking…</button>` : `<button class="btn" data-checkupdates>Check now</button>`) : ""}</span>
        <span class="meta wrap">${U.latest ? "Up to date" : U.check ? "Checks for new versions once a day" : "Not checking for new versions"}${U.checked_at ? ` · checked ${esc(when(U.checked_at, s.now))}` : ""}${where}</span></div>`;
  return `<div class="list">${line}${sw("Update automatically", "Every machine installs new releases by itself, checked like a manual update", U.auto, "data-autoupdate")}</div>`;
}

function renderSettings() {
  const P = state.prefs;
  if (!P) return waiting("prefs", "Loading settings…");
  let h = `<p class="note pad">The same settings as <code>quotavore config</code> in a terminal.</p>`;
  let section = "";
  for (const p of P) {
    if (p.section !== section) {
      if (section) h += `</div>`;
      section = p.section;
      h += `<h3>${esc(section)}</h3><div class="list">`;
    }
    const reset = p.changed ? `<button class="link quiet" data-prefreset="${esc(p.key)}" title="Back to ${esc(String(p.kind === "list" ? "none" : p.default))}">Reset</button>` : "";
    let ctl = "";
    if (p.kind === "bool") ctl = `<button class="switch" role="switch" aria-checked="${p.value}" data-prefbool="${esc(p.key)}" aria-label="${esc(p.label)}"></button>`;
    else if (p.kind === "num") ctl = `<span class="numin"><input type="number" data-prefnum="${esc(p.key)}" value="${p.value}" min="${p.min}" max="${p.max}" step="any" aria-label="${esc(p.label)}"><small>${esc(p.unit)}</small></span>`;
    else if (p.kind === "choice") ctl = `<select data-prefchoice="${esc(p.key)}" aria-label="${esc(p.label)}">${p.options.map((o) => `<option ${o === p.value ? "selected" : ""}>${esc(o)}</option>`).join("")}</select>`;
    else ctl = (p.value || []).length ? `<span class="chips">${p.value.map((v) => `<button class="chip x" data-unhide="${esc(v)}" title="Show again">${esc(v)} ×</button>`).join("")}</span>` : `<span class="note">none</span>`;
    h += `<div class="pref"><div class="txt">${esc(p.label)} ${reset}</div>${ctl}<small>${esc(p.help)}</small></div>`;
  }
  return h + `</div>`;
}

async function loadPrefs() {
  try { state.prefs = await invoke("prefs"); state.errors.prefs = null; } catch (e) { state.errors.prefs = String(e); if (state.prefs) toast(String(e)); }
  render();
}

async function setPref(key, value) {
  try {
    state.prefs = await invoke("set_pref", { key, value });
    state.recs = await invoke("recs", { fresh: true });
  } catch (e) { toast(String(e)); $("#panel")._html = null; } // the box still holds what was refused
  render();
}

const MARK = { ok: ["✓", "good"], warn: ["!", "warn"], fail: ["✕", "crit"], info: ["·", ""] };

function renderChecks(d) {
  return `<div class="list">` + d.checks.map((c) => {
    const [m, cls] = MARK[c.level];
    const detail = c.detail ? `<div class="cdetail">${esc(c.detail).replace(/\n/g, "<br>")}</div>` : "";
    const fix = c.fix ? `<div class="cmd"><code>${esc(c.fix)}</code><button class="btn" data-copy="${esc(c.fix)}">Copy</button></div>` : "";
    return `<div class="check"><span class="mark status ${cls}">${m}</span><div><div>${esc(c.title)}</div>${detail}${fix}</div></div>`;
  }).join("") + `</div>`;
}

function renderPair(s, d) {
  const P = state.pair;
  const addrs = (d && d.addresses) || [];
  if (!P.host && addrs.length) P.host = addrs[0].ip;
  const kind = { lan: "same network", overlay: "VPN", public: "public" };
  let h = `<h3>Add a machine</h3><div class="list"><div class="steps">
    <label class="field"><span>Name</span><input id="pair-name" placeholder="e.g. cloud-vm" value="${esc(P.name)}" spellcheck="false"></label>`;
  {
    h += `<div class="acts"><button class="btn primary" data-pairshort>${P.short ? "New code" : "Create code"}</button></div>`;
    if (!s.hub_port && !P.short) h += `<p class="note">This also turns on “Accept other machines”, so machines on your network can reach this Mac.</p>`;
    if (!P.short && !(state.relay && state.relay.relay)) h += `<p class="note">Codes work on this network. For machines on other networks, turn on <b>Connect my machines anywhere</b> above.</p>`;
    if (P.short) {
      const say = `Join Quotavore with code ${P.short.code}`;
      const cmd = `quotavore join ${P.short.code} --install-agent`;
      h += `<div class="bigcode" aria-label="Pairing code">${esc(P.short.code)}</div>
        <p class="note">On the other machine (${/^\d+-/.test(P.short.code) ? "any network, valid 10 min" : "same network, valid 15 min"}, one use), ask Claude Code:</p>
        <div class="cmd"><code>${esc(say)}</code><button class="btn" data-copy="${esc(say)}">Copy</button></div>
        <p class="note">That needs the Quotavore plugin: <code>/plugin install quotavore --marketplace Igor-G/quotavore</code>. Or, with Quotavore installed, in a terminal:</p>
        <div class="cmd"><code>${esc(cmd)}</code><button class="btn" data-copy="${esc(cmd)}">Copy</button></div>
        <p class="note">${P.joined ? `<span class="status good">✓ ${esc(P.joined)} paired</span>` : "Waiting for it to connect…"}</p>`;
    }
    if (s.hub_port) {
      h += `<details class="more" data-k="pairline"><summary>It can't find this Mac? Use a join line</summary>
        <label class="field"><span>Reach this Mac at</span><select id="pair-host">${addrs.map((a) => `<option value="${esc(a.ip)}" ${a.ip === P.host ? "selected" : ""}>${esc(a.ip)} · ${kind[a.kind]} (${esc(a.iface)})</option>`).join("")}<option value="__custom" ${P.custom ? "selected" : ""}>Other address (a VPN)…</option></select></label>`;
      if (P.custom) h += `<label class="field"><span>Address</span><input id="pair-custom" placeholder="host or host:port" value="${esc(P.customHost || "")}" spellcheck="false"></label>`;
      h += `<div class="acts"><button class="btn" data-paircode>Create join line</button></div>`;
      if (P.code) {
        h += `<p class="note">On the other machine, with Quotavore installed, run (one use, valid 15 min):</p>
          <div class="cmd"><code>${esc(P.code.command)}</code><button class="btn" data-copy="${esc(P.code.command)}">Copy</button></div>`;
      }
      h += `</details>`;
    }
  }
  return h + `</div></div>`;
}

// The other direction: this Mac sends its usage to another machine that shows a code.
function renderJoin(s) {
  const P = state.pair;
  const others = s.machines.filter((m) => !m.this).length;
  return `<details class="more" data-k="joinother" ${P.joinCode ? "open" : ""}><summary>Send this Mac's usage to another machine instead</summary><div class="list"><div class="steps">
    <p class="note">On the main machine, open Quotavore › Settings › Machines › Create code. Then type the code here.${others ? " This Mac collects other machines' usage now: they'd need to pair with the new main machine." : ""}</p>
    <label class="field"><span>Code</span><input id="join-code" placeholder="K7QM-4TZP" value="${esc(P.joinCode)}" spellcheck="false" autocapitalize="characters" autocomplete="off"></label>
    <div class="acts"><button class="btn primary" data-joincode ${P.joining ? "disabled" : ""}>${P.joining ? "Looking for it…" : "Join"}</button></div>
  </div></div></details>`;
}

// The relay: machines anywhere send here, and machines on the user's Claude account join by
// themselves with the invite (uploaded to claude.ai once).
function relayLiveLine(r, now) {
  const L = r.live || {};
  const host = esc(String(r.url).replace(/^https?:\/\//, ""));
  const got = L.collected_at ? ` · collected ${ago(now - L.collected_at)}` : "";
  if (L.error) return `<span class="status warn">● Can't reach the relay</span> ${host}<br>${esc(L.error)}`;
  if (L.live) return `<span class="status good">● Live</span> ${host}${got}`;
  return `<span class="status dim">● Connecting…</span> ${host}${got}`;
}

function renderRelay(s) {
  const R = state.relay;
  if (!R) return `<h3>Over the internet</h3><div class="list">${waiting("relay", "Checking…")}</div>`;
  const on = !!R.relay;
  let h = `<h3>Over the internet</h3><div class="list"><div class="toggle"><div class="txt">Connect my machines anywhere<small>${on
    ? relayLiveLine(R.relay, s.now)
    : "Off: only machines on this network can send here. On: machines signed in to your Claude account join by themselves, on any network, through the Quotavore relay. It only passes sealed data it can't read."}</small></div>
    <button class="switch" role="switch" aria-checked="${on}" data-relay ${state.relayBusy ? "disabled" : ""} aria-label="Connect my machines anywhere"></button></div>`;
  if (on && R.invite) {
    const inv = R.invite;
    if (inv.on_account === true) {
      h += `<div class="check"><span class="mark status good">✓</span><div><div>The invite is on your claude.ai account</div>
        <div class="cdetail">Any machine signed in to it joins by itself once Quotavore is installed there. Key ${esc(inv.fingerprint)}.</div></div></div>`;
    } else {
      h += `<div class="check"><span class="mark status warn">!</span><div><div>One step, once: add the invite to your claude.ai account</div>
        <div class="cdetail">1. <button class="link" data-invitefile>Show the file</button> (quotavore-invite.zip in Downloads)<br>
        2. <button class="link" data-openclaude>Open claude.ai</button>, click Plugins in the sidebar, then Add › Upload plugin, and pick the file. (A sidebar with Customize instead: Customize › Skills › + › Create skill › Upload a skill.)<br>
        3. Check the skill is switched on there. (<button class="link" data-inviteguide>Step by step, with a picture</button>)<br>
        ${inv.on_account === false ? "This Mac ticks this off when the skill arrives, and deletes the file." : "Claude Code isn't signed in to claude.ai on this Mac, so it can't tell when that's done."}
        Keep the file to yourself: anyone with it could add a machine here.</div></div></div>`;
    }
    if (!inv.account) {
      h += `<div class="check"><span class="mark status warn">!</span><div><div>Claude Code isn't signed in to claude.ai on this Mac</div>
        <div class="cdetail">Other machines can't tell the invite is theirs, so they won't join by themselves. Sign in to Claude Code here, then make a new invite.</div></div></div>`;
    }
    h += `<div class="check"><span class="mark status dim">·</span><div><div>On machines without Quotavore</div>
      <div class="cdetail">Add the Quotavore plugin on claude.ai too (Plugins, then add the marketplace Igor-G/quotavore), and Claude Code there asks whether to install it. <button class="link" data-inviteguide>How it looks</button></div>
      <div class="cmd"><code>Igor-G/quotavore</code><button class="btn" data-copy="Igor-G/quotavore">Copy</button></div></div></div>`;
    const confirm = state.relayConfirm === "invitenew";
    h += `<div class="acts pad">${confirm
      ? `<span class="note">The current invite stops working; you upload the new one.</span> <button class="btn" data-invitenew>Make a new invite</button> <button class="link" data-relaycancel>Cancel</button>`
      : `<button class="link quiet" data-invitenew>New invite…</button>`}</div>`;
  }
  h += `</div>`;
  const joins = (R.joins || []).slice(0, 5);
  if (on && joins.length) {
    const what = { joined: ["✓", "good", "joined by itself"], busy: ["!", "warn", "turned away: more than 5 joined today"], unreadable: ["·", "dim", "ignored: an old invite"] };
    h += `<h3>Joined with the invite</h3><div class="list">` + joins.map((j) => {
      const [m, cls, txt] = what[j.outcome] || ["·", "dim", j.outcome];
      return `<div class="item"><span class="mark status ${cls}">${m}</span><span class="title">${esc(j.name || "unknown machine")}</span><span class="right" style="grid-row:span 2"><small>${ago(s.now - j.at)}</small></span><span class="meta">${esc(txt)}</span></div>`;
    }).join("") + `</div>`;
  }
  return h;
}

// This Mac sends its usage to a main machine: where, how, and whether it's getting through.
function renderSends(s) {
  const R = state.relay;
  if (!R) return "";
  if (R.sends) {
    const S = R.sends, L = S.last || {};
    const how = S.relay ? "through the relay" : "directly";
    const joined = S.joined === "invite" ? `joined by itself${S.joined_at ? " " + ago(s.now - S.joined_at) : ""}` : "paired with a code";
    const state_ = L.error
      ? `<span class="status warn">● Not getting through</span> ${esc(L.error)}${S.waiting ? ` · ${S.waiting} waiting` : ""}`
      : L.sent_at ? `<span class="status good">● Sending</span> last ${ago(s.now - L.sent_at)}${S.waiting ? ` · ${S.waiting} waiting to be collected` : ""}`
      : `<span class="status dim">● Nothing sent yet</span>`;
    const confirm = state.relayConfirm === "leave";
    return `<h3>This Mac's usage goes to</h3><div class="list"><div class="item"><span class="dot ${L.error ? "" : "busy"}"></span>
      <span class="title">${esc(S.hub || "the main machine")}</span>
      <span class="right" style="grid-row:span 2">${confirm ? `<button class="btn" data-leave>Leave</button> <button class="link" data-relaycancel>Cancel</button>` : `<button class="link quiet" data-leave>Leave…</button>`}</span>
      <span class="meta">${how} · ${esc(joined)}</span></div>
      <div class="check"><span class="mark"></span><div class="cdetail">${state_}${confirm ? "<br>This Mac keeps its usage to itself from now on, and won't join by itself again." : ""}</div></div></div>`;
  }
  if (R.found && R.auto_join) {
    return `<h3>This Mac's usage goes to</h3><div class="list"><div class="item"><span class="dot active"></span><span class="title">${esc(R.found.hub)}</span>
      <span class="meta">Joining by itself with the invite on your Claude account…</span></div></div>`;
  }
  if (R.found && !R.auto_join) {
    return `<h3>This Mac's usage goes to</h3><div class="list"><div class="item"><span class="dot"></span><span class="title">Nowhere: you left ${esc(R.found.hub)}</span>
      <span class="right" style="grid-row:span 2"><button class="btn" data-autojoin>Join again</button></span>
      <span class="meta">The invite on your Claude account is still there.</span></div></div>`;
  }
  return "";
}

const OS = { macos: "macOS", linux: "Linux", windows: "Windows", freebsd: "FreeBSD" };
// how long a machine may be silent and still count as there: through the relay, one with nothing
// new reports once an hour
function quietFor(m) {
  const v = state.relay && state.relay.machines && state.relay.machines[m.name];
  return v && v.relay ? 75 * 60 : 900;
}

function viaTag(m) {
  const v = state.relay && state.relay.machines && state.relay.machines[m.name];
  if (!v || m.this) return "";
  return (v.relay ? " · via relay" : "") + (v.invite ? " · joined by itself" : "");
}

const cap = (t) => t ? t[0].toUpperCase() + t.slice(1) : t;
function versionsLine(m) {
  const v = [m.version ? "Quotavore " + m.version : "Quotavore version unknown"];
  v.push(m.plugin ? "plugin " + m.plugin : "no plugin seen");
  if (m.claude_code) v.push("Claude Code " + m.claude_code);
  return v.join(" · ");
}
const versionsTitle = (m) => m.plugin ? "" : "Machines with Quotavore 0.8 or later report their Claude Code plugin's version when a Claude Code session starts there.";

function renderMachines(s) {
  const d = state.doctor;
  const isHub = !!s.hub_port;
  const R = state.relay;
  const member = !!(R && (R.sends || R.found));
  let h = member ? renderSends(s) : "";
  if (!member) h += renderRelay(s);
  h += `<h3>On this network</h3><div class="list"><div class="toggle"><div class="txt">Accept other machines<small>${!isHub ? "Off: only this Mac is tracked" : d && d.hub_bind === "127.0.0.1" ? `Port ${s.hub_port}, this Mac only until a machine pairs (a join code opens it)` : `Listening on port ${s.hub_port}`}</small></div>
    <button class="switch" role="switch" aria-checked="${isHub}" data-hub aria-label="Accept other machines"></button></div></div>`;
  const behindN = s.machines.filter((m) => m.this ? newRelease(s) : quotavoreBehind(m) && m.asks && !(m.update && !m.update.why)).length;
  const all = behindN > 1 ? `<span class="aside"><button class="btn primary" data-updateall ${state.updating ? "disabled" : ""}>Update all (${behindN})</button></span>` : "";
  h += `<h3>Machines${all}</h3><div class="list">` + s.machines.map((m) => `<div class="item"><span class="dot ${m.this || (s.now - (m.last_seen || 0)) < quietFor(m) ? "busy" : ""}"></span>
      ${state.renaming === m.name && !m.this
        ? `<span class="title rename"><input id="rename-input" value="${esc(state.renameTo)}" maxlength="40" spellcheck="false" autocomplete="off" aria-label="New name for ${esc(m.name)}">
           <button class="btn primary" data-renamesave>Save</button><button class="btn" data-renamecancel>Cancel</button></span>`
        : `<span class="title named" title="${esc(m.name)}"><span>${esc(m.name)}${m.this ? " (this one)" : ""}</span>${m.this ? "" : ` <button class="link" data-rename="${esc(m.name)}">Rename</button>`}</span>`}<span class="right" style="grid-row:span 2">${m.this && (newRelease(s) || pluginBehind(m)) ? updateBtn(s) : machineUpdateBtn(s, m)}</span>
      <span class="meta">${esc(OS[m.os] || m.os || "")}${m.this ? "" : " · last report " + (m.last_seen ? ago(s.now - m.last_seen) : "never")}${viaTag(m)}</span>
      <span class="meta wrap" title="${esc(versionsTitle(m))}">${esc(versionsLine(m))}</span>
      ${m.storage ? `<span class="meta wrap">${esc(storageOf(m))}</span>` : ""}
      ${behindLines(s, m)}</div>`).join("") + `</div>`;
  h += renderPair(s, d);
  h += renderJoin(s);
  h += `<h3>Connection check <span class="aside"><button class="link" data-redoctor>Run again</button></span></h3>`;
  h += d ? renderChecks(d) : `<div class="list">${waiting("doctor", "Checking…")}</div>`;
  return h;
}

// `quiet`: a refresh nobody asked for. It leaves the panel alone while something is being typed or
// selected there; what a click asked for is always shown.
function render(quiet = false) {
  const s = state.snap;
  if (!s) return;
  // Settings and its pages take the whole popover: no meters, warning or tabs behind them
  const PAGES = { settings: "Settings", machines: "Machines", storage: "Storage", advanced: "Advanced" };
  const page = PAGES[state.tab];
  $("#shell").classList.toggle("sub", !!page);
  $("#page-title").textContent = page || "";
  if (!page) { renderBanner(s); renderOffers(s); renderMeters(s); }
  const n = state.recs ? state.recs.recs.filter((r) => r.changes.length && !r.applied).length : 0;
  $("#fix-count").textContent = n ? String(n) : "";
  const panel = $("#panel");
  document.querySelectorAll(".tabs button").forEach((b) => { const on = b.dataset.tab === state.tab; b.classList.toggle("on", on); b.setAttribute("aria-selected", String(on)); });
  const ae = document.activeElement, sel = window.getSelection();
  const typing = ae && panel.contains(ae) && (ae.tagName === "INPUT" || ae.tagName === "SELECT");
  if (quiet && (typing || (sel && !sel.isCollapsed && panel.contains(sel.anchorNode)))) { updated(); return; }
  const top = panel.scrollTop;
  // the 5 s refresh rebuilds the panel: keep whatever the user expanded
  const opened = new Set([...panel.querySelectorAll("details[open][data-k]")].map((d) => d.dataset.k));
  const html = { now: renderNow, limit: renderLimit, fixes: renderFixes, machines: renderMachines, storage: renderStorage, settings: renderSettingsHome, advanced: renderSettings }[state.tab](s);
  put(panel, html, () => {
    panel.querySelectorAll("details[data-k]").forEach((d) => { if (opened.has(d.dataset.k)) d.open = true; });
    panel.scrollTop = top;
  });
  markPending();
  updated();
}

function updated() {
  const el = $("#updated");
  if (!state.snap || !el) return;
  const age = state.snap.meter_age_s;
  el.textContent = "Updated " + ago((Date.now() - state.at) / 1000) + (age != null && age > 120 ? " · limits read " + ago(age) : "");
}

// ---- data -------------------------------------------------------------------------
let loading = 0; // when the refresh under way started: the next one waits for it, a minute at most
async function load(fresh = false) {
  if (!fresh && Date.now() - loading < 60000) return;
  const mine = (loading = Date.now());
  try { await refresh(fresh); } finally { if (loading === mine) loading = 0; }
}
async function refresh(fresh) {
  try {
    state.snap = await invoke("snapshot", { fresh });
    state.at = Date.now();
    state.loadError = null;
    render(!fresh);
  } catch (e) {
    state.loadError = String(e);
    if (!state.snap) { put($("#panel"), `<div class="empty">Couldn't read the database: ${esc(e)}<br><button class="btn" data-refresh>Try again</button></div>`); return; }
    render(!fresh);
  }
  if (state.tab === "machines" && (fresh || Date.now() - state.doctorAt > 15000)) loadDoctor();
  if (state.tab === "machines" || state.tab === "settings") loadRelay();
  const P = state.pair;
  if ((P.code || P.short) && !P.joined && state.snap) {
    const added = state.snap.machines.find((m) => !m.this && !P.known.includes(m.name));
    if (added) { P.joined = added.name; toast(added.name + " paired"); render(); }
  }
  const recs = loadRecs(fresh);
  if (fresh) await recs; // the advice takes a second: the numbers don't wait for it
}

let advising = false;
async function loadRecs(fresh) {
  if (advising && !fresh) return;
  advising = true;
  try {
    state.recs = await invoke("recs", { fresh });
    state.recsError = null;
  } catch (e) {
    state.recsError = String(e); // what was found before stays
  } finally { advising = false; }
  render(!fresh);
}

async function loadRelay() {
  try {
    state.relay = await invoke("relay_status");
    state.errors.relay = null;
    // a machine that just joined by itself: say so
    const j = (state.relay.joins || []).find((x) => x.outcome === "joined");
    if (j && state.lastJoin != null && j.at > state.lastJoin) toast(`${j.name} joined by itself`);
    if (j) state.lastJoin = Math.max(state.lastJoin || 0, j.at); else if (state.lastJoin == null) state.lastJoin = 0;
    render(true);
  } catch (e) { state.errors.relay = String(e); render(true); }
}

async function loadDoctor() {
  state.doctorAt = Date.now();
  try { state.doctor = await invoke("doctor"); state.errors.doctor = null; } catch (e) { state.errors.doctor = String(e); if (state.doctor) toast(String(e)); }
  render(true);
}

async function act(fn) {
  if (state.busy) return;
  state.busy = true;
  document.querySelectorAll("#panel button, #banner button, #offers button").forEach((b) => (b.disabled = true));
  $("#panel")._html = $("#banner")._html = $("#offers")._html = null; // changed by hand: the next render writes it
  try {
    await fn();
  } catch (e) {
    toast(String(e));
  } finally {
    state.busy = false;
    state.confirm = null;
    await load(true);
  }
}

async function showPeriod(w, end) {
  state.period[w] = end;
  render();
  try { state.hist[w + ":" + end] = await invoke("window_usage", { name: w, end }); }
  catch (err) { toast(String(err)); state.period[w] = null; }
  render();
}

// From a session tip to its card in Fixes, opened and outlined.
async function goFix(id) {
  if (!state.recs) { state.tab = "fixes"; render(); await loadRecs(false); if (state.tab !== "fixes") return; }
  state.tab = "fixes"; state.confirm = null; state.focus = id; state.open.add("rec:" + id);
  render();
  const el = document.getElementById("fix-" + id);
  if (el) {
    const det = el.closest("details");
    if (det) det.open = true;
    el.scrollIntoView({ block: "start" });
  } else toast("That fix is no longer suggested.");
  setTimeout(() => { state.focus = null; const e = document.getElementById("fix-" + id); if (e) e.classList.remove("focus"); }, 2500);
}

// ---- events -----------------------------------------------------------------------
// A switch answers the click at once: it moves to where it's going and spins until the work is
// done (turning the relay on takes a few seconds). Redraws in between keep that look; the redraw
// after it shows what really happened, so one that failed moves back.
function switchSelector(b) {
  const a = [...b.attributes].find((x) => x.name.startsWith("data-"));
  return a ? `button.switch[${a.name}="${CSS.escape(a.value)}"]` : null;
}
function markPending() {
  const P = state.pendingSwitch;
  const b = P && document.querySelector(P.sel);
  if (!b) return;
  b.classList.add("pending");
  $("#panel")._html = null;
  b.setAttribute("aria-checked", String(P.to));
  b.setAttribute("aria-busy", "true");
}
document.addEventListener("click", async (e) => {
  const b = e.target.closest("button.switch");
  const sel = b && !b.disabled && !state.busy && !state.pendingSwitch && switchSelector(b);
  if (!sel) return onClick(e);
  state.pendingSwitch = { sel, to: b.getAttribute("aria-checked") !== "true" };
  markPending();
  try { await onClick(e); } finally { state.pendingSwitch = null; render(); }
});

// A first click asks, a second one does it: not the second half of a double-click (or a held key).
function ask(e, field, key) {
  if (state[field] !== key) { state[field] = key; state.askedAt = Date.now(); render(); return true; }
  return e.detail > 1 || Date.now() - state.askedAt < 500;
}

async function onClick(e) {
  const t = e.target.closest("button, .use, [data-goperiod], [data-tab]");
  if (!t) return;
  if (t.classList.contains("use") && e.target.closest(".detail")) return; // reading or selecting, not collapsing
  const d = t.dataset;
  if (d.tab) { state.tab = d.tab; state.confirm = null; $("#panel").scrollTop = 0; render(); return; }
  if (d.sub) {
    state.tab = d.sub; $("#panel").scrollTop = 0;
    if (d.sub === "machines") { render(); loadDoctor(); loadRelay(); }
    else if (d.sub === "storage") { state.storage = null; state.storageConfirm = null; render(); loadStorage(); }
    else loadPrefs();
    return;
  }
  if (d.sclean) {
    if (ask(e, "storageConfirm", d.sclean)) return;
    state.storageConfirm = null;
    const kinds = d.sclean === "leftovers" ? state.storage.groups.filter((g) => g.kind !== "old-sessions").map((g) => g.kind) : [d.sclean];
    return act(async () => {
      const c = await invoke("storage_clean", { kinds });
      toast(c.moved ? `Moved ${c.moved} item${c.moved > 1 ? "s" : ""} (${bytes(c.bytes)}) to the trash` : "Nothing to clean any more");
      await loadStorage();
    });
  }
  if (d.ssess) {
    const key = "s:" + d.ssess;
    if (ask(e, "storageConfirm", key)) return;
    state.storageConfirm = null;
    return act(async () => {
      const c = await invoke("storage_clean_sessions", { ids: [d.ssess] });
      toast(c.moved ? `Moved the session (${bytes(c.bytes)}) to the trash` : (c.failed[0] || "Nothing moved"));
      await loadStorage();
    });
  }
  if ("sall" in d) { state.storageAll = true; render(); return; }
  if (d.sundo) {
    return act(async () => {
      const r = await invoke("storage_undo", { id: d.sundo });
      toast(r.kept.length ? `Put back ${r.restored}; ${r.kept.length} left in the trash (something new is in its place)` : `Put back ${r.restored} item${r.restored === 1 ? "" : "s"}`);
      await loadStorage();
    });
  }
  if ("scancel" in d) { state.storageConfirm = null; render(); return; }
  if ("sempty" in d) {
    if (ask(e, "storageConfirm", "empty")) return;
    state.storageConfirm = null;
    return act(async () => { const freed = await invoke("storage_empty"); toast(`Deleted for good: ${bytes(freed)} freed`); await loadStorage(); });
  }
  if ("alertfold" in d) { state.alertOpen = !state.alertOpen; if (state.alertOpen) state.offers = null; render(); return; }
  if ("alertclose" in d) { store.set("alert.closed", state.snap && state.snap.alert ? state.snap.alert.id : null); state.alertOpen = false; render(); return; }
  if (d.offerfold) {
    const o = ((state.snap && state.snap.offers) || []).find((x) => x.id === d.offerfold);
    if (o) { const to = !offerOpen(o); if (to) state.alertOpen = false; state.offers = { ...state.offers, [o.id]: to }; render(); }
    return;
  }
  if ("offeropen" in d) { invoke("open_usage"); return; }
  if (d.offerused) {
    const o = ((state.snap && state.snap.offers) || []).find((x) => x.id === d.offerused);
    return act(async () => {
      await invoke("offer_used", { id: d.offerused, used: true });
      const mine = (state.usedOffer = { id: d.offerused, title: o ? o.title : "" });
      setTimeout(() => { if (state.usedOffer === mine) { state.usedOffer = null; render(true); } }, 15000);
    });
  }
  if ("offerundo" in d) {
    const u = state.usedOffer;
    state.usedOffer = null;
    return u && act(() => invoke("offer_used", { id: u.id, used: false }));
  }
  if (d.offerclose) { store.set("offer.closed", [...(store.get("offer.closed") || "").split(" "), d.offerclose].slice(-20).join(" ").trim()); render(); return; }
  if ("quit" in d) { invoke("quit"); return; }
  if ("diskopen" in d) { state.back = state.tab; state.direct = true; state.tab = "storage"; state.storage = null; state.storageConfirm = null; $("#panel").scrollTop = 0; render(); loadStorage(); return; }
  if ("diskclose" in d) { const D = state.snap && diskNote(state.snap); store.set("disk.closed", D ? D.can : 0); render(); return; }
  if ("updateclose" in d) { store.set("update.closed", state.snap && state.snap.updates ? state.snap.updates.latest : null); render(); return; }
  if ("checkupdates" in d) {
    if (state.checking) return;
    state.checking = true; render();
    try {
      const v = await invoke("check_updates");
      await load(true);
      toast(state.snap && newRelease(state.snap) ? `Quotavore ${v} is out` : `Quotavore ${v} is the latest`);
    } catch (e) { toast(String(e)); }
    state.checking = false; render();
    return;
  }
  if (d.updatemachine) {
    return act(async () => {
      const r = await invoke("update_machines", { name: d.updatemachine });
      toast(r.asked.length ? `Asked ${d.updatemachine} to install Quotavore ${r.latest}.` : `${d.updatemachine}: ${r.not.length ? r.not[0][1] : "nothing to do"}.`);
      await load(true);
    });
  }
  if ("updateall" in d) {
    if (state.updating) return;
    const snap = state.snap;
    return act(async () => {
      const r = await invoke("update_machines", { name: null });
      const others = r.asked.length ? `Asked ${r.asked.length === 1 ? r.asked[0] : r.asked.length + " machines"} to install Quotavore ${r.latest}` : "";
      if (snap && newRelease(snap)) {
        state.updating = true; render();
        try { await invoke("update_now"); toast((others ? others + ". " : "") + "Updating this Mac: the app closes and opens again when it's done."); }
        catch (e) { state.updating = false; render(); toast(String(e)); }
        setTimeout(() => { state.updating = false; render(); }, 180000);
      } else {
        toast(others ? others + "." : "Nothing to update.");
      }
      await load(true);
    });
  }
  if ("update" in d) {
    if (state.updating) return;
    state.updating = true; render();
    const app = state.snap && newRelease(state.snap);
    try { await invoke("update_now"); toast(app ? "Updating Quotavore. The app closes and opens again when it's done." : "Updating the Claude Code plugin. Claude Code uses it once restarted."); }
    catch (e) { state.updating = false; render(); toast(String(e)); }
    setTimeout(() => { state.updating = false; render(); }, 180000);
    return;
  }
  if ("autoupdate" in d) {
    return act(async () => {
      const on = !(state.snap && state.snap.updates && state.snap.updates.auto);
      state.prefs = await invoke("set_pref", { key: "update.auto", value: on });
      await load();
      toast(on ? "Every machine now installs new versions by itself." : "Automatic updates off.");
    });
  }
  if ("refresh" in d) { await load(true); toast("Refreshed"); return; }
  if ("redoctor" in d) { state.doctor = null; render(); return loadDoctor(); }
  if ("relaycancel" in d) { state.relayConfirm = null; render(); return; }
  if ("relay" in d) {
    const on = !(state.relay && state.relay.relay);
    state.relayBusy = true; render();
    try {
      state.relay = await invoke("relay_set", { on });
      toast(on ? (state.relay.invite && state.relay.invite.on_account !== true ? "Relay on. One step left: add the invite to claude.ai." : "Relay on: your machines join by themselves.") : "Relay off. Machines send directly again when they can reach this Mac.");
    } catch (e) { toast(String(e)); }
    state.relayBusy = false; render();
    return;
  }
  if ("invitefile" in d) { try { state.relay = await invoke("invite_file"); render(); } catch (e) { toast(String(e)); } return; }
  if ("openclaude" in d) { invoke("open_claude_ai"); return; }
  if ("inviteguide" in d) { invoke("open_invite_guide"); return; }
  if ("invitenew" in d) {
    if (ask(e, "relayConfirm", "invitenew")) return;
    state.relayConfirm = null;
    return act(async () => { state.relay = await invoke("invite_new"); toast("New invite in Downloads: upload it on claude.ai, replacing the old one."); });
  }
  if ("leave" in d) {
    if (ask(e, "relayConfirm", "leave")) return;
    state.relayConfirm = null;
    return act(async () => { state.relay = await invoke("leave_hub"); toast("This Mac keeps its usage to itself now."); });
  }
  if ("autojoin" in d) {
    return act(async () => { state.relay = await invoke("auto_join_again"); toast("This Mac joins by itself again in a moment."); });
  }
  if ("hub" in d) {
    return act(async () => {
      const on = !(state.snap && state.snap.hub_port);
      const r = await invoke("hub_set", { on });
      toast(on ? (r.restarted ? "Other machines can now pair with this Mac." : "Saved. Start the agent: quotavore agent install") : "This Mac no longer accepts other machines.");
      setTimeout(loadDoctor, 1500);
    });
  }
  if ("paircode" in d) {
    const P = state.pair;
    const host = P.custom ? P.customHost : P.host;
    if (!host) { toast("Pick an address"); return; }
    try {
      P.code = await invoke("pair_code", { name: P.name, host });
      P.known = state.snap.machines.map((m) => m.name);
      P.joined = null;
      render();
    } catch (e) { toast(String(e)); }
    return;
  }
  if ("pairshort" in d) {
    const P = state.pair;
    return act(async () => {
      const r = await invoke("pair_short", { name: P.name });
      P.short = r; P.known = state.snap.machines.map((m) => m.name); P.joined = null;
      if (r.enabled != null) setTimeout(loadDoctor, 1500);
      await load(true);
    });
  }
  if (d.rename) {
    state.renaming = d.rename; state.renameTo = d.rename; render();
    const el = $("#rename-input");
    if (el) { el.focus(); el.select(); }
    return;
  }
  if ("renamecancel" in d) { state.renaming = null; render(); return; }
  if ("renamesave" in d) {
    const from = state.renaming, to = (state.renameTo || "").trim();
    if (!from) return;
    if (!to || to === from) { state.renaming = null; render(); return; }
    try {
      const name = await invoke("rename_machine", { name: from, newName: to });
      state.renaming = null;
      toast(`'${from}' is called '${name}' now, its usage so far included.`);
    } catch (e) { toast(String(e)); return; }
    document.activeElement && document.activeElement.blur();
    await load(true);
    return;
  }
  if ("joincode" in d) {
    const P = state.pair;
    if (!/^\s*(\d{1,4}[\s-]+)?([0-9a-z][\s-]*){8}$/i.test(P.joinCode)) { toast("A code has 8 letters and digits, like K7QM-4TZP, sometimes with a number in front"); return; }
    P.joining = true; render();
    try {
      const r = await invoke("join_code", { code: P.joinCode });
      P.joinCode = "";
      toast(`Paired with ${r.hub} as ${r.machine}: this Mac's usage goes there now.`);
    } catch (e) { toast(String(e)); }
    P.joining = false;
    await load(true);
    return;
  }
  if (d.again) { state.errors[d.again] = null; render(); return { storage: loadStorage, prefs: loadPrefs, relay: loadRelay, doctor: loadDoctor }[d.again](); }
  if (d.win) { state.window = d.win; render(); return; }
  if (d.gofix) { goFix(d.gofix); return; }
  if (d.setup) {
    const step = d.setup;
    if (state.busy) return;
    state.starting = step;
    render();
    return act(async () => {
      try { await invoke("setup_step", { step }); }
      catch (e) { state.setupError = { step, text: String(e), missing: /command line isn't installed/.test(e) }; return; }
      finally { state.starting = null; }
      state.setupError = null;
      toast(step === "agent" ? "The agent is running and starts at login." : "Set up. Claude Code sessions report your limits from their next reply.");
    });
  }
  if (d.showsess) {
    state.tab = "now"; state.open.add("live:" + d.showsess); render();
    const el = document.querySelector(`[data-sid="live:${CSS.escape(d.showsess)}"]`);
    if (el) { const det = el.closest("details"); if (det) det.open = true; el.scrollIntoView({ block: "start" }); }
    return;
  }
  if (d.winShow) { state.tab = "limit"; state.window = d.winShow; state.period[d.winShow] = null; $("#panel").scrollTop = 0; render(); return; }
  if ("alerts" in d) {
    return act(async () => {
      const on = await invoke("set_alerts", { on: !(state.snap && state.snap.alerts_on) });
      toast(on ? "You'll be warned before a limit runs out." : "Limit warnings off.");
    });
  }
  if (d.goperiod) {
    const [w, p] = d.goperiod.split(":");
    state.tab = "limit"; state.window = w; state.period[w] = null; $("#panel").scrollTop = 0; render();
    if (p !== "now") showPeriod(w, Number(p));
    return;
  }
  if ("period" in d) {
    const w = state.window;
    if (d.period === "now" || d.period === "") { state.period[w] = null; render(); return; }
    return showPeriod(w, Number(d.period));
  }
  if (d.copy) { e.stopPropagation(); await navigator.clipboard.writeText(d.copy).catch(() => {}); toast("Copied"); return; }
  if (d.confirm) { state.confirm = d.confirm; state.askedAt = Date.now(); render(); return; }
  if ("cancel" in d) { state.confirm = null; render(); return; }
  if (d.track) {
    return act(async () => { await invoke("track", { id: d.track }); toast("Tracking it. Results appear under Applied after a day."); });
  }
  if (d.hide) {
    return act(async () => { await invoke("hide_rec", { id: d.hide, hidden: true }); toast("Hidden. Settings › Advanced brings it back."); });
  }
  if (d.unhide) {
    await invoke("hide_rec", { id: d.unhide, hidden: false }).catch((e) => toast(String(e)));
    return loadPrefs();
  }
  if (d.prefbool) {
    const p = state.prefs.find((x) => x.key === d.prefbool);
    return setPref(p.key, String(!p.value));
  }
  if (d.prefreset) return setPref(d.prefreset, null);
  if (d.fork) {
    e.stopPropagation();
    return act(async () => {
      const r = await invoke("fork_session", { sid: d.fork });
      const what = `${r.dropped} output${r.dropped === 1 ? "" : "s"} gone, ≈${Math.round(r.tokens / 1000)}k tokens fewer`;
      if (r.opened) toast(`Opened “${r.title}” in Terminal: ${what}. Close the old session's window.`);
      else { await navigator.clipboard.writeText(r.command).catch(() => {}); toast(`Wrote “${r.title}” (${what}). The command to open it is copied: paste it in a terminal.`); }
    });
  }
  if (d.apply) {
    if (e.detail > 1 || Date.now() - state.askedAt < 500) return;
    return act(async () => {
      const r = await invoke("apply", { id: d.apply });
      toast(r.action ? "Applied. It's listed under Applied, which shows when Claude Code starts using it." : "Already in place.");
    });
  }
  if (d.undo) {
    return act(async () => {
      const r = await invoke("undo", { action: d.undo, force: false });
      toast(r.complete ? "Undone. Your settings are back as they were." : r.log.join(" "));
    });
  }
  if ("auto" in d) {
    return act(async () => {
      const on = await invoke("set_auto", { on: d.auto === "" ? !(state.snap && state.snap.auto_apply) : true });
      toast(on ? "Safe fixes will be applied automatically." : "Auto-apply off.");
    });
  }
  if (t.classList.contains("use") && d.sid) {
    const sid = d.sid;
    state.open.has(sid) ? state.open.delete(sid) : state.open.add(sid);
    t.classList.toggle("open");
    const head = t.querySelector("[aria-expanded]");
    if (head) head.setAttribute("aria-expanded", String(state.open.has(sid)));
    return;
  }
}

document.addEventListener("input", (e) => {
  const P = state.pair, id = e.target.id;
  if (id === "pair-name") P.name = e.target.value;
  if (id === "pair-custom") P.customHost = e.target.value;
  if (id === "join-code") P.joinCode = e.target.value;
  if (id === "rename-input") state.renameTo = e.target.value;
});
document.addEventListener("change", (e) => {
  const d = e.target.dataset;
  if (d.prefnum) { setPref(d.prefnum, e.target.value); e.target.blur(); return; }
  if (d.prefchoice) { setPref(d.prefchoice, e.target.value); e.target.blur(); return; }
  if (e.target.id === "pair-host") {
    const P = state.pair;
    P.custom = e.target.value === "__custom";
    if (!P.custom) P.host = e.target.value;
    e.target.blur();
    render();
  }
});

$("#back").addEventListener("click", () => {
  // a page opened straight from the main screen goes back there
  state.tab = state.tab === "settings" || state.direct ? state.back || "now" : "settings";
  state.direct = false;
  $("#panel").scrollTop = 0; render();
});
$("#settings").addEventListener("click", () => {
  if (!state.snap) return; // nothing to draw a page from yet
  if (state.tab === "settings") { state.tab = state.back || "now"; render(); return; }
  if (!state.direct) state.back = state.tab;
  state.direct = false; state.tab = "settings"; $("#panel").scrollTop = 0; loadPrefs(); loadRelay();
});
document.addEventListener("keydown", (e) => {
  if (e.target.id === "rename-input" && (e.key === "Enter" || e.key === "Escape")) {
    e.preventDefault();
    const b = $(e.key === "Enter" ? "[data-renamesave]" : "[data-renamecancel]");
    if (b) b.click();
    return;
  }
  const go = e.key === "Enter" && { "join-code": "[data-joincode]", "pair-name": "[data-pairshort]", "pair-custom": "[data-paircode]" }[e.target.id];
  if (go) { e.preventDefault(); const b = $(go); if (b && !b.disabled) b.click(); return; }
  if ((e.key === "ArrowRight" || e.key === "ArrowLeft") && e.target.matches(".tabs button")) {
    const all = [...document.querySelectorAll(".tabs button")];
    const to = all[(all.indexOf(e.target) + (e.key === "ArrowRight" ? 1 : all.length - 1)) % all.length];
    e.preventDefault(); to.focus(); to.click();
    return;
  }
  if (e.key === "Escape") invoke("hide");
  else if ((e.key === "Enter" || e.key === " ") && e.target.matches("div[role=button]")) { e.preventDefault(); e.target.click(); }
});

let timer = null;
function poll(on) {
  clearInterval(timer);
  timer = on ? setInterval(() => load(false), 5000) : null;
}
let told = false; // the app said whether this is on screen
const listening = T.event.listen("popover", (e) => { told = true; if (e.payload) load(false); poll(e.payload); });
setInterval(() => { if (timer) updated(); }, 1000);
// what was shown last, at once; the current numbers follow
(async () => {
  try {
    await listening; // from here on, being opened isn't missed
    const l = await invoke("last");
    // loaded ahead of a click: nothing to refresh until it's opened
    if (l && l.showing === false && !told) poll(false);
    if (l && l.snap && !state.snap) { state.snap = l.snap; state.at = l.at; state.recs = state.recs || l.recs; render(); }
  } catch (e) { /* the refresh below shows what it finds */ }
})();
load(false);
// the page is loaded to be shown: its first "popover" event can come before anything listens
poll(true);
