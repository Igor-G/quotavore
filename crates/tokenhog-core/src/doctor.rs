//! `tokenhog doctor`: is this machine connected the way it should be, and if not,
//! exactly what to do. Same report for the CLI and the app's Machines tab.

use serde::Serialize;
use serde_json::{json, Value};
use std::fs::{OpenOptions, TryLockError};
use std::time::Duration;

use crate::wire::{aad, key_from_hex, open_json, seal_json};
use crate::{config, db, expose, net, paths, remote};

#[derive(Serialize, Debug, Clone, Copy, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Level {
    Ok,
    Warn,
    Fail,
    Info,
}

#[derive(Serialize, Debug, Clone)]
pub struct Check {
    pub level: Level,
    pub title: String,
    pub detail: Option<String>,
    pub fix: Option<String>,
}

fn check(level: Level, title: impl Into<String>) -> Check {
    Check { level, title: title.into(), detail: None, fix: None }
}

impl Check {
    fn detail(mut self, d: impl Into<String>) -> Self {
        self.detail = Some(d.into());
        self
    }
    fn fix(mut self, f: impl Into<String>) -> Self {
        self.fix = Some(f.into());
        self
    }
}

#[derive(Serialize, Debug)]
pub struct Report {
    /// "hub" | "member" | "standalone"
    pub role: &'static str,
    pub machine: String,
    pub checks: Vec<Check>,
    pub addresses: Vec<net::Addr>,
    pub tools: Vec<net::Tool>,
    pub tunnels: Vec<remote::TunnelStatus>,
    pub hub_port: Option<u16>,
    pub hub_bind: Option<String>,
    /// the public tunnel, when one is configured
    pub expose: Option<expose::Expose>,
    pub expose_status: Option<expose::Status>,
}

/// The agent holds `agent.lock` while it runs; if we can take it, nothing is collecting.
pub fn agent_running() -> bool {
    let Ok(f) = OpenOptions::new().create(true).truncate(false).write(true).open(paths::tokenhog_home().join("agent.lock")) else {
        return false;
    };
    match f.try_lock() {
        Ok(()) => {
            let _ = f.unlock();
            false
        }
        Err(TryLockError::WouldBlock) => true,
        Err(_) => false,
    }
}

fn ago(s: i64) -> String {
    if s < 120 { format!("{s}s ago") } else if s < 7200 { format!("{}m ago", s / 60) } else if s < 172800 { format!("{}h ago", s / 3600) } else { format!("{}d ago", s / 86400) }
}

/// macOS application firewall: on? and is the agent's binary allowed in?
#[cfg(target_os = "macos")]
fn firewall(checks: &mut Vec<Check>) {
    const FW: &str = "/usr/libexec/ApplicationFirewall/socketfilterfw";
    let run = |args: &[&str]| std::process::Command::new(FW).args(args).output().ok().map(|o| String::from_utf8_lossy(&o.stdout).to_lowercase());
    let Some(state) = run(&["--getglobalstate"]) else { return };
    if !state.contains("enabled") {
        checks.push(check(Level::Ok, "macOS firewall is off: nothing blocks incoming pairing"));
        return;
    }
    let exe = std::fs::read_to_string(paths::tokenhog_home().join("agent.exe")).unwrap_or_default();
    let exe = exe.trim();
    if exe.is_empty() {
        checks.push(check(Level::Info, "macOS firewall is on").detail("macOS asks the first time another machine connects: click Allow"));
        return;
    }
    let app = run(&["--getappblocked", exe]).unwrap_or_default();
    let allow = format!("sudo {FW} --add '{exe}' && sudo {FW} --unblockapp '{exe}'");
    if app.contains("blocked") && !app.contains("not blocked") && !app.contains("permitted") {
        checks.push(check(Level::Fail, "macOS firewall blocks tokenhog: other machines can't connect").fix(allow));
    } else if app.contains("permitted") || app.contains("not blocked") || app.contains("allowed") {
        checks.push(check(Level::Ok, "macOS firewall allows tokenhog"));
    } else {
        checks.push(check(Level::Info, "macOS firewall is on and hasn't seen tokenhog yet")
            .detail("it asks the first time another machine connects (click Allow), or allow it ahead of time:")
            .fix(allow));
    }
}
#[cfg(not(target_os = "macos"))]
fn firewall(checks: &mut Vec<Check>) {
    let how = if cfg!(windows) {
        "Windows asks the first time; or: netsh advfirewall firewall add rule name=tokenhog dir=in action=allow protocol=TCP localport=<port>"
    } else {
        "if a firewall is on (ufw, firewalld), allow the hub's TCP port, e.g. sudo ufw allow <port>/tcp"
    };
    checks.push(check(Level::Info, "Firewall").detail(how));
}

/// Where the agent's hub listens right now (see net::hub_listen).
fn listening(cfg: &Value) -> String {
    crate::db::open(&crate::paths::db_path())
        .map(|c| net::hub_listen(cfg, &c, chrono::Utc::now().timestamp()))
        .unwrap_or_else(|_| net::hub_bind(cfg))
}

fn hub_checks(cfg: &Value, port: u16, checks: &mut Vec<Check>, addrs: &[net::Addr]) {
    let bind = listening(cfg);
    // Windows reports a closed loopback port only after ~2 s of retries: allow for it, or it reads as a timeout
    let local = net::probe(&format!("127.0.0.1:{port}"), Duration::from_secs(5));
    if local.ok {
        checks.push(check(Level::Ok, format!("hub is listening on {bind}:{port}")));
    } else {
        let f = local.fail.as_ref().map(net::Fail::explain).unwrap_or_default();
        checks.push(check(Level::Fail, format!("hub isn't answering on port {port}")).detail(f).fix("tokenhog agent restart   (then: tokenhog agent status)"));
        return;
    }
    if bind == "127.0.0.1" && net::hub_bind(cfg) == "0.0.0.0" {
        checks.push(check(Level::Info, "hub is closed to the network until you pair a machine")
            .detail("nothing is paired yet, so it listens on this machine only (SSH and public tunnels still work); \
                     creating a join code opens it to your network within a few seconds"));
    } else if bind == "127.0.0.1" {
        checks.push(check(Level::Info, "hub accepts this machine only (127.0.0.1)")
            .detail("enough for SSH tunnels; for machines on your network: tokenhog hub enable --bind 0.0.0.0"));
    } else {
        firewall(checks);
        let reach: Vec<String> = addrs.iter().map(|a| {
            let kind = match a.kind { net::Kind::Lan => "same network", net::Kind::Overlay => "VPN/overlay", net::Kind::Public => "public" };
            format!("{}:{port}  ({kind}, {})", a.ip, a.iface)
        }).collect();
        if !reach.is_empty() {
            checks.push(check(Level::Info, "other machines can use").detail(reach.join("\n")));
        }
    }

    // paired machines
    if let Ok(conn) = db::open(&paths::db_path()) {
        let now = chrono::Utc::now().timestamp();
        let rows: Vec<(String, Option<i64>, Option<String>)> = conn
            .prepare("SELECT name, last_seen, last_ip FROM machines ORDER BY last_seen DESC")
            .and_then(|mut q| q.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect())
            .unwrap_or_default();
        if rows.is_empty() {
            checks.push(check(Level::Info, "no machines paired yet")
                .detail("same network: tokenhog hub pair --name <machine>\nanywhere: tokenhog hub expose ngrok, then tokenhog hub pair --public"));
        }
        for (name, seen, ip) in rows {
            let age = seen.map(|s| now - s);
            let via = ip.map(|i| format!(" from {i}")).unwrap_or_default();
            match age {
                Some(a) if a < 900 => checks.push(check(Level::Ok, format!("{name}: last report {}{via}", ago(a)))),
                Some(a) => checks.push(check(Level::Warn, format!("{name}: silent since {}{via}", ago(a)))
                    .detail("asleep or off is fine: it buffers and catches up. If it's on, run `tokenhog doctor` there.")),
                None => checks.push(check(Level::Warn, format!("{name}: paired but never reported"))),
            }
        }
    }

    expose_checks(cfg, checks);

    for t in remote::statuses() {
        let lvl = match t.state.as_str() { "up" => Level::Ok, "connecting" => Level::Info, _ => Level::Fail };
        let mut c = check(lvl, format!("SSH tunnel to {} ({})", t.ssh, t.state));
        if let Some(e) = t.error {
            c = c.detail(e);
        }
        checks.push(c);
    }
}

/// The public tunnel: configured, up, and really reaching this hub from outside?
fn expose_checks(cfg: &Value, checks: &mut Vec<Check>) {
    let Some(e) = expose::from_config(cfg) else { return };
    let st = expose::status();
    match st.as_ref().map(|s| s.state.as_str()) {
        Some("up") => {
            let url = st.as_ref().and_then(|s| s.url.clone()).unwrap_or_default();
            let stable = if expose::stable(&e) { "a fixed address" } else { "the address changes when the tunnel restarts; paired machines follow it while they can reach this hub" };
            // all the way round: out to the tunnel service and back in
            let p = net::probe_url(&url, Duration::from_secs(8));
            if p.ok {
                checks.push(check(Level::Ok, format!("reachable from the internet at {url} ({} ms)", p.ms.unwrap_or(0))).detail(format!("via {}: {stable}", e.tool)));
            } else {
                let f = p.fail.map(|f| f.explain()).unwrap_or_default();
                checks.push(check(Level::Fail, format!("{} says {url}, but the hub isn't answering there", e.tool)).detail(f).fix("tokenhog agent restart"));
            }
        }
        Some("starting") => checks.push(check(Level::Info, format!("public tunnel ({}) is starting", e.tool))),
        _ => {
            let err = st.and_then(|s| s.error).unwrap_or_else(|| "the agent hasn't started it yet".into());
            let c = check(Level::Fail, format!("public tunnel ({}) is down", e.tool)).detail(err.clone());
            checks.push(if err.contains("add-authtoken") { c.fix("ngrok config add-authtoken <your token from dashboard.ngrok.com>") } else { c.fix("tokenhog agent restart") });
        }
    }
}

fn member_checks(hub: &Value, checks: &mut Vec<Check>) {
    let url = hub.get("url").and_then(Value::as_str).unwrap_or_default().trim_end_matches('/').to_owned();
    let https = url.starts_with("https://");
    let target = url.trim_start_matches("http://").trim_start_matches("https://").to_owned();
    let hub_name = hub.get("hub_name").and_then(Value::as_str).unwrap_or("the hub");
    if target.starts_with("127.0.0.1:") || target.starts_with("localhost:") {
        checks.push(check(Level::Info, format!("connected to {hub_name} through an SSH tunnel it keeps open"))
            .detail("reports arrive whenever that machine is awake and online; in between they're buffered here"));
    }
    let p = if https { net::probe_url(&url, Duration::from_secs(8)) } else { net::probe(&target, Duration::from_secs(5)) };
    if !p.ok {
        let f = p.fail.clone().unwrap_or(net::Fail::Timeout);
        let mut c = check(if f == net::Fail::Refused || f == net::Fail::Timeout { Level::Warn } else { Level::Fail },
                          format!("{hub_name} at {target} isn't reachable right now"))
            .detail(f.explain());
        if target.starts_with("127.0.0.1:") {
            c = c.detail("the tunnel is down: the main machine is asleep, offline, or its agent stopped. Data is buffered meanwhile.");
        }
        checks.push(c);
    } else {
        checks.push(check(Level::Ok, format!("{hub_name} answers at {target} ({} ms)", p.ms.unwrap_or(0))));
        // authenticated: is our machine key still accepted?
        let mid = hub.get("machine_id").and_then(Value::as_str).unwrap_or_default();
        if let Some(key) = hub.get("key").and_then(Value::as_str).and_then(key_from_hex) {
            let now = chrono::Utc::now().timestamp();
            let body = seal_json(&key, &aad("ping", mid), &json!({}), now);
            match net::request_url("POST", &format!("{url}/v1/ping"), &[("X-Tokenhog-Machine", mid)], &body, Duration::from_secs(8)) {
                Ok((200, resp)) if open_json(&key, &aad("pong", mid), &resp, now).is_some() => {
                    checks.push(check(Level::Ok, "this machine's key is accepted"))
                }
                Ok((403, b)) => checks.push(check(Level::Fail, "the hub doesn't recognise this machine any more")
                    .detail(String::from_utf8_lossy(&b).into_owned())
                    .fix("pair again: on the hub `tokenhog hub pair`, then `tokenhog join …` here")),
                Ok((404, _)) => checks.push(check(Level::Info, "the hub runs an older tokenhog (no key check); update it")),
                Ok((c, _)) => checks.push(check(Level::Warn, format!("key check: hub answered HTTP {c}"))),
                Err(e) => checks.push(check(Level::Warn, format!("key check failed: {e}"))),
            }
        }
    }
    // backlog waiting to ship
    if let Ok(conn) = db::open(&paths::db_path()) {
        let mut pending = 0i64;
        for t in db::SHIP_TABLES {
            let after = db::ship_watermark(&conn, t).unwrap_or(0);
            pending += conn.query_row(&format!("SELECT COUNT(*) FROM {t} WHERE rowid > ?1"), [after], |r| r.get::<_, i64>(0)).unwrap_or(0);
        }
        checks.push(if pending == 0 {
            check(Level::Ok, "everything collected here has reached the hub")
        } else {
            check(Level::Info, format!("{pending} rows waiting to be sent (sent automatically once the hub is reachable)"))
        });
    }
}

pub fn run() -> Report {
    let cfg = config::load();
    let mut checks = Vec::new();
    let addresses = net::addresses();
    checks.push(if agent_running() {
        check(Level::Ok, "agent is running")
    } else {
        check(Level::Fail, "agent isn't running: nothing is collected or shared").fix("tokenhog agent install")
    });
    let port = net::hub_port(&cfg);
    let role = if let Some(port) = port {
        hub_checks(&cfg, port, &mut checks, &addresses);
        "hub"
    } else if let Some(h) = cfg.get("hub") {
        member_checks(h, &mut checks);
        "member"
    } else {
        checks.push(check(Level::Info, "standalone: this machine isn't a hub and isn't paired")
            .detail("main machine: `tokenhog hub enable`. Other machine: run the join line the main machine gives you."));
        "standalone"
    };
    Report {
        role,
        machine: config::machine_name(),
        checks,
        addresses,
        tools: net::tools(),
        tunnels: remote::statuses(),
        hub_port: port,
        hub_bind: port.map(|_| listening(&cfg)),
        expose: expose::from_config(&cfg),
        expose_status: expose::from_config(&cfg).and_then(|_| expose::status()),
    }
}
