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
    let done = run_installer(version, &tmp, &bin_dir);
    let _ = std::fs::remove_dir_all(&tmp);
    done
}

fn run_installer(version: &str, tmp: &std::path::Path, bin_dir: &std::path::Path) -> Result<()> {
    let script = tmp.join("install.sh");
    // the installer checks everything it downloads; it's checked itself before it runs
    for name in ["install.sh", "SHA256SUMS"] {
        let url = format!("https://github.com/{REPO}/releases/download/v{version}/{name}");
        let got = Command::new("curl").args(["-fsSL", "--proto", "=https", "--max-time", "120", "-o"]).arg(tmp.join(name)).arg(&url).status()
            .context("curl is needed to download the update")?;
        anyhow::ensure!(got.success(), "couldn't download the installer for {version}");
    }
    let sums = std::fs::read_to_string(tmp.join("SHA256SUMS"))?;
    anyhow::ensure!(listed_sum(&sums, "install.sh").is_some_and(|s| s == quotavore_core::wire::sha256_hex(&std::fs::read(&script).unwrap_or_default())),
        "the installer for {version} doesn't match its checksum; nothing was installed");
    let mut sh = Command::new("sh");
    sh.arg(&script).args(["--version", &format!("v{version}"), "--no-setup"]).env("QUOTAVORE_BIN_DIR", bin_dir).env("QUOTAVORE_UPDATING", "1")
        // the agent is restarted once, by `run` or the agent itself, not by the installer too
        .env("QUOTAVORE_RELOADS", "1").current_dir(tmp);
    match app_dir() {
        Some(d) => {
            sh.env("QUOTAVORE_APP_DIR", d);
        }
        None => {
            sh.arg("--no-app");
        }
    }
    let ok = sh.status().context("running the installer")?.success();
    anyhow::ensure!(ok, "the installer stopped; nothing was replaced unless it said so");
    Ok(())
}

/// The checksum SHA256SUMS lists for `name`.
fn listed_sum<'a>(sums: &'a str, name: &str) -> Option<&'a str> {
    sums.lines().filter_map(|l| l.split_once(char::is_whitespace)).find(|(_, n)| n.trim_start().trim_start_matches('*') == name).map(|(s, _)| s)
}

/// Run `claude` with `args`, for at most `limit`: (it succeeded, the last line it printed).
fn claude(claude: &std::path::Path, args: &[&str], limit: std::time::Duration) -> Result<(bool, String)> {
    let (ok, said) = claude_all(claude, args, limit)?;
    Ok((ok, said.lines().map(str::trim).filter(|l| !l.is_empty()).last().unwrap_or("").chars().take(200).collect()))
}

/// Run `claude` with `args`, for at most `limit`: (it succeeded, everything it printed).
fn claude_all(claude: &std::path::Path, args: &[&str], limit: std::time::Duration) -> Result<(bool, String)> {
    let tmp = private_dir()?;
    let out = tmp.join("out");
    let f = std::fs::File::create(&out)?;
    let mut child = Command::new(claude).args(args).stdin(std::process::Stdio::null())
        .stdout(f.try_clone()?).stderr(f).spawn().context("starting claude")?;
    let start = std::time::Instant::now();
    let status = loop {
        if let Some(s) = child.try_wait()? {
            break Some(s);
        }
        if start.elapsed() > limit {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    };
    let said = std::fs::read_to_string(&out).unwrap_or_default();
    let _ = std::fs::remove_dir_all(&tmp);
    match status {
        Some(s) => Ok((s.success(), said)),
        None => Ok((false, "it took too long".into())),
    }
}

/// Bring the Claude Code plugin up to date with Claude Code's own commands: refresh the Quotavore
/// marketplace (Claude Code only looks at it when auto-update is on for it, which a marketplace
/// can't turn on), then update the plugin. It takes effect when Claude Code next starts.
///
/// A plugin that came from the claude.ai account (`quotavore@synced`) only changes when claude.ai
/// fetches the marketplace again, which it may not do by itself. So where the plugin isn't
/// installed from the marketplace here, this adds the marketplace and installs it: Claude Code loads
/// a copy installed on the machine in place of the synced one with the same name, and from then on
/// this keeps it current.
pub fn update_plugin() -> Result<()> {
    let bin = quotavore_core::smarttrim::claude_bin().context("Claude Code's `claude` command isn't on this machine")?;
    let limit = std::time::Duration::from_secs(120);
    let listed = |args: &[&str], key: &str, want: &str| -> Result<bool> {
        let (ok, out) = claude_all(&bin, args, limit)?;
        anyhow::ensure!(ok, "`claude {}` failed", args.join(" "));
        Ok(has_entry(&out, key, want))
    };
    let (ok, said) = if listed(&["plugin", "marketplace", "list", "--json"], "name", "quotavore")? {
        claude(&bin, &["plugin", "marketplace", "update", "quotavore"], limit)?
    } else {
        claude(&bin, &["plugin", "marketplace", "add", MARKETPLACE], limit)?
    };
    anyhow::ensure!(ok, "refreshing the Quotavore marketplace: {said}");
    let (ok, said) = if listed(&["plugin", "list", "--json"], "id", "quotavore@quotavore")? {
        claude(&bin, &["plugin", "update", "quotavore@quotavore"], limit)?
    } else {
        claude(&bin, &["plugin", "install", "quotavore@quotavore"], limit)?
    };
    anyhow::ensure!(ok, "updating the plugin: {said}");
    Ok(())
}

/// Where the plugin is published: the marketplace in Quotavore's own repository.
const MARKETPLACE: &str = "Igor-G/quotavore";

/// Whether `claude … list --json` output (a JSON array of objects) has one whose `key` is `want`.
fn has_entry(json: &str, key: &str, want: &str) -> bool {
    let start = json.find('[').unwrap_or(0);
    serde_json::from_str::<serde_json::Value>(&json[start..])
        .ok()
        .and_then(|v| v.as_array().cloned())
        .is_some_and(|a| a.iter().any(|e| e.get(key).and_then(serde_json::Value::as_str) == Some(want)))
}

/// Say what happened to the plugin, and what's left to do.
fn plugin_now(target: &str) {
    match update_plugin() {
        Ok(()) => println!("The Claude Code plugin updated to {target}: it's used from the next time Claude Code starts (or /reload-plugins)."),
        Err(e) => println!("Couldn't update the Claude Code plugin ({e:#}): the agent tries again within a day, or in Claude Code run /plugin, then restart Claude Code."),
    }
}

/// `quotavore update [--check] [--yes] [--to VERSION]`.
pub fn run(check: bool, yes: bool, no_restart: bool, to: Option<String>) -> Result<()> {
    let cfg = quotavore_core::config::load();
    let now = chrono::Utc::now().timestamp();
    // the main machine (or one on its own) asks GitHub; a paired machine knows what its main one told it
    let mut asked = true;
    if cfg.get("hub").is_none() {
        if let Err(e) = update::check_now(now) {
            asked = false;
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
    let plugin_behind = lines.iter().find(|l| l.starts_with("the Claude Code plugin"));
    if let Some(l) = plugin_behind {
        println!("  {l}{}", if check { ": `quotavore update` updates it" } else { "" });
    }
    let plugin_target = latest.clone().unwrap_or_else(|| here.to_owned());
    if let Some(t) = &to {
        anyhow::ensure!(update::parse(t).is_some(), "--to takes a release version like 0.8.0");
    }
    let Some(target) = to.map(|t| t.trim_start_matches('v').to_owned()).or_else(update::available) else {
        println!("{}", if asked { "Quotavore is up to date." } else { "Couldn't tell whether there's a newer one: try again when you're online." });
        if plugin_behind.is_some() && !check {
            plugin_now(&plugin_target);
        }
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
    if plugin_behind.is_some() {
        plugin_now(&plugin_target);
    }
    Ok(())
}

/// The agent, hourly: ask GitHub when it's due (main machine only), and with `update.auto` install a
/// newer release (once a day at most per version). An update the main machine asked for installs
/// whatever `update.auto` says, and a new ask tries again at once. Returns true when it installed
/// one; the login service is then asked to restart the agent on it. When an ask can't be done, the
/// next batch tells the main machine why (`update::note_failed`).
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
    // Quotavore here is current: the plugin follows it, update.auto or not (it's the version the
    // user already installed, and a plugin from the claude.ai account can't follow by itself)
    let Some(target) = update::available() else {
        auto_plugin(now);
        return false;
    };
    let asked = update::asked();
    if asked.is_none() && !quotavore_core::prefs::Prefs::from_value(cfg).bool("update.auto") {
        return false;
    }
    let cant = if cfg!(windows) {
        Some("Quotavore doesn't update itself on Windows yet: run quotavore update there")
    } else if !quotavore_core::service::installed() {
        Some("its agent doesn't run as a login service (quotavore agent install), so it can't restart on a new version: run quotavore update there")
    } else {
        None
    };
    if let Some(why) = cant {
        if asked.is_some() {
            update::note_failed(&target, Some(why), now);
        }
        return false;
    }
    let mut s = update::state();
    let tried = s.get("tried").and_then(|t| t.get(&target)).and_then(serde_json::Value::as_i64);
    if tried.is_some_and(|t| now - t < update::CHECK_EVERY_S && asked.as_ref().is_none_or(|(_, at)| *at <= t)) {
        return false;
    }
    s["tried"] = serde_json::json!({ &target: now });
    let _ = quotavore_core::config::write_json_atomic(&quotavore_core::paths::quotavore_home().join("update.json"), &s);
    eprintln!("quotavore agent: installing Quotavore {target} ({})", if asked.is_some() { "asked for on the main machine" } else { "update.auto" });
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
            update::note_failed(&target, None, now);
            eprintln!("quotavore agent: updated to {target}; restarting");
            if let Err(e) = quotavore_core::service::reload_detached() {
                eprintln!("quotavore agent: restarting: {e:#}");
            }
            true
        }
        Ok(st) => {
            eprintln!("quotavore agent: the update to {target} failed ({st}); trying again tomorrow");
            update::note_failed(&target, Some(&format!("the installer failed ({st}); see quotavore update there")), now);
            false
        }
        Err(e) => {
            eprintln!("quotavore agent: the update to {target} failed ({e}); trying again tomorrow");
            update::note_failed(&target, Some(&format!("the installer didn't start ({e})")), now);
            false
        }
    }
}

/// A plugin behind the Quotavore here is brought up to it by the agent, once a day per version at
/// most: it says its new version only when Claude Code next starts.
fn auto_plugin(now: i64) {
    let here = update::current();
    let plugin = update::plugin().map(|p| p.0);
    let latest = update::latest();
    if !update::behind(Some(here), plugin.as_deref(), latest.as_deref()).iter().any(|l| l.starts_with("the Claude Code plugin")) {
        return;
    }
    let target = latest.unwrap_or_else(|| here.to_owned());
    let mut s = update::state();
    if s.get("plugin_tried").and_then(|t| t.get(&target)).and_then(serde_json::Value::as_i64).is_some_and(|t| now - t < update::CHECK_EVERY_S) {
        return;
    }
    s["plugin_tried"] = serde_json::json!({ &target: now });
    let _ = quotavore_core::config::write_json_atomic(&quotavore_core::paths::quotavore_home().join("update.json"), &s);
    match update_plugin() {
        Ok(()) => eprintln!("quotavore agent: updated the Claude Code plugin to {target}; Claude Code uses it from its next start"),
        Err(e) => eprintln!("quotavore agent: updating the Claude Code plugin: {e:#}; trying again tomorrow"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_quotavore_marketplace_and_plugin_in_claudes_lists() {
        let markets = r#"[{"name":"claude-plugins-official","source":"github"},{"name":"quotavore","source":"github","repo":"Igor-G/quotavore"}]"#;
        assert!(has_entry(markets, "name", "quotavore"));
        let plugins = "Checking…\n[{\"id\":\"quotavore@synced\",\"version\":\"0.10.8\"}]";
        assert!(!has_entry(plugins, "id", "quotavore@quotavore"), "the synced copy isn't one installed here");
        assert!(has_entry(plugins, "id", "quotavore@synced"));
        assert!(!has_entry("[]", "name", "quotavore"));
        assert!(!has_entry("not json", "name", "quotavore"));
    }

    #[test]
    fn finds_a_files_checksum() {
        let sums = "aa11  quotavore-x86_64.tar.gz\nbb22  install.sh\ncc33 *other.sh\n";
        assert_eq!(listed_sum(sums, "install.sh"), Some("bb22"));
        assert_eq!(listed_sum(sums, "other.sh"), Some("cc33"));
        assert_eq!(listed_sum(sums, "sh"), None);
        assert_eq!(quotavore_core::wire::sha256_hex(b"abc"), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    }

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
