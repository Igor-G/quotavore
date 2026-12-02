use std::path::PathBuf;

fn env_dir(var: &str) -> Option<PathBuf> {
    std::env::var(var).ok().filter(|s| !s.is_empty()).map(PathBuf::from)
}

fn home() -> PathBuf {
    dirs::home_dir().unwrap_or_else(|| PathBuf::from("."))
}

/// Claude Code's config dir: `$CLAUDE_CONFIG_DIR`, else `~/.claude`
/// (`%USERPROFILE%\.claude` on Windows).
pub fn claude_dir() -> PathBuf {
    env_dir("CLAUDE_CONFIG_DIR").unwrap_or_else(|| home().join(".claude"))
}

pub fn projects_dir() -> PathBuf {
    claude_dir().join("projects")
}

pub fn live_sessions_dir() -> PathBuf {
    claude_dir().join("sessions")
}

pub fn claude_settings() -> PathBuf {
    claude_dir().join("settings.json")
}

/// Our own data: `$TOKENHOG_HOME`, else the platform's local data dir
/// (macOS: ~/Library/Application Support/tokenhog, Linux: ~/.local/share/tokenhog,
/// Windows: %LOCALAPPDATA%\tokenhog).
pub fn tokenhog_home() -> PathBuf {
    env_dir("TOKENHOG_HOME").unwrap_or_else(|| {
        dirs::data_local_dir()
            .unwrap_or_else(|| home().join(".local").join("share"))
            .join("tokenhog")
    })
}

/// One-time move of data written before the rename (`.../wmta/wmta.db` -> `.../tokenhog/tokenhog.db`).
/// Only for the default location; an explicit `$TOKENHOG_HOME` is left alone. Returns what moved.
pub fn migrate_legacy_home() -> Option<PathBuf> {
    if env_dir("TOKENHOG_HOME").is_some() {
        return None;
    }
    let new = tokenhog_home();
    let old = new.parent()?.join("wmta");
    if new.exists() || !old.is_dir() {
        return None;
    }
    std::fs::rename(&old, &new).ok()?;
    for suffix in ["", "-wal", "-shm"] {
        let from = new.join(format!("wmta.db{suffix}"));
        if from.exists() {
            let _ = std::fs::rename(&from, new.join(format!("tokenhog.db{suffix}")));
        }
    }
    Some(old)
}

pub fn spool_dir() -> PathBuf {
    tokenhog_home().join("spool")
}

pub fn meter_spool() -> PathBuf {
    spool_dir().join("meter.ndjson")
}

/// The merged account-wide meter every status line displays.
pub fn current_meter() -> PathBuf {
    tokenhog_home().join("meter.current.json")
}

pub fn db_path() -> PathBuf {
    tokenhog_home().join("tokenhog.db")
}

pub fn config_path() -> PathBuf {
    tokenhog_home().join("config.json")
}

/// The menu bar app's executable inside its bundle (macOS), where the installer or a drag
/// to Applications puts it: /Applications first, then ~/Applications.
pub fn app_executable() -> Option<PathBuf> {
    if !cfg!(target_os = "macos") {
        return None;
    }
    let mut dirs = vec![PathBuf::from("/Applications")];
    if let Some(h) = dirs::home_dir() {
        dirs.push(h.join("Applications"));
    }
    dirs.into_iter().map(|d| d.join("Tokenhog.app/Contents/MacOS/tokenhog-app")).find(|p| p.is_file())
}

/// The `tokenhog` command line: this process if it is tokenhog, else where the installer puts it
/// (`~/.local/bin`), else `cargo install`'s `~/.cargo/bin`, else PATH. A GUI app's PATH is minimal,
/// so the fixed places come first.
pub fn cli() -> Option<PathBuf> {
    let name = if cfg!(windows) { "tokenhog.exe" } else { "tokenhog" };
    let me = std::env::current_exe().ok().and_then(|e| e.canonicalize().ok());
    me.filter(|e| e.file_stem().is_some_and(|n| n == "tokenhog"))
        .or_else(|| {
            let local = if cfg!(windows) {
                dirs::data_local_dir().map(|d| d.join("Programs").join("tokenhog"))
            } else {
                Some(home().join(".local").join("bin"))
            };
            [local, Some(home().join(".cargo").join("bin"))].into_iter().flatten().map(|d| d.join(name)).find(|p| p.is_file())
        })
        .or_else(|| std::env::var_os("PATH").and_then(|path| std::env::split_paths(&path).map(|d| d.join(name)).find(|p| p.is_file())))
}
