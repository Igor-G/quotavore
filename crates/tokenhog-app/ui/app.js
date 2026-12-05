// Tokenhog popover. Plain JS, no build step: the Rust side does the work,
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

// tab: now | limit | fixes, or a page under Settings: settings | machines | advanced
const state = { tab: "now", alertOpen: false, focus: null, window: "5h", period: { "5h": null, week: null }, hist: {}, snap: null, recs: null, open: new Set(), confirm: null, busy: false, at: 0,
  doctor: null, doctorAt: 0, prefs: null, back: "now",
  relay: null, relayBusy: false, relayConfirm: null, lastJoin: null,
  pair: { mode: "lan", name: "", host: "", custom: false, customHost: "", target: "", code: null, short: null, joinCode: "", joining: false, known: [], joined: null, busy: false, log: [], result: null, error: null } };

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
  get(k) { try { return localStorage.getItem("tokenhog." + k); } catch (e) { return null; } },
  set(k, v) { try { v == null ? localStorage.removeItem("tokenhog." + k) : localStorage.setItem("tokenhog." + k, v); } catch (e) { /* private mode */ } },
};

// ---- meters -----------------------------------------------------------------------
// Each limit says one thing in words: when it runs out, or where it lands, and when it resets.
// The finer numbers (what 1% is worth, the share from outside Claude Code) live in Usage.
function renderMeters(s) {
  const names = { "5h": "5-hour limit", week: "Weekly limit" };
  const by = Object.fromEntries((s.meter || []).map((m) => [m.name, m]));
  const stale = s.meter_age_s != null && s.meter_age_s > 1800 ? ` · reading from ${ago(s.meter_age_s)}` : "";
  $("#meters").innerHTML = ["5h", "week"].map((k) => {
    const m = by[k];
    if (!m) {
      return `<div class="meter"><span class="name">${names[k]}</span><span class="pct">–</span>
        <div class="bar"></div><span class="line">No reading yet</span><span class="sub">Send a message in Claude Code</span></div>`;
    }
    const p = m.projected_pct != null ? Math.min(m.projected_pct, 999) : null;
    // the bar's colour agrees with its words: where it is heading, not only where it is
    const lvl = m.limit_at || m.pct >= 85 ? "crit" : m.pct >= 60 || (p != null && p >= 90) ? "warn" : "";
    let line = "";
    if (m.limit_at) line = `<span class="status crit">Runs out ~${clock(m.limit_at)}</span>`;
    else if (p != null && p >= 90) line = `<span class="status warn">On pace for ${Math.round(p)}%</span>`;
    else if (p != null) line = `On pace for ${Math.round(p)}%`;
    const resets = `resets ${short(m.resets_at, s.now)}`;
    const detail = [`resets in ${dur(m.resets_at - s.now)}`, m.usd_per_pct ? `1% ≈ ${money(m.usd_per_pct)} at list price` : "",
      m.untracked_pct >= 1 ? `≈${Math.round(m.untracked_pct)}% from outside Claude Code` : ""].filter(Boolean).join(" · ");
    const proj = p != null && !m.limit_at ? `<div class="proj" style="left:calc(${Math.min(p, 100)}% - 1px)"></div>` : "";
    return `<div class="meter" title="${esc(detail)}">
      <span class="name">${names[k]}</span><span class="pct">${Math.round(m.pct)}<small>%</small></span>
      <div class="bar" role="meter" aria-valuenow="${m.pct}" aria-valuemin="0" aria-valuemax="100" aria-label="${names[k]}"><div class="fill ${lvl}" style="width:${Math.min(m.pct, 100)}%"></div>${proj}</div>
      <span class="line">${line}</span><span class="sub">${resets}${stale}</span></div>`;
  }).join("");
}

function renderBanner(s) {
  let b = "";
  if (!s.agent_running) {
    b = `<div class="banner"><div class="txt"><b>Not collecting.</b> The background agent isn't running. It reads Claude Code's files and starts at login.</div>
      <button class="btn primary" data-setup="agent">Start</button></div>`;
  } else if (!s.statusline_installed && !(s.meter || []).length) {
    b = `<div class="banner"><div class="txt"><b>No plan meter yet.</b> Tokenhog reads your limits from Claude Code's status line. Your settings are backed up first.</div>
      <button class="btn primary" data-setup="statusline">Set up</button></div>`;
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
  }
  $("#banner").innerHTML = b;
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
    const fix = a.startsWith("tokenhog apply ") ? a.slice(15) : null;
    const cmd = !fix && (a.startsWith("tokenhog ") || a.startsWith("/"));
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
    <div class="cmd"><code>claude --resume ${esc(sid)}</code><button class="btn" data-copy="claude --resume ${esc(sid)}">Copy</button></div>
  </div>`;
}

// A session's own soft colour, the same everywhere it shows: hues that don't read as a state.
const HUES = [212, 262, 330, 190, 290, 28, 168, 236];
function hue(name) {
  let h = 0;
  for (const ch of String(name || "")) h = (h * 31 + ch.codePointAt(0)) >>> 0;
  return HUES[h % HUES.length];
}
const initial = (name) => (String(name || "?").match(/[\p{L}\p{N}]/u) || ["?"])[0];

// Two lines per session: its name and cost, then what it is doing. The rest opens in place.
function liveItem(l, s) {
  const i = l.info || {};
  const elsewhere = s.machines.length > 1 || !s.machines.some((m) => m.this && m.name === l.machine);
  const busy = l.status === "busy";
  const doing = busy && i.recent && i.recent.length ? i.recent[0] + (i.subagents ? ` · ${i.subagents} subagent${i.subagents > 1 ? "s" : ""}` : "")
    : busy ? "working" : ago(l.last_activity_s);
  const meta = [doing, model(l.model), elsewhere ? l.machine : ""].filter(Boolean).join(" · ");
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
    <div class="row"><span class="av" style="--h:${hue(l.label)}">${esc(initial(l.label))}<span class="dot ${esc(l.status)}"></span></span>
      <div class="body"><div class="title">${esc(l.label)}</div><div class="meta">${badge}${esc(meta)}</div>${tipLine}</div>
      <div class="right">${right}</div></div>
    ${sessionDetail(l.session_id, { ...i, tips }, l.project, elsewhere ? l.machine : "", s.now, spent + forkBlock, l.label)}</div>`;
}

function renderNow(s) {
  const working = s.live.filter((l) => l.status === "busy" || (l.last_activity_s ?? 1e9) < 900);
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
    <span class="seg"><button data-win="5h" class="${w === "5h" ? "on" : ""}">5h</button><button data-win="week" class="${w === "week" ? "on" : ""}">Week</button></span></div>`;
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
      <div class="head"><span class="title">${esc(r.label)}</span><span class="pts">${unit(r)}</span></div>
      <div class="stack" style="width:${Math.max(width, 2)}%">${segs}</div>
      ${sessionDetail(r.session_id, i, r.project, r.machine, s.now, `<div class="facts">${esc(where)}</div>${parts.length > 1 ? `<table>${detail}</table>` : ""}`, r.label)}</div>`;
  }).join("");
  if (showOut) {
    h += `<div class="use out ${state.open.has("out") ? "open" : ""}" data-sid="out">
      <div class="head"><span class="title">Outside Claude Code</span><span class="pts">≈${pts(out)}%</span></div>
      <div class="stack" style="width:${Math.max((outUsd / max) * 100, 2)}%"><i class="untracked"></i></div>
      <div class="detail">claude.ai chat, the desktop and mobile apps, and machines that aren't paired. Nothing on this Mac records that use,
        so it's estimated: the meter shows ${Math.round(m.pct)}%, and the sessions above explain ${pts(m.pct - out)}% of it at ${money(m.usd_per_pct)} per 1%.
        Pair other machines (Settings › Machines) to move their share into the list.</div></div>`;
  }
  h += `</div>` + spendLine;
  const how = m && m.calibrated
    ? `<p class="note">1% of the limit ≈ ${money(m.usd_per_pct)} at list price, learned from your past windows.${m.pct == null ? " No meter reading for this week: shares are estimated from spend." : !showOut ? " Nothing noticeable came from outside Claude Code (claude.ai chat, the apps, unpaired machines) in this window." : ""}</p>`
    : m && m.pct == null ? `<p class="note">No plan reading for this week (it's from before Tokenhog read your limits), so sessions show what they spent.</p>`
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
      : `<div class="acts"><button class="btn primary" data-confirm="${esc(r.id)}">Apply…</button>${hide}</div>`;
  } else if (r.metric && r.metric.kind !== "none") {
    acts = `<div class="acts"><button class="btn" data-track="${esc(r.id)}" title="Measure it day by day while you change how you work">Track it</button>${hide}</div>`;
  } else {
    acts = `<div class="acts">${hide}</div>`;
  }
  return `<div class="use rec ${state.open.has(key) ? "open" : ""}${state.focus === r.id ? " focus" : ""}" data-sid="${esc(key)}" id="fix-${esc(r.id)}">
    <div class="head"><span class="title">${esc(plainTitle(r.title))}</span><span class="pts">${big}</span></div>
    <div class="meta">${meta}</div>
    <div class="detail"><p class="note">${esc(basis)}</p>${acts}
      <div class="label">What to do</div><p class="fix">${esc(home(r.fix))}</p>
      <div class="label">What it's based on</div><ul>${r.evidence.map((e) => `<li>${esc(home(e))}</li>`).join("")}</ul></div></div>`;
}

function renderFixes(s) {
  const R = state.recs;
  if (!R) return `<div class="empty">Looking for savings…</div>`;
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
    <div class="head"><span class="title">${esc(plainTitle(a.title))}</span><span class="state status ${cls}">${esc(state_)}</span></div>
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
    <div class="list">${go("Machines", machinesLine(s, n), "machines")}
      ${go("Advanced", `Thresholds, tips and measuring${hidden.length ? ` · ${hidden.length} hidden suggestion${hidden.length > 1 ? "s" : ""}` : ""}`, "advanced")}</div>
    <div class="foot"><span id="updated"></span><button class="link" data-refresh>Refresh</button><button class="link" data-quit>Quit Tokenhog</button></div>`;
}

function renderSettings() {
  const P = state.prefs;
  if (!P) return `<div class="empty">Loading settings…</div>`;
  let h = `<p class="note pad">The same settings as <code>tokenhog config</code> in a terminal.</p>`;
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
  try { state.prefs = await invoke("prefs"); } catch (e) { toast(String(e)); }
  render();
}

async function setPref(key, value) {
  try {
    state.prefs = await invoke("set_pref", { key, value });
    state.recs = await invoke("recs", { fresh: true });
  } catch (e) { toast(String(e)); }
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
    <label class="field"><span>Name</span><input id="pair-name" placeholder="e.g. trading-box" value="${esc(P.name)}" spellcheck="false"></label>
    <div class="seg wide">${[["lan", "Same network"], ["net", "Internet"], ["ssh", "SSH"]].map(([k, n]) =>
      `<button data-pmode="${k}" class="${P.mode === k ? "on" : ""}">${n}</button>`).join("")}</div>`;
  if (P.mode === "net") {
    h += renderPublic(d);
  } else if (P.mode === "lan") {
    h += `<div class="acts"><button class="btn primary" data-pairshort>${P.short ? "New code" : "Create code"}</button></div>`;
    if (!s.hub_port && !P.short) h += `<p class="note">This also turns on “Accept other machines”, so machines on your network can reach this Mac.</p>`;
    if (P.short) {
      const say = `Join Tokenhog with code ${P.short.code}`;
      const cmd = `tokenhog join ${P.short.code} --install-agent`;
      h += `<div class="bigcode" aria-label="Pairing code">${esc(P.short.code)}</div>
        <p class="note">On the other machine (${/^\d+-/.test(P.short.code) ? "any network, valid 10 min" : "same network, valid 15 min"}, one use), ask Claude Code:</p>
        <div class="cmd"><code>${esc(say)}</code><button class="btn" data-copy="${esc(say)}">Copy</button></div>
        <p class="note">That needs the Tokenhog plugin: <code>/plugin install tokenhog --marketplace Igor-G/tokenhog</code>. Or, with Tokenhog installed, in a terminal:</p>
        <div class="cmd"><code>${esc(cmd)}</code><button class="btn" data-copy="${esc(cmd)}">Copy</button></div>
        <p class="note">${P.joined ? `<span class="status good">✓ ${esc(P.joined)} paired</span>` : "Waiting for it to connect…"}</p>`;
    }
    if (s.hub_port) {
      h += `<details class="more" data-k="pairline"><summary>It can't find this Mac? Use a join line</summary>
        <label class="field"><span>Reach this Mac at</span><select id="pair-host">${addrs.map((a) => `<option value="${esc(a.ip)}" ${a.ip === P.host ? "selected" : ""}>${esc(a.ip)} · ${kind[a.kind]} (${esc(a.iface)})</option>`).join("")}<option value="__custom" ${P.custom ? "selected" : ""}>Other address or relay…</option></select></label>`;
      if (P.custom) h += `<label class="field"><span>Address</span><input id="pair-custom" placeholder="host or host:port" value="${esc(P.customHost || "")}" spellcheck="false"></label>`;
      h += `<div class="acts"><button class="btn" data-paircode>Create join line</button></div>`;
      if (P.code && !P.code.public) {
        h += `<p class="note">On the other machine, with Tokenhog installed, run (one use, valid 15 min):</p>
          <div class="cmd"><code>${esc(P.code.command)}</code><button class="btn" data-copy="${esc(P.code.command)}">Copy</button></div>`;
      }
      h += `</details>`;
    }
  } else {
    h += `<label class="field"><span>SSH to</span><input id="pair-target" placeholder="user@host or ~/.ssh/config alias" value="${esc(P.target)}" spellcheck="false" autocapitalize="off"></label>
      <p class="note">This Mac keeps an SSH tunnel open to it, so it works through NAT with no open ports. Needs SSH key login (no password prompts).</p>
      <div class="acts"><button class="btn primary" data-pairssh ${P.busy ? "disabled" : ""}>${P.busy ? "Connecting…" : "Connect & pair"}</button></div>`;
    if (P.log.length) h += `<div class="preview">${P.log.map((l) => `<p>${esc(l)}</p>`).join("")}</div>`;
    if (P.result) {
      const r = P.result;
      h += r.result === "paired"
        ? `<p class="note"><span class="status good">✓ ${esc(r.machine)} paired</span> (${esc(r.os)}). Its usage arrives whenever this Mac is awake.</p>`
        : `<p class="note">The tunnel is ready, but tokenhog isn't installed there (${esc(r.os)}). Install it, then run:</p>
           <div class="cmd"><code>${esc(r.join_line)}</code><button class="btn" data-copy="${esc(r.join_line)}">Copy</button></div>`;
    }
    if (P.error) h += `<p class="note"><span class="status crit">✕</span> ${esc(P.error)}</p>`;
  }
  return h + `</div></div>`;
}

// The other direction: this Mac sends its usage to another machine that shows a code.
function renderJoin(s) {
  const P = state.pair;
  const others = s.machines.filter((m) => !m.this).length;
  return `<details class="more" data-k="joinother" ${P.joinCode ? "open" : ""}><summary>Send this Mac's usage to another machine instead</summary><div class="list"><div class="steps">
    <p class="note">On the main machine, open Tokenhog › Settings › Machines › Create code. Then type the code here.${others ? " This Mac collects other machines' usage now: they'd need to pair with the new main machine." : ""}</p>
    <label class="field"><span>Code</span><input id="join-code" placeholder="K7QM-4TZP" value="${esc(P.joinCode)}" spellcheck="false" autocapitalize="characters" autocomplete="off"></label>
    <div class="acts"><button class="btn primary" data-joincode ${P.joining ? "disabled" : ""}>${P.joining ? "Looking for it…" : "Join"}</button></div>
  </div></div></details>`;
}

// Internet: a public tunnel to this hub through a tool on this Mac, then join codes for that address.
const TUNNELS = [
  ["ngrok", "Fixed address that never changes. Needs a free ngrok account."],
  ["bore", "No account. Uses the public bore.pub relay."],
  ["cloudflared", "No account. The address changes whenever it restarts."],
];
function renderPublic(d) {
  const P = state.pair;
  // the relay is the easy way: codes work anywhere, and machines on your account join by themselves
  if (state.relay && state.relay.relay) return `<p class="note">The relay is on, so codes from Same network work anywhere (they get a number in front, like 42-K7QM-4TZP), and machines signed in to your Claude account join by themselves.</p>`;
  const easy = `<p class="note">Easiest: turn on <b>Connect my machines anywhere</b> at the top. Or open a public address for this Mac yourself:</p>`;
  if (!d) return easy + `<p class="note">Checking…</p>`;
  const e = d.expose, st = d.expose_status;
  if (e && st && st.state === "up" && st.url) {
    let h = `<p class="note"><span class="status good">● Public</span> ${esc(st.url)} <span class="sep">·</span> via ${esc(e.tool === "url" ? "your address" : e.tool)}
      <button class="link" data-expose="">Turn off</button></p>
      <p class="note">Any machine, on any network, can join with a code. Traffic is end-to-end sealed; ${esc(e.tool === "url" ? "your proxy" : e.tool)} only sees ciphertext.</p>
      <div class="acts"><button class="btn primary" data-paircode="public">Create join code</button></div>`;
    if (P.code && P.code.public) {
      h += `<p class="note">On the other machine, with tokenhog installed, run (one use, valid 15 min):</p>
        <div class="cmd"><code>${esc(P.code.command)}</code><button class="btn" data-copy="${esc(P.code.command)}">Copy</button></div>
        <p class="note">${P.joined ? `<span class="status good">✓ ${esc(P.joined)} paired</span>` : "Waiting for it to connect…"}</p>`;
    }
    return h;
  }
  if (e) {
    const down = st && st.state === "down";
    return `<p class="note">${down ? `<span class="status crit">✕ ${esc(e.tool)} isn't running</span>` : `<span class="status warn">● Starting ${esc(e.tool)}…</span>`}
        <button class="link" data-expose="">Turn off</button></p>
      ${down && st.error ? `<p class="note">${esc(st.error)}</p>` : ""}
      ${down && /add-authtoken/.test(st.error || "") ? `<div class="cmd"><code>ngrok config add-authtoken &lt;token&gt;</code><button class="btn" data-copy="ngrok config add-authtoken ">Copy</button></div>
        <p class="note">Your token is on dashboard.ngrok.com after a free sign-up. Then retry.</p>` : ""}
      ${down ? `<div class="acts"><button class="btn" data-expose="${esc(e.tool === "url" ? e.url : e.tool)}">Retry</button></div>` : ""}`;
  }
  const have = Object.fromEntries((d.tools || []).map((t) => [t.name, t.found]));
  return easy + `<p class="note">Put this Mac's hub on the internet through a tunnel tool, so machines anywhere can send their usage. Only sealed data passes through it.</p>` +
    TUNNELS.map(([t, why]) => `<div class="tunnel-opt"><div><b>${t}</b>${have[t] ? ` <span class="status good">installed</span>` : ""}<small>${esc(why)}</small></div>
      ${have[t] ? `<button class="btn ${t === "ngrok" ? "primary" : ""}" data-expose="${t}">Use</button>` : `<span class="muted">not installed</span>`}</div>`).join("") +
    `<label class="field"><span>Or your own address</span><input id="pub-url" placeholder="https://hub.example.com" value="${esc(P.ownUrl || "")}" spellcheck="false" autocapitalize="off"></label>
     <div class="acts"><button class="btn" data-expose="__own">Use this address</button></div>`;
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
  if (!R) return `<h3>Over the internet</h3><div class="list"><div class="empty">Checking…</div></div>`;
  const on = !!R.relay;
  let h = `<h3>Over the internet</h3><div class="list"><div class="toggle"><div class="txt">Connect my machines anywhere<small>${on
    ? relayLiveLine(R.relay, s.now)
    : "Off: only machines on this network (or a tunnel) can send here. On: machines signed in to your Claude account join by themselves, on any network, through the Tokenhog relay. It only passes sealed data it can't read."}</small></div>
    <button class="switch" role="switch" aria-checked="${on}" data-relay ${state.relayBusy ? "disabled" : ""} aria-label="Connect my machines anywhere"></button></div>`;
  if (on && R.invite) {
    const inv = R.invite;
    if (inv.on_account === true) {
      h += `<div class="check"><span class="mark status good">✓</span><div><div>The invite is on your claude.ai account</div>
        <div class="cdetail">Any machine signed in to it joins by itself once Tokenhog is installed there. Key ${esc(inv.fingerprint)}.</div></div></div>`;
    } else {
      h += `<div class="check"><span class="mark status warn">!</span><div><div>One step, once: add the invite to your claude.ai account</div>
        <div class="cdetail">1. <button class="link" data-invitefile>Show the file</button> (tokenhog-invite.zip in Downloads)<br>
        2. <button class="link" data-openclaude>Open claude.ai</button>, go to Skills (Customize › Skills, or Settings › Capabilities) and choose Upload a skill.<br>
        ${inv.on_account === false ? "This Mac ticks this off when the skill arrives, and deletes the file." : "Claude Code isn't signed in to claude.ai on this Mac, so it can't tell when that's done."}
        Keep the file to yourself: anyone with it could add a machine here.</div></div></div>`;
    }
    if (!inv.account) {
      h += `<div class="check"><span class="mark status warn">!</span><div><div>Claude Code isn't signed in to claude.ai on this Mac</div>
        <div class="cdetail">Other machines can't tell the invite is theirs, so they won't join by themselves. Sign in to Claude Code here, then make a new invite.</div></div></div>`;
    }
    h += `<div class="check"><span class="mark status dim">·</span><div><div>On machines without Tokenhog</div>
      <div class="cdetail">Add the Tokenhog plugin on claude.ai too (Plugins › Add marketplace), and Claude Code there offers to install it.</div>
      <div class="cmd"><code>Igor-G/tokenhog</code><button class="btn" data-copy="Igor-G/tokenhog">Copy</button></div></div></div>`;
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
function viaTag(m) {
  const v = state.relay && state.relay.machines && state.relay.machines[m.name];
  if (!v || m.this) return "";
  return (v.relay ? " · via relay" : "") + (v.invite ? " · joined by itself" : "");
}

function renderMachines(s) {
  const d = state.doctor;
  const isHub = !!s.hub_port;
  const R = state.relay;
  const member = !!(R && (R.sends || R.found));
  let h = member ? renderSends(s) : "";
  if (!member) h += renderRelay(s);
  h += `<h3>On this network</h3><div class="list"><div class="toggle"><div class="txt">Accept other machines<small>${!isHub ? "Off: only this Mac is tracked" : d && d.hub_bind === "127.0.0.1" ? `Port ${s.hub_port}, this Mac only until a machine pairs (a join code opens it)` : `Listening on port ${s.hub_port}`}</small></div>
    <button class="switch" role="switch" aria-checked="${isHub}" data-hub aria-label="Accept other machines"></button></div></div>`;
  h += `<h3>Machines</h3><div class="list">` + s.machines.map((m) => `<div class="item"><span class="dot ${m.this || (s.now - (m.last_seen || 0)) < 900 ? "busy" : ""}"></span>
      <span class="title">${esc(m.name)}${m.this ? " (this one)" : ""}</span><span class="right" style="grid-row:span 2"></span>
      <span class="meta">${esc(OS[m.os] || m.os || "")}${m.this ? "" : " · last report " + (m.last_seen ? ago(s.now - m.last_seen) : "never")}${viaTag(m)}</span></div>`).join("") + `</div>`;
  if (d && d.tunnels.length) {
    h += `<h3>SSH tunnels</h3><div class="list">` + d.tunnels.map((t) => `<div class="item"><span class="dot ${t.state === "up" ? "busy" : t.state === "connecting" ? "active" : ""}"></span>
      <span class="title">${esc(t.ssh)}</span><span class="right" style="grid-row:span 2"><button class="btn" data-untunnel="${esc(t.ssh)}">Remove</button></span>
      <span class="meta">${esc(t.state)}${t.error ? " · " + esc(t.error) : ""}</span></div>`).join("") + `</div>`;
  }
  h += renderPair(s, d);
  h += renderJoin(s);
  h += `<h3>Connection check <span class="aside"><button class="link" data-redoctor>Run again</button></span></h3>`;
  h += d ? renderChecks(d) : `<div class="list"><div class="empty">Checking…</div></div>`;
  return h;
}

function render() {
  const s = state.snap;
  if (!s) return;
  // Settings and its pages take the whole popover: no meters, warning or tabs behind them
  const PAGES = { settings: "Settings", machines: "Machines", advanced: "Advanced" };
  const page = PAGES[state.tab];
  $("#shell").classList.toggle("sub", !!page);
  $("#page-title").textContent = page || "";
  if (!page) { renderBanner(s); renderMeters(s); }
  const n = state.recs ? state.recs.recs.filter((r) => r.changes.length && !r.applied).length : 0;
  $("#fix-count").textContent = n ? String(n) : "";
  const panel = $("#panel");
  const ae = document.activeElement;
  if (ae && panel.contains(ae) && (ae.tagName === "INPUT" || ae.tagName === "SELECT")) { updated(); return; }
  const top = panel.scrollTop;
  // the 5 s refresh rebuilds the panel: keep whatever the user expanded
  const opened = new Set([...panel.querySelectorAll("details[open][data-k]")].map((d) => d.dataset.k));
  panel.innerHTML = { now: renderNow, limit: renderLimit, fixes: renderFixes, machines: renderMachines, settings: renderSettingsHome, advanced: renderSettings }[state.tab](s);
  panel.querySelectorAll("details[data-k]").forEach((d) => { if (opened.has(d.dataset.k)) d.open = true; });
  panel.scrollTop = top;
  document.querySelectorAll(".tabs button").forEach((b) => b.classList.toggle("on", b.dataset.tab === state.tab));
  updated();
}

function updated() {
  const el = $("#updated");
  if (!state.snap || !el) return;
  const age = state.snap.meter_age_s;
  el.textContent = "Updated " + ago((Date.now() - state.at) / 1000) + (age != null && age > 120 ? " · limits read " + ago(age) : "");
}

// ---- data -------------------------------------------------------------------------
async function load(fresh = false) {
  try {
    state.snap = await invoke("snapshot");
    state.at = Date.now();
    render();
  } catch (e) {
    $("#panel").innerHTML = `<div class="empty">Couldn't read the database: ${esc(e)}</div>`;
  }
  if (state.tab === "machines" && (fresh || Date.now() - state.doctorAt > 15000)) loadDoctor();
  if (state.tab === "machines" || state.tab === "settings") loadRelay();
  const P = state.pair;
  if ((P.code || P.short) && !P.joined && state.snap) {
    const added = state.snap.machines.find((m) => !m.this && !P.known.includes(m.name));
    if (added) { P.joined = added.name; toast(added.name + " paired"); render(); }
  }
  try {
    state.recs = await invoke("recs", { fresh });
    render();
  } catch (e) {
    state.recs = { days: 7, total_usd: 0, recs: [], applied: [], usd_per_pt: null };
  }
}

async function loadRelay() {
  try {
    state.relay = await invoke("relay_status");
    // a machine that just joined by itself: say so
    const j = (state.relay.joins || []).find((x) => x.outcome === "joined");
    if (j && state.lastJoin != null && j.at > state.lastJoin) toast(`${j.name} joined by itself`);
    if (j) state.lastJoin = Math.max(state.lastJoin || 0, j.at); else if (state.lastJoin == null) state.lastJoin = 0;
    render();
  } catch (e) { /* the page shows "Checking…" */ }
}

async function loadDoctor() {
  state.doctorAt = Date.now();
  try { state.doctor = await invoke("doctor"); render(); } catch (e) { toast(String(e)); }
}

async function act(fn) {
  if (state.busy) return;
  state.busy = true;
  document.querySelectorAll("#panel button").forEach((b) => (b.disabled = true));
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
function goFix(id) {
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
document.addEventListener("click", async (e) => {
  const t = e.target.closest("button, .use, [data-goperiod], [data-tab]");
  if (!t) return;
  if (t.classList.contains("use") && e.target.closest(".detail")) return; // reading or selecting, not collapsing
  const d = t.dataset;
  if (d.tab) { state.tab = d.tab; state.confirm = null; $("#panel").scrollTop = 0; render(); return; }
  if (d.sub) { state.tab = d.sub; $("#panel").scrollTop = 0; if (d.sub === "machines") { render(); loadDoctor(); loadRelay(); } else loadPrefs(); return; }
  if ("alertfold" in d) { state.alertOpen = !state.alertOpen; render(); return; }
  if ("alertclose" in d) { store.set("alert.closed", state.snap && state.snap.alert ? state.snap.alert.id : null); state.alertOpen = false; render(); return; }
  if ("quit" in d) { invoke("quit"); return; }
  if ("refresh" in d) { await load(true); toast("Up to date"); return; }
  if (d.pmode) { state.pair.mode = d.pmode; state.pair.error = null; render(); return; }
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
  if ("invitenew" in d) {
    if (state.relayConfirm !== "invitenew") { state.relayConfirm = "invitenew"; render(); return; }
    state.relayConfirm = null;
    return act(async () => { state.relay = await invoke("invite_new"); toast("New invite in Downloads: upload it on claude.ai, replacing the old one."); });
  }
  if ("leave" in d) {
    if (state.relayConfirm !== "leave") { state.relayConfirm = "leave"; render(); return; }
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
      toast(on ? (r.restarted ? "Other machines can now pair with this Mac." : "Saved. Start the agent: tokenhog agent install") : "This Mac no longer accepts other machines.");
      setTimeout(loadDoctor, 1500);
    });
  }
  if ("expose" in d) {
    const tool = d.expose === "__own" ? (state.pair.ownUrl || "").trim() : d.expose;
    if (d.expose === "__own" && !/^https?:\/\//.test(tool)) { toast("Enter an address starting with https://"); return; }
    return act(async () => {
      await invoke("expose_set", { tool: tool || null });
      toast(tool ? "Opening the tunnel…" : "Public tunnel closed.");
      state.doctor = null; render();
      for (const wait of [2500, 4000, 6000]) { await new Promise((r) => setTimeout(r, wait)); await loadDoctor(); if (!state.doctor || !state.doctor.expose_status || state.doctor.expose_status.state !== "starting") break; }
    });
  }
  if ("paircode" in d) {
    const P = state.pair;
    const pub = d.paircode === "public" && state.doctor && state.doctor.expose_status ? state.doctor.expose_status.url : null;
    const host = pub || (P.custom ? P.customHost : P.host);
    if (!host) { toast("Pick an address"); return; }
    try {
      P.code = { ...(await invoke("pair_code", { name: P.name, host })), public: !!pub };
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
  if ("pairssh" in d) {
    const P = state.pair;
    if (!P.target.trim()) { toast("Enter user@host"); return; }
    P.busy = true; P.log = []; P.result = null; P.error = null; render();
    try { P.result = await invoke("pair_ssh", { target: P.target, name: P.name }); }
    catch (e) { P.error = String(e); }
    P.busy = false;
    await load(true);
    return;
  }
  if (d.untunnel) {
    return act(async () => { await invoke("tunnel_remove", { ssh: d.untunnel }); toast("Tunnel removed"); setTimeout(loadDoctor, 1500); });
  }
  if (d.win) { state.window = d.win; render(); return; }
  if (d.gofix) { goFix(d.gofix); return; }
  if (d.setup) {
    const step = d.setup;
    return act(async () => {
      await invoke("setup_step", { step });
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
  if (d.confirm) { state.confirm = d.confirm; render(); return; }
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
  if (t.classList.contains("use")) {
    const sid = d.sid;
    state.open.has(sid) ? state.open.delete(sid) : state.open.add(sid);
    t.classList.toggle("open");
    return;
  }
});

document.addEventListener("input", (e) => {
  const P = state.pair, id = e.target.id;
  if (id === "pair-name") P.name = e.target.value;
  if (id === "pair-target") P.target = e.target.value;
  if (id === "pair-custom") P.customHost = e.target.value;
  if (id === "join-code") P.joinCode = e.target.value;
  if (id === "pub-url") P.ownUrl = e.target.value;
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
T.event.listen("pair-log", (e) => { state.pair.log.push(e.payload); if (document.activeElement) document.activeElement.blur(); render(); });

$("#back").addEventListener("click", () => {
  state.tab = state.tab === "settings" ? state.back || "now" : "settings";
  $("#panel").scrollTop = 0; render();
});
$("#settings").addEventListener("click", () => {
  if (state.tab === "settings") { state.tab = state.back || "now"; render(); return; }
  state.back = state.tab; state.tab = "settings"; $("#panel").scrollTop = 0; loadPrefs(); loadRelay();
});
document.addEventListener("keydown", (e) => {
  if (e.key === "Escape") invoke("hide");
  else if ((e.key === "Enter" || e.key === " ") && e.target.matches("div[role=button]")) { e.preventDefault(); e.target.click(); }
});

let timer = null;
function poll(on) {
  clearInterval(timer);
  timer = on ? setInterval(() => load(false), 5000) : null;
}
T.event.listen("popover", (e) => { if (e.payload) load(false); poll(e.payload); });
setInterval(updated, 1000);
load(false);
