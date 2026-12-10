//! Knowing when Quotavore or its plugin is out of date, and on which machine.
//!
//! - **The latest release.** The main machine (or a machine on its own) asks GitHub once a day
//!   (`update.check`, on by default): one unauthenticated GET of the latest release, with nothing
//!   about the user in it. Paired machines don't ask: the main machine's replies and receipts carry
//!   the version it knows (`learn`).
//! - **The plugin's version.** The plugin's session-start hook runs `quotavore hook-notice`, which
//!   reads the plugin's own manifest and notes it here (`plugin_seen`). Each batch carries it to the
//!   main machine (`about`), which shows it per machine.
//! - **Updating** is `quotavore update` (or the app's button): the release's installer, which checks
//!   every file against the release's checksums. `update.auto` (off by default; it follows the main
//!   machine like every setting) lets each machine's agent do that by itself within a day.
//! - **Updating another machine from the main one** (from 0.10.12): the main machine notes the
//!   release it asks a machine for (`connect::ask_update`) and its replies and receipts carry it
//!   (`update`). The machine's agent installs it at once, `update.auto` or not, and its batches say
//!   why when it can't (`about`, `update_error`), so the Machines page can tell.

use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// The first release that installs an update asked for on the main machine.
pub const ASKS_FROM: &str = "0.10.12";
/// Set when the main machine has just asked for an update: the agent installs it now rather than
/// at its next hourly look.
pub static ASKED: AtomicBool = AtomicBool::new(false);
/// Set when an asked-for update couldn't install: the next batch goes soon, to say why.
pub static REPORT: AtomicBool = AtomicBool::new(false);

pub const REPO: &str = "Igor-G/quotavore";
/// How often the main machine asks GitHub.
pub const CHECK_EVERY_S: i64 = 86_400;

pub fn current() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

fn state_path() -> PathBuf {
    crate::paths::quotavore_home().join("update.json")
}

pub fn state() -> Value {
    std::fs::read_to_string(state_path()).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_else(|| json!({}))
}

fn save(v: &Value) {
    let _ = std::fs::create_dir_all(crate::paths::quotavore_home());
    let _ = crate::config::write_json_atomic(&state_path(), v);
}

/// `0.7.0`, `v0.7.0` → (0, 7, 0). Anything else (a pre-release, nonsense) → None.
pub fn parse(v: &str) -> Option<(u64, u64, u64)> {
    let mut it = v.trim().trim_start_matches('v').split('.');
    let p = (it.next()?.parse().ok()?, it.next()?.parse().ok()?, it.next()?.parse().ok()?);
    it.next().is_none().then_some(p)
}

/// Is `a` a later version than `b`? (False when either doesn't parse.)
pub fn newer(a: &str, b: &str) -> bool {
    matches!((parse(a), parse(b)), (Some(x), Some(y)) if x > y)
}

/// The newest release this machine knows of (from GitHub, or from the main machine).
pub fn latest() -> Option<String> {
    state().get("latest").and_then(Value::as_str).filter(|v| parse(v).is_some()).map(str::to_owned)
}

/// A newer release than this machine runs, if one is known.
pub fn available() -> Option<String> {
    latest().filter(|l| newer(l, current()))
}

/// Remember `v` as the latest release if it's later than what's known (from the main machine).
pub fn learn(v: Option<&Value>) {
    let Some(v) = v.and_then(Value::as_str).filter(|v| parse(v).is_some()) else { return };
    let mut s = state();
    if latest().is_none_or(|l| newer(v, &l)) {
        s["latest"] = json!(v.trim_start_matches('v'));
        save(&s);
    }
}

/// The main machine asks this machine to install `to` (`{"to", "at"}` in its reply or receipt).
/// Kept until this machine runs `to` or later; the same ask read again changes nothing.
pub fn take_ask(v: Option<&Value>) {
    let mut s = state();
    let Some(to) = note_ask(&mut s, v) else { return };
    save(&s);
    learn(Some(&json!(to)));
    if newer(&to, current()) {
        ASKED.store(true, Ordering::SeqCst);
    }
}

/// `take_ask` on the state `s`: the release asked for, when the ask is new.
fn note_ask(s: &mut Value, v: Option<&Value>) -> Option<String> {
    let v = v?;
    let to = v.get("to").and_then(Value::as_str).filter(|t| parse(t).is_some())?.trim_start_matches('v').to_owned();
    let at = v.get("at").and_then(Value::as_i64)?;
    if s.pointer("/asked/at").and_then(Value::as_i64).is_some_and(|t| t >= at) {
        return None;
    }
    s["asked"] = json!({ "to": to, "at": at });
    Some(to)
}

/// An update the main machine asked for that isn't installed yet: (release, when asked).
pub fn asked() -> Option<(String, i64)> {
    pending_ask(&state(), current())
}

fn pending_ask(s: &Value, here: &str) -> Option<(String, i64)> {
    let a = s.get("asked")?;
    let to = a.get("to")?.as_str().filter(|t| newer(t, here))?;
    Some((to.to_owned(), a.get("at")?.as_i64()?))
}

/// The agent couldn't install `to` (asked for, or with `update.auto`): `why`, for the main machine.
/// `None` clears it.
pub fn note_failed(to: &str, why: Option<&str>, now: i64) {
    let mut s = state();
    match why {
        Some(w) => {
            s["failed_auto"] = json!({ "to": to, "at": now, "why": w });
            REPORT.store(true, Ordering::SeqCst);
        }
        None => {
            if let Some(o) = s.as_object_mut() {
                o.remove("failed_auto");
            }
        }
    }
    save(&s);
}

/// Should this machine ask GitHub now? Only a machine that doesn't send to another (the main
/// machine, or one on its own), with `update.check` on, once a day.
pub fn check_due(cfg: &Value, now: i64) -> bool {
    cfg.get("hub").is_none()
        && crate::prefs::Prefs::from_value(cfg.clone()).bool("update.check")
        && state().get("checked_at").and_then(Value::as_i64).is_none_or(|t| now - t >= CHECK_EVERY_S || t > now)
}

/// Ask GitHub for the latest release and remember it. One GET, no credentials, nothing about the user.
pub fn check_now(now: i64) -> anyhow::Result<String> {
    let mut s = state();
    s["checked_at"] = json!(now); // also when it fails: tried again tomorrow, not every hour
    save(&s);
    let url = format!("https://api.github.com/repos/{REPO}/releases/latest");
    let (status, body) = crate::net::request_url("GET", &url, &[("Accept", "application/vnd.github+json")], &[], Duration::from_secs(15))?;
    anyhow::ensure!(status == 200, "GitHub answered {status}");
    let v: Value = serde_json::from_slice(&body)?;
    let tag = v.get("tag_name").and_then(Value::as_str).filter(|t| parse(t).is_some())
        .ok_or_else(|| anyhow::anyhow!("no release version in GitHub's answer"))?;
    let tag = tag.trim_start_matches('v').to_owned();
    let mut s = state();
    s["latest"] = json!(tag);
    save(&s);
    Ok(tag)
}

fn plugin_path() -> PathBuf {
    crate::paths::quotavore_home().join("plugin.json")
}

/// The Claude Code plugin on this machine said its version (at session start).
pub fn plugin_seen(version: &str, now: i64) {
    if parse(version).is_none() {
        return;
    }
    let _ = std::fs::create_dir_all(crate::paths::quotavore_home());
    let _ = crate::config::write_json_atomic(&plugin_path(), &json!({ "version": version, "at": now }));
}

/// (the plugin's version, when it last said so) on this machine.
pub fn plugin() -> Option<(String, i64)> {
    let v: Value = serde_json::from_str(&std::fs::read_to_string(plugin_path()).ok()?).ok()?;
    Some((v.get("version")?.as_str()?.to_owned(), v.get("at")?.as_i64()?))
}

/// The newest Quotavore plugin Claude Code has installed on this machine
/// (`plugins/installed_plugins.json`). Sessions already running keep the one they started with,
/// so this runs ahead of [`plugin`] until the next session starts.
pub fn plugin_installed() -> Option<String> {
    let path = crate::paths::claude_dir().join("plugins").join("installed_plugins.json");
    let v: Value = serde_json::from_slice(&crate::paths::read_regular(&path, 1 << 20).ok()?).ok()?;
    installed_in(&v)
}

fn installed_in(v: &Value) -> Option<String> {
    v.get("plugins")?.get("quotavore@quotavore")?.as_array()?.iter()
        .filter_map(|e| e.get("version")?.as_str().filter(|s| parse(s).is_some()))
        .fold(None, |best: Option<&str>, s| match best { Some(b) if !newer(s, b) => Some(b), _ => Some(s) })
        .map(str::to_owned)
}

/// What a batch tells the main machine about this machine besides its usage.
pub fn about() -> Value {
    let mut v = match plugin() {
        Some((v, at)) => json!({ "plugin": v, "plugin_at": at }),
        None => json!({}),
    };
    if let Some(i) = plugin_installed() {
        v["plugin_installed"] = json!(i);
    }
    // disk use, for the Machines page: three sizes and when they were measured, nothing else
    if let Some(s) = crate::storage::summary().as_ref().and_then(crate::storage::plausible_summary) {
        v["storage"] = s;
    }
    // why the release the main machine asked for didn't install, while it still isn't here
    let s = state();
    if let Some(f) = s.get("failed_auto").filter(|f| f.get("to").and_then(Value::as_str).is_some_and(|t| newer(t, current()))) {
        v["update_error"] = json!({
            "to": f.get("to"), "at": f.get("at"),
            "why": f.get("why").and_then(Value::as_str).map(|w| w.chars().take(200).collect::<String>()),
        });
    }
    v
}

/// What's out of date on a machine running `quotavore`, with its plugin at `plugin` (None: not seen),
/// given the newest release `latest`: one line each, for the app and for Claude Code.
pub fn behind(quotavore: Option<&str>, plugin: Option<&str>, latest: Option<&str>) -> Vec<String> {
    let mut out = Vec::new();
    let newest = |a: Option<&str>| match (a, latest) {
        (Some(a), Some(l)) if newer(l, a) => Some(l.to_owned()),
        _ => None,
    };
    if let Some(l) = newest(quotavore) {
        out.push(format!("Quotavore is {} ({l} is out)", quotavore.unwrap_or("?")));
    }
    // the plugin is released with Quotavore: behind the Quotavore it runs with means it's old
    let target = match (quotavore, latest) {
        (Some(t), Some(l)) if newer(l, t) => Some(l),
        (Some(t), _) => Some(t),
        (None, l) => l,
    };
    if let (Some(p), Some(t)) = (plugin, target) {
        if newer(t, p) {
            out.push(format!("the Claude Code plugin is {p} ({t} is out)"));
        }
    }
    out
}

/// The plugin's version from its own manifest: Claude Code runs the plugin's hooks with
/// CLAUDE_PLUGIN_ROOT set to the plugin's folder.
pub fn plugin_from_env() -> Option<String> {
    let root = std::env::var_os("CLAUDE_PLUGIN_ROOT")?;
    let raw = std::fs::read_to_string(PathBuf::from(root).join(".claude-plugin/plugin.json")).ok()?;
    let v: Value = serde_json::from_str(&raw).ok()?;
    v.get("version")?.as_str().filter(|v| parse(v).is_some()).map(str::to_owned)
}

/// How often the same "out of date" line is said again in Claude Code.
const REMIND_EVERY_S: i64 = 7 * 86_400;

/// A line for Claude Code at session start when something here is out of date: once per new
/// state, then weekly.
pub fn notice(now: i64) -> Option<String> {
    let plugin = plugin().map(|p| p.0);
    let lines = behind(Some(current()), plugin.as_deref(), latest().as_deref());
    if lines.is_empty() {
        return None;
    }
    let key = lines.join("; ");
    let mut s = state();
    let told = s.get("told").and_then(|t| t.get("what")).and_then(Value::as_str) == Some(key.as_str())
        && s.get("told").and_then(|t| t.get("at")).and_then(Value::as_i64).is_some_and(|t| now - t < REMIND_EVERY_S && t <= now);
    if told {
        return None;
    }
    s["told"] = json!({ "what": key, "at": now });
    save(&s);
    let mut how = Vec::new();
    if lines.iter().any(|l| l.starts_with("Quotavore")) {
        how.push(if crate::prefs::Prefs::load().bool("update.auto") {
            "it installs by itself within a day (or run `quotavore update` now)"
        } else {
            "say \"update Quotavore\" or run `quotavore update`"
        });
    }
    if lines.iter().any(|l| l.starts_with("the Claude Code plugin")) {
        how.push(if how.is_empty() {
            "Quotavore updates the plugin by itself within the hour (or run `quotavore update` now), then restart Claude Code"
        } else {
            "that updates the plugin too"
        });
    }
    let what = lines.join(", and ");
    let what = if what.starts_with("Quotavore") { format!("{what} on this machine") } else { format!("Quotavore: {what} on this machine") };
    Some(format!("{what}. To update, {}.", how.join("; ")))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An ask is taken once (read again, or an older one, changes nothing) and stays until the
    /// machine runs that release.
    #[test]
    fn the_installed_plugin_is_the_newest_entry() {
        let v = json!({"version": 2, "plugins": {
            "quotavore@quotavore": [{"scope": "user", "version": "0.10.9"}, {"scope": "project", "version": "0.10.13"}, {"version": "junk"}],
            "other@x": [{"version": "9.9.9"}]}});
        assert_eq!(installed_in(&v).as_deref(), Some("0.10.13"));
        assert_eq!(installed_in(&json!({"plugins": {}})), None);
    }

    #[test]
    fn an_ask_from_the_main_machine_holds_until_its_release_runs() {
        let mut s = json!({});
        assert_eq!(note_ask(&mut s, Some(&json!({ "to": "v0.10.13", "at": 100 }))), Some("0.10.13".into()));
        assert_eq!(note_ask(&mut s, Some(&json!({ "to": "0.10.13", "at": 100 }))), None, "the same receipt read again");
        assert_eq!(note_ask(&mut s, Some(&json!({ "to": "0.10.12", "at": 50 }))), None, "an older ask");
        assert_eq!(note_ask(&mut s, Some(&json!({ "to": "nonsense", "at": 200 }))), None);
        assert_eq!(note_ask(&mut s, None), None);
        assert_eq!(pending_ask(&s, "0.10.12"), Some(("0.10.13".into(), 100)));
        assert_eq!(pending_ask(&s, "0.10.13"), None, "installed");
        // asked again later (Try again): new
        assert_eq!(note_ask(&mut s, Some(&json!({ "to": "0.10.13", "at": 300 }))), Some("0.10.13".into()));
    }

    #[test]
    fn versions_compare_as_numbers() {
        assert_eq!(parse("v0.10.2"), Some((0, 10, 2)));
        assert_eq!(parse("0.7.0"), Some((0, 7, 0)));
        assert_eq!(parse("0.7"), None);
        assert_eq!(parse("0.7.0-rc1"), None);
        assert_eq!(parse("0.7.0.1"), None);
        assert!(newer("0.10.0", "0.9.9"));
        assert!(newer("v1.0.0", "0.99.99"));
        assert!(!newer("0.7.0", "0.7.0"));
        assert!(!newer("junk", "0.1.0") && !newer("0.1.0", "junk"));
    }

    #[test]
    fn what_is_behind() {
        assert!(behind(Some("0.8.0"), Some("0.8.0"), Some("0.8.0")).is_empty());
        assert_eq!(behind(Some("0.7.0"), Some("0.8.0"), Some("0.8.0")), vec!["Quotavore is 0.7.0 (0.8.0 is out)"]);
        assert_eq!(behind(Some("0.8.0"), Some("0.7.0"), Some("0.8.0")), vec!["the Claude Code plugin is 0.7.0 (0.8.0 is out)"]);
        // no release known: the plugin is still compared with the Quotavore it runs with
        assert_eq!(behind(Some("0.8.0"), Some("0.7.0"), None), vec!["the Claude Code plugin is 0.7.0 (0.8.0 is out)"]);
        assert_eq!(behind(Some("0.7.0"), Some("0.7.0"), Some("0.8.0")).len(), 2);
        assert!(behind(Some("0.8.0"), None, Some("0.8.0")).is_empty(), "no plugin seen: nothing to say");
        assert!(behind(Some("0.9.0"), Some("0.9.0"), Some("0.8.0")).is_empty(), "a build newer than the release");
    }

    #[test]
    fn the_plugin_ships_with_the_same_version() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let read = |p: &str| -> Value { serde_json::from_str(&std::fs::read_to_string(root.join(p)).unwrap()).unwrap() };
        assert_eq!(read("plugin/.claude-plugin/plugin.json")["version"], json!(current()));
        let m = read(".claude-plugin/marketplace.json");
        assert_eq!(m["plugins"][0]["source"]["ref"], json!(format!("v{}", current())));
    }
}
