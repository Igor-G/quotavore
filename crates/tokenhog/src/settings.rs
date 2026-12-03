//! Install / remove the status line in Claude Code's settings.json.
//! Rules: always back up first, never clobber someone's existing status line
//! (it is chained and restored on `unsetup`), write atomically.

use anyhow::Result;
use serde_json::{json, Map, Value};
use tokenhog_core::config::{backup, read_json, write_json_atomic};
use tokenhog_core::paths;

/// Ours, including the pre-rename `wmta statusline` (so setup re-points it and unsetup can undo it).
fn ours(cmd: &str) -> bool {
    cmd.contains("statusline") && cmd.split(['/', '\\', ' ', '\'']).any(|w| matches!(w, "tokenhog" | "tokenhog.exe" | "wmta" | "wmta.exe"))
}

fn our_command() -> Result<String> {
    let exe = std::env::current_exe()?.canonicalize()?;
    let s = exe.display().to_string();
    let q = if s.contains(' ') { format!("'{s}'") } else { s };
    Ok(format!("{q} statusline"))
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
    if let Some(c) = &existing_cmd {
        if !ours(c) {
            cfg.insert("chain_command".into(), Value::String(c.clone()));
            chain_note = Some(c.clone());
        }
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
    println!("done. Running Claude Code sessions pick it up on their next reply. Undo: tokenhog unsetup");
    Ok(())
}

pub fn unsetup() -> Result<()> {
    let sp = paths::claude_settings();
    let mut settings = read_json(&sp)?;
    let cur = settings.get("statusLine").and_then(|v| v.get("command")).and_then(Value::as_str).unwrap_or("");
    if !ours(cur) {
        println!("statusLine is not tokenhog's; nothing to undo.");
        return Ok(());
    }
    let cfg = crate::config();
    if let Some(b) = backup(&sp)? {
        println!("backup   : {b}");
    }
    match cfg.get("chain_command").and_then(Value::as_str) {
        Some(prev) => {
            settings.insert("statusLine".into(), json!({ "type": "command", "command": prev }));
            println!("restored : your previous status line `{prev}`");
        }
        None => {
            settings.remove("statusLine");
            println!("removed  : statusLine (you had none before)");
        }
    }
    write_json_atomic(&sp, &Value::Object(settings))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn recognises_our_status_line_old_and_new() {
        assert!(super::ours("/Users/a/.cargo/bin/tokenhog statusline"));
        assert!(super::ours("/Users/a/.cargo/bin/wmta statusline"));
        assert!(super::ours("'/Apps/My Tools/tokenhog' statusline"));
        assert!(!super::ours("~/bin/my-statusline.sh"));
        assert!(!super::ours("npx ccstatusline"));
    }
}
