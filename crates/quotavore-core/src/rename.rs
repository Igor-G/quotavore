//! Moving an install made before the rename: Quotavore was called Tokenhog until 0.10. The
//! installer runs `quotavore migrate` when it updates one (see install.sh); running it again
//! changes nothing.
//!
//! In order: the old login service is stopped and removed (it ran the old binary), the data folder
//! and the trash in Claude Code's folder take their new names, the status line and hooks in
//! Claude Code's settings are pointed at the new binary, and the login service is installed under
//! the new name if there was one.
//!
//! The old status line can still run for a moment while this happens, so either folder may already
//! exist with a few readings in it: the database is never overwritten, everything else moves where
//! its name is free, and readings waiting in the spool are added to the new spool.

use anyhow::Result;
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};

use crate::{config, paths, service, storage};

const LEGACY_DB: &str = "tokenhog.db";
const LEGACY_TRASH: &str = ".tokenhog-trash";

#[derive(Debug, Default, PartialEq)]
pub struct Moved {
    /// The old login service was removed (and this one installed).
    pub service: bool,
    /// Where the data came from.
    pub data: Option<PathBuf>,
    pub trash: bool,
    /// Commands in Claude Code's settings now running the new binary.
    pub commands: usize,
    /// Why the data stayed where it was.
    pub waiting: Option<String>,
}

/// Is there an install from before the rename here: its data, or its login service?
pub fn pending() -> bool {
    paths::legacy_home().is_some_and(|d| d.join(LEGACY_DB).is_file())
}

/// `quotavore migrate`. `install_service`: put the login service back under the new name when the
/// old one was removed (false only in tests).
pub fn run(install_service: bool) -> Result<Moved> {
    let mut m = Moved { service: service::retire_legacy(), ..Default::default() };
    if let Some(old) = paths::legacy_home() {
        match move_data_in(&old, &paths::quotavore_home()) {
            Ok(moved) => m.data = moved.then_some(old),
            Err(why) => m.waiting = Some(why),
        }
    }
    m.trash = move_trash_in(&paths::claude_dir());
    if let Some(cli) = paths::cli() {
        m.commands = repoint_settings(&paths::claude_settings(), &cli)?;
    }
    if m.service && install_service {
        service::install()?;
    }
    Ok(m)
}

/// Move `old` (Tokenhog's data folder) into `new`. Ok(false): nothing to move. Err: why not now.
pub fn move_data_in(old: &Path, new: &Path) -> Result<bool, String> {
    if !old.join(LEGACY_DB).is_file() {
        return Ok(false);
    }
    if new.join("quotavore.db").exists() {
        return Err(format!("both {} and {} hold a database; the old one was left as it is", old.display(), new.display()));
    }
    // an old agent outside the login service (started by hand) still has it open
    // (let go of before moving: Windows won't move a folder with a file open in it)
    if let Ok(lock) = fs::OpenOptions::new().write(true).open(old.join("agent.lock")) {
        let free = (0..20).any(|i| {
            if i > 0 {
                std::thread::sleep(std::time::Duration::from_millis(500));
            }
            lock.try_lock().is_ok()
        });
        drop(lock);
        if !free {
            return Err("an agent from before the rename is still running (`tokenhog agent`): stop it, then run `quotavore migrate`".into());
        }
    }
    if !new.exists() && fs::rename(old, new).is_ok() {
        rename_db(new, new);
        return Ok(true);
    }
    fs::create_dir_all(new).map_err(|e| format!("making {}: {e}", new.display()))?;
    rename_db(old, new);
    merge(old, new);
    Ok(true)
}

/// `tokenhog.db` (and its -wal and -shm, which belong to it) in `from` -> `quotavore.db` in `to`.
fn rename_db(from: &Path, to: &Path) {
    for suffix in ["", "-wal", "-shm"] {
        let f = from.join(format!("{LEGACY_DB}{suffix}"));
        if f.exists() {
            let _ = fs::rename(&f, to.join(format!("quotavore.db{suffix}")));
        }
    }
}

/// Everything in `old` into `new` where its name is free; spool files that exist in both are
/// appended, so no reading waiting there is lost.
fn merge(old: &Path, new: &Path) {
    let Ok(rd) = fs::read_dir(old) else { return };
    for e in rd.flatten() {
        let (from, to) = (e.path(), new.join(e.file_name()));
        if !to.exists() {
            let _ = fs::rename(&from, &to);
        } else if e.file_name() == "spool" && from.is_dir() && to.is_dir() {
            merge_spool(&from, &to);
        }
    }
    let _ = fs::remove_dir(old.join("spool"));
    let _ = fs::remove_dir(old); // only when empty
}

fn merge_spool(old: &Path, new: &Path) {
    let Ok(rd) = fs::read_dir(old) else { return };
    for e in rd.flatten() {
        let (from, to) = (e.path(), new.join(e.file_name()));
        if !to.exists() {
            let _ = fs::rename(&from, &to);
            continue;
        }
        let (Ok(mut text), Ok(meta)) = (fs::read(&from), fs::symlink_metadata(&from)) else { continue };
        if !meta.is_file() {
            continue;
        }
        if !text.ends_with(b"\n") && !text.is_empty() {
            text.push(b'\n');
        }
        use std::io::Write;
        let appended = fs::OpenOptions::new().append(true).open(&to).and_then(|mut f| f.write_all(&text));
        if appended.is_ok() {
            let _ = fs::remove_file(&from);
        }
    }
}

/// The trash in Claude Code's folder (`clean --undo` reads it) under its new name.
pub fn move_trash_in(claude: &Path) -> bool {
    let (old, new) = (claude.join(LEGACY_TRASH), claude.join(storage::TRASH));
    if !fs::symlink_metadata(&old).is_ok_and(|m| m.is_dir()) {
        return false;
    }
    if !new.exists() {
        return fs::rename(&old, &new).is_ok();
    }
    let Ok(rd) = fs::read_dir(&old) else { return false };
    for e in rd.flatten() {
        let to = new.join(e.file_name());
        if !to.exists() {
            let _ = fs::rename(e.path(), to);
        }
    }
    let _ = fs::remove_dir(&old);
    true
}

/// A command whose program is the old binary (`/x/tokenhog statusline`, `'/a b/tokenhog' filter`),
/// running `cli` instead. None: not one of those.
pub fn repoint(cmd: &str, cli: &str) -> Option<String> {
    let t = cmd.trim_start();
    let (prog, rest) = match t.strip_prefix('\'') {
        Some(q) => {
            let end = q.find('\'')?;
            (&q[..end], &q[end + 1..])
        }
        None => t.split_at(t.find(' ').unwrap_or(t.len())),
    };
    let base = prog.rsplit(['/', '\\']).next().unwrap_or(prog);
    matches!(base, "tokenhog" | "tokenhog.exe").then(|| format!("{}{rest}", paths::shell_arg(cli)))
}

/// Point the status line and hooks in Claude Code's `settings` at `cli`; returns how many changed.
/// The file is backed up first, as everywhere else Quotavore changes it.
pub fn repoint_settings(settings: &Path, cli: &Path) -> Result<usize> {
    if !settings.is_file() {
        return Ok(0);
    }
    let mut v = config::read_json(settings)?;
    let cli = cli.display().to_string();
    let mut n = 0;
    let mut fix = |c: &mut Value| {
        if let Some(new) = c.as_str().and_then(|s| repoint(s, &cli)) {
            *c = Value::String(new);
            n += 1;
        }
    };
    if let Some(c) = v.get_mut("statusLine").and_then(|s| s.get_mut("command")) {
        fix(c);
    }
    if let Some(events) = v.get_mut("hooks").and_then(Value::as_object_mut) {
        for groups in events.values_mut().filter_map(Value::as_array_mut) {
            for hooks in groups.iter_mut().filter_map(|g| g.get_mut("hooks")).filter_map(Value::as_array_mut) {
                for c in hooks.iter_mut().filter_map(|h| h.get_mut("command")) {
                    fix(c);
                }
            }
        }
    }
    if n > 0 {
        config::backup(settings)?;
        config::write_json_atomic(settings, &Value::Object(v))?;
    }
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("quotavore-rename-{tag}-{}", crate::wire::hex(&crate::wire::random_bytes::<6>())));
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn only_the_old_binary_is_repointed() {
        let cli = "/Users/a b/.local/bin/quotavore";
        assert_eq!(repoint("/x/.cargo/bin/tokenhog statusline", cli).as_deref(), Some("'/Users/a b/.local/bin/quotavore' statusline"));
        assert_eq!(repoint("'/a b/tokenhog' filter --max 4", "/q/quotavore").as_deref(), Some("/q/quotavore filter --max 4"));
        assert_eq!(repoint("tokenhog coldcache", "/q/quotavore").as_deref(), Some("/q/quotavore coldcache"));
        assert_eq!(repoint(r"C:\p\tokenhog.exe taskmodel", "/q/quotavore").as_deref(), Some("/q/quotavore taskmodel"));
        for theirs in ["/x/quotavore statusline", "my-statusline.sh --tokenhog", "/x/tokenhogger go", "'unclosed tokenhog"] {
            assert_eq!(repoint(theirs, cli), None, "{theirs}");
        }
    }

    #[test]
    fn settings_keep_everything_but_our_programs() {
        let d = dir("settings");
        let p = d.join("settings.json");
        let before = json!({
            "model": "opus",
            "statusLine": { "type": "command", "command": "/x/tokenhog statusline", "padding": 0 },
            "hooks": { "PostToolUse": [
                { "matcher": "Bash", "hooks": [{ "type": "command", "command": "/x/tokenhog filter" }, { "type": "command", "command": "./mine.sh" }] }
            ] }
        });
        fs::write(&p, before.to_string()).unwrap();
        assert_eq!(repoint_settings(&p, Path::new("/y/quotavore")).unwrap(), 2);
        let after: Value = serde_json::from_str(&fs::read_to_string(&p).unwrap()).unwrap();
        assert_eq!(after["statusLine"]["command"], "/y/quotavore statusline");
        assert_eq!(after["hooks"]["PostToolUse"][0]["hooks"][0]["command"], "/y/quotavore filter");
        assert_eq!(after["hooks"]["PostToolUse"][0]["hooks"][1]["command"], "./mine.sh");
        assert_eq!(after["model"], "opus");
        assert_eq!(repoint_settings(&p, Path::new("/y/quotavore")).unwrap(), 0, "a second run changes nothing");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn the_data_folder_moves_whole_and_the_database_takes_its_new_name() {
        let d = dir("whole");
        let (old, new) = (d.join("tokenhog"), d.join("quotavore"));
        fs::create_dir_all(old.join("spool")).unwrap();
        for f in ["tokenhog.db", "tokenhog.db-wal", "config.json", "spool/meter.ndjson"] {
            fs::write(old.join(f), f).unwrap();
        }
        assert_eq!(move_data_in(&old, &new), Ok(true));
        assert!(!old.exists());
        assert_eq!(fs::read_to_string(new.join("quotavore.db")).unwrap(), "tokenhog.db");
        assert_eq!(fs::read_to_string(new.join("quotavore.db-wal")).unwrap(), "tokenhog.db-wal");
        assert!(new.join("config.json").is_file() && new.join("spool/meter.ndjson").is_file());
        assert_eq!(move_data_in(&old, &new), Ok(false), "nothing left to move");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn a_new_folder_started_meanwhile_is_merged_into_and_no_reading_is_lost() {
        let d = dir("merge");
        let (old, new) = (d.join("tokenhog"), d.join("quotavore"));
        fs::create_dir_all(old.join("spool")).unwrap();
        fs::create_dir_all(new.join("spool")).unwrap();
        fs::write(old.join("tokenhog.db"), "db").unwrap();
        fs::write(old.join("config.json"), "{\"hub\":1}").unwrap();
        fs::write(old.join("meter.current.json"), "old").unwrap();
        fs::write(old.join("spool/meter.ndjson"), "{\"a\":1}").unwrap();
        fs::write(new.join("meter.current.json"), "new").unwrap();
        fs::write(new.join("spool/meter.ndjson"), "{\"b\":2}\n").unwrap();
        assert_eq!(move_data_in(&old, &new), Ok(true));
        assert_eq!(fs::read_to_string(new.join("quotavore.db")).unwrap(), "db");
        assert_eq!(fs::read_to_string(new.join("config.json")).unwrap(), "{\"hub\":1}");
        assert_eq!(fs::read_to_string(new.join("meter.current.json")).unwrap(), "new", "the newer reading stays");
        assert_eq!(fs::read_to_string(new.join("spool/meter.ndjson")).unwrap(), "{\"b\":2}\n{\"a\":1}\n");
        assert!(!pending_in(&old));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn two_databases_are_never_merged() {
        let d = dir("both");
        let (old, new) = (d.join("tokenhog"), d.join("quotavore"));
        fs::create_dir_all(&old).unwrap();
        fs::create_dir_all(&new).unwrap();
        fs::write(old.join("tokenhog.db"), "old").unwrap();
        fs::write(new.join("quotavore.db"), "new").unwrap();
        assert!(move_data_in(&old, &new).is_err());
        assert_eq!(fs::read_to_string(old.join("tokenhog.db")).unwrap(), "old");
        assert_eq!(fs::read_to_string(new.join("quotavore.db")).unwrap(), "new");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn the_trash_moves_and_undo_still_finds_it() {
        let d = dir("trash");
        fs::create_dir_all(d.join(".tokenhog-trash/c1")).unwrap();
        fs::write(d.join(".tokenhog-trash/c1/meta.json"), "{}").unwrap();
        assert!(move_trash_in(&d));
        assert!(d.join(storage::TRASH).join("c1/meta.json").is_file());
        assert!(!d.join(".tokenhog-trash").exists());
        assert!(!move_trash_in(&d));
        let _ = fs::remove_dir_all(&d);
    }

    fn pending_in(old: &Path) -> bool {
        old.join(LEGACY_DB).is_file()
    }
}
