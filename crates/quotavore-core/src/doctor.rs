//! `quotavore doctor`: is this machine connected the way it should be, and if not,
//! exactly what to do. Same report for the CLI and the app's Machines tab.

use serde::Serialize;
use serde_json::{json, Value};
use std::fs::{OpenOptions, TryLockError};
use std::time::Duration;

use crate::wire::{aad, key_from_hex, open_json, seal_json};
use crate::{config, db, net, paths};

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
    pub hub_port: Option<u16>,
    pub hub_bind: Option<String>,
}

/// The agent holds `agent.lock` while it runs; if we can take it, nothing is collecting.
pub fn agent_running() -> bool {
    let Ok(f) = OpenOptions::new().create(true).truncate(false).write(true).open(paths::quotavore_home().join("agent.lock")) else {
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
    let exe = std::fs::read_to_string(paths::quotavore_home().join("agent.exe")).unwrap_or_default();
    let exe = exe.trim();
    if exe.is_empty() {
        checks.push(check(Level::Info, "macOS firewall is on").detail("macOS asks the first time another machine connects: click Allow"));
        return;
    }
    let app = run(&["--getappblocked", exe]).unwrap_or_default();
    let allow = format!("sudo {FW} --add '{exe}' && sudo {FW} --unblockapp '{exe}'");
    if app.contains("blocked") && !app.contains("not blocked") && !app.contains("permitted") {
        checks.push(check(Level::Fail, "macOS firewall blocks quotavore: other machines can't connect").fix(allow));
    } else if app.contains("permitted") || app.contains("not blocked") || app.contains("allowed") {
        checks.push(check(Level::Ok, "macOS firewall allows quotavore"));
    } else {
        checks.push(check(Level::Info, "macOS firewall is on and hasn't seen quotavore yet")
            .detail("it asks the first time another machine connects (click Allow), or allow it ahead of time:")
            .fix(allow));
    }
}
#[cfg(not(target_os = "macos"))]
fn firewall(checks: &mut Vec<Check>) {
    let how = if cfg!(windows) {
        "Windows asks the first time; or: netsh advfirewall firewall add rule name=quotavore dir=in action=allow protocol=TCP localport=<port>"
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
        checks.push(check(Level::Fail, format!("hub isn't answering on port {port}")).detail(f).fix("quotavore agent restart   (then: quotavore agent status)"));
        return;
    }
    if bind == "127.0.0.1" && net::hub_bind(cfg) == "0.0.0.0" {
        checks.push(check(Level::Info, "hub is closed to the network until you pair a machine")
            .detail("nothing is paired yet, so it listens on this machine only ; \
                     creating a join code opens it to your network within a few seconds"));
    } else if bind == "127.0.0.1" {
        checks.push(check(Level::Info, "hub accepts this machine only (127.0.0.1)")
            .detail("for machines on your network: quotavore hub enable --bind 0.0.0.0"));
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

    paired_machines(checks);
    removed_tunnels(cfg, checks);
}

/// The machines paired with this one, and when each last reported.
fn paired_machines(checks: &mut Vec<Check>) {
    if let Ok(conn) = db::open(&paths::db_path()) {
        let now = chrono::Utc::now().timestamp();
        let rows: Vec<(String, Option<i64>, Option<String>, bool)> = conn
            .prepare("SELECT name, last_seen, last_ip, relay_box IS NOT NULL AND relay_batch > 0 FROM machines ORDER BY last_seen DESC")
            .and_then(|mut q| q.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?.collect())
            .unwrap_or_default();
        if rows.is_empty() {
            checks.push(check(Level::Info, "no machines paired yet")
                .detail("same network: quotavore hub pair --name <machine>\nanywhere: quotavore relay enable, then quotavore hub pair"));
        }
        for (name, seen, ip, relayed) in rows {
            let age = seen.map(|s| now - s);
            let via = ip.map(|i| format!(" from {i}")).unwrap_or_default();
            match age {
                // through the relay, a machine with nothing new reports once an hour
                Some(a) if a < if relayed { QUIET_RELAYED } else { 900 } => checks.push(check(Level::Ok, format!("{name}: last report {}{via}", ago(a)))),
                Some(a) => checks.push(check(Level::Warn, format!("{name}: silent since {}{via}", ago(a)))
                    .detail("asleep or off is fine: it buffers and catches up. If it's on, run `quotavore doctor` there.")),
                None => checks.push(check(Level::Warn, format!("{name}: paired but never reported"))),
            }
        }
    }
}

/// How long a machine paired through the relay may be silent and still count as there: with
/// nothing new it sends once an hour (`ship::settings_every` in the CLI).
pub const QUIET_RELAYED: i64 = 75 * 60;

/// A main machine that collects through the relay: is it connected, and how much of the box's day
/// is used.
fn relay_hub_checks(o: &crate::relay::Owner, checks: &mut Vec<Check>) {
    let st = crate::connect::read_hub_status();
    let host = o.url.trim_start_matches("https://").trim_start_matches("http://").trim_end_matches('/');
    if st.get("live").and_then(Value::as_bool) == Some(true) {
        checks.push(check(Level::Ok, format!("connected to the relay ({host})"))
            .detail("what machines on other networks send shows here within a minute or two"));
    } else if let Some(e) = st.get("error").and_then(Value::as_str) {
        checks.push(check(Level::Warn, format!("the relay ({host}): {e}"))
            .detail("machines on other networks keep their data and send it once the relay takes it again"));
    } else {
        checks.push(check(Level::Info, format!("not connected to the relay ({host}) right now"))
            .detail("it checks every 15 minutes meanwhile and reconnects by itself"));
    }
    if let Some(u) = st.get("used_pct").and_then(Value::as_i64) {
        checks.push(check(if u >= 85 { Level::Warn } else { Level::Info }, format!("today the relay box has used {u}% of its allowance"))
            .detail("machines send less often as it fills; it starts over at midnight UTC"));
        if st.get("pace_pct").and_then(Value::as_i64).is_some_and(|p| p >= 50 && p > u) {
            checks.push(check(Level::Info, "the relay is busy today, so machines send less often")
                .detail("it's shared: when it's used faster than its day can last, every box slows down a little"));
        }
    }
}

/// A machine that sends through the relay: when it last did, and what went wrong if anything.
fn relay_send_checks(hub_name: &str, checks: &mut Vec<Check>) {
    let st = crate::connect::read_send_status();
    let now = chrono::Utc::now().timestamp();
    let sent = st.get("sent_at").and_then(Value::as_i64);
    match st.get("error").and_then(Value::as_str) {
        Some(e) => checks.push(check(Level::Warn, format!("sending to {hub_name}: {e}"))
            .detail("the data stays here and goes once it can")),
        None => checks.push(check(Level::Ok, match sent {
            Some(t) => format!("sends to {hub_name} through the relay (last {})", ago(now - t)),
            None => format!("sends to {hub_name} through the relay"),
        })),
    }
}

/// SSH and public tunnels were removed in 0.5: say so once, where someone set one up.
fn removed_tunnels(cfg: &Value, checks: &mut Vec<Check>) {
    let had = ["tunnels", "expose"].iter().any(|k| cfg.get(*k).is_some_and(|v| !v.is_null() && v != &json!([])));
    if had && crate::relay::Owner::from_config(cfg).is_none() {
        checks.push(check(Level::Warn, "SSH and public tunnels aren't supported any more")
            .detail("machines on other networks send through the relay instead; pair them again with a code after turning it on")
            .fix("quotavore relay enable"));
    }
}

fn member_checks(hub: &Value, checks: &mut Vec<Check>) {
    let url = hub.get("url").and_then(Value::as_str).unwrap_or_default().trim_end_matches('/').to_owned();
    let https = url.starts_with("https://");
    let target = url.trim_start_matches("http://").trim_start_matches("https://").to_owned();
    let hub_name = hub.get("hub_name").and_then(Value::as_str).unwrap_or("the hub");
    let relayed = crate::relay::from_value(hub.get("relay")).is_some();
    if relayed {
        relay_send_checks(hub_name, checks);
    }
    let p = if url.is_empty() {
        None
    } else if https {
        Some(net::probe_url(&url, Duration::from_secs(8)))
    } else {
        Some(net::probe(&target, Duration::from_secs(5)))
    };
    if relayed && p.as_ref().is_some_and(|p| !p.ok) {
        // through the relay, the main machine being out of reach directly is normal
        checks.push(check(Level::Info, format!("{hub_name} isn't reachable directly from here ({target})"))
            .detail("that's fine: everything goes through the relay"));
    } else if let Some(p) = p.as_ref().filter(|p| !p.ok) {
        let f = p.fail.clone().unwrap_or(net::Fail::Timeout);
        checks.push(check(if f == net::Fail::Refused || f == net::Fail::Timeout { Level::Warn } else { Level::Fail },
                          format!("{hub_name} at {target} isn't reachable right now"))
            .detail(f.explain()));
    } else if let Some(p) = p {
        checks.push(check(Level::Ok, format!("{hub_name} answers at {target} ({} ms)", p.ms.unwrap_or(0))));
        // authenticated: is our machine key still accepted?
        let mid = hub.get("machine_id").and_then(Value::as_str).unwrap_or_default();
        if let Some(key) = hub.get("key").and_then(Value::as_str).and_then(key_from_hex) {
            let now = chrono::Utc::now().timestamp();
            let body = seal_json(&key, &aad("ping", mid), &json!({}), now);
            match net::request_url("POST", &format!("{url}/v1/ping"), &[("X-Quotavore-Machine", mid)], &body, Duration::from_secs(8)) {
                Ok((200, resp)) if open_json(&key, &aad("pong", mid), &resp, now).is_some() => {
                    checks.push(check(Level::Ok, "this machine's key is accepted"))
                }
                Ok((403, b)) => checks.push(check(Level::Fail, "the hub doesn't recognise this machine any more")
                    .detail(String::from_utf8_lossy(&b).into_owned())
                    .fix("pair again: on the hub `quotavore hub pair`, then `quotavore join …` here")),
                Ok((404, _)) => checks.push(check(Level::Info, "the hub runs an older quotavore (no key check); update it")),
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
            check(Level::Info, if relayed {
                format!("{pending} rows waiting to be sent (they go with the next send)")
            } else {
                format!("{pending} rows waiting to be sent (sent automatically once the hub is reachable)")
            })
        });
    }
}

pub fn run() -> Report {
    let cfg = config::load();
    let mut checks = Vec::new();
    if let Err(e) = config::read_json(&crate::paths::config_path()) {
        checks.push(check(Level::Fail, format!("Quotavore's settings can't be read, so the defaults are used and nothing is saved: {e:#}"))
            .fix("correct the file by hand, then: quotavore agent restart"));
    }
    let addresses = net::addresses();
    checks.push(if agent_running() {
        check(Level::Ok, "agent is running")
    } else {
        check(Level::Fail, "agent isn't running: nothing is collected or shared").fix("quotavore agent install")
    });
    let port = net::hub_port(&cfg);
    let relay = crate::relay::Owner::from_config(&cfg);
    let role = if let Some(port) = port {
        hub_checks(&cfg, port, &mut checks, &addresses);
        if let Some(o) = &relay {
            relay_hub_checks(o, &mut checks);
        }
        "hub"
    } else if let Some(o) = &relay {
        // a main machine that only collects through the relay: no port of its own
        relay_hub_checks(o, &mut checks);
        paired_machines(&mut checks);
        "hub"
    } else if let Some(h) = cfg.get("hub") {
        member_checks(h, &mut checks);
        "member"
    } else {
        checks.push(check(Level::Info, "standalone: this machine isn't a hub and isn't paired")
            .detail("main machine: `quotavore hub enable`. Other machine: run the join line the main machine gives you."));
        "standalone"
    };
    Report {
        role,
        machine: config::machine_name(),
        checks,
        addresses,
        hub_port: port,
        hub_bind: port.map(|_| listening(&cfg)),
    }
}
