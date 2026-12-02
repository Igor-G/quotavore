//! Put the hub on the internet through a tunnel tool the user already has, so any
//! machine anywhere can pair and ship to it: `tokenhog hub expose ngrok`.
//!
//! The hub itself keeps listening on 127.0.0.1 only; the tool connects out to its
//! service and forwards a public address back here. Payloads are sealed per machine
//! (wire.rs), so the tunnel service only ever sees ciphertext, and the hub checks
//! who is calling before reading a request (hub.rs).
//!
//! Tools, best first:
//! - **ngrok**: free account; every account gets one fixed `*.ngrok-free.app` address,
//!   so paired machines never need re-pointing.
//! - **bore** (bore.pub): no account; plain TCP. The port is pinned after the first
//!   start so the address usually survives restarts.
//! - **cloudflared** quick tunnel: no account, but a new address on every restart.
//!   Machines follow it only while they can still reach the hub some other way.
//! - **url**: your own address (router port forward, reverse proxy, named tunnel).
//!
//! The agent supervises the tool (restarts with backoff) and writes
//! `expose-status.json`; the hub tells machines its current addresses in every ack.

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::PathBuf;

use crate::{config, net, paths};

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Expose {
    /// ngrok | bore | cloudflared | url
    pub tool: String,
    /// `url`: the address to hand out; ngrok: a reserved domain to ask for
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// bore: the public port to ask for again (pinned after the first start)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
}

#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq)]
pub struct Status {
    pub tool: String,
    /// up | starting | down
    pub state: String,
    pub url: Option<String>,
    pub since: i64,
    pub error: Option<String>,
}

pub const TOOLS: &[&str] = &["ngrok", "bore", "cloudflared"];

pub fn from_config(cfg: &Value) -> Option<Expose> {
    cfg.get("expose").and_then(|e| serde_json::from_value(e.clone()).ok())
}

pub fn status_path() -> PathBuf {
    paths::tokenhog_home().join("expose-status.json")
}

pub fn status() -> Option<Status> {
    std::fs::read(status_path()).ok().and_then(|b| serde_json::from_slice(&b).ok())
}

/// Does the address survive a restart of the tool?
pub fn stable(e: &Expose) -> bool {
    match e.tool.as_str() {
        "ngrok" | "url" => true,
        "bore" => e.port.is_some(),
        _ => false,
    }
}

/// The address other machines should use right now, if there is one.
pub fn public_url(cfg: &Value) -> Option<String> {
    let e = from_config(cfg)?;
    if e.tool == "url" {
        return e.url.map(|u| u.trim_end_matches('/').to_owned());
    }
    status().filter(|s| s.state == "up" && s.tool == e.tool).and_then(|s| s.url)
}

/// The command line that opens the tunnel to the hub on 127.0.0.1:`port`.
pub fn command(e: &Expose, port: u16) -> Option<Vec<String>> {
    let local = format!("127.0.0.1:{port}");
    let mut a: Vec<String> = match e.tool.as_str() {
        "ngrok" => vec!["ngrok".into(), "http".into(), local, "--log".into(), "stdout".into(), "--log-format".into(), "logfmt".into()],
        "bore" => vec!["bore".into(), "local".into(), port.to_string(), "--to".into(), "bore.pub".into()],
        "cloudflared" => vec!["cloudflared".into(), "tunnel".into(), "--no-autoupdate".into(), "--url".into(), format!("http://{local}")],
        _ => return None,
    };
    match e.tool.as_str() {
        "ngrok" => {
            if let Some(u) = &e.url {
                a.extend(["--url".into(), u.clone()]);
            }
        }
        "bore" => {
            if let Some(p) = e.port {
                a.extend(["--port".into(), p.to_string()]);
            }
        }
        _ => {}
    }
    Some(a)
}

fn first_url(text: &str, pred: impl Fn(&str) -> bool) -> Option<String> {
    text.split(|c: char| c.is_whitespace() || c == '"' || c == '|' || c == '\'')
        .map(|w| w.trim_start_matches("url=").trim_end_matches([',', '.']))
        .filter(|w| w.starts_with("https://") || w.starts_with("http://"))
        .find(|w| pred(w))
        .map(str::to_owned)
}

/// The public address in the tool's output, once it's up.
pub fn find_url(tool: &str, log: &str) -> Option<String> {
    match tool {
        // logfmt: lvl=info msg="started tunnel" obj=tunnels name=command_line addr=http://127.0.0.1:47800 url=https://x.ngrok-free.app
        "ngrok" => log.lines().filter(|l| l.contains("started tunnel")).find_map(|l| first_url(l, |u| !u.contains("127.0.0.1") && !u.contains("localhost"))),
        // "listening at bore.pub:41234"
        "bore" => log.lines().find_map(|l| {
            let i = l.find("listening at ")?;
            let hp = l[i + 13..].split_whitespace().next()?.trim_end_matches(['.', ',']);
            hp.contains(':').then(|| format!("http://{hp}"))
        }),
        "cloudflared" => first_url(log, |u| u.contains(".trycloudflare.com")),
        _ => None,
    }
}

/// The tool's error output -> what to do about it.
pub fn explain(tool: &str, log: &str) -> String {
    let l = log.to_lowercase();
    match tool {
        "ngrok" if l.contains("err_ngrok_4018") || l.contains("authtoken") || l.contains("authentication failed") => {
            "ngrok needs a free account: sign up at ngrok.com, then run `ngrok config add-authtoken <token>` once".into()
        }
        "ngrok" if l.contains("err_ngrok_108") || l.contains("simultaneous") => {
            "this ngrok account already runs a tunnel somewhere else (free accounts get one at a time): stop that one".into()
        }
        "ngrok" if l.contains("err_ngrok_313") || l.contains("err_ngrok_320") || l.contains("domain") && l.contains("not") => {
            "ngrok refused that address: check the domain on your ngrok dashboard, or remove it to use your free one".into()
        }
        "bore" if l.contains("port already in use") || l.contains("port is not available") => {
            "bore.pub gave the pinned port to someone else; tokenhog will take a new one (paired machines follow automatically while they can reach this hub)".into()
        }
        _ if l.contains("could not resolve") || l.contains("no such host") || l.contains("network is unreachable") => {
            "this machine is offline (the tunnel reconnects by itself)".into()
        }
        _ => log.lines().rev().map(str::trim).find(|x| !x.is_empty()).unwrap_or("the tunnel tool exited without a message").chars().take(200).collect(),
    }
}

/// Turn it on (`tool` = ngrok | bore | cloudflared | an https:// URL) or off (None).
/// Makes sure the hub listens; returns whether the agent was restarted.
pub fn set(tool: Option<&str>) -> Result<bool> {
    let mut cfg = config::load();
    match tool {
        None => {
            if let Some(m) = cfg.as_object_mut() {
                m.remove("expose");
            }
            config::save(&cfg)?;
            let _ = std::fs::remove_file(status_path());
        }
        Some(t) => {
            let e = if t.starts_with("https://") || t.starts_with("http://") {
                Expose { tool: "url".into(), url: Some(t.trim_end_matches('/').to_owned()), port: None }
            } else if TOOLS.contains(&t) {
                if !net::which(t) {
                    bail!("{t} isn't installed here. {}", install_hint(t));
                }
                // keep a pinned address when switching back to the same tool
                let old = from_config(&cfg).filter(|o| o.tool == t);
                Expose { tool: t.into(), url: old.as_ref().and_then(|o| o.url.clone()), port: old.and_then(|o| o.port) }
            } else {
                bail!("unknown tunnel `{t}`: use ngrok, bore, cloudflared, or your own https:// address");
            };
            cfg["expose"] = serde_json::to_value(e)?;
            config::save(&cfg)?;
            if net::hub_port(&cfg).is_none() {
                // the tunnel brings the internet in; the hub itself stays loopback-only
                return net::enable_hub(crate::wire::DEFAULT_PORT, "127.0.0.1");
            }
        }
    }
    net::restart_agent()
}

pub fn install_hint(tool: &str) -> &'static str {
    match tool {
        "ngrok" => "Install: https://ngrok.com/download (brew install ngrok), then `ngrok config add-authtoken <token>` from your free account.",
        "bore" => "Install: `cargo install bore-cli`, or a binary from github.com/ekzhang/bore/releases (no account needed).",
        "cloudflared" => "Install: `brew install cloudflared`, or developers.cloudflare.com/cloudflare-one/connections/connect-networks/downloads.",
        _ => "",
    }
}

/// Remember bore's port so the address survives restarts.
pub fn pin(url: &str) {
    let mut cfg = config::load();
    let Some(mut e) = from_config(&cfg) else { return };
    if e.tool == "bore" && e.port.is_none() {
        e.port = url.rsplit(':').next().and_then(|p| p.parse().ok());
        if let Ok(v) = serde_json::to_value(e) {
            cfg["expose"] = v;
            let _ = config::save(&cfg);
        }
    }
}

/// Addresses the hub tells paired machines about (in every ack), so they can follow
/// a changed tunnel address or fall back to the LAN.
pub fn advertised(cfg: &Value) -> Vec<String> {
    let mut v = Vec::new();
    if let Some(u) = public_url(cfg) {
        v.push(u);
    }
    if let Some(port) = net::hub_port(cfg) {
        if net::hub_bind(cfg) != "127.0.0.1" {
            for a in net::addresses() {
                v.push(format!("http://{}", net::host_port(&a.ip.to_string(), port)));
            }
        }
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls_are_found_in_each_tools_output() {
        let ngrok = "t=2026-11-30 lvl=info msg=\"tunnel session started\" obj=tunnels.session\n\
                     t=2026-11-30 lvl=info msg=\"started tunnel\" obj=tunnels name=command_line addr=http://127.0.0.1:47800 url=https://ab12.ngrok-free.app\n";
        assert_eq!(find_url("ngrok", ngrok).as_deref(), Some("https://ab12.ngrok-free.app"));
        assert_eq!(find_url("ngrok", "lvl=info msg=\"tunnel session started\"\n"), None);
        assert_eq!(find_url("bore", "2026-11-30T10:00:00Z  INFO bore_cli::client: listening at bore.pub:41234\n").as_deref(), Some("http://bore.pub:41234"));
        let cf = "2026-11-30T10:00:00Z INF |  https://quiet-river-1234.trycloudflare.com                                     |\n";
        assert_eq!(find_url("cloudflared", cf).as_deref(), Some("https://quiet-river-1234.trycloudflare.com"));
        assert_eq!(find_url("cloudflared", "INF Requesting new quick Tunnel on trycloudflare.com...\n"), None);
    }

    #[test]
    fn commands_and_errors() {
        let e = Expose { tool: "bore".into(), url: None, port: Some(41234) };
        assert_eq!(command(&e, 47800).unwrap().join(" "), "bore local 47800 --to bore.pub --port 41234");
        assert!(stable(&e) && !stable(&Expose { tool: "cloudflared".into(), url: None, port: None }));
        let n = command(&Expose { tool: "ngrok".into(), url: None, port: None }, 47800).unwrap().join(" ");
        assert!(n.starts_with("ngrok http 127.0.0.1:47800 --log stdout"), "{n}");
        assert!(explain("ngrok", "ERROR: authentication failed: ERR_NGROK_4018").contains("add-authtoken"));
        assert_eq!(command(&Expose { tool: "url".into(), url: Some("https://x".into()), port: None }, 1), None);
    }
}
