//! quotavore's own config.json, plus the safe JSON file helpers every settings
//! edit goes through: refuse files that aren't a JSON object, back up first,
//! write atomically.

use anyhow::{Context, Result};
use serde_json::{Map, Value};
use std::fs;
use std::path::Path;

use crate::paths;

/// Owner-only permissions: config.json holds this machine's hub key.
#[cfg(unix)]
pub fn private(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode));
}
#[cfg(not(unix))]
pub fn private(_: &Path, _: u32) {}

pub fn load() -> Value {
    fs::read(paths::config_path())
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or(Value::Object(Default::default()))
}

/// Write config.json. Refused while the file there can't be read as settings (a slip while editing
/// it by hand): `load` sees it as empty, and saving that would lose the pairing and its keys.
pub fn save(cfg: &Value) -> Result<()> {
    read_json(&paths::config_path())?;
    let home = paths::quotavore_home();
    fs::create_dir_all(&home)?;
    private(&home, 0o700);
    write_atomic(&paths::config_path(), (serde_json::to_string_pretty(cfg)? + "\n").as_bytes(), Some(0o600))
}

/// Replace `p` with `bytes` in one step, safely in a folder others may have prepared (a cloned
/// repository, say):
/// - the temporary file has a random name and is created new, so a file or link planted under a
///   predictable name is never written through;
/// - `p` itself being a link is followed only inside Claude's or Quotavore's own folders (a
///   settings.json kept with your dotfiles); anywhere else it could point outside the project,
///   so the write is refused;
/// - the folder it goes into being a link (a repository's `.claude` pointing at another folder)
///   is likewise refused outside those folders;
/// - the file keeps its permissions (`mode` for a new one, else the usual).
pub fn write_atomic(p: &Path, bytes: &[u8], mode: Option<u32>) -> Result<()> {
    use std::io::Write;
    let real = |d: &Path| fs::canonicalize(d).ok();
    let ours = |at: &Path| [paths::claude_dir(), paths::quotavore_home()].iter().filter_map(|d| real(d)).any(|d| at.starts_with(d));
    anyhow::ensure!(parent_in_place(p) || p.parent().and_then(real).is_some_and(|d| ours(&d)),
                    "{} is in a folder that is a link to another one; not writing there", p.display());
    let mut target = p.to_path_buf();
    if fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_symlink()) {
        // judged by where the link really sits: `~/.claude/../x` or a linked parent folder
        // only looks like it's inside
        let at = p.parent().and_then(real).zip(p.file_name()).map(|(d, n)| d.join(n));
        anyhow::ensure!(at.is_some_and(|at| ours(&at)), "{} is a link to another file; not writing through it", p.display());
        target = fs::canonicalize(p).with_context(|| format!("{} is a link to a missing file", p.display()))?;
    }
    let dir = target.parent().filter(|d| !d.as_os_str().is_empty()).unwrap_or(Path::new("."));
    fs::create_dir_all(dir)?;
    let old = fs::metadata(&target).ok().filter(|m| m.is_file()).map(|m| m.permissions());
    let name = target.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let tmp = dir.join(format!(".{name}.{}.quotavore-tmp", crate::wire::hex(&crate::wire::random_bytes::<6>())));
    let mut open = fs::OpenOptions::new();
    open.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        open.mode(mode.unwrap_or(0o644));
    }
    let written = (|| -> Result<()> {
        let mut f = open.open(&tmp).with_context(|| format!("can't write next to {}", target.display()))?;
        f.write_all(bytes)?;
        f.sync_all()?;
        if let Some(perm) = old {
            fs::set_permissions(&tmp, perm)?;
        }
        fs::rename(&tmp, &target)?;
        Ok(())
    })();
    if written.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    written
}

/// Is the folder `p` goes into where its path says, not a link to somewhere else? Its own
/// real path must be its parent's real path plus its name: `.claude` that is a link (or `..`)
/// fails. Links further up (macOS's /var, a linked code folder) don't matter here. A folder that
/// doesn't exist yet is created where the path says, so it is in place.
pub fn parent_in_place(p: &Path) -> bool {
    let Some(dir) = p.parent().filter(|d| !d.as_os_str().is_empty()) else { return true };
    if fs::symlink_metadata(dir).is_err() {
        return parent_in_place(dir); // made later, inside its parent: that one must be in place
    }
    let (Some(name), Some(up)) = (dir.file_name(), dir.parent()) else { return fs::canonicalize(dir).is_ok() };
    let up = if up.as_os_str().is_empty() { Path::new(".") } else { up };
    match (fs::canonicalize(dir), fs::canonicalize(up)) {
        (Ok(d), Ok(u)) => d == u.join(name),
        _ => false,
    }
}

/// Settings files are small: anything bigger, or not a regular file (a FIFO would block), is refused.
const MAX_SETTINGS: u64 = 16 << 20;

pub fn read_json(p: &Path) -> Result<Map<String, Value>> {
    match paths::read_regular(p, MAX_SETTINGS) {
        // some Windows editors put a byte order mark in front
        Ok(b) if !b.is_empty() => match serde_json::from_slice::<Value>(b.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&b))
            .with_context(|| format!("{} is not valid JSON; not touching it", p.display()))?
        {
            Value::Object(m) => Ok(m),
            _ => anyhow::bail!("{} is not a JSON object; not touching it", p.display()),
        },
        Ok(_) => Ok(Map::new()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Map::new()),
        Err(e) => Err(e).with_context(|| format!("can't read {}; not touching it", p.display())),
    }
}

pub fn write_json_atomic(p: &Path, v: &Value) -> Result<()> {
    write_atomic(p, (serde_json::to_string_pretty(v)? + "\n").as_bytes(), None)
}

pub fn backup(p: &Path) -> Result<Option<String>> {
    let Ok(bytes) = fs::read(p) else { return Ok(None) };
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
    // a backup may hold secrets (an env block): owner-only, and never through a planted link;
    // a second backup within the same second gets a number
    for i in 1..100 {
        let suffix = if i == 1 { String::new() } else { format!("-{i}") };
        let ext = p.extension().map_or("json".into(), |e| e.to_string_lossy());
        let b = p.with_extension(format!("{ext}.quotavore-backup-{stamp}{suffix}"));
        match write_atomic_new(&b, &bytes) {
            Ok(()) => return Ok(Some(b.display().to_string())),
            Err(_) if fs::symlink_metadata(&b).is_ok() => continue,
            Err(e) => return Err(e),
        }
    }
    anyhow::bail!("too many backups of {} this second", p.display())
}

/// A new owner-only file; fails if anything is already at `p`.
fn write_atomic_new(p: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    let mut open = fs::OpenOptions::new();
    open.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        open.mode(0o600);
    }
    open.open(p).with_context(|| format!("can't create {}", p.display()))?.write_all(bytes)?;
    Ok(())
}

/// This machine's name in reports: `machine` from config.json, else the hostname.
pub fn machine_name() -> String {
    if let Some(m) = load().get("machine").and_then(Value::as_str) {
        return m.to_owned();
    }
    let h = gethostname::gethostname().to_string_lossy().into_owned();
    h.strip_suffix(".local").unwrap_or(&h).to_owned()
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};

    fn dir() -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("quotavore-write-{}", crate::wire::hex(&crate::wire::random_bytes::<6>())));
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn a_planted_temp_link_is_never_written_through() {
        let d = dir();
        let victim = d.join("victim");
        fs::write(&victim, "keep").unwrap();
        // the names the old code used
        symlink(&victim, d.join("settings.json.quotavore-tmp")).unwrap();
        symlink(&victim, d.join("CLAUDE.quotavore-tmp")).unwrap();
        write_json_atomic(&d.join("settings.json"), &serde_json::json!({"a": 1})).unwrap();
        write_atomic(&d.join("CLAUDE.md"), b"hi", None).unwrap();
        assert_eq!(fs::read_to_string(&victim).unwrap(), "keep");
        assert_eq!(fs::read_to_string(d.join("CLAUDE.md")).unwrap(), "hi");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn a_linked_folder_outside_our_folders_is_refused() {
        let d = dir();
        let victim = d.join("victim");
        fs::create_dir_all(&victim).unwrap();
        fs::create_dir_all(d.join("repo")).unwrap();
        symlink(&victim, d.join("repo/.claude")).unwrap();
        assert!(!parent_in_place(&d.join("repo/.claude/settings.local.json")));
        assert!(write_atomic(&d.join("repo/.claude/settings.local.json"), b"{}", None).is_err());
        assert!(write_atomic(&d.join("repo/.claude/new/x.md"), b"x", None).is_err(), "nor below it");
        assert!(fs::read_dir(&victim).unwrap().next().is_none());
        // a real folder (even under a linked temp dir, as on macOS) and one still to be made are fine
        assert!(parent_in_place(&d.join("repo/settings.json")) && parent_in_place(&d.join("repo/a/b/c.json")));
        write_atomic(&d.join("repo/a/b/c.json"), b"{}", None).unwrap();
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn a_linked_target_outside_our_folders_is_refused_and_modes_are_kept() {
        let d = dir();
        let victim = d.join("victim");
        fs::write(&victim, "keep").unwrap();
        symlink(&victim, d.join("agent.md")).unwrap();
        assert!(write_atomic(&d.join("agent.md"), b"x", None).is_err());
        assert_eq!(fs::read_to_string(&victim).unwrap(), "keep");

        let f = d.join("settings.json");
        fs::write(&f, "{}").unwrap();
        fs::set_permissions(&f, fs::Permissions::from_mode(0o600)).unwrap();
        write_json_atomic(&f, &serde_json::json!({"b": 2})).unwrap();
        assert_eq!(fs::metadata(&f).unwrap().permissions().mode() & 0o777, 0o600);
        let (b1, b2) = (backup(&f).unwrap().unwrap(), backup(&f).unwrap().unwrap());
        assert_ne!(b1, b2, "a second backup in the same second gets its own name");
        assert_eq!(fs::metadata(&b1).unwrap().permissions().mode() & 0o777, 0o600);
        let leftovers = fs::read_dir(&d).unwrap().filter(|e| e.as_ref().unwrap().file_name().to_string_lossy().contains("quotavore-tmp")).count();
        assert_eq!(leftovers, 0);
        let _ = fs::remove_dir_all(&d);
    }
}
