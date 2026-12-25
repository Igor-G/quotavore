//! Quotavore menu bar app: a tray icon showing the plan meter, and a popover with
//! live sessions, who used the limit, and recommendations you can apply/undo.
//!
//! It reads the same local database the agent writes (WAL: concurrent readers are
//! fine) and changes settings only through `quotavore_core::actions`, so every
//! change is backed up, journaled and undoable exactly like `quotavore apply`.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod gauge;
mod notify;

use serde_json::{json, Value};
use std::fs::{File, OpenOptions};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager, Rect, WebviewUrl, WebviewWindow, WebviewWindowBuilder, WindowEvent};

use quotavore_core::doctor::agent_running;
use quotavore_core::{actions, calib, config, connect, dash, db, doctor, net, paths, wire};

const W: f64 = 380.0;
const H: f64 = 620.0;

#[derive(Default)]
struct State {
    recs: Mutex<Option<(Instant, Value)>>,
    /// the last snapshot and when it was taken (ms): a popover that opens shows it at once, and
    /// one asked for again within a second is this one
    last: Mutex<Option<(i64, Value)>>,
    /// the popover is on screen
    showing: std::sync::atomic::AtomicBool,
    /// held while a snapshot is worked out, so two asking together share one
    taking: Mutex<()>,
    hidden_at: Mutex<Option<Instant>>,
    /// bumped on every show and hide: a pending close of the hidden popover checks it's still current
    shown: std::sync::atomic::AtomicU64,
    /// where to open the popover once a fresh one has loaded
    open_at: Mutex<Option<Option<Rect>>>,
    /// a pairing code is on show until then: the page holding it isn't closed
    code_until: Mutex<Option<Instant>>,
}

impl State {
    fn code_shown(&self) {
        *self.code_until.lock().unwrap() = Some(Instant::now() + Duration::from_secs(15 * 60));
    }
}

/// How long a hidden popover is kept before it's closed, which frees its web view (most of the
/// app's memory). Opening it again within this is instant; after, it loads afresh, from the moment
/// the pointer reaches the icon.
const KEEP_HIDDEN: Duration = Duration::from_secs(600);
/// The same for one loaded because the pointer came by, and never opened.
const KEEP_UNOPENED: Duration = Duration::from_secs(60);

fn err(e: impl std::fmt::Display) -> String {
    format!("{e:#}")
}

#[tauri::command]
async fn snapshot(fresh: bool, state: tauri::State<'_, State>) -> Result<Value, String> {
    take_snapshot(&state, fresh)
}

/// `fresh`: something was just changed, so not even one from a moment ago will do.
fn take_snapshot(state: &State, fresh: bool) -> Result<Value, String> {
    let _taking = state.taking.lock().unwrap_or_else(|e| e.into_inner());
    let now = chrono::Utc::now();
    if let Some((_, v)) = state.last.lock().unwrap_or_else(|e| e.into_inner()).as_ref().filter(|(at, _)| !fresh && (0..1000).contains(&(now.timestamp_millis() - at))) {
        return Ok(v.clone());
    }
    let conn = db::open(&paths::db_path()).map_err(err)?;
    let s = dash::snapshot(&conn, now.timestamp(), &config::machine_name()).map_err(err)?;
    let mut v = serde_json::to_value(s).map_err(err)?;
    v["agent_running"] = json!(agent_running());
    v["statusline_installed"] = json!(statusline_installed());
    v["alerts_on"] = json!(alerts_on());
    v["claude_code"] = json!(paths::claude_dir().exists());
    *state.last.lock().unwrap_or_else(|e| e.into_inner()) = Some((chrono::Utc::now().timestamp_millis(), v.clone()));
    Ok(v)
}

/// What the popover showed last, with its time, and whether it's on screen: {at, snap, recs, showing}. Never waits for anything, so
/// one that opens has something to show while the current numbers are worked out.
#[tauri::command]
fn last(state: tauri::State<'_, State>) -> Value {
    let snap = state.last.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let recs = state.recs.lock().unwrap().as_ref().map(|(_, v)| v.clone());
    json!({ "at": snap.as_ref().map(|(at, _)| at), "snap": snap.map(|(_, v)| v), "recs": recs,
            "showing": state.showing.load(std::sync::atomic::Ordering::SeqCst) })
}

/// "Who used it" for a window that already reset.
#[tauri::command]
async fn window_usage(name: String, end: i64) -> Result<Value, String> {
    let conn = db::open(&paths::db_path()).map_err(err)?;
    let w = dash::window_usage(&conn, &name, end, chrono::Utc::now().timestamp()).map_err(err)?;
    serde_json::to_value(w).map_err(err)
}

fn statusline_installed() -> bool {
    config::read_json(&paths::claude_settings())
        .ok()
        .and_then(|s| s.get("statusLine")?.get("command")?.as_str().map(|c| c.contains("quotavore") && c.contains("statusline")))
        .unwrap_or(false)
}

/// Recommendations take about a second, so they're cached for 5 minutes unless `fresh`.
#[tauri::command]
async fn recs(fresh: bool, state: tauri::State<'_, State>) -> Result<Value, String> {
    if !fresh {
        if let Some((t, v)) = state.recs.lock().unwrap().as_ref() {
            if t.elapsed() < Duration::from_secs(300) {
                return Ok(v.clone());
            }
        }
    }
    let conn = db::open(&paths::db_path()).map_err(err)?;
    let v = serde_json::to_value(dash::recs(&conn, 7).map_err(err)?).map_err(err)?;
    *state.recs.lock().unwrap() = Some((Instant::now(), v.clone()));
    Ok(v)
}

#[tauri::command]
async fn apply(id: String, state: tauri::State<'_, State>) -> Result<Value, String> {
    let f = actions::find(&id, 7).map_err(err)?;
    if f.id != id {
        return Err("the list changed; refresh and try again".into());
    }
    let mut log = Vec::new();
    let res = actions::record(&f, false, false, &mut log).map_err(err)?;
    *state.recs.lock().unwrap() = None;
    Ok(json!({ "action": res.map(|a| a.id), "log": log }))
}

/// Measure an advice recommendation while the user changes the habit.
#[tauri::command]
async fn track(id: String, state: tauri::State<'_, State>) -> Result<Value, String> {
    let f = actions::find(&id, 7).map_err(err)?;
    let a = actions::track(&f).map_err(err)?;
    *state.recs.lock().unwrap() = None;
    Ok(json!({ "action": a.id }))
}

/// Every setting with its value, default and range (the settings view is built from it).
#[tauri::command]
async fn prefs() -> Result<Value, String> {
    serde_json::to_value(quotavore_core::prefs::views()).map_err(err)
}

/// Change one setting (value null: back to the default).
#[tauri::command]
async fn set_pref(key: String, value: Value, state: tauri::State<'_, State>) -> Result<Value, String> {
    use quotavore_core::prefs;
    let v = match value {
        Value::Null => None,
        Value::String(s) => Some(prefs::parse(&key, &s).map_err(err)?),
        other => Some(prefs::parse(&key, &other.to_string()).map_err(err)?),
    };
    prefs::set(&key, v).map_err(err)?;
    *state.recs.lock().unwrap() = None;
    serde_json::to_value(prefs::views()).map_err(err)
}

/// Write a trimmed copy of an idle session and open it in a new Terminal window in the
/// session's folder. The session itself is never changed.
#[tauri::command]
async fn fork_session(sid: String) -> Result<Value, String> {
    use quotavore_core::trim;
    let conn = db::open_ro(&paths::db_path()).map_err(err)?;
    let now = chrono::Utc::now().timestamp();
    if let Some(h) = trim::fork_hold(&conn, &sid, now) {
        return Err(h.to_string());
    }
    let f = trim::fork_session(&conn, &sid, now, &quotavore_core::prefs::Prefs::load()).map_err(err)?;
    let cwd: Option<String> = conn
        .query_row("SELECT cwd FROM live WHERE session_id = ?1 AND cwd IS NOT NULL ORDER BY updated_at DESC LIMIT 1", [&sid], |r| r.get(0))
        .or_else(|_| conn.query_row("SELECT project FROM requests WHERE session_id = ?1 AND project IS NOT NULL LIMIT 1", [&sid], |r| r.get(0)))
        .ok();
    let resume = format!("claude --resume {}", f.id);
    let command = match &cwd {
        Some(d) => format!("cd {} && {resume}", shell_quote(d)),
        None => resume.clone(),
    };
    Ok(json!({ "title": f.title, "dropped": f.dropped, "tokens": f.tokens, "command": command, "opened": open_terminal(&command) }))
}

/// Run a command in a new Terminal window (macOS); false where that isn't possible.
fn open_terminal(command: &str) -> bool {
    if !cfg!(target_os = "macos") || !std::path::Path::new("/System/Applications/Utilities/Terminal.app").exists() {
        return false;
    }
    let dir = paths::quotavore_home().join("open");
    let _ = std::fs::create_dir_all(&dir);
    // last week's scripts are of no use to anyone
    if let Ok(rd) = std::fs::read_dir(&dir) {
        for e in rd.flatten() {
            if e.metadata().and_then(|m| m.modified()).is_ok_and(|t| t.elapsed().is_ok_and(|a| a > Duration::from_secs(7 * 86_400))) {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
    let file = dir.join(format!("resume-{}.command", chrono::Utc::now().timestamp_millis()));
    // the user's own shell, as a login shell, so `claude` is on PATH as in any terminal
    let script = format!("#!/bin/sh\nexec \"${{SHELL:-/bin/zsh}}\" -lic {}\n", shell_quote(&format!("{command}; exec \"${{SHELL:-/bin/zsh}}\" -l")));
    if std::fs::write(&file, script).is_err() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o700));
    }
    std::process::Command::new("open").args(["-a", "Terminal"]).arg(&file).status().is_ok_and(|s| s.success())
}

fn shell_quote(x: &str) -> String {
    format!("'{}'", x.replace('\'', "'\\''"))
}

/// Hide a recommendation (or show it again).
#[tauri::command]
async fn hide_rec(id: String, hidden: bool, state: tauri::State<'_, State>) -> Result<(), String> {
    quotavore_core::prefs::toggle_in_list("advise.hidden", &id, hidden).map_err(err)?;
    *state.recs.lock().unwrap() = None;
    Ok(())
}

/// The user used Anthropic's free limit reset: stop showing it.
#[tauri::command]
async fn offer_used(id: String, used: Option<bool>) -> Result<bool, String> {
    let conn = db::open(&paths::db_path()).map_err(err)?;
    quotavore_core::offers::set_used(&conn, &id, used.unwrap_or(true).then(|| chrono::Utc::now().timestamp())).map_err(err)
}

/// Claude's own usage page, where a free limit reset is used.
#[tauri::command]
async fn open_usage() -> Result<(), String> {
    open_thing("https://claude.ai/settings/usage");
    Ok(())
}

#[tauri::command]
async fn undo(action: String, force: bool, state: tauri::State<'_, State>) -> Result<Value, String> {
    let mut log = Vec::new();
    let (_, all) = actions::undo(Some(&action), force, &mut log).map_err(err)?;
    *state.recs.lock().unwrap() = None;
    Ok(json!({ "complete": all, "log": log }))
}

/// Limit warnings (notifications and the status line), on unless turned off.
fn alerts_on() -> bool {
    quotavore_core::guard::alerts_on()
}

// ---- storage ----------------------------------------------------------------------------

/// What Claude Code keeps on this machine and which of it is left over (nothing is moved). It
/// becomes the summary too, so the main screen's disk notice follows a clean at once.
#[tauri::command]
async fn storage() -> Result<Value, String> {
    let conn = db::open_ro(&paths::db_path()).ok();
    let r = quotavore_core::storage::scan(conn.as_ref(), None, chrono::Utc::now().timestamp());
    quotavore_core::storage::save_summary(&r);
    serde_json::to_value(r).map_err(err)
}

/// Move the chosen kinds to the trash (scanned again first: never from the list on screen).
#[tauri::command]
async fn storage_clean(kinds: Vec<String>) -> Result<Value, String> {
    use quotavore_core::storage::{self, Kind};
    let k: Vec<Kind> = kinds.iter().filter_map(|k| Kind::parse(k)).collect();
    if k.is_empty() {
        return Err("nothing picked".into());
    }
    let conn = db::open_ro(&paths::db_path()).ok();
    serde_json::to_value(storage::clean(conn.as_ref(), &k, None, chrono::Utc::now().timestamp()).map_err(err)?).map_err(err)
}

/// Move whole sessions that have ended to the trash (each looked up again: never a running one).
#[tauri::command]
async fn storage_clean_sessions(ids: Vec<String>) -> Result<Value, String> {
    let conn = db::open_ro(&paths::db_path()).ok();
    serde_json::to_value(quotavore_core::storage::clean_sessions(conn.as_ref(), &ids, chrono::Utc::now().timestamp()).map_err(err)?).map_err(err)
}

#[tauri::command]
async fn storage_undo(id: String) -> Result<Value, String> {
    serde_json::to_value(quotavore_core::storage::undo(Some(&id)).map_err(err)?).map_err(err)
}

#[tauri::command]
async fn storage_empty() -> Result<u64, String> {
    Ok(quotavore_core::storage::empty(None, chrono::Utc::now().timestamp()))
}

#[tauri::command]
async fn set_alerts(on: bool) -> Result<bool, String> {
    let mut cfg = config::load();
    cfg["limit_alerts"] = json!(on);
    config::save(&cfg).map_err(err)?;
    #[cfg(target_os = "macos")]
    if on {
        std::thread::spawn(|| notify::authorize(Duration::from_secs(300)));
    }
    Ok(alerts_on())
}

#[tauri::command]
async fn set_auto(on: bool) -> Result<bool, String> {
    actions::set_auto(on).map_err(err)?;
    Ok(actions::auto_enabled())
}

// ---- machines ---------------------------------------------------------------------------

/// One-click setup from the banners: runs the installed `quotavore` command line, so the
/// status line and the login service point at it (not at the app).
#[tauri::command]
async fn setup_step(step: String) -> Result<String, String> {
    let args: &[&str] = match step.as_str() {
        "agent" => &["agent", "install"],
        "statusline" => &["setup"],
        _ => return Err(format!("unknown step: {step}")),
    };
    let cli = quotavore_core::paths::cli().ok_or_else(|| {
        "The quotavore command line isn't installed. Install it with: \
         curl -fsSL https://github.com/Igor-G/quotavore/releases/latest/download/install.sh | sh"
            .to_string()
    })?;
    let out = std::process::Command::new(&cli).args(args).output().map_err(err)?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_owned())
    }
}

/// Install the newest release with `quotavore update`. It runs on its own: the installer closes this
/// app, puts the new one in place and opens it, then the agent restarts.
#[tauri::command]
async fn update_now() -> Result<(), String> {
    let cli = quotavore_core::paths::cli().ok_or("The quotavore command line isn't installed.")?;
    let log = std::fs::File::create(quotavore_core::paths::quotavore_home().join("update.log")).map_err(err)?;
    let mut c = std::process::Command::new(&cli);
    c.args(["update", "--yes"]).stdin(std::process::Stdio::null()).stdout(log.try_clone().map_err(err)?).stderr(log);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        c.process_group(0); // not closed with this app when the installer replaces it
    }
    c.spawn().map_err(err)?;
    Ok(())
}

/// Ask GitHub for the latest release now (Settings › Updates › Check now): the same one GET as
/// the daily check. A paired machine learns it from its main machine instead.
#[tauri::command]
async fn check_updates() -> Result<String, String> {
    if quotavore_core::config::load().get("hub").is_some() {
        return Err("This Mac learns about new versions from your main machine.".into());
    }
    blocking(|| quotavore_core::update::check_now(chrono::Utc::now().timestamp())).await
}

#[tauri::command]
async fn doctor() -> Result<Value, String> {
    serde_json::to_value(doctor::run()).map_err(err)
}

/// Accept other machines (all interfaces) or stop. Restarts the agent.
#[tauri::command]
async fn hub_set(on: bool) -> Result<Value, String> {
    let cfg = config::load();
    let restarted = if on {
        net::enable_hub(net::hub_port(&cfg).unwrap_or(wire::DEFAULT_PORT), "0.0.0.0").map_err(err)?
    } else {
        net::disable_hub().map_err(err)?
    };
    Ok(json!({ "restarted": restarted }))
}

/// One-time join line for a machine that can reach `host` (an address from the doctor).
#[tauri::command]
async fn pair_code(state: tauri::State<'_, State>, name: String, host: String) -> Result<Value, String> {
    let cfg = config::load();
    let port = net::hub_port(&cfg).ok_or("turn on \"Accept other machines\" first")?;
    let conn = db::open(&paths::db_path()).map_err(err)?;
    let name = name.trim();
    let line = net::create_pairing(&conn, (!name.is_empty()).then_some(name), &net::host_port(host.trim(), port), 15).map_err(err)?;
    state.code_shown();
    Ok(json!({ "command": format!("quotavore join '{line}' --install-agent"), "since": chrono::Utc::now().timestamp() - 5 }))
}

/// A short code (K7QM-4TZP) for a machine on this network. Turns on "Accept other machines"
/// first if it's off: clicking "Create code" is asking for exactly that.
#[tauri::command]
async fn pair_short(state: tauri::State<'_, State>, name: String) -> Result<Value, String> {
    let mut restarted = None;
    if net::hub_port(&config::load()).is_none() {
        restarted = Some(net::enable_hub(wire::DEFAULT_PORT, "0.0.0.0").map_err(err)?);
    }
    let conn = db::open(&paths::db_path()).map_err(err)?;
    let name = name.trim();
    let code = quotavore_core::code::create(&conn, (!name.is_empty()).then_some(name), 15).map_err(err)?;
    state.code_shown();
    Ok(json!({ "code": code, "since": chrono::Utc::now().timestamp() - 5, "enabled": restarted }))
}

/// Join another machine's Quotavore with the code it shows, then start sending usage there.
#[tauri::command]
async fn join_code(code: String) -> Result<Value, String> {
    tauri::async_runtime::spawn_blocking(move || -> anyhow::Result<Value> {
        let j = quotavore_core::code::join(&code, None, None, None)?;
        if quotavore_core::service::installed() {
            quotavore_core::service::restart()?;
        } else {
            quotavore_core::service::install()?;
        }
        Ok(json!({ "hub": j.hub, "machine": j.machine }))
    })
    .await
    .map_err(err)?
    .map_err(|e| format!("{e:#}"))
}

// ---- the relay and the invite (Settings › Machines) --------------------------------------------

/// Run something that may wait on the network off the UI thread.
async fn blocking<T: Send + 'static>(f: impl FnOnce() -> anyhow::Result<T> + Send + 'static) -> Result<T, String> {
    tauri::async_runtime::spawn_blocking(f).await.map_err(err)?.map_err(|e| format!("{e:#}"))
}

/// Everything the Machines page shows about the relay, the invite and where this Mac sends.
#[tauri::command]
async fn relay_status() -> Result<Value, String> {
    blocking(|| Ok(connect::status())).await
}

/// Turn the relay on (which also makes the invite) or off. Returns the new status.
#[tauri::command]
async fn relay_set(on: bool) -> Result<Value, String> {
    blocking(move || {
        if on {
            connect::enable(None)?;
        } else {
            connect::disable()?;
        }
        Ok(connect::status())
    }).await
}

/// A new invite (the old one stops working); its file is written to Downloads.
#[tauri::command]
async fn invite_new() -> Result<Value, String> {
    blocking(|| {
        let mut cfg = config::load();
        let owner = quotavore_core::relay::Owner::from_config(&cfg).ok_or_else(|| anyhow::anyhow!("turn the relay on first"))?;
        connect::make_invite(&mut cfg, &owner, true)?;
        if let Some(inv) = connect::invite(&cfg) {
            connect::write_zip(&inv, None)?;
        }
        connect::restart_agent()?;
        Ok(connect::status())
    }).await
}

/// Show the invite's file (writing it again if it's gone), selected in Finder.
#[tauri::command]
async fn invite_file() -> Result<Value, String> {
    blocking(|| {
        let inv = connect::invite(&config::load()).ok_or_else(|| anyhow::anyhow!("no invite: turn the relay on first"))?;
        let p = connect::default_zip();
        if !p.is_file() {
            connect::write_zip(&inv, Some(p.clone()))?;
        }
        reveal(&p);
        Ok(connect::status())
    }).await
}

/// claude.ai, where the invite is uploaded (Skills).
#[tauri::command]
async fn open_claude_ai() -> Result<(), String> {
    open_thing("https://claude.ai/plugins");
    Ok(())
}

/// The website's step-by-step guide to the invite, with a picture of claude.ai's Plugins page.
#[tauri::command]
async fn open_invite_guide() -> Result<(), String> {
    open_thing("https://quotavore.com/guides/track-claude-code-usage-across-machines/#invite");
    Ok(())
}

/// Ask a paired machine (`name`), or every machine behind (`None`), to install the newest release.
/// Returns {latest, asked: [names], not: [[name, why]]}. This Mac's own update is `update_now`.
#[tauri::command]
async fn update_machines(name: Option<String>) -> Result<Value, String> {
    blocking(move || {
        let conn = db::open(&paths::db_path())?;
        let (latest, out) = connect::ask_update(&conn, name.as_deref(), chrono::Utc::now().timestamp())?;
        let asked: Vec<&String> = out.iter().filter(|(_, r)| r.is_ok()).map(|(n, _)| n).collect();
        let not: Vec<(&String, &String)> = out.iter().filter_map(|(n, r)| r.as_ref().err().map(|e| (n, e))).collect();
        Ok(json!({ "latest": latest, "asked": asked, "not": not }))
    }).await
}

/// Rename a paired machine here, its usage so far included. Returns the new name.
#[tauri::command]
async fn rename_machine(name: String, new_name: String) -> Result<String, String> {
    blocking(move || {
        let mut conn = db::open(&paths::db_path())?;
        connect::rename_machine(&mut conn, &name, &new_name)
    }).await
}

/// This Mac stops sending to its main machine and won't join by itself again.
#[tauri::command]
async fn leave_hub() -> Result<Value, String> {
    blocking(|| {
        connect::leave()?;
        connect::restart_agent()?;
        Ok(connect::status())
    }).await
}

/// After leaving: let this Mac join by itself again (with the invite on the account).
#[tauri::command]
async fn auto_join_again() -> Result<Value, String> {
    blocking(|| {
        connect::allow_auto_join()?;
        connect::restart_agent()?;
        Ok(connect::status())
    }).await
}

fn reveal(p: &std::path::Path) {
    #[cfg(target_os = "macos")]
    let _ = std::process::Command::new("open").arg("-R").arg(p).status();
    #[cfg(target_os = "windows")]
    let _ = std::process::Command::new("explorer").arg(format!("/select,{}", p.display())).status();
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    if let Some(d) = p.parent() {
        open_thing(&d.display().to_string());
    }
}

fn open_thing(what: &str) {
    #[cfg(target_os = "macos")]
    let _ = std::process::Command::new("open").arg(what).status();
    #[cfg(target_os = "windows")]
    let _ = std::process::Command::new("explorer").arg(what).status();
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let _ = std::process::Command::new("xdg-open").arg(what).status();
}

#[tauri::command]
fn hide(app: AppHandle) {
    hide_popover(&app);
}

/// Hide the popover, and close it for good if it's still hidden a little later.
fn hide_popover(app: &AppHandle) {
    use std::sync::atomic::Ordering;
    let Some(win) = app.get_webview_window("main") else { return };
    let _ = win.hide();
    let state = app.state::<State>();
    *state.hidden_at.lock().unwrap() = Some(Instant::now());
    state.showing.store(false, Ordering::SeqCst);
    let _ = app.emit("popover", false);
    close_later(app, KEEP_HIDDEN);
}

/// Close the hidden popover after `keep`, unless it's opened or hidden again before.
fn close_later(app: &AppHandle, keep: Duration) {
    use std::sync::atomic::Ordering;
    let ticket = app.state::<State>().shown.fetch_add(1, Ordering::SeqCst) + 1;
    let app = app.clone();
    std::thread::spawn(move || {
        std::thread::sleep(keep);
        // a pairing code is typed on another machine while this is out of sight
        let left = app.state::<State>().code_until.lock().unwrap().and_then(|t| t.checked_duration_since(Instant::now()));
        if let Some(left) = left {
            std::thread::sleep(left);
        }
        if app.state::<State>().shown.load(Ordering::SeqCst) == ticket {
            if let Some(w) = app.get_webview_window("main") {
                if !w.is_visible().unwrap_or(false) {
                    let _ = w.destroy();
                }
            }
        }
    });
}

#[tauri::command]
fn quit(app: AppHandle) {
    app.exit(0);
}

// ---- tray -----------------------------------------------------------------------------

/// "12% · 57%": 5-hour window, then week. "–" until the status line has reported. A plan
/// without a 5-hour limit (Ultra) shows the week alone. Returns the title, the share the icon
/// shows eaten (the 5-hour window, else the week), and the tooltip.
fn tray_text(conn: &quotavore_core::rusqlite::Connection) -> (String, Option<f64>, String) {
    let now = chrono::Utc::now().timestamp();
    let ws = calib::windows(conn, now);
    let get = |n: &str| ws.iter().find(|w| w.name == n);
    let fmt = |w: Option<&calib::Window>| w.map_or("–".to_owned(), |w| format!("{:.0}%", w.pct));
    let at = |w: Option<&calib::Window>| {
        w.and_then(|w| chrono::DateTime::from_timestamp(w.resets_at, 0))
            .map(|t| t.with_timezone(&chrono::Local).format(" (resets %a %H:%M)").to_string())
            .unwrap_or_default()
    };
    let (five, week) = (get("5h"), get("week"));
    if five.is_none() && week.is_some() && quotavore_core::limits::no_five(conn) {
        let tip = format!("Quotavore: week {}{}; no 5-hour limit on your plan", fmt(week), at(week));
        return (fmt(week), week.map(|w| w.pct), tip);
    }
    let tip = format!("Quotavore: 5-hour window {}{}, week {}{}", fmt(five), at(five), fmt(week), at(week));
    (format!("{} · {}", fmt(five), fmt(week)), five.map(|w| w.pct), tip)
}

fn refresh_tray(app: &AppHandle, conn: &quotavore_core::rusqlite::Connection) {
    // drawing the icon and handing it to the system is most of the work: only when it changed
    static SHOWN: std::sync::Mutex<Option<(String, Option<f64>, String)>> = std::sync::Mutex::new(None);
    let Some(tray) = app.tray_by_id("main") else { return };
    let new = tray_text(conn);
    let mut shown = SHOWN.lock().unwrap_or_else(|e| e.into_inner());
    if shown.as_ref() == Some(&new) {
        return;
    }
    *shown = Some(new.clone());
    drop(shown);
    let (title, eaten, tip) = new;
    let icon = gauge::icon(eaten.unwrap_or(0.0));
    #[cfg(target_os = "macos")]
    let _ = tray.set_icon_templated(Some(icon));
    #[cfg(not(target_os = "macos"))]
    let _ = tray.set_icon(Some(icon));
    #[cfg(target_os = "macos")]
    let _ = tray.set_title(Some(&title));
    let _ = tray.set_tooltip(Some(if cfg!(target_os = "macos") { tip } else { format!("{title} · {tip}") }));
}

/// The screen the icon is on and where the popover goes there, both in points (x, y, width,
/// height). Each screen of a Mac gives its positions, and the icon's, times its own scale, so the
/// same numbers can mean a place on two screens: then it's the one with the pointer, or the one
/// where the icon is as high as a menu bar.
fn spot(screens: &[((f64, f64, f64, f64), f64)], icon: (f64, f64, f64, f64), pointer: Option<(f64, f64)>) -> Option<(f64, f64)> {
    let on = |(x, y, w, h): (f64, f64, f64, f64), p: (f64, f64)| p.0 >= x && p.0 < x + w && p.1 >= y - 1.0 && p.1 < y + h;
    let mut found: Vec<_> = screens.iter().filter_map(|&(area, scale)| {
        let i = (icon.0 / scale, icon.1 / scale, icon.2 / scale, icon.3 / scale);
        on(area, (i.0 + i.2 / 2.0, i.1 + i.3 / 2.0)).then_some((area, i))
    }).collect();
    found.sort_by_key(|(area, i)| (!pointer.is_some_and(|p| on(*area, p)), !(20.0..=50.0).contains(&i.3)));
    let ((sx, _, sw, _), i) = *found.first()?;
    let x = (i.0 + i.2 / 2.0 - W / 2.0).clamp(sx + 8.0, (sx + sw - W - 8.0).max(sx + 8.0));
    Some((x, i.1 + i.3 + 6.0))
}

#[cfg(target_os = "macos")]
fn place(win: &WebviewWindow, rect: &Rect) {
    let screens: Vec<_> = win.available_monitors().unwrap_or_default().iter().map(|m| {
        let (s, p, z) = (m.scale_factor(), m.position(), m.size());
        ((p.x as f64 / s, p.y as f64 / s, z.width as f64 / s, z.height as f64 / s), s)
    }).collect();
    let (p, z) = (rect.position.to_physical::<f64>(1.0), rect.size.to_physical::<f64>(1.0));
    // the pointer comes times the main screen's scale
    let main = win.primary_monitor().ok().flatten().map_or(1.0, |m| m.scale_factor());
    let pointer = win.cursor_position().ok().map(|c| (c.x / main, c.y / main));
    match spot(&screens, (p.x, p.y, z.width, z.height), pointer) {
        // in points: a window that was last on a screen of another scale would misread pixels
        Some((x, y)) => { let _ = win.set_position(tauri::LogicalPosition::new(x, y)); }
        None => { let _ = win.center(); }
    }
}

#[cfg(not(target_os = "macos"))]
fn place(win: &WebviewWindow, rect: &Rect) {
    let scale = win.scale_factor().unwrap_or(1.0);
    let pos = rect.position.to_physical::<f64>(scale);
    let size = rect.size.to_physical::<f64>(scale);
    let (w, h) = (W * scale, H * scale);
    let mut x = pos.x + size.width / 2.0 - w / 2.0;
    let mut y = pos.y + size.height + 6.0 * scale;
    let on = win.monitor_from_point(pos.x + size.width / 2.0, pos.y + size.height / 2.0).ok().flatten();
    if let Some(m) = on.or_else(|| win.primary_monitor().ok().flatten()) {
        let (mp, ms) = (m.position(), m.size());
        // taskbar at the bottom (Windows, some Linux): open upwards
        if pos.y > mp.y as f64 + ms.height as f64 / 2.0 {
            y = pos.y - h - 6.0 * scale;
        }
        x = x.clamp(mp.x as f64 + 8.0 * scale, mp.x as f64 + ms.width as f64 - w - 8.0 * scale);
    }
    let _ = win.set_position(tauri::PhysicalPosition::new(x, y));
}

fn toggle(app: &AppHandle, rect: Option<Rect>) {
    let win = app.get_webview_window("main");
    if win.as_ref().is_some_and(|w| w.is_visible().unwrap_or(false)) {
        hide_popover(app);
        return;
    }
    // the click that blurred (and so hid) the popover must not reopen it
    let state = app.state::<State>();
    if state.hidden_at.lock().unwrap().is_some_and(|t| t.elapsed() < Duration::from_millis(300)) {
        return;
    }
    state.shown.fetch_add(1, std::sync::atomic::Ordering::SeqCst); // a pending close no longer applies
    match win {
        Some(win) => show(app, &win, rect),
        None => {
            snapshot_ahead(app);
            // closed while hidden: load a fresh one, shown once its page is ready (build_window)
            *state.open_at.lock().unwrap() = Some(rect);
            if build_window(app).is_err() {
                state.open_at.lock().unwrap().take();
            }
        }
    }
}

/// Work the numbers out while the page loads, not after.
fn snapshot_ahead(app: &AppHandle) {
    let handle = app.clone();
    std::thread::spawn(move || take_snapshot(&handle.state::<State>(), false));
}

/// The pointer is on the icon: a click likely follows, so have the popover loaded by then.
fn get_ready(app: &AppHandle) {
    if app.get_webview_window("main").is_none() {
        snapshot_ahead(app);
        if build_window(app).is_ok() {
            close_later(app, KEEP_UNOPENED);
        }
    }
}

/// Open the popover under its icon if it isn't open (a notification was clicked, or the app was
/// opened again from Finder or Spotlight).
#[cfg(target_os = "macos")]
fn open(app: &AppHandle) {
    if app.get_webview_window("main").is_some_and(|w| w.is_visible().unwrap_or(false)) {
        return;
    }
    toggle(app, app.tray_by_id("main").and_then(|t| t.rect().ok().flatten()));
}

fn show(app: &AppHandle, win: &WebviewWindow, rect: Option<Rect>) {
    match rect {
        Some(r) => place(&win, &r),
        None => {
            let _ = win.center();
        }
    }
    let _ = win.show();
    let _ = win.set_focus();
    app.state::<State>().showing.store(true, std::sync::atomic::Ordering::SeqCst);
    let _ = app.emit("popover", true);
}

fn build_window(app: &AppHandle) -> tauri::Result<WebviewWindow> {
    let b = WebviewWindowBuilder::new(app, "main", WebviewUrl::App("index.html".into()))
        .title("Quotavore")
        .inner_size(W, H)
        .resizable(false)
        .decorations(false)
        .always_on_top(true)
        .skip_taskbar(true)
        .visible(false)
        .shadow(true);
    #[cfg(target_os = "macos")]
    let b = {
        use tauri::window::{Effect, EffectState, EffectsBuilder};
        b.transparent(true)
            .effects(EffectsBuilder::new().effect(Effect::Popover).state(EffectState::Active).radius(12.0).build())
    };
    let handle = app.clone();
    let b = b.on_page_load(move |win, payload| {
        if matches!(payload.event(), tauri::webview::PageLoadEvent::Finished) {
            if let Some(rect) = handle.state::<State>().open_at.lock().unwrap().take() {
                show(&handle, &win, rect);
            }
        }
    });
    let win = b.build()?;
    let handle = app.clone();
    win.on_window_event(move |e| {
        if let WindowEvent::Focused(false) = e {
            if handle.get_webview_window("main").is_some_and(|w| w.is_visible().unwrap_or(false)) {
                hide_popover(&handle);
            }
        }
    });
    Ok(win)
}

/// One app per user: a second launch just exits.
fn single_instance() -> Option<File> {
    std::fs::create_dir_all(paths::quotavore_home()).ok()?;
    let f = OpenOptions::new().create(true).truncate(false).write(true).open(paths::quotavore_home().join("app.lock")).ok()?;
    f.try_lock().ok()?;
    Some(f)
}

fn main() {
    if let Some(code) = notify::from_args() {
        std::process::exit(code);
    }
    let Some(_lock) = single_instance() else {
        eprintln!("quotavore-app: already running");
        return;
    };
    tauri::Builder::default()
        .manage(State::default())
        .invoke_handler(tauri::generate_handler![last, snapshot, window_usage, fork_session, set_alerts, recs, apply, track, offer_used, open_usage, prefs, set_pref, hide_rec, undo, set_auto, setup_step, update_now, check_updates, doctor, hub_set, pair_code, pair_short, join_code, relay_status, relay_set, invite_new, invite_file, open_claude_ai, open_invite_guide, leave_hub, rename_machine, update_machines, auto_join_again, storage, storage_clean, storage_clean_sessions, storage_undo, storage_empty, hide, quit])
        .setup(|app| {
            #[cfg(target_os = "macos")]
            app.set_activation_policy(tauri::ActivationPolicy::Accessory); // menu bar only, no Dock icon

            // ask for notification permission now, while the app is in front, rather than
            // when the first limit warning arrives
            #[cfg(target_os = "macos")]
            if alerts_on() {
                std::thread::spawn(|| notify::authorize(Duration::from_secs(300)));
            }
            let open = MenuItem::with_id(app, "open", "Open Quotavore", true, None::<&str>)?;
            let quit = MenuItem::with_id(app, "quit", "Quit Quotavore", true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&open, &PredefinedMenuItem::separator(app)?, &quit])?;
            TrayIconBuilder::with_id("main")
                .icon_templated(gauge::icon(0.0))
                .menu(&menu)
                .show_menu_on_left_click(false)
                .on_menu_event(|app, e| match e.id.as_ref() {
                    "open" => toggle(app, app.tray_by_id("main").and_then(|t| t.rect().ok().flatten())),
                    "quit" => app.exit(0),
                    _ => {}
                })
                .on_tray_icon_event(|tray, e| {
                    match e {
                        TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, rect, .. } => toggle(tray.app_handle(), Some(rect)),
                        TrayIconEvent::Enter { .. } => get_ready(tray.app_handle()),
                        _ => {}
                    }
                })
                .build(app)?;

            if std::env::var_os("QUOTAVORE_APP_SHOW").is_some() {
                toggle(app.handle(), None); // dev/screenshots: open the popover at launch
            }

            // keep the menu bar reading current
            let handle = app.handle().clone();
            std::thread::spawn(move || {
                // and have something to show at the first click
                let _ = take_snapshot(&handle.state::<State>(), false);
                let mut conn = None;
                loop {
                    if conn.is_none() {
                        conn = db::open(&paths::db_path()).ok();
                    }
                    if let Some(c) = &conn {
                        refresh_tray(&handle, c);
                    }
                    std::thread::sleep(Duration::from_secs(15));
                }
            });
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("quotavore-app failed to start")
        .run(|_app, e| {
            #[cfg(target_os = "macos")]
            if let tauri::RunEvent::Reopen { .. } = e {
                open(_app);
            }
            // closing the hidden popover closes the last window: the app stays in the menu bar.
            // Quit (app.exit) carries a code and still ends it.
            if let tauri::RunEvent::ExitRequested { code: None, api, .. } = e {
                api.prevent_exit();
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_popover_opens_under_the_icon_that_was_clicked() {
        // a Retina Mac, with an ordinary screen to its right and one above to the left
        let mac = ((0.0, 0.0, 1512.0, 982.0), 2.0);
        let right = ((1512.0, 0.0, 1920.0, 1080.0), 1.0);
        let above = ((-1000.0, -1440.0, 2560.0, 1440.0), 1.0);
        let all = [mac, right, above];
        let icon = |(x, y): (f64, f64), h: f64, s: f64| (x * s, y * s, 80.0 * s, h * s);
        assert_eq!(spot(&all, icon((1000.0, 0.0), 37.0, 2.0), Some((1040.0, 10.0))), Some((1040.0 - W / 2.0, 43.0)));
        // these pixels are also a place on the Mac's own screen
        for pointer in [Some((2540.0, 10.0)), None] {
            assert_eq!(spot(&all, icon((2500.0, 0.0), 24.0, 1.0), pointer), Some((2540.0 - W / 2.0, 30.0)));
        }
        assert_eq!(spot(&all, icon((500.0, -1440.0), 24.0, 1.0), None), Some((540.0 - W / 2.0, -1410.0)));
        // kept on its screen at the edge
        assert_eq!(spot(&all, icon((3340.0, 0.0), 24.0, 1.0), None), Some((3432.0 - W - 8.0, 30.0)));
        assert_eq!(spot(&[], icon((0.0, 0.0), 24.0, 1.0), None), None);
    }
}
