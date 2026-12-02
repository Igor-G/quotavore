//! Pairing over SSH, for a machine on another network (a VPS, a box at the office).
//!
//! The main machine is usually the one behind NAT (a laptop), while it can SSH
//! out to the other machine. So the agent here keeps a *reverse* tunnel open
//! (`ssh -R 127.0.0.1:P:127.0.0.1:P other`) and the other machine ships to its own
//! 127.0.0.1:P, which arrives at this hub. No third party, no open ports, and the
//! payload is sealed anyway. While the laptop sleeps, the other machine buffers.
//!
//! The agent supervises the tunnels listed in config.json (`tunnels`) and writes
//! their state to `tunnels-status.json` for `doctor` and the app.

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::Duration;

use crate::{config, db, net, paths, wire};

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Tunnel {
    /// `user@host` or an alias from ~/.ssh/config
    pub ssh: String,
    /// port on the other machine's loopback that leads here
    pub remote_port: u16,
}

#[derive(Serialize, Deserialize, Debug, Clone, Default)]
pub struct TunnelStatus {
    pub ssh: String,
    pub remote_port: u16,
    /// "up" | "connecting" | "down"
    pub state: String,
    pub since: i64,
    pub error: Option<String>,
}

pub fn tunnels(cfg: &Value) -> Vec<Tunnel> {
    cfg.get("tunnels").and_then(|t| serde_json::from_value(t.clone()).ok()).unwrap_or_default()
}

pub fn status_path() -> PathBuf {
    paths::tokenhog_home().join("tunnels-status.json")
}

pub fn statuses() -> Vec<TunnelStatus> {
    std::fs::read(status_path()).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

pub fn add_tunnel(t: Tunnel) -> Result<()> {
    let mut cfg = config::load();
    let mut list = tunnels(&cfg);
    list.retain(|x| x.ssh != t.ssh);
    list.push(t);
    cfg["tunnels"] = serde_json::to_value(list)?;
    config::save(&cfg)
}

pub fn remove_tunnel(ssh: &str) -> Result<bool> {
    let mut cfg = config::load();
    let mut list = tunnels(&cfg);
    let n = list.len();
    list.retain(|x| x.ssh != ssh);
    cfg["tunnels"] = serde_json::to_value(&list)?;
    config::save(&cfg)?;
    Ok(list.len() != n)
}

/// Options every ssh call here uses: never prompt (the agent has no terminal), keep
/// the connection alive, accept a host key on first contact but refuse a changed one.
pub fn ssh_opts() -> Vec<String> {
    ["-o", "BatchMode=yes", "-o", "ConnectTimeout=10", "-o", "StrictHostKeyChecking=accept-new",
     "-o", "ServerAliveInterval=20", "-o", "ServerAliveCountMax=3"]
        .iter().map(|s| s.to_string()).collect()
}

/// The supervised tunnel's command line.
pub fn tunnel_args(t: &Tunnel, hub_port: u16) -> Vec<String> {
    let mut a = vec!["-N".to_owned(), "-T".to_owned()];
    a.extend(ssh_opts());
    a.extend(["-o".into(), "ExitOnForwardFailure=yes".into(), "-R".into(),
              format!("127.0.0.1:{}:127.0.0.1:{hub_port}", t.remote_port), t.ssh.clone()]);
    a
}

/// Turn ssh's stderr into what to do about it.
pub fn explain_ssh(stderr: &str, target: &str) -> String {
    let s = stderr.trim();
    let host = target.rsplit('@').next().unwrap_or(target);
    if s.contains("Permission denied") {
        format!("SSH key login to {target} isn't set up (tokenhog can't type passwords). Run once: ssh-copy-id {target}")
    } else if s.contains("Could not resolve hostname") {
        format!("`{host}` doesn't resolve: use its IP address or an alias from ~/.ssh/config")
    } else if s.contains("timed out") || s.contains("Operation timed out") {
        format!("{host} didn't answer on SSH (port 22): is it on, and is SSH reachable from here?")
    } else if s.contains("Connection refused") {
        format!("{host} refused SSH: is an SSH server running there?")
    } else if s.contains("REMOTE HOST IDENTIFICATION HAS CHANGED") || s.contains("Host key verification failed") {
        format!("{host}'s host key changed or can't be verified; check it, then fix ~/.ssh/known_hosts")
    } else if s.contains("remote port forwarding failed") || s.contains("forwarding failed") {
        "the port is already taken on the other machine (another tunnel?): pick another with --remote-port".into()
    } else if s.is_empty() {
        "ssh exited without a message".into()
    } else {
        s.lines().last().unwrap_or(s).to_owned()
    }
}

fn ssh(target: &str, remote_cmd: &str) -> Result<String> {
    let out = Command::new("ssh").args(ssh_opts()).arg(target).arg(remote_cmd)
        .stdin(Stdio::null()).output().context("could not run ssh (is OpenSSH installed?)")?;
    if !out.status.success() {
        bail!("{}", explain_ssh(&String::from_utf8_lossy(&out.stderr), target));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// What's on the other side: OS/arch and where tokenhog is installed (if it is).
pub fn inspect(target: &str) -> Result<(String, Option<String>)> {
    let script = r#"uname -sm; for p in "$(command -v tokenhog 2>/dev/null)" "$HOME/.cargo/bin/tokenhog" "$HOME/.local/bin/tokenhog" /usr/local/bin/tokenhog; do if [ -n "$p" ] && [ -x "$p" ]; then echo "TOKENHOG:$p"; break; fi; done"#;
    let out = ssh(target, &format!("sh -c {}", sh_quote(script)))?;
    let os = out.lines().next().unwrap_or("?").trim().to_owned();
    let bin = out.lines().find_map(|l| l.strip_prefix("TOKENHOG:")).map(|s| s.trim().to_owned());
    Ok((os, bin))
}

#[derive(Serialize, Debug)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum SshPair {
    /// joined and shipping
    Paired { machine: String, os: String },
    /// tunnel set up, but tokenhog isn't installed there yet: run this line there after installing
    NeedsInstall { join_line: String, os: String },
}

/// The whole flow: check SSH, make sure the hub listens (loopback is enough for a
/// tunnel), add the supervised tunnel, then run `tokenhog join` over SSH.
pub fn pair_over_ssh(target: &str, name: Option<&str>, remote_port: Option<u16>, log: &mut dyn FnMut(String)) -> Result<SshPair> {
    if !net::which("ssh") {
        bail!("ssh isn't installed on this machine");
    }
    if !crate::service::installed() && !crate::doctor::agent_running() {
        bail!("the agent service isn't running here; it keeps the tunnel open. Run `tokenhog agent install` first");
    }
    log(format!("checking SSH to {target}…"));
    let (os, bin) = inspect(target)?;
    log(format!("reached {target} ({os}); tokenhog {}", bin.as_deref().map_or("not installed".into(), |b| format!("at {b}"))));

    let cfg = config::load();
    let port = match net::hub_port(&cfg) {
        Some(p) => p,
        None => {
            log("turning on the hub (this machine only: 127.0.0.1, the tunnel brings the other machine in)".into());
            net::enable_hub(wire::DEFAULT_PORT, "127.0.0.1")?;
            wire::DEFAULT_PORT
        }
    };
    let rport = remote_port.unwrap_or(port);
    add_tunnel(Tunnel { ssh: target.to_owned(), remote_port: rport })?;
    net::restart_agent()?;
    log(format!("tunnel: {target}:127.0.0.1:{rport} → this hub (kept open by the agent)"));

    let conn = db::open(&paths::db_path())?;
    let hp = format!("127.0.0.1:{rport}");
    let label = name.map(str::to_owned).unwrap_or_else(|| target.rsplit('@').next().unwrap_or(target).to_owned());
    let line = net::create_pairing(&conn, Some(&label), &hp, 15)?;
    let Some(bin) = bin else {
        return Ok(SshPair::NeedsInstall { join_line: format!("tokenhog join '{line}' --install-agent"), os });
    };

    // the tunnel needs a moment to come up after the agent restart
    let cmd = format!("{} join {} --name {} --install-agent", sh_quote(&bin), sh_quote(&line), sh_quote(&net::sanitize_name(&label)));
    let mut last = String::new();
    for attempt in 0..8 {
        std::thread::sleep(Duration::from_secs(if attempt == 0 { 3 } else { 4 }));
        match ssh(target, &cmd) {
            Ok(out) => {
                for l in out.lines().filter(|l| !l.trim().is_empty()) {
                    log(format!("{target}: {l}"));
                }
                let machine = conn
                    .query_row("SELECT name FROM machines ORDER BY paired_at DESC LIMIT 1", [], |r| r.get::<_, String>(0))
                    .unwrap_or(label);
                return Ok(SshPair::Paired { machine, os });
            }
            Err(e) => {
                last = format!("{e:#}");
                if attempt == 0 {
                    log("waiting for the tunnel…".into());
                }
            }
        }
    }
    bail!("the other machine couldn't reach this hub through the tunnel: {last}. See `tokenhog doctor`")
}

pub fn status_json() -> Value {
    json!(statuses())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tunnel_command_is_reverse_loopback_only_and_never_prompts() {
        let a = tunnel_args(&Tunnel { ssh: "me@box".into(), remote_port: 47800 }, 47801).join(" ");
        assert!(a.contains("-R 127.0.0.1:47800:127.0.0.1:47801"), "{a}");
        assert!(a.contains("BatchMode=yes") && a.contains("ExitOnForwardFailure=yes"));
        assert!(a.ends_with("me@box"));
    }

    #[test]
    fn ssh_errors_become_instructions() {
        assert!(explain_ssh("me@box: Permission denied (publickey).", "me@box").contains("ssh-copy-id me@box"));
        assert!(explain_ssh("ssh: Could not resolve hostname boxx: nodename nor servname", "boxx").contains("doesn't resolve"));
        assert!(explain_ssh("Warning: remote port forwarding failed for listen port 47800", "b").contains("--remote-port"));
        assert_eq!(sh_quote("it's"), r"'it'\''s'");
    }
}
