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

use serde_json::{json, Value};
use std::path::PathBuf;
use std::time::Duration;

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

/// What a batch tells the main machine about this machine besides its usage.
pub fn about() -> Value {
    let mut v = match plugin() {
        Some((v, at)) => json!({ "plugin": v, "plugin_at": at }),
        None => json!({}),
    };
    // disk use, for the Machines page: three sizes and when they were measured, nothing else
    if let Some(s) = crate::storage::summary().as_ref().and_then(crate::storage::plausible_summary) {
        v["storage"] = s;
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
