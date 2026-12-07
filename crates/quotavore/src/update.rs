//! `quotavore update`: install the latest release with its own installer (every file checked against
//! the release's checksums), where this Quotavore and its app already are, then restart the agent.
//! The agent does the same by itself with `update.auto` (see `auto_tick`).

use anyhow::{bail, Context, Result};
use std::path::PathBuf;
use std::process::Command;

use quotavore_core::update::{self, REPO};

/// Where the menu bar app is installed, if it is.
fn app_dir() -> Option<PathBuf> {
    if !cfg!(target_os = "macos") {
        return None;
    }
    let home = std::env::var_os("HOME").map(PathBuf::from)?;
    [PathBuf::from("/Applications"), home.join("Applications")].into_iter().find(|d| d.join("Quotavore.app").is_dir())
}

/// A new folder only this user can open, with a name nobody can guess: on a shared machine /tmp is
/// everyone's, and a folder another user made (or swapped in) could hand `sh` their script.
fn private_dir() -> Result<PathBuf> {
    let base = std::env::temp_dir();
    for _ in 0..8 {
        let name: [u8; 12] = quotavore_core::wire::random_bytes();
        let d = base.join(format!("quotavore-update-{}", name.iter().map(|b| format!("{b:02x}")).collect::<String>()));
        let mut b = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            b.mode(0o700);
        }
        match b.create(&d) {
            Ok(()) => return Ok(d),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e).with_context(|| format!("making {}", d.display())),
        }
    }
    bail!("couldn't make a private folder for the download")
}

/// Run the release's installer for `version` (files only, no setup questions).
fn install(version: &str) -> Result<()> {
    if cfg!(windows) {
        bail!("on Windows, download quotavore-x86_64-pc-windows-msvc.zip from https://github.com/{REPO}/releases/tag/v{version} \
               and replace quotavore.exe (then `quotavore agent restart`)");
    }
    let exe = std::env::current_exe().context("can't tell where this quotavore is")?;
    let exe = std::fs::canonicalize(&exe).unwrap_or(exe);
    let bin_dir = exe.parent().context("can't tell where this quotavore is")?.to_path_buf();
    let tmp = private_dir()?;
    let script = tmp.join("install.sh");
    let url = format!("https://github.com/{REPO}/releases/download/v{version}/install.sh");
    let got = Command::new("curl").args(["-fsSL", "--proto", "=https", "-o"]).arg(&script).arg(&url).status()
        .context("curl is needed to download the update")?;
    anyhow::ensure!(got.success(), "couldn't download the installer for {version}");
    let mut sh = Command::new("sh");
    sh.arg(&script).args(["--version", &format!("v{version}"), "--no-setup"]).env("QUOTAVORE_BIN_DIR", &bin_dir).env("QUOTAVORE_UPDATING", "1")
        // the agent is restarted once, by `run` or the agent itself, not by the installer too
        .env("QUOTAVORE_RELOADS", "1").current_dir(&tmp);
    match app_dir() {
        Some(d) => {
            sh.env("QUOTAVORE_APP_DIR", d);
        }
        None => {
            sh.arg("--no-app");
        }
    }
    let ok = sh.status().context("running the installer")?.success();
    let _ = std::fs::remove_dir_all(&tmp);
    anyhow::ensure!(ok, "the installer stopped; nothing was replaced unless it said so");
    Ok(())
}

/// `quotavore update [--check] [--yes] [--to VERSION]`.
pub fn run(check: bool, yes: bool, no_restart: bool, to: Option<String>) -> Result<()> {
    let cfg = quotavore_core::config::load();
    let now = chrono::Utc::now().timestamp();
    // the main machine (or one on its own) asks GitHub; a paired machine knows what its main one told it
    if cfg.get("hub").is_none() {
        if let Err(e) = update::check_now(now) {
            eprintln!("couldn't ask GitHub for the latest release ({e:#}); using what was known");
        }
    }
    let here = update::current();
    let latest = update::latest();
    let plugin = update::plugin().map(|p| p.0);
    let lines = update::behind(Some(here), plugin.as_deref(), latest.as_deref());
    println!("Quotavore {here} here; latest release: {}", latest.as_deref().unwrap_or("unknown"));
    if let Some(p) = &plugin {
        println!("Claude Code plugin here: {p}");
    }
    for l in &lines {
        if l.starts_with("the Claude Code plugin") {
            println!("  {l}: in Claude Code run /plugin (or `claude plugin update quotavore@quotavore`), then restart Claude Code");
        }
    }
    if let Some(t) = &to {
        anyhow::ensure!(update::parse(t).is_some(), "--to takes a release version like 0.8.0");
    }
    let Some(target) = to.map(|t| t.trim_start_matches('v').to_owned()).or_else(update::available) else {
        println!("Quotavore is up to date.");
        return Ok(());
    };
    if check {
        println!("Quotavore {target} is out: `quotavore update` installs it.");
        return Ok(());
    }
    if !yes {
        use std::io::{BufRead, IsTerminal, Write};
        if !std::io::stdin().is_terminal() {
            bail!("Quotavore {target} is out; run `quotavore update --yes` to install it");
        }
        print!("Install Quotavore {target}? It's checked against the release's checksums, and your data stays. [Y/n] ");
        std::io::stdout().flush()?;
        let mut a = String::new();
        std::io::stdin().lock().read_line(&mut a)?;
        if !matches!(a.trim(), "" | "y" | "Y" | "yes" | "Yes") {
            println!("Not updated.");
            return Ok(());
        }
    }
    if let Err(e) = install(&target) {
        let mut s = update::state();
        s["failed"] = serde_json::json!({ "version": target, "error": format!("{e:#}") });
        let _ = quotavore_core::config::write_json_atomic(&quotavore_core::paths::quotavore_home().join("update.json"), &s);
        return Err(e);
    }
    let mut s = update::state();
    if s.as_object_mut().and_then(|o| o.remove("failed")).is_some() {
        let _ = quotavore_core::config::write_json_atomic(&quotavore_core::paths::quotavore_home().join("update.json"), &s);
    }
    if !no_restart && quotavore_core::service::installed() {
        quotavore_core::service::reload()?;
        println!("The agent restarted on {target}.");
    }
    println!("Updated to Quotavore {target}.");
    Ok(())
}

/// The agent, hourly: ask GitHub when it's due (main machine only), and with `update.auto` install a
/// newer release (once a day at most per version). Returns true when it installed one; the login
/// service is then asked to restart the agent on it.
pub fn auto_tick() -> bool {
    let cfg = quotavore_core::sync::refresh();
    let now = chrono::Utc::now().timestamp();
    if update::check_due(&cfg, now) {
        match update::check_now(now) {
            Ok(v) if update::newer(&v, update::current()) => eprintln!("quotavore agent: Quotavore {v} is out"),
            Ok(_) => {}
            Err(e) => eprintln!("quotavore agent: checking for a new version: {e:#}"),
        }
    }
    let Some(target) = update::available() else { return false };
    if cfg!(windows) || !quotavore_core::service::installed() || !quotavore_core::prefs::Prefs::from_value(cfg).bool("update.auto") {
        return false;
    }
    let mut s = update::state();
    let tried = s.get("tried").and_then(|t| t.get(&target)).and_then(serde_json::Value::as_i64);
    if tried.is_some_and(|t| now - t < update::CHECK_EVERY_S) {
        return false;
    }
    s["tried"] = serde_json::json!({ &target: now });
    let _ = quotavore_core::config::write_json_atomic(&quotavore_core::paths::quotavore_home().join("update.json"), &s);
    eprintln!("quotavore agent: installing Quotavore {target} (update.auto)");
    let Ok(exe) = std::env::current_exe() else { return false };
    // in a process group of its own: the installer reloads the login service, which stops this agent
    // and everything in its group
    let mut cmd = Command::new(exe);
    cmd.args(["update", "--yes", "--no-restart"]);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    match cmd.status() {
        Ok(st) if st.success() => {
            eprintln!("quotavore agent: updated to {target}; restarting");
            if let Err(e) = quotavore_core::service::reload_detached() {
                eprintln!("quotavore agent: restarting: {e:#}");
            }
            true
        }
        Ok(st) => {
            eprintln!("quotavore agent: the update to {target} failed ({st}); trying again tomorrow");
            false
        }
        Err(e) => {
            eprintln!("quotavore agent: the update to {target} failed ({e}); trying again tomorrow");
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_download_folder_is_new_unguessable_and_private() {
        let (a, b) = (private_dir().unwrap(), private_dir().unwrap());
        assert_ne!(a, b);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&a).unwrap().permissions().mode() & 0o777, 0o700);
        }
        let _ = (std::fs::remove_dir(&a), std::fs::remove_dir(&b));
    }
}
