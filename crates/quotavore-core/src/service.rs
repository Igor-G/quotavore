//! `quotavore agent install|uninstall|status|restart`: run the agent at login.
//!
//! macOS: launchd LaunchAgent · Linux: systemd --user unit · Windows: Task Scheduler.
//! The service definitions are plain functions so every platform's output is
//! unit-tested on any OS; only the install step itself is platform-gated.

use anyhow::Result;
use std::path::{Path, PathBuf};

use crate::paths;

// Each platform only calls its own generator; the others stay compiled (and
// unit-tested) everywhere so a macOS developer can't silently break Linux/Windows.
pub const LABEL: &str = "dev.quotavore.agent";
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub const UNIT: &str = "quotavore-agent.service";
#[cfg_attr(not(windows), allow(dead_code))]
pub const TASK: &str = "quotavore-agent";
/// The same, as named until 0.10 (Tokenhog): `retire_legacy` removes them.
const LEGACY_LABEL: &str = "dev.tokenhog.agent";
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
const LEGACY_UNIT: &str = "tokenhog-agent.service";
#[cfg_attr(not(windows), allow(dead_code))]
const LEGACY_TASK: &str = "tokenhog-agent";

/// Env vars that change where we read/write; the service must see the same ones.
fn passthrough_env() -> Vec<(String, String)> {
    ["CLAUDE_CONFIG_DIR", "QUOTAVORE_HOME"]
        .iter()
        .filter_map(|k| std::env::var(k).ok().filter(|v| !v.is_empty()).map(|v| (k.to_string(), v)))
        .collect()
}

fn xml(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

pub fn launchd_plist(exe: &Path, log: &Path, env: &[(String, String)]) -> String {
    let env_xml = if env.is_empty() {
        String::new()
    } else {
        let kv: String = env.iter().map(|(k, v)| format!("    <key>{}</key><string>{}</string>\n", xml(k), xml(v))).collect();
        format!("  <key>EnvironmentVariables</key>\n  <dict>\n{kv}  </dict>\n")
    };
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>{LABEL}</string>
  <key>ProgramArguments</key>
  <array><string>{exe}</string><string>agent</string></array>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><dict><key>SuccessfulExit</key><false/></dict>
  <key>ThrottleInterval</key><integer>10</integer>
  <key>ProcessType</key><string>Background</string>
  <key>LowPriorityIO</key><true/>
  <key>Nice</key><integer>10</integer>
  <key>StandardOutPath</key><string>{log}</string>
  <key>StandardErrorPath</key><string>{log}</string>
{env_xml}</dict>
</plist>
"#,
        exe = xml(&exe.display().to_string()),
        log = xml(&log.display().to_string()),
    )
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn systemd_unit(exe: &Path, env: &[(String, String)]) -> String {
    let env_lines: String = env.iter().map(|(k, v)| format!("Environment=\"{k}={v}\"\n")).collect();
    format!(
        "[Unit]\nDescription=quotavore agent (Claude usage tracking)\nAfter=network-online.target\n\n\
         [Service]\nExecStart=\"{}\" agent\nRestart=on-failure\nRestartSec=10\nNice=10\n\
         IOSchedulingClass=idle\n{env_lines}\n[Install]\nWantedBy=default.target\n",
        exe.display()
    )
}

#[cfg_attr(not(windows), allow(dead_code))]
pub fn schtasks_create_args(exe: &Path) -> Vec<String> {
    vec![
        "/Create".into(), "/F".into(), "/TN".into(), TASK.into(), "/SC".into(), "ONLOGON".into(),
        "/RL".into(), "LIMITED".into(), "/TR".into(), format!("\"{}\" agent", exe.display()),
    ]
}

fn exe() -> Result<PathBuf> {
    Ok(std::env::current_exe()?.canonicalize()?)
}

fn run(cmd: &str, args: &[&str]) -> Result<std::process::Output> {
    Ok(std::process::Command::new(cmd).args(args).output()?)
}

fn ok_or_explain(out: std::process::Output, what: &str) -> Result<()> {
    if out.status.success() {
        return Ok(());
    }
    anyhow::bail!("{what} failed: {}{}", String::from_utf8_lossy(&out.stderr), String::from_utf8_lossy(&out.stdout))
}

// ---- macOS ---------------------------------------------------------------------

#[cfg(target_os = "macos")]
fn plist_path() -> PathBuf {
    plist_for(LABEL)
}

fn plist_for(label: &str) -> PathBuf {
    dirs_home().join("Library/LaunchAgents").join(format!("{label}.plist"))
}

/// Stop and remove the login service as it was named until 0.10 (Tokenhog's), which runs the old
/// binary. True when there was one: the caller then installs this one in its place.
pub fn retire_legacy() -> bool {
    #[cfg(target_os = "macos")]
    {
        let p = plist_for(LEGACY_LABEL);
        if !p.exists() {
            return false;
        }
        if let Ok(dom) = gui_domain() {
            let _ = run("launchctl", &["bootout", &format!("{dom}/{LEGACY_LABEL}")]);
        }
        return std::fs::remove_file(&p).is_ok();
    }
    #[cfg(target_os = "linux")]
    {
        let p = unit_path().with_file_name(LEGACY_UNIT);
        if !p.exists() {
            return false;
        }
        let _ = run("systemctl", &["--user", "disable", "--now", LEGACY_UNIT]);
        let gone = std::fs::remove_file(&p).is_ok();
        let _ = run("systemctl", &["--user", "daemon-reload"]);
        return gone;
    }
    #[cfg(windows)]
    {
        if !run("schtasks", &["/Query", "/TN", LEGACY_TASK]).map(|o| o.status.success()).unwrap_or(false) {
            return false;
        }
        let _ = run("schtasks", &["/End", "/TN", LEGACY_TASK]);
        return run("schtasks", &["/Delete", "/F", "/TN", LEGACY_TASK]).map(|o| o.status.success()).unwrap_or(false);
    }
    #[allow(unreachable_code)]
    {
        let _ = LEGACY_LABEL;
        false
    }
}

#[cfg(target_os = "macos")]
fn gui_domain() -> Result<String> {
    let out = run("id", &["-u"])?;
    Ok(format!("gui/{}", String::from_utf8_lossy(&out.stdout).trim()))
}

fn dirs_home() -> PathBuf {
    PathBuf::from(std::env::var("HOME").or_else(|_| std::env::var("USERPROFILE")).unwrap_or_else(|_| ".".into()))
}

pub fn installed() -> bool {
    #[cfg(target_os = "macos")]
    return plist_path().exists();
    #[cfg(target_os = "linux")]
    return unit_path().exists();
    #[cfg(windows)]
    return run("schtasks", &["/Query", "/TN", TASK]).map(|o| o.status.success()).unwrap_or(false);
    #[allow(unreachable_code)]
    false
}

pub fn install() -> Result<()> {
    let exe = exe()?;
    std::fs::create_dir_all(paths::quotavore_home())?;
    let log = paths::quotavore_home().join("agent.log");
    #[cfg(target_os = "macos")]
    {
        let p = plist_path();
        std::fs::create_dir_all(p.parent().unwrap())?;
        std::fs::write(&p, launchd_plist(&exe, &log, &passthrough_env()))?;
        let dom = gui_domain()?;
        let _ = run("launchctl", &["bootout", &format!("{dom}/{LABEL}")]); // fine if not loaded
        load(&dom, &p)?;
        println!("installed: {} (launchd, starts at login, restarts on crash)", p.display());
    }
    #[cfg(target_os = "linux")]
    {
        let p = unit_path();
        std::fs::create_dir_all(p.parent().unwrap())?;
        std::fs::write(&p, systemd_unit(&exe, &passthrough_env()))?;
        // containers and some servers have no systemd session for the user (or no systemd at all)
        if !run("systemctl", &["--user", "daemon-reload"]).is_ok_and(|o| o.status.success()) {
            println!("There's no systemd user session here, so the agent can't start by itself. Run it with:");
            println!("  nohup \"{}\" agent >> \"{}\" 2>&1 &", exe.display(), log.display());
            println!("On a server, `sudo loginctl enable-linger $USER`, a new login and `quotavore agent install` make it start at boot.");
            return Ok(());
        }
        ok_or_explain(run("systemctl", &["--user", "enable", "--now", UNIT])?, "systemctl --user enable")?;
        println!("installed: {} (systemd user service)", p.display());
        let user = std::env::var("USER").unwrap_or_default();
        let linger = run("loginctl", &["show-user", &user, "-p", "Linger"]).map(|o| String::from_utf8_lossy(&o.stdout).contains("yes")).unwrap_or(false);
        if !linger {
            println!("note: on a headless server, run `sudo loginctl enable-linger {user}` so the agent runs without an open login session");
        }
        let _ = &log;
    }
    #[cfg(windows)]
    {
        let args = schtasks_create_args(&exe);
        let a: Vec<&str> = args.iter().map(String::as_str).collect();
        ok_or_explain(run("schtasks", &a)?, "schtasks /Create")?;
        let _ = run("schtasks", &["/Run", "/TN", TASK]);
        println!("installed: Task Scheduler task '{TASK}' (runs at logon)");
        let _ = &log;
    }
    println!("logs: {}", log.display());
    Ok(())
}

pub fn uninstall() -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        let dom = gui_domain()?;
        let _ = run("launchctl", &["bootout", &format!("{dom}/{LABEL}")]);
        let _ = std::fs::remove_file(plist_path());
    }
    #[cfg(target_os = "linux")]
    {
        let _ = run("systemctl", &["--user", "disable", "--now", UNIT]);
        let _ = std::fs::remove_file(unit_path());
        let _ = run("systemctl", &["--user", "daemon-reload"]);
    }
    #[cfg(windows)]
    {
        let _ = run("schtasks", &["/End", "/TN", TASK]);
        let _ = run("schtasks", &["/Delete", "/F", "/TN", TASK]);
    }
    println!("uninstalled the agent service (your data in {} is kept)", paths::quotavore_home().display());
    Ok(())
}

pub fn restart() -> Result<()> {
    if !installed() {
        anyhow::bail!("the agent service is not installed: run `quotavore agent install`");
    }
    #[cfg(target_os = "macos")]
    ok_or_explain(run("launchctl", &["kickstart", "-k", &format!("{}/{LABEL}", gui_domain()?)])?, "launchctl kickstart")?;
    #[cfg(target_os = "linux")]
    ok_or_explain(run("systemctl", &["--user", "restart", UNIT])?, "systemctl --user restart")?;
    #[cfg(windows)]
    {
        let _ = run("schtasks", &["/End", "/TN", TASK]);
        ok_or_explain(run("schtasks", &["/Run", "/TN", TASK])?, "schtasks /Run")?;
    }
    Ok(())
}

/// Load the job right after a bootout, which returns before the old one is gone: the first tries can fail.
#[cfg(target_os = "macos")]
fn load(dom: &str, plist: &Path) -> Result<()> {
    let p = plist.display().to_string();
    let mut last = None;
    for _ in 0..10 {
        let out = run("launchctl", &["bootstrap", dom, &p])?;
        if out.status.success() {
            return Ok(());
        }
        last = Some(out);
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    ok_or_explain(last.expect("tried"), "launchctl bootstrap")
}

/// After the binary was replaced: start the agent on the new one. On macOS a plain restart isn't
/// enough: a login item loaded at login carries a launch constraint for the binary it was loaded
/// with, and launchd refuses a different one ("OS_REASON_CODESIGNING") until the job is loaded again.
pub fn reload() -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        if !installed() {
            anyhow::bail!("the agent service is not installed: run `quotavore agent install`");
        }
        let dom = gui_domain()?;
        let _ = run("launchctl", &["bootout", &format!("{dom}/{LABEL}")]);
        load(&dom, &plist_path())
    }
    #[cfg(not(target_os = "macos"))]
    restart()
}

/// `reload` from inside the agent: in a process of its own, which outlives the agent it stops.
pub fn reload_detached() -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::process::CommandExt;
        let exe = std::env::current_exe()?;
        std::process::Command::new(exe).args(["agent", "reload"])
            .stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null())
            .process_group(0).spawn()?;
        Ok(())
    }
    #[cfg(not(target_os = "macos"))]
    restart()
}

pub fn status() -> Result<()> {
    println!("service installed: {}", if installed() { "yes" } else { "no (run `quotavore agent install`)" });
    #[cfg(target_os = "macos")]
    if let Ok(o) = run("launchctl", &["print", &format!("{}/{LABEL}", gui_domain()?)]) {
        let s = String::from_utf8_lossy(&o.stdout);
        // the service's own keys come first; later sections (sockets, endpoints) reuse the names
        for key in ["state =", "pid =", "last exit code ="] {
            if let Some(l) = s.lines().map(str::trim).find(|l| l.starts_with(key)) {
                println!("  {l}");
            }
        }
    }
    #[cfg(target_os = "linux")]
    if let Ok(o) = run("systemctl", &["--user", "is-active", UNIT]) {
        println!("  state = {}", String::from_utf8_lossy(&o.stdout).trim());
    }
    println!("logs: {}", paths::quotavore_home().join("agent.log").display());
    Ok(())
}

#[cfg(target_os = "linux")]
fn unit_path() -> PathBuf {
    std::env::var("XDG_CONFIG_HOME").map(PathBuf::from).unwrap_or_else(|_| dirs_home().join(".config"))
        .join("systemd/user").join(UNIT)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plist_is_well_formed_and_escaped() {
        let p = launchd_plist(Path::new("/Apps/A & B/quotavore"), Path::new("/tmp/a.log"), &[("QUOTAVORE_HOME".into(), "/x".into())]);
        assert!(p.contains("<string>/Apps/A &amp; B/quotavore</string><string>agent</string>"));
        assert!(p.contains("<key>QUOTAVORE_HOME</key><string>/x</string>"));
        assert!(p.contains("<key>ProcessType</key><string>Background</string>"));
        assert!(p.contains("<key>SuccessfulExit</key><false/>"), "a second instance exits 0 and must not be restarted");
    }

    #[test]
    fn systemd_unit_quotes_paths_with_spaces() {
        let u = systemd_unit(Path::new("/opt/my tools/quotavore"), &[]);
        assert!(u.contains("ExecStart=\"/opt/my tools/quotavore\" agent"));
        assert!(u.contains("WantedBy=default.target"));
        assert!(u.contains("Restart=on-failure"));
    }

    #[test]
    fn schtasks_runs_at_logon_with_quoted_path() {
        let a = schtasks_create_args(Path::new(r"C:\Program Files\quotavore\quotavore.exe"));
        assert!(a.contains(&"ONLOGON".to_string()));
        assert!(a.contains(&r#""C:\Program Files\quotavore\quotavore.exe" agent"#.to_string()));
    }
}
