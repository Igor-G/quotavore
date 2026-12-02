//! Connectivity: which addresses this machine has, whether a hub answers at an
//! address (and if not, *why*), which tunnel tools are installed, and the hub's
//! pairing/enable switches. Used by `tokenhog doctor`, `hub pair` and the app.
//!
//! No provider-specific networking: any address that reaches the hub works (LAN,
//! a VPN/overlay you already run, a forwarded port, an SSH tunnel, a TCP relay).
//! Traffic is sealed end to end (see `wire`), so a relay only ever sees ciphertext.

use anyhow::{Context, Result};
use rusqlite::{params, Connection};
use serde::Serialize;
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream, ToSocketAddrs, UdpSocket};
use std::time::{Duration, Instant};

use crate::wire::{self, hex, Pairing};
use crate::{config, db, paths};

#[derive(Serialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// home/office network (RFC 1918)
    Lan,
    /// VPN or overlay network (tun/utun/wg interfaces, 100.64/10)
    Overlay,
    /// publicly routable: reachable from anywhere only if no NAT/firewall is in the way
    Public,
}

#[derive(Serialize, Debug, Clone)]
pub struct Addr {
    pub iface: String,
    pub ip: String,
    pub kind: Kind,
    /// the address the default route uses (the one to try first)
    pub primary: bool,
}

/// The address other machines on this network should use. Uses the routing table
/// only (a UDP "connect" sends no packets); 192.0.2.1 is a reserved test address.
pub fn lan_ip() -> Option<IpAddr> {
    let s = UdpSocket::bind("0.0.0.0:0").ok()?;
    s.connect("192.0.2.1:9").ok()?;
    s.local_addr().ok().map(|a| a.ip()).filter(|ip| !ip.is_unspecified())
}

pub fn classify(iface: &str, ip: Ipv4Addr) -> Option<Kind> {
    if ip.is_loopback() || ip.is_link_local() || ip.is_unspecified() || ip.is_multicast() {
        return None;
    }
    let o = ip.octets();
    let cgnat = o[0] == 100 && (64..128).contains(&o[1]);
    let tunnel_iface = ["utun", "tun", "tap", "wg", "zt", "ppp", "ipsec"].iter().any(|p| iface.starts_with(p));
    Some(if cgnat || tunnel_iface {
        Kind::Overlay
    } else if ip.is_private() {
        Kind::Lan
    } else {
        Kind::Public
    })
}

/// IPv4 addresses worth offering to another machine, best first.
pub fn addresses() -> Vec<Addr> {
    let primary = lan_ip();
    let mut out: Vec<Addr> = if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|i| match i.ip() {
            IpAddr::V4(v4) => classify(&i.name, v4).map(|kind| Addr {
                primary: primary == Some(IpAddr::V4(v4)),
                iface: i.name.clone(),
                ip: v4.to_string(),
                kind,
            }),
            IpAddr::V6(_) => None,
        })
        .collect();
    out.sort_by_key(|a| (!a.primary, a.kind as u8));
    out.dedup_by(|a, b| a.ip == b.ip);
    out
}

/// Why a hub didn't answer, in terms of what to do about it.
#[derive(Serialize, Debug, Clone, PartialEq)]
#[serde(tag = "kind", content = "detail", rename_all = "snake_case")]
pub enum Fail {
    /// the name doesn't resolve
    Resolve(String),
    /// something answered "nothing listens on that port"
    Refused,
    /// no answer at all: firewall, wrong network, or the machine is asleep/off
    Timeout,
    /// no route to that network
    Unreachable(String),
    /// something answered, but it isn't a tokenhog hub
    NotTokenhog(String),
    /// a tokenhog hub, but an incompatible protocol version
    Protocol(String),
}

impl Fail {
    pub fn explain(&self) -> String {
        match self {
            Fail::Resolve(h) => format!("the name `{h}` doesn't resolve from here: use an IP address, or fix DNS"),
            Fail::Refused => "nothing is listening there: the hub isn't enabled or the agent isn't running on the main machine \
                              (there: `tokenhog hub enable`, `tokenhog agent status`), or the port is wrong".into(),
            Fail::Timeout => "no answer: a firewall is dropping it, the machines are on different networks, or the main machine \
                              is asleep. Same network? allow tokenhog through the firewall. Different networks? use a tunnel \
                              (`tokenhog doctor` on the main machine lists the options)".into(),
            Fail::Unreachable(e) => format!("no route to that address ({e}): the machines are on different networks; use a tunnel"),
            Fail::NotTokenhog(s) => format!("something else is listening on that port ({s}): pick another port with `tokenhog hub enable --port`"),
            Fail::Protocol(p) => format!("the hub speaks protocol {p}, this machine {}: update tokenhog on both", wire::PROTOCOL),
        }
    }
}

#[derive(Serialize, Debug, Clone)]
pub struct Probe {
    pub target: String,
    pub ok: bool,
    pub ms: Option<u64>,
    pub fail: Option<Fail>,
    /// the hub's health reply (service, protocol, version)
    pub health: Option<Value>,
}

fn http_get(addr: SocketAddr, host: &str, path: &str, timeout: Duration) -> std::io::Result<(u16, Vec<u8>)> {
    http(addr, host, "GET", path, &[], &[], timeout)
}

/// Minimal HTTP/1.0 client (the core crate stays free of an HTTP stack).
pub fn http(addr: SocketAddr, host: &str, method: &str, path: &str, headers: &[(&str, &str)], body: &[u8], timeout: Duration)
    -> std::io::Result<(u16, Vec<u8>)> {
    let mut s = TcpStream::connect_timeout(&addr, timeout)?;
    s.set_read_timeout(Some(timeout))?;
    s.set_write_timeout(Some(timeout))?;
    let mut head = format!("{method} {path} HTTP/1.0\r\nHost: {host}\r\nConnection: close\r\nContent-Length: {}\r\n", body.len());
    for (k, v) in headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    s.write_all(head.as_bytes())?;
    s.write_all(body)?;
    let mut buf = Vec::new();
    s.take(64 * 1024).read_to_end(&mut buf)?;
    let split = buf.windows(4).position(|w| w == b"\r\n\r\n").map_or(buf.len(), |i| i + 4);
    let head = String::from_utf8_lossy(&buf[..split]);
    let code = head.split_whitespace().nth(1).and_then(|c| c.parse().ok()).unwrap_or(0);
    Ok((code, buf[split..].to_vec()))
}

/// Is there a tokenhog hub at `host:port`? Unauthenticated (health only).
pub fn resolve(target: &str) -> Option<SocketAddr> {
    let addrs: Vec<SocketAddr> = target.to_socket_addrs().ok()?.collect();
    addrs.iter().find(|a| a.is_ipv4()).or(addrs.first()).copied()
}

pub fn probe(target: &str, timeout: Duration) -> Probe {
    let mut p = Probe { target: target.to_owned(), ok: false, ms: None, fail: None, health: None };
    let host = target.rsplit_once(':').map_or(target, |(h, _)| h).trim_matches(['[', ']']);
    let addrs: Vec<SocketAddr> = match target.to_socket_addrs() {
        Ok(a) => a.collect(),
        Err(_) => {
            p.fail = Some(Fail::Resolve(host.to_owned()));
            return p;
        }
    };
    let Some(addr) = addrs.iter().find(|a| a.is_ipv4()).or(addrs.first()).copied() else {
        p.fail = Some(Fail::Resolve(host.to_owned()));
        return p;
    };
    let t = Instant::now();
    match http_get(addr, host, "/v1/health", timeout) {
        Ok((200, body)) => {
            p.ms = Some(t.elapsed().as_millis() as u64);
            match serde_json::from_slice::<Value>(&body) {
                Ok(v) if v.get("service").and_then(Value::as_str) == Some("tokenhog-hub") => {
                    let proto = v.get("protocol").and_then(Value::as_str).unwrap_or("?").to_owned();
                    if proto == wire::PROTOCOL {
                        p.ok = true;
                    } else {
                        p.fail = Some(Fail::Protocol(proto));
                    }
                    p.health = Some(v);
                }
                _ => p.fail = Some(Fail::NotTokenhog("HTTP 200, not a tokenhog hub".into())),
            }
        }
        Ok((code, _)) => p.fail = Some(Fail::NotTokenhog(format!("HTTP {code}"))),
        Err(e) => {
            use std::io::ErrorKind::*;
            p.fail = Some(match e.kind() {
                ConnectionRefused => Fail::Refused,
                TimedOut | WouldBlock => Fail::Timeout,
                HostUnreachable | NetworkUnreachable | AddrNotAvailable => Fail::Unreachable(e.to_string()),
                ConnectionReset | ConnectionAborted | UnexpectedEof => Fail::NotTokenhog(e.to_string()),
                _ => Fail::Unreachable(e.to_string()),
            });
        }
    }
    p
}

/// Tunnel tools on PATH. SSH needs no third party; the relays are optional extras.
#[derive(Serialize, Debug, Clone)]
pub struct Tool {
    pub name: &'static str,
    pub found: bool,
    pub how: &'static str,
}

pub fn which(cmd: &str) -> bool {
    let exts: &[&str] = if cfg!(windows) { &[".exe", ".cmd", ""] } else { &[""] };
    std::env::var_os("PATH").is_some_and(|p| {
        std::env::split_paths(&p).any(|d| exts.iter().any(|e| d.join(format!("{cmd}{e}")).is_file()))
    })
}

pub fn tools() -> Vec<Tool> {
    vec![
        Tool { name: "ngrok", found: which("ngrok"), how: "tokenhog hub expose ngrok  (public address that never changes; free account; sees only sealed bytes)" },
        Tool { name: "bore", found: which("bore"), how: "tokenhog hub expose bore  (no account; bore.pub relay; sees only sealed bytes)" },
        Tool { name: "cloudflared", found: which("cloudflared"), how: "tokenhog hub expose cloudflared  (no account; the address changes on every restart)" },
        Tool { name: "ssh", found: which("ssh"), how: "tokenhog hub pair --ssh user@other-machine  (this machine SSHes out; no third party)" },
    ]
}

// ---- hub switches ------------------------------------------------------------------------

pub fn hub_port(cfg: &Value) -> Option<u16> {
    cfg.get("hub_server").and_then(|h| h.get("port")).and_then(Value::as_u64).map(|p| p as u16)
}

pub fn hub_bind(cfg: &Value) -> String {
    cfg.get("hub_server").and_then(|h| h.get("bind")).and_then(Value::as_str).unwrap_or("0.0.0.0").to_owned()
}

/// Where the hub actually listens right now. "0.0.0.0" (the default) opens it to the
/// network only while something there needs it: a paired machine or an unused join code
/// that hasn't expired. Otherwise this machine only; SSH and public tunnels arrive
/// locally, so they keep working. The agent re-checks every few seconds.
pub fn hub_listen(cfg: &Value, conn: &Connection, now: i64) -> String {
    let bind = hub_bind(cfg);
    if bind != "0.0.0.0" {
        return bind;
    }
    let count = |sql: &str| conn.query_row(sql, [now], |r| r.get::<_, i64>(0)).unwrap_or(1);
    let machines = count("SELECT COUNT(*) FROM machines WHERE ?1 IS NOT NULL");
    let codes = count("SELECT COUNT(*) FROM pairings WHERE used_at IS NULL AND expires_at > ?1");
    if machines > 0 || codes > 0 { bind } else { "127.0.0.1".into() }
}

/// Turn the hub on (or change where it listens). Restarts the agent service if installed.
pub fn enable_hub(port: u16, bind: &str) -> Result<bool> {
    let mut cfg = config::load();
    cfg["hub_server"] = json!({ "port": port, "bind": bind });
    config::save(&cfg)?;
    restart_agent()
}

pub fn disable_hub() -> Result<bool> {
    let mut cfg = config::load();
    if let Some(o) = cfg.as_object_mut() {
        o.remove("hub_server");
    }
    config::save(&cfg)?;
    restart_agent()
}

/// Restart the agent so it picks up config changes. false: no service installed.
pub fn restart_agent() -> Result<bool> {
    if !crate::service::installed() {
        return Ok(false);
    }
    crate::service::restart()?;
    Ok(true)
}

pub fn sanitize_name(s: &str) -> String {
    let n: String = s.chars().filter(|c| c.is_ascii_alphanumeric() || "-_.".contains(*c)).take(40).collect();
    if n.is_empty() { "machine".into() } else { n }
}

/// Create a one-time join code for `host_port` (as the OTHER machine will reach the hub).
pub fn create_pairing(conn: &Connection, name: Option<&str>, host_port: &str, ttl_min: i64) -> Result<String> {
    let now = chrono::Utc::now().timestamp();
    let p = Pairing::new();
    conn.execute(
        "INSERT INTO pairings(pairing_id, key_hex, name, created_at, expires_at) VALUES (?1,?2,?3,?4,?5)",
        params![p.id(), hex(&p.key()), name.map(sanitize_name), now, now + ttl_min * 60],
    )?;
    Ok(p.join_url(host_port))
}

/// `host` as given (may include a port, e.g. a relay's), else host + the hub's port.
pub fn host_port(host: &str, port: u16) -> String {
    if host.contains("://") {
        return host.trim_end_matches('/').to_owned(); // a full URL (public tunnel): already complete
    }
    if let Some(rest) = host.strip_prefix('[') {
        return if rest.contains("]:") { host.to_owned() } else { format!("{host}:{port}") };
    }
    match host.rsplit_once(':') {
        Some((h, p)) if !h.contains(':') && p.parse::<u16>().is_ok() => host.to_owned(),
        Some(_) => format!("[{host}]:{port}"), // bare IPv6
        None => format!("{host}:{port}"),
    }
}

/// The address to put in a join line when the caller didn't choose: the primary LAN IP.
pub fn default_host() -> Result<String> {
    lan_ip().map(|ip| ip.to_string()).context("could not detect this machine's address; pass a host")
}

/// Machines that paired since `since` (epoch s): lets the UI notice a join.
pub fn paired_since(since: i64) -> Result<Vec<String>> {
    let conn = db::open(&paths::db_path())?;
    let mut q = conn.prepare("SELECT name FROM machines WHERE paired_at >= ?1 ORDER BY paired_at")?;
    let v = q.query_map([since], |r| r.get(0))?.collect::<Result<_, _>>()?;
    Ok(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_addresses() {
        assert_eq!(classify("en0", "192.168.1.20".parse().unwrap()), Some(Kind::Lan));
        assert_eq!(classify("en0", "10.0.0.5".parse().unwrap()), Some(Kind::Lan));
        assert_eq!(classify("utun4", "10.8.0.2".parse().unwrap()), Some(Kind::Overlay));
        assert_eq!(classify("en0", "100.101.5.6".parse().unwrap()), Some(Kind::Overlay));
        assert_eq!(classify("wg0", "172.16.0.1".parse().unwrap()), Some(Kind::Overlay));
        assert_eq!(classify("eth0", "203.0.113.7".parse().unwrap()), Some(Kind::Public));
        assert_eq!(classify("lo0", "127.0.0.1".parse().unwrap()), None);
        assert_eq!(classify("en0", "169.254.3.3".parse().unwrap()), None);
    }

    #[test]
    fn host_port_keeps_explicit_ports() {
        assert_eq!(host_port("192.168.1.5", 47800), "192.168.1.5:47800");
        assert_eq!(host_port("bore.pub:41234", 47800), "bore.pub:41234");
        assert_eq!(host_port("box.local", 47800), "box.local:47800");
        assert_eq!(host_port("[fe80::1]:9000", 47800), "[fe80::1]:9000");
    }

    #[test]
    fn probe_explains_refused_and_not_tokenhog() {
        // a port nobody listens on
        let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = free.local_addr().unwrap().port();
        drop(free);
        // Windows answers a closed loopback port only after ~2 s of SYN retries
        let p = probe(&format!("127.0.0.1:{port}"), Duration::from_secs(5));
        assert_eq!(p.fail, Some(Fail::Refused));

        // something that isn't a hub
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        std::thread::spawn(move || {
            if let Ok((mut s, _)) = l.accept() {
                let mut b = [0u8; 512];
                let _ = s.read(&mut b);
                let _ = s.write_all(b"HTTP/1.0 404 Not Found\r\n\r\nnope");
            }
        });
        let p = probe(&addr.to_string(), Duration::from_secs(2));
        assert!(matches!(p.fail, Some(Fail::NotTokenhog(_))), "{:?}", p.fail);
        assert!(probe("no-such-host.invalid:1", Duration::from_secs(2)).fail.is_some_and(|f| matches!(f, Fail::Resolve(_))));
    }

    #[test]
    fn hub_opens_to_the_network_only_while_something_needs_it() {
        let c = rusqlite::Connection::open_in_memory().unwrap();
        c.execute_batch(crate::db::SCHEMA).unwrap();
        let cfg = serde_json::json!({ "hub_server": { "port": 47800, "bind": "0.0.0.0" } });
        assert_eq!(hub_listen(&cfg, &c, 1000), "127.0.0.1");
        // a join code opens it until it's used or expires
        c.execute("INSERT INTO pairings(pairing_id, key_hex, created_at, expires_at) VALUES ('p', 'k', 900, 1900)", []).unwrap();
        assert_eq!(hub_listen(&cfg, &c, 1000), "0.0.0.0");
        assert_eq!(hub_listen(&cfg, &c, 2000), "127.0.0.1");
        c.execute("INSERT INTO machines(machine_id, name, key_hex) VALUES ('m', 'box', 'k')", []).unwrap();
        assert_eq!(hub_listen(&cfg, &c, 2000), "0.0.0.0");
        // an explicit local-only setting is kept
        let local = serde_json::json!({ "hub_server": { "port": 47800, "bind": "127.0.0.1" } });
        assert_eq!(hub_listen(&local, &c, 2000), "127.0.0.1");
    }
}

/// One request over HTTP or HTTPS (public tunnels hand out HTTPS addresses).
/// Returns the status and body; network failures are errors.
pub fn request_url(method: &str, url: &str, headers: &[(&str, &str)], body: &[u8], timeout: Duration) -> anyhow::Result<(u16, Vec<u8>)> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(timeout))
        .http_status_as_error(false)
        .user_agent(concat!("tokenhog/", env!("CARGO_PKG_VERSION")))
        .build()
        .into();
    let mut resp = if method == "GET" {
        let mut r = agent.get(url).header("ngrok-skip-browser-warning", "1");
        for (k, v) in headers {
            r = r.header(*k, *v);
        }
        r.call()?
    } else {
        let mut r = agent.post(url).header("Content-Type", "application/octet-stream").header("ngrok-skip-browser-warning", "1");
        for (k, v) in headers {
            r = r.header(*k, *v);
        }
        r.send(body)?
    };
    let status = resp.status().as_u16();
    let bytes = resp.body_mut().with_config().limit(64 * 1024 * 1024).read_to_vec()?;
    Ok((status, bytes))
}

/// Probe a full hub URL (http or https): is a tokenhog hub answering there?
pub fn probe_url(base: &str, timeout: Duration) -> Probe {
    let base = base.trim_end_matches('/');
    let host = base.split_once("://").map_or(base, |(_, h)| h).split('/').next().unwrap_or(base).to_owned();
    let t0 = std::time::Instant::now();
    let done = |ok: bool, fail: Option<Fail>, health: Option<Value>| Probe {
        target: base.to_owned(), ok, ms: ok.then(|| t0.elapsed().as_millis() as u64), fail, health,
    };
    match request_url("GET", &format!("{base}/v1/health"), &[], &[], timeout) {
        Ok((200, b)) => match serde_json::from_slice::<Value>(&b) {
            Ok(v) if v.get("service").and_then(Value::as_str) == Some("tokenhog-hub") => {
                let proto = v.get("protocol").map(|p| p.as_str().map_or(p.to_string(), str::to_owned)).unwrap_or_default();
                if proto != wire::PROTOCOL {
                    done(false, Some(Fail::Protocol(proto)), Some(v))
                } else {
                    done(true, None, Some(v))
                }
            }
            _ => done(false, Some(Fail::NotTokenhog(String::from_utf8_lossy(&b).chars().take(60).collect())), None),
        },
        // the tunnel service answers for a tunnel whose far end (the main machine) is gone
        Ok((_, b)) if { let t = String::from_utf8_lossy(&b); t.contains("ERR_NGROK_3200") || t.contains("1033") || t.contains("offline") } => {
            done(false, Some(Fail::Refused), None)
        }
        Ok((code, b)) => done(false, Some(Fail::NotTokenhog(format!("HTTP {code} {}", String::from_utf8_lossy(&b).chars().take(60).collect::<String>()))), None),
        Err(e) => {
            let s = format!("{e:#}").to_lowercase();
            let fail = if s.contains("dns") || s.contains("resolve") || s.contains("host not found") || s.contains("nodename") || s.contains("lookup") {
                Fail::Resolve(host)
            } else if s.contains("refused") {
                Fail::Refused
            } else if s.contains("timed out") || s.contains("timeout") {
                Fail::Timeout
            } else {
                Fail::Unreachable(s.chars().take(80).collect())
            };
            done(false, Some(fail), None)
        }
    }
}
