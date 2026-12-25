//! Install / remove the status line in Claude Code's settings.json.
//! Rules: always back up first, never clobber someone's existing status line
//! (it is chained and restored on `unsetup`), write atomically.

use anyhow::Result;
use serde_json::{json, Map, Value};
use quotavore_core::config::{backup, read_json, write_json_atomic};
use quotavore_core::paths;

/// Ours, including the pre-rename `wmta statusline` (so setup re-points it and unsetup can undo it).
fn ours(cmd: &str) -> bool {
    cmd.contains("statusline") && cmd.split(['/', '\\', ' ', '\'']).any(|w| quotavore_core::paths::names_us(w) || matches!(w, "wmta" | "wmta.exe"))
}

fn our_command() -> Result<String> {
    let exe = std::env::current_exe()?.canonicalize()?;
    Ok(format!("{} statusline", paths::shell_arg(&exe.display().to_string())))
}

pub fn setup(dry_run: bool) -> Result<()> {
    let sp = paths::claude_settings();
    let mut settings = read_json(&sp)?;
    let cmd = our_command()?;
    let existing = settings.get("statusLine").cloned();
    let existing_cmd = existing.as_ref().and_then(|v| v.get("command")).and_then(Value::as_str).map(str::to_owned);

    let mut cfg = match crate::config() {
        Value::Object(m) => m,
        _ => Map::new(),
    };
    let mut chain_note = None;
    match &existing_cmd {
        // ours already: what it was put in front of stays as noted
        Some(c) if ours(c) => {}
        Some(c) => {
            cfg.insert("chain_command".into(), Value::String(c.clone()));
            cfg.insert("chain_status_line".into(), existing.clone().unwrap_or_default());
            chain_note = Some(c.clone());
        }
        // none now: one noted earlier was removed since, and doesn't come back
        None => forget_chain(&mut cfg),
    }
    // refreshInterval: re-run every minute while idle too, so "cache expires in…" stays current
    // (without it the status line only updates on events)
    let new_value = json!({ "type": "command", "command": cmd, "padding": 0, "refreshInterval": 60 });

    println!("settings : {}", sp.display());
    println!("before   : statusLine = {}", existing.as_ref().map_or("(none)".into(), |v| v.to_string()));
    println!("after    : statusLine = {new_value}");
    if let Some(c) = &chain_note {
        println!("chained  : your existing status line `{c}` keeps running and is shown after ours");
    }
    if dry_run {
        println!("(dry run: nothing written)");
        return Ok(());
    }
    if let Some(b) = backup(&sp)? {
        println!("backup   : {b}");
    }
    settings.insert("statusLine".into(), new_value);
    write_json_atomic(&sp, &Value::Object(settings))?;
    crate::save_config(&Value::Object(cfg))?; // keeps config.json owner-only (it may hold a hub key)
    println!("done. Running Claude Code sessions pick it up on their next reply. Undo: quotavore unsetup");
    Ok(())
}

/// The status line that was there before ours: its command (`chain_command`, run after ours) and
/// the whole setting (`chain_status_line`), to put back as it was.
fn forget_chain(cfg: &mut Map<String, Value>) {
    cfg.remove("chain_command");
    cfg.remove("chain_status_line");
}

/// What to put back for `prev`, with the padding and other options it had.
fn restored(cfg: &Value, prev: &str) -> Value {
    cfg.get("chain_status_line").filter(|v| v.get("command").and_then(Value::as_str) == Some(prev)).cloned()
        .unwrap_or_else(|| json!({ "type": "command", "command": prev }))
}

/// Take out the hooks applied fixes put in: with the binary gone, each would fail on every tool
/// call or prompt. Everyone else's stay. How many went.
fn remove_hooks(settings: &mut Map<String, Value>) -> usize {
    use quotavore_core::{coldtrim, filter, taskmodel};
    let mine = |h: &Value| h.get("command").and_then(Value::as_str).is_some_and(|c| filter::is_ours(c) || coldtrim::is_ours(c) || taskmodel::is_ours(c));
    let Some(Value::Object(events)) = settings.get_mut("hooks") else { return 0 };
    let mut n = 0;
    events.retain(|_, groups| {
        let Value::Array(groups) = groups else { return true };
        let before = n;
        groups.retain_mut(|g| {
            let Some(Value::Array(hs)) = g.get_mut("hooks") else { return true };
            let had = hs.len();
            hs.retain(|h| !mine(h));
            n += had - hs.len();
            had == hs.len() || !hs.is_empty()
        });
        n == before || !groups.is_empty()
    });
    if n > 0 && events.is_empty() {
        settings.remove("hooks");
    }
    n
}

pub fn unsetup() -> Result<()> {
    let sp = paths::claude_settings();
    let mut settings = read_json(&sp)?;
    let hooks = remove_hooks(&mut settings);
    let cur = settings.get("statusLine").and_then(|v| v.get("command")).and_then(Value::as_str).unwrap_or("");
    let line = ours(cur);
    if !line && hooks == 0 {
        println!("statusLine is not quotavore's; nothing to undo.");
        return Ok(());
    }
    let cfg = crate::config();
    if let Some(b) = backup(&sp)? {
        println!("backup   : {b}");
    }
    if hooks > 0 {
        println!("removed  : {hooks} hook{} that ran quotavore", if hooks == 1 { "" } else { "s" });
    }
    if !line {
        println!("statusLine is not quotavore's: left as it is");
        return write_json_atomic(&sp, &Value::Object(settings));
    }
    match cfg.get("chain_command").and_then(Value::as_str) {
        Some(prev) => {
            settings.insert("statusLine".into(), restored(&cfg, prev));
            println!("restored : your previous status line `{prev}`");
        }
        None => {
            settings.remove("statusLine");
            println!("removed  : statusLine (you had none before)");
        }
    }
    write_json_atomic(&sp, &Value::Object(settings))?;
    if let Value::Object(mut m) = cfg {
        if m.contains_key("chain_command") {
            forget_chain(&mut m);
            crate::save_config(&Value::Object(m))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn takes_out_our_hooks_and_no_one_elses() {
        use serde_json::json;
        let mine = |what: &str| json!({ "type": "command", "command": format!("\"/Users/a/.local/bin/quotavore\" {what}") });
        let theirs = json!({ "type": "command", "command": "prettier --write" });
        let v = json!({ "model": "opus", "hooks": {
            "PostToolUse": [{ "matcher": "Bash", "hooks": [mine("filter")] }, { "matcher": "Write", "hooks": [theirs, mine("filter")] }],
            "UserPromptSubmit": [{ "hooks": [mine("coldcache")] }],
            "PreToolUse": [{ "matcher": "Agent", "hooks": [mine("taskmodel")] }],
            "Stop": [] } });
        let mut m = v.as_object().unwrap().clone();
        assert_eq!(super::remove_hooks(&mut m), 4);
        assert_eq!(serde_json::Value::Object(m.clone()), json!({ "model": "opus", "hooks": { "PostToolUse": [{ "matcher": "Write", "hooks": [theirs] }], "Stop": [] } }));
        assert_eq!(super::remove_hooks(&mut m), 0);
        // nothing but ours: no empty shell stays
        let mut m = json!({ "hooks": { "UserPromptSubmit": [{ "hooks": [mine("coldcache")] }] } }).as_object().unwrap().clone();
        assert_eq!((super::remove_hooks(&mut m), m.len()), (1, 0));
    }

    #[test]
    fn puts_the_previous_status_line_back_as_it_was() {
        use serde_json::json;
        let was = json!({ "type": "command", "command": "mine.sh", "padding": 2 });
        assert_eq!(super::restored(&json!({ "chain_status_line": was }), "mine.sh"), was);
        assert_eq!(super::restored(&json!({}), "mine.sh"), json!({ "type": "command", "command": "mine.sh" }));
    }

    #[test]
    fn recognises_our_status_line_old_and_new() {
        assert!(super::ours("/Users/a/.cargo/bin/quotavore statusline"));
        assert!(super::ours("/Users/a/.cargo/bin/wmta statusline"));
        assert!(super::ours("'/Apps/My Tools/quotavore' statusline"));
        assert!(!super::ours("~/bin/my-statusline.sh"));
        assert!(!super::ours("npx ccstatusline"));
    }
}
