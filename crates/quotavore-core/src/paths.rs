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

/// Where a container or VM can leave its transcripts for us: mount `<this>/<name>` over the
/// container's `~/.claude/projects`. Only transcripts cross over; the container's login stays inside it.
pub fn containers_dir() -> PathBuf {
    home().join(".quotavore").join("containers")
}

/// Every folder of Claude Code transcripts on this machine: the main one, ClaudeBox's
/// per-project slots, folders shared out of containers, and any `claude_dirs` in config.json.
/// Requests carry their own ids, so a session seen in two of these is still counted once.
pub fn transcript_roots() -> Vec<PathBuf> {
    let extra: Vec<PathBuf> = crate::config::load()
        .get("claude_dirs")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|s| s.as_str()).map(PathBuf::from).collect())
        .unwrap_or_default();
    roots_from(&projects_dir(), &home(), &containers_dir(), &extra)
}

fn subdirs(d: &std::path::Path) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = std::fs::read_dir(d)
        .map(|rd| rd.flatten().filter(|e| e.file_type().is_ok_and(|t| t.is_dir())).map(|e| e.path()).collect())
        .unwrap_or_default();
    v.sort();
    v
}

fn roots_from(main: &std::path::Path, home: &std::path::Path, containers: &std::path::Path, extra: &[PathBuf]) -> Vec<PathBuf> {
    let mut out = vec![main.to_path_buf()];
    // ClaudeBox: ~/.claudebox/projects/<project>/<slot>/.claude/projects. The container can
    // write in the slot, so `.claude` there must be a real folder, not a link to somewhere else.
    let real_dir = |p: &std::path::Path| std::fs::symlink_metadata(p).is_ok_and(|m| m.is_dir());
    for project in subdirs(&home.join(".claudebox").join("projects")) {
        out.extend(subdirs(&project).into_iter().map(|slot| slot.join(".claude"))
            .filter(|c| real_dir(c) && real_dir(&c.join("projects")))
            .map(|c| c.join("projects")));
    }
    out.extend(subdirs(containers));
    // a configured Claude config dir, or its projects folder directly
    out.extend(extra.iter().map(|d| if d.join("projects").is_dir() { d.join("projects") } else { d.clone() }));
    // the main folder stays first even before Claude Code has created it; the rest only if they exist
    let key = |p: &std::path::Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
    let mut seen = std::collections::HashSet::from([key(main)]);
    let rest = out.split_off(1);
    out.extend(rest.into_iter().filter(|p| p.is_dir() && seen.insert(key(p))));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_claudebox_container_and_configured_folders_once() {
        let t = std::env::temp_dir().join(format!("th-roots-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&t);
        let main = t.join("home/.claude/projects");
        let cb = t.join("home/.claudebox/projects/app-1a2b/1/.claude/projects");
        let cont = t.join("home/.quotavore/containers");
        let extra = t.join("other/.claude");
        for d in [&main, &cb, &cont.join("web"), &extra.join("projects")] {
            std::fs::create_dir_all(d).unwrap();
        }
        // a ClaudeBox slot that never ran has no projects folder yet: skipped
        std::fs::create_dir_all(t.join("home/.claudebox/projects/app-1a2b/2")).unwrap();
        let got = roots_from(&main, &t.join("home"), &cont, &[extra.clone(), main.clone(), t.join("missing")]);
        assert_eq!(got, vec![main.clone(), cb, cont.join("web"), extra.join("projects")]);
        let _ = std::fs::remove_dir_all(&t);
    }
}

pub fn live_sessions_dir() -> PathBuf {
    claude_dir().join("sessions")
}

pub fn claude_settings() -> PathBuf {
    claude_dir().join("settings.json")
}

/// Our own data: `$QUOTAVORE_HOME`, else the platform's local data dir (macOS: ~/Library/Application Support/quotavore, Linux: ~/.local/share/quotavore,
/// Windows: %LOCALAPPDATA%\quotavore).
pub fn quotavore_home() -> PathBuf {
    explicit_home().unwrap_or_else(|| data_dir().join("quotavore"))
}

fn explicit_home() -> Option<PathBuf> {
    env_dir("QUOTAVORE_HOME")
}

fn data_dir() -> PathBuf {
    dirs::data_local_dir().unwrap_or_else(|| home().join(".local").join("share"))
}

/// Where Quotavore kept its data until 0.10, as Tokenhog, for `quotavore migrate` (None with an
/// explicit home: that stays put).
pub fn legacy_home() -> Option<PathBuf> {
    explicit_home().is_none().then(|| data_dir().join("tokenhog"))
}


/// One-time move of data written before the rename (`.../wmta/wmta.db` -> `.../quotavore/quotavore.db`).
/// Only for the default location; an explicit `$QUOTAVORE_HOME` is left alone. Returns what moved.
pub fn migrate_legacy_home() -> Option<PathBuf> {
    if explicit_home().is_some() {
        return None;
    }
    let new = quotavore_home();
    let old = new.parent()?.join("wmta");
    if new.exists() || !old.is_dir() {
        return None;
    }
    std::fs::rename(&old, &new).ok()?;
    for suffix in ["", "-wal", "-shm"] {
        let from = new.join(format!("wmta.db{suffix}"));
        if from.exists() {
            let _ = std::fs::rename(&from, new.join(format!("quotavore.db{suffix}")));
        }
    }
    Some(old)
}

pub fn spool_dir() -> PathBuf {
    quotavore_home().join("spool")
}

pub fn meter_spool() -> PathBuf {
    spool_dir().join("meter.ndjson")
}

/// The spool moved aside once read (`Ingestor::ingest_spool`), until nothing writes to it any more.
pub fn meter_spool_old() -> PathBuf {
    spool_dir().join("meter.ndjson.1")
}

/// The merged account-wide meter every status line displays.
pub fn current_meter() -> PathBuf {
    quotavore_home().join("meter.current.json")
}

pub fn db_path() -> PathBuf {
    quotavore_home().join("quotavore.db")
}

pub fn config_path() -> PathBuf {
    quotavore_home().join("config.json")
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
    dirs.into_iter().map(|d| d.join("Quotavore.app/Contents/MacOS/quotavore-app")).find(|p| p.is_file())
}

/// Is `word` (a piece of a command line) this program?
pub fn names_us(word: &str) -> bool {
    matches!(word, "quotavore" | "quotavore.exe")
}

/// The `quotavore` command line: this process if it is quotavore, else where the installer puts it
/// (`~/.local/bin`), else `cargo install`'s `~/.cargo/bin`, else PATH. A GUI app's PATH is minimal,
/// so the fixed places come first.
pub fn cli() -> Option<PathBuf> {
    let name = if cfg!(windows) { "quotavore.exe" } else { "quotavore" };
    let me = std::env::current_exe().ok().and_then(|e| e.canonicalize().ok());
    me.filter(|e| e.file_stem().is_some_and(|n| n == "quotavore"))
        .or_else(|| {
            let local = if cfg!(windows) {
                dirs::data_local_dir().map(|d| d.join("Programs").join("quotavore"))
            } else {
                Some(home().join(".local").join("bin"))
            };
            [local, Some(home().join(".cargo").join("bin"))].into_iter().flatten().map(|d| d.join(name)).find(|p| p.is_file())
        })
        .or_else(|| std::env::var_os("PATH").and_then(|path| std::env::split_paths(&path).map(|d| d.join(name)).find(|p| p.is_file())))
}

/// The user's Downloads folder, if there is one.
pub fn downloads_dir() -> Option<PathBuf> {
    dirs::download_dir().filter(|d| d.is_dir())
}

/// Opens a regular file, never through a link: a container sharing its transcripts could swap
/// one for a link to any file between a check and the open, so the file actually opened is
/// compared with what the path held before.
pub fn open_no_link(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    let refuse = || std::io::Error::new(std::io::ErrorKind::InvalidInput, "not a regular file");
    let before = std::fs::symlink_metadata(path)?;
    if !before.file_type().is_file() {
        return Err(refuse());
    }
    let f = open_nonblocking(path)?;
    let after = f.metadata()?;
    #[cfg(unix)]
    let same = {
        use std::os::unix::fs::MetadataExt;
        before.dev() == after.dev() && before.ino() == after.ino()
    };
    #[cfg(not(unix))]
    let same = true;
    if !after.is_file() || !same {
        return Err(refuse());
    }
    Ok(f)
}

/// Opens for reading without waiting: a FIFO swapped in for a file opens at once instead of
/// blocking until a writer comes (the caller then sees it isn't a regular file).
fn open_nonblocking(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    let mut open = std::fs::OpenOptions::new();
    open.read(true);
    #[cfg(any(target_os = "macos", all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64", target_arch = "x86", target_arch = "arm", target_arch = "riscv64"))))]
    {
        use std::os::unix::fs::OpenOptionsExt;
        #[cfg(target_os = "macos")]
        const O_NONBLOCK: i32 = 0x0004;
        #[cfg(target_os = "linux")]
        const O_NONBLOCK: i32 = 0o4000;
        open.custom_flags(O_NONBLOCK);
    }
    open.open(path)
}

/// Reads a regular file of at most `max` bytes. Links are followed (a settings.json kept with
/// your dotfiles), but a FIFO, device or socket is never read: opening a FIFO blocks until a
/// writer comes, and /dev/zero never ends. The file is opened non-blocking and checked again
/// once open, so swapping one in after the first check doesn't help. A missing file is NotFound.
pub fn read_regular(path: &std::path::Path, max: u64) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    let refuse = |what: &str| std::io::Error::new(std::io::ErrorKind::InvalidInput, format!("{}: {what}", path.display()));
    if !std::fs::metadata(path)?.is_file() {
        return Err(refuse("not a regular file"));
    }
    let f = open_nonblocking(path)?;
    if !f.metadata()?.is_file() {
        return Err(refuse("not a regular file"));
    }
    let mut buf = Vec::new();
    f.take(max.saturating_add(1)).read_to_end(&mut buf)?;
    if buf.len() as u64 > max {
        return Err(refuse("too big"));
    }
    Ok(buf)
}

/// A path as one word in a hook command (Claude Code runs hooks with a POSIX shell, Git Bash on
/// Windows): left bare when it's plainly safe, else single-quoted with any quote in it escaped,
/// so a folder named `it's $HOME` can't break or change the command.
pub fn shell_arg(s: &str) -> String {
    // Windows: no `\\?\` prefix (Git Bash doesn't understand it) and forward slashes, which
    // both Windows and the shell read as separators (a backslash is an escape to the shell)
    let fixed;
    let s = if cfg!(windows) {
        fixed = s.strip_prefix(r"\\?\UNC\").map(|r| format!("//{r}")).unwrap_or_else(|| s.strip_prefix(r"\\?\").unwrap_or(s).to_owned()).replace('\\', "/");
        fixed.as_str()
    } else {
        s
    };
    if !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || "/\\._-+:@%,=".contains(c)) {
        s.to_owned()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

#[cfg(test)]
mod shell_arg_tests {
    #[test]
    fn quotes_what_needs_it() {
        assert_eq!(super::shell_arg("/usr/local/bin/quotavore"), "/usr/local/bin/quotavore");
        assert_eq!(super::shell_arg("/Users/a b/quotavore"), "'/Users/a b/quotavore'");
        assert_eq!(super::shell_arg("/x/it's $(id)/t"), "'/x/it'\\''s $(id)/t'");
    }

    #[cfg(windows)]
    #[test]
    fn windows_paths_lose_the_long_prefix_and_backslashes() {
        assert_eq!(super::shell_arg(r"\\?\C:\Users\a\quotavore.exe"), "C:/Users/a/quotavore.exe");
        assert_eq!(super::shell_arg(r"C:\Program Files\t.exe"), "'C:/Program Files/t.exe'");
    }

    #[cfg(unix)]
    #[test]
    fn opens_files_but_not_links() {
        let d = std::env::temp_dir().join(format!("th-nolink-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("a.jsonl"), "x").unwrap();
        std::os::unix::fs::symlink(d.join("a.jsonl"), d.join("b.jsonl")).unwrap();
        assert!(super::open_no_link(&d.join("a.jsonl")).is_ok());
        assert!(super::open_no_link(&d.join("b.jsonl")).is_err());
        assert!(super::open_no_link(&d).is_err());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[cfg(unix)]
    #[test]
    fn reads_regular_files_only_and_never_waits_on_a_fifo() {
        let d = std::env::temp_dir().join(format!("th-regular-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("a.json"), "{}").unwrap();
        std::os::unix::fs::symlink(d.join("a.json"), d.join("b.json")).unwrap();
        assert!(std::process::Command::new("mkfifo").arg(d.join("f.json")).status().unwrap().success());
        assert_eq!(super::read_regular(&d.join("a.json"), 10).unwrap(), b"{}");
        assert_eq!(super::read_regular(&d.join("b.json"), 10).unwrap(), b"{}", "links are followed");
        assert!(super::read_regular(&d.join("a.json"), 1).is_err(), "too big");
        assert_eq!(super::read_regular(&d.join("none.json"), 10).unwrap_err().kind(), std::io::ErrorKind::NotFound);
        let (tx, rx) = std::sync::mpsc::channel();
        let (fifo, zero) = (d.join("f.json"), std::path::PathBuf::from("/dev/zero"));
        std::thread::spawn(move || {
            let _ = tx.send((super::read_regular(&fifo, 10).is_err(), super::read_regular(&zero, 10).is_err(), super::open_no_link(&fifo).is_err()));
        });
        assert_eq!(rx.recv_timeout(std::time::Duration::from_secs(10)).expect("blocked on a FIFO"), (true, true, true));
        let _ = std::fs::remove_dir_all(&d);
    }
}
