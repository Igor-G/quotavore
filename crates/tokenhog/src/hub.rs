//! The hub: a small HTTP server inside `tokenhog agent` on the main machine.
//!
//!   GET  /v1/health   unauthenticated liveness probe (no data)
//!   POST /v1/pair     sealed with the one-time pairing key  -> sealed machine key
//!   POST /v1/ingest   sealed with that machine's key        -> sealed ack
//!
//! Everything except /health is sealed (see tokenhog_core::wire). The hub binds all
//! interfaces only when `tokenhog hub enable` was run; by default nothing listens.
//!
//! It may sit behind a public tunnel (`tokenhog hub expose`), so a request is checked
//! against a known machine or a live pairing code BEFORE its body is read: strangers
//! get a 403 without costing a read, and only pairing gets a small body limit.

use anyhow::{Context, Result};
use serde_json::{json, Value};
use std::io::Read;
use std::time::Duration;

use tokenhog_core::rusqlite::{params, Connection, OptionalExtension};
use tokenhog_core::wire::{self, aad, hex, key_from_hex, open_json, seal_json};
use tokenhog_core::{db, meter, net, paths, remote};

const MAX_BODY: u64 = 32 * 1024 * 1024;
const MAX_PAIR_BODY: u64 = 64 * 1024;

/// Is this caller allowed to send a body at all? (Cheap indexed lookups.)
fn admitted(conn: &Connection, req: &tiny_http::Request) -> bool {
    match req.url() {
        "/v1/pair" => header(req, "X-Tokenhog-Pairing").is_some_and(|id| {
            conn.query_row("SELECT 1 FROM pairings WHERE pairing_id = ?1 AND used_at IS NULL AND expires_at >= ?2",
                           params![id, now()], |_| Ok(())).optional().ok().flatten().is_some()
        }),
        "/v1/ingest" | "/v1/ping" => header(req, "X-Tokenhog-Machine").is_some_and(|id| {
            conn.query_row("SELECT 1 FROM machines WHERE machine_id = ?1", [id], |_| Ok(())).optional().ok().flatten().is_some()
        }),
        _ => true,
    }
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

fn header(req: &tiny_http::Request, name: &'static str) -> Option<String> {
    req.headers().iter().find(|h| h.field.equiv(name)).map(|h| h.value.as_str().to_owned())
}

fn reply(req: tiny_http::Request, code: u16, body: Vec<u8>) {
    let _ = req.respond(tiny_http::Response::from_data(body).with_status_code(code));
}

use tokenhog_core::net::sanitize_name;

fn unique_name(conn: &Connection, wanted: &str, local: &str) -> Result<String> {
    let base = sanitize_name(wanted);
    for i in 1..1000 {
        let cand = if i == 1 { base.clone() } else { format!("{base}-{i}") };
        let taken: bool = cand == local
            || conn.query_row("SELECT 1 FROM machines WHERE name = ?1", [&cand], |_| Ok(())).optional()?.is_some();
        if !taken {
            return Ok(cand);
        }
    }
    anyhow::bail!("could not find a free machine name")
}

fn handle_pair(conn: &Connection, req: &mut tiny_http::Request, body: &[u8], local: &str) -> (u16, Vec<u8>) {
    let Some(id) = header(req, "X-Tokenhog-Pairing") else { return (400, b"missing pairing id".to_vec()) };
    let row: Option<(String, Option<String>, i64, Option<i64>)> = conn
        .query_row("SELECT key_hex, name, expires_at, used_at FROM pairings WHERE pairing_id = ?1", [&id],
                   |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .optional()
        .unwrap_or(None);
    let Some((key_hex, name, expires, used)) = row else { return (403, b"unknown pairing code".to_vec()) };
    if used.is_some() || expires < now() {
        return (403, b"pairing code used or expired".to_vec());
    }
    let Some(key) = key_from_hex(&key_hex) else { return (500, vec![]) };
    let Some(hello) = open_json(&key, &aad("pair", &id), body, now()) else { return (403, b"bad pairing message".to_vec()) };

    let wanted = name.or_else(|| hello.get("name").and_then(Value::as_str).map(str::to_owned)).unwrap_or_default();
    let res = (|| -> Result<Value> {
        let name = unique_name(conn, &wanted, local)?;
        let machine_id = hex(&wire::random_bytes::<8>());
        let mkey: [u8; 32] = wire::random_bytes();
        conn.execute(
            "INSERT INTO machines(machine_id, name, key_hex, os, version, paired_at, last_seen, last_ip)
             VALUES (?1,?2,?3,?4,?5,?6,?6,?7)",
            params![machine_id, name, hex(&mkey),
                    hello.get("os").and_then(Value::as_str), hello.get("version").and_then(Value::as_str),
                    now(), req.remote_addr().map(|a| a.ip().to_string())],
        )?;
        conn.execute("UPDATE pairings SET used_at = ?1 WHERE pairing_id = ?2", params![now(), id])?;
        eprintln!("tokenhog hub: paired machine '{name}' ({machine_id})");
        Ok(json!({ "machine_id": machine_id, "key": hex(&mkey), "name": name, "hub": local,
                   "urls": tokenhog_core::expose::advertised(&tokenhog_core::config::load()) }))
    })();
    match res {
        Ok(v) => (200, seal_json(&key, &aad("pair-ok", &id), &v, now())),
        Err(e) => (500, format!("{e}").into_bytes()),
    }
}

fn handle_ingest(conn: &mut Connection, req: &tiny_http::Request, body: &[u8]) -> (u16, Vec<u8>) {
    let Some(mid) = header(req, "X-Tokenhog-Machine") else { return (400, vec![]) };
    let row: Option<(String, String)> = conn
        .query_row("SELECT key_hex, name FROM machines WHERE machine_id = ?1", [&mid], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()
        .unwrap_or(None);
    let Some((key_hex, name)) = row else { return (403, b"unknown machine (re-pair it)".to_vec()) };
    let Some(key) = key_from_hex(&key_hex) else { return (500, vec![]) };
    let Some(batch) = open_json(&key, &aad("ingest", &mid), body, now()) else { return (403, b"bad or stale message".to_vec()) };

    let res = (|| -> Result<usize> {
        let tx = conn.transaction()?;
        let mut n = 0;
        if let Some(tables) = batch.get("tables").and_then(Value::as_object) {
            for (t, rows) in tables {
                if let Some(rows) = rows.as_array() {
                    n += db::import_rows(&tx, t, rows, &name).unwrap_or(0);
                }
            }
        }
        if let Some(live) = batch.get("live").and_then(Value::as_array) {
            tx.execute("DELETE FROM live WHERE machine = ?1", [&name])?;
            db::import_rows(&tx, "live", live, &name)?;
        }
        tx.execute(
            "UPDATE machines SET last_seen = ?1, version = COALESCE(?2, version), last_ip = ?3 WHERE machine_id = ?4",
            params![now(), batch.get("version").and_then(Value::as_str), req.remote_addr().map(|a| a.ip().to_string()), mid],
        )?;
        tx.commit()?;

        // a remote machine's fresher reading lifts the shared meter every local status line shows
        if let Some(rows) = batch.get("tables").and_then(|t| t.get("meter")).and_then(Value::as_array) {
            for r in rows {
                let s = meter::MeterSample {
                    ts_ms: r.get("ts_ms").and_then(Value::as_i64).unwrap_or(0),
                    five_pct: r.get("five_pct").and_then(Value::as_f64),
                    five_reset: r.get("five_reset").and_then(Value::as_i64),
                    week_pct: r.get("week_pct").and_then(Value::as_f64),
                    week_reset: r.get("week_reset").and_then(Value::as_i64),
                    ..Default::default()
                };
                meter::Current::update_file(&paths::current_meter(), &s, now());
            }
        }
        Ok(n)
    })();
    match res {
        // the hub's current addresses: machines follow a changed tunnel address with these
        Ok(n) => (200, seal_json(&key, &aad("ingest-ok", &mid),
                                 &json!({ "ok": true, "imported": n, "urls": tokenhog_core::expose::advertised(&tokenhog_core::config::load()) }), now())),
        Err(e) => (500, format!("{e}").into_bytes()),
    }
}

/// Authenticated reachability check for `tokenhog doctor`: proves the machine key
/// still works without sending data.
fn handle_ping(conn: &Connection, req: &tiny_http::Request, body: &[u8]) -> (u16, Vec<u8>) {
    let Some(mid) = header(req, "X-Tokenhog-Machine") else { return (400, vec![]) };
    let key = conn
        .query_row("SELECT key_hex FROM machines WHERE machine_id = ?1", [&mid], |r| r.get::<_, String>(0))
        .optional()
        .unwrap_or(None)
        .and_then(|k| key_from_hex(&k));
    let Some(key) = key else { return (403, b"unknown machine (re-pair it)".to_vec()) };
    if open_json(&key, &aad("ping", &mid), body, now()).is_none() {
        return (403, b"bad or stale message".to_vec());
    }
    (200, seal_json(&key, &aad("pong", &mid), &json!({ "ok": true }), now()))
}

/// A running hub server; `stop` closes its socket so it can listen somewhere else.
pub struct Running {
    pub addr: String,
    server: std::sync::Arc<tiny_http::Server>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Running {
    pub fn stop(mut self) {
        self.server.unblock();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Start the hub server on its own thread (with its own database connection).
pub fn spawn(bind: &str, port: u16, local_name: String) -> Result<Running> {
    let server = std::sync::Arc::new(tiny_http::Server::http((bind, port))
        .map_err(|e| anyhow::anyhow!("hub could not listen on {bind}:{port}: {e}"))?);
    let mut conn = db::open(&paths::db_path())?;
    eprintln!("tokenhog hub: listening on {bind}:{port}");
    let srv = server.clone();
    let thread = std::thread::Builder::new().name("tokenhog-hub".into()).spawn(move || {
        for mut req in srv.incoming_requests() {
            if req.method().as_str() == "POST" && !admitted(&conn, &req) {
                let msg: &[u8] = if req.url() == "/v1/pair" { b"pairing code used or expired (or never issued)" } else { b"unknown machine (re-pair it)" };
                reply(req, 403, msg.to_vec());
                continue;
            }
            let limit = if req.url() == "/v1/pair" { MAX_PAIR_BODY } else { MAX_BODY };
            let mut body = Vec::new();
            if req.as_reader().take(limit).read_to_end(&mut body).is_err() {
                reply(req, 400, vec![]);
                continue;
            }
            let method = req.method().as_str().to_owned();
            let url = req.url().to_owned();
            let (code, out) = match (method.as_str(), url.as_str()) {
                ("GET", "/v1/health") => (200, json!({ "service": "tokenhog-hub", "protocol": wire::PROTOCOL,
                                                        "version": env!("CARGO_PKG_VERSION") }).to_string().into_bytes()),
                ("POST", "/v1/pair") => handle_pair(&conn, &mut req, &body, &local_name),
                ("POST", "/v1/ingest") => handle_ingest(&mut conn, &req, &body),
                ("POST", "/v1/ping") => handle_ping(&conn, &req, &body),
                _ => (404, vec![]),
            };
            reply(req, code, out);
        }
    })?;
    Ok(Running { addr: bind.to_owned(), server, thread: Some(thread) })
}

// ---- commands ----------------------------------------------------------------------

pub use tokenhog_core::net::hub_port as port_from;

pub fn enable(port: u16, bind: &str) -> Result<()> {
    let restarted = net::enable_hub(port, bind)?;
    println!("hub enabled on {bind}:{port}. Other machines can now pair with this one.");
    if !restarted {
        println!("start it with `tokenhog agent install` (or run `tokenhog agent` in a terminal)");
    } else {
        println!("agent restarted");
    }
    if cfg!(target_os = "macos") && bind != "127.0.0.1" {
        println!("macOS may ask whether `tokenhog` may accept incoming connections: allow it for pairing to work.");
    }
    println!("next: tokenhog hub pair --name <other-machine>    (other network? tokenhog hub pair --ssh user@host)");
    Ok(())
}

pub fn disable() -> Result<()> {
    net::disable_hub()?;
    println!("hub disabled: nothing listens for other machines any more (paired machines are kept).");
    Ok(())
}

pub fn pair(name: Option<String>, host: Option<String>, ttl_min: i64, public: bool) -> Result<()> {
    let cfg = crate::config();
    let port = port_from(&cfg).context("the hub is not enabled: run `tokenhog hub enable` first")?;
    let host = match host {
        Some(h) => h,
        None if public => tokenhog_core::expose::public_url(&cfg)
            .context("no public address yet: run `tokenhog hub expose ngrok` (or bore, cloudflared), then `tokenhog doctor`")?,
        None => net::default_host()?,
    };
    let conn = db::open(&paths::db_path())?;
    let url = net::create_pairing(&conn, name.as_deref(), &net::host_port(&host, port), ttl_min)?;
    println!("Run this on the other machine (valid {ttl_min} min, one use):\n");
    println!("  tokenhog join '{url}' --install-agent\n");
    println!("Not installed there yet? Install tokenhog first, then run the line above.");
    println!("Different network? `tokenhog hub pair --ssh user@host` sets up a tunnel and pairs in one go;");
    println!("`tokenhog doctor` lists every option.");
    Ok(())
}

pub fn expose(tool: Option<String>, off: bool) -> Result<()> {
    use tokenhog_core::expose;
    if off {
        expose::set(None)?;
        println!("public tunnel closed. Machines paired through it keep their data until they can reach this hub again.");
        return Ok(());
    }
    let Some(tool) = tool else {
        let cfg = crate::config();
        match (expose::from_config(&cfg), expose::status()) {
            (None, _) => {
                println!("not exposed. Reachable from anywhere with a tool you have:");
                for t in expose::TOOLS {
                    let have = net::which(t);
                    println!("  {} tokenhog hub expose {t}{}", if have { "✓" } else { " " }, if have { "" } else { "   (not installed)" });
                }
                println!("  or your own address: tokenhog hub expose https://hub.example.com");
            }
            (Some(e), s) => {
                let s = s.unwrap_or_default();
                println!("{}: {}{}", e.tool, s.state, s.url.map(|u| format!(" at {u}")).unwrap_or_default());
                if let Some(err) = s.error {
                    println!("  {err}");
                }
            }
        }
        return Ok(());
    };
    expose::set(Some(&tool))?;
    if !tokenhog_core::service::installed() {
        println!("saved. The agent opens the tunnel: tokenhog agent install");
        return Ok(());
    }
    if tool.contains("://") {
        println!("announcing {tool} to machines. Make sure it forwards to this machine's port {}.", port_from(&crate::config()).unwrap_or(0));
        return Ok(());
    }
    print!("opening a public tunnel with {tool}…");
    let _ = std::io::Write::flush(&mut std::io::stdout());
    for _ in 0..40 {
        std::thread::sleep(Duration::from_millis(500));
        match expose::status() {
            Some(s) if s.state == "up" => {
                let url = s.url.unwrap_or_default();
                let e = expose::from_config(&crate::config());
                println!(" up.\n\n  {url}\n");
                if e.as_ref().is_some_and(|e| !expose::stable(e)) {
                    println!("note: {tool} gives a new address when it restarts. Machines follow it while they can reach this hub;");
                    println!("for an address that never changes use ngrok (free account).");
                }
                println!("pair any machine: tokenhog hub pair --public --name <machine>");
                return Ok(());
            }
            Some(s) if s.state == "down" => {
                println!(" failed.\n  {}", s.error.unwrap_or_default());
                println!("the agent keeps retrying; check with `tokenhog doctor`.");
                return Ok(());
            }
            _ => {}
        }
    }
    println!(" still starting; check with `tokenhog hub expose` or `tokenhog doctor`.");
    Ok(())
}

pub fn pair_ssh(target: &str, name: Option<String>, remote_port: Option<u16>) -> Result<()> {
    let mut log = |l: String| println!("  {l}");
    match remote::pair_over_ssh(target, name.as_deref(), remote_port, &mut log)? {
        remote::SshPair::Paired { machine, os } => {
            println!("paired '{machine}' ({os}) over SSH. Its usage arrives here whenever this machine is awake and online;");
            println!("in between it buffers locally. Remove the tunnel: tokenhog tunnel remove {target}");
        }
        remote::SshPair::NeedsInstall { join_line, os } => {
            println!("the tunnel is ready, but tokenhog isn't installed on {target} ({os}).");
            println!("install it there, then run (valid 15 min):\n\n  {join_line}\n");
            println!("or re-run this command after installing.");
        }
    }
    Ok(())
}

pub fn machines() -> Result<()> {
    let conn = db::open(&paths::db_path())?;
    let mut q = conn.prepare("SELECT name, os, version, last_seen, last_ip FROM machines ORDER BY last_seen DESC")?;
    let rows: Vec<(String, Option<String>, Option<String>, Option<i64>, Option<String>)> =
        q.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?.filter_map(|r| r.ok()).collect();
    if rows.is_empty() {
        println!("no paired machines yet: `tokenhog hub pair --name <machine>`");
    }
    for (name, os, ver, seen, ip) in rows {
        let ago = seen.map(|s| now() - s).map_or("never".into(), |d| {
            if d < 120 { format!("{d}s ago") } else if d < 7200 { format!("{}m ago", d / 60) } else { format!("{}h ago", d / 3600) }
        });
        println!("  {name:<20} {:<8} v{:<8} last seen {ago:<10} {}", os.unwrap_or_default(), ver.unwrap_or_default(), ip.unwrap_or_default());
    }
    let _ = Duration::ZERO;
    Ok(())
}
