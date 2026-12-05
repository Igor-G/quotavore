//! The hub: a small HTTP server inside `tokenhog agent` on the main machine.
//!
//!   GET  /v1/health   unauthenticated liveness probe (no data)
//!   POST /v1/pair     sealed with the one-time pairing key  -> sealed machine key
//!   POST /v1/pake     a short code's first step (SPAKE2)    -> the hub's SPAKE2 message
//!   UDP  <port>       `tokenhog-v1 find` -> port and name, only while a short code is open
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
use std::collections::HashMap;
use std::io::Read;
use std::time::{Duration, Instant};

use tokenhog_core::rusqlite::{params, Connection, OptionalExtension};
use tokenhog_core::wire::{self, aad, hex, key_from_hex, open_json, seal_json};
use tokenhog_core::{db, meter, net, paths, remote};

const MAX_BODY: u64 = 32 * 1024 * 1024;
const MAX_PAIR_BODY: u64 = 64 * 1024;

/// Short-code key exchanges between their two steps: session -> (key, pairing id, started).
type Pending = HashMap<String, ([u8; 32], String, Instant)>;
const PENDING_MAX: usize = 32;
const PENDING_TTL: Duration = Duration::from_secs(60);

/// Is this caller allowed to send a body at all? (Cheap indexed lookups.)
fn admitted(conn: &Connection, req: &tiny_http::Request, pending: &Pending) -> bool {
    match req.url() {
        "/v1/pake" => tokenhog_core::code::open_code(conn, now()).is_some(),
        "/v1/pair" if header(req, "X-Tokenhog-Pake").is_some() => header(req, "X-Tokenhog-Pake").is_some_and(|s| pending.contains_key(&s)),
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

/// A short, printable label from another machine (its OS, its version).
fn short(s: &str) -> String {
    s.chars().filter(|c| c.is_ascii_graphic() || *c == ' ').take(40).collect()
}

/// A free name for a new machine. `fresh`: also not one a removed machine used, so a machine that
/// joined with an invite can't take over what an earlier one sent under that name.
fn unique_name(conn: &Connection, wanted: &str, local: &str, fresh: bool) -> Result<String> {
    let base = sanitize_name(wanted);
    for i in 1..1000 {
        let cand = if i == 1 { base.clone() } else { format!("{base}-{i}") };
        let taken: bool = cand == local
            || conn.query_row("SELECT 1 FROM machines WHERE name = ?1", [&cand], |_| Ok(())).optional()?.is_some()
            || (fresh && conn.query_row("SELECT 1 FROM requests WHERE machine = ?1 LIMIT 1", [&cand], |_| Ok(())).optional()?.is_some());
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

    match register(conn, req.remote_addr().map(|a| a.ip().to_string()), &hello, name, &id, local) {
        Ok(v) => (200, seal_json(&key, &aad("pair-ok", &id), &v, now())),
        Err(e) => (500, format!("{e}").into_bytes()),
    }
}

/// Short code, step 1: the joiner's SPAKE2 message in, ours out. The key is kept for step 2.
fn handle_pake(conn: &Connection, body: &[u8], pending: &mut Pending) -> (u16, Vec<u8>) {
    let Some((pairing_id, code)) = tokenhog_core::code::open_code(conn, now()) else { return (403, b"no open code".to_vec()) };
    let msg = serde_json::from_slice::<Value>(body).ok()
        .and_then(|v| v.get("msg").and_then(Value::as_str).and_then(wire::unhex));
    let Some(msg) = msg else { return (400, b"bad request".to_vec()) };
    let Some((ours, key)) = tokenhog_core::code::hub_exchange(&code, &msg) else { return (400, b"bad key message".to_vec()) };
    pending.retain(|_, (_, _, at)| at.elapsed() < PENDING_TTL);
    if pending.len() >= PENDING_MAX {
        return (429, b"busy, try again".to_vec());
    }
    let session = hex(&wire::random_bytes::<12>());
    pending.insert(session.clone(), (key, pairing_id, Instant::now()));
    (200, json!({ "session": session, "msg": hex(&ours) }).to_string().into_bytes())
}

/// Short code, step 2: the hello sealed with the agreed key. If it doesn't open, the
/// joiner had another code: that counts as a wrong guess.
fn handle_pake_pair(conn: &Connection, req: &tiny_http::Request, body: &[u8], local: &str, pending: &mut Pending) -> (u16, Vec<u8>) {
    let Some(session) = header(req, "X-Tokenhog-Pake") else { return (400, vec![]) };
    let Some((key, pairing_id, _)) = pending.remove(&session) else { return (403, b"unknown session".to_vec()) };
    let Some(hello) = open_json(&key, &aad("pair", &session), body, now()) else {
        tokenhog_core::code::failed(conn, &pairing_id, now());
        return (403, b"wrong code".to_vec());
    };
    // still open? (it may have been used, cancelled or replaced since step 1)
    if tokenhog_core::code::open_code(conn, now()).is_none_or(|(id, _)| id != pairing_id) {
        return (403, b"code used or expired".to_vec());
    }
    let name: Option<String> = conn.query_row("SELECT name FROM pairings WHERE pairing_id = ?1", [&pairing_id], |r| r.get(0)).optional().ok().flatten().flatten();
    match register(conn, req.remote_addr().map(|a| a.ip().to_string()), &hello, name, &pairing_id, local) {
        Ok(v) => (200, seal_json(&key, &aad("pair-ok", &session), &v, now())),
        Err(e) => (500, format!("{e}").into_bytes()),
    }
}

/// Add the machine that proved it holds a pairing code; marks the code used.
pub(crate) fn register(conn: &Connection, ip: Option<String>, hello: &Value, name: Option<String>, pairing_id: &str, local: &str) -> Result<Value> {
    let id = pairing_id;
    let wanted = name.or_else(|| hello.get("name").and_then(Value::as_str).map(str::to_owned)).unwrap_or_default();
    {
        let name = unique_name(conn, &wanted, local, id == "invite")?;
        let machine_id = hex(&wire::random_bytes::<8>());
        let mkey: [u8; 32] = wire::random_bytes();
        conn.execute(
            "INSERT INTO machines(machine_id, name, key_hex, os, version, paired_at, last_seen, last_ip)
             VALUES (?1,?2,?3,?4,?5,?6,?6,?7)",
            params![machine_id, name, hex(&mkey),
                    hello.get("os").and_then(Value::as_str).map(short), hello.get("version").and_then(Value::as_str).map(short),
                    now(), ip],
        )?;
        // an invite stays usable; a code or join line is spent, and a short code shown next to
        // this join line has done its job too
        if id != "invite" {
            conn.execute("UPDATE pairings SET used_at = ?1 WHERE pairing_id = ?2", params![now(), id])?;
            conn.execute("UPDATE pairings SET expires_at = ?1 WHERE code IS NOT NULL AND used_at IS NULL AND expires_at > ?1", [now()])?;
        }
        eprintln!("tokenhog hub: paired machine '{name}' ({machine_id})");
        // with a relay, the agent registers the new machine's send key there within seconds
        Ok(ack(json!({ "machine_id": machine_id, "key": hex(&mkey), "name": name, "hub": local })))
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
    let ip = req.remote_addr().map(|a| a.ip().to_string());
    match import_batch(conn, &mid, &name, &batch, ip) {
        // the hub's current addresses: machines follow a changed tunnel address with these
        Ok(n) => (200, seal_json(&key, &aad("ingest-ok", &mid), &ack(json!({ "ok": true, "imported": n })), now())),
        Err(e) => (500, format!("{e}").into_bytes()),
    }
}

/// What every confirmation tells a machine besides its own news: the hub's addresses, and
/// its relay, so machines follow a changed tunnel address and learn about a new relay.
pub(crate) fn ack(mut v: Value) -> Value {
    let cfg = tokenhog_core::config::load();
    v["urls"] = json!(tokenhog_core::expose::advertised(&cfg));
    if let Some(r) = tokenhog_core::relay::Owner::from_config(&cfg) {
        v["relay"] = r.public();
    }
    v
}

/// Import one machine's batch (from a direct send or from the relay), in one transaction.
pub(crate) fn import_batch(conn: &mut Connection, mid: &str, name: &str, batch: &Value, ip: Option<String>) -> Result<usize> {
    {
        let tx = conn.transaction()?;
        let mut n = 0;
        if let Some(tables) = batch.get("tables").and_then(Value::as_object) {
            for (t, rows) in tables {
                if let Some(rows) = rows.as_array() {
                    n += db::import_rows(&tx, t, rows, name).unwrap_or(0);
                }
            }
        }
        if let Some(live) = batch.get("live").and_then(Value::as_array) {
            tx.execute("DELETE FROM live WHERE machine = ?1", [&name])?;
            db::import_rows(&tx, "live", live, name)?;
        }
        tx.execute(
            "UPDATE machines SET last_seen = ?1, version = COALESCE(?2, version), last_ip = COALESCE(?3, last_ip) WHERE machine_id = ?4",
            params![now(), batch.get("version").and_then(Value::as_str).map(short), ip, mid],
        )?;
        tx.commit()?;

        // a remote machine's fresher reading lifts the shared meter every local status line shows
        if let Some(rows) = batch.get("tables").and_then(|t| t.get("meter")).and_then(Value::as_array) {
            let t = now();
            // only plausible readings: a reading from the future, or a window resetting further
            // ahead than its length, would stick on every status line
            for r in rows {
                let ts_ms = r.get("ts_ms").and_then(Value::as_i64).unwrap_or(0);
                if ts_ms > (t + 300) * 1000 {
                    continue;
                }
                let within = |k: &str, len: i64| r.get(k).and_then(Value::as_i64).filter(|&v| v <= t + len + 300);
                let pct = |k: &str| r.get(k).and_then(Value::as_f64).filter(|v| v.is_finite()).map(|v| v.clamp(0.0, 100.0));
                let s = meter::MeterSample {
                    ts_ms,
                    five_pct: pct("five_pct"),
                    five_reset: within("five_reset", 5 * 3600),
                    week_pct: pct("week_pct"),
                    week_reset: within("week_reset", 7 * 86_400),
                    ..Default::default()
                };
                meter::Current::update_file(&paths::current_meter(), &s, now());
            }
        }
        Ok(n)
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
    finder: Option<(std::sync::Arc<std::sync::atomic::AtomicBool>, std::thread::JoinHandle<()>)>,
}

impl Running {
    pub fn stop(mut self) {
        self.server.unblock();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        if let Some((stop, t)) = self.finder.take() {
            stop.store(true, std::sync::atomic::Ordering::Relaxed);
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
    // answer short-code broadcasts on the same port (UDP); nothing else is said over it
    let finder = match std::net::UdpSocket::bind((bind, port)) {
        Ok(sock) => {
            let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let (s, c, name) = (stop.clone(), db::open(&paths::db_path())?, local_name.clone());
            let t = std::thread::Builder::new().name("tokenhog-find".into())
                .spawn(move || tokenhog_core::code::responder(sock, c, port, name, s))?;
            Some((stop, t))
        }
        Err(e) => {
            eprintln!("tokenhog hub: short codes can't be found on this network (UDP {bind}:{port}: {e})");
            None
        }
    };
    let srv = server.clone();
    let thread = std::thread::Builder::new().name("tokenhog-hub".into()).spawn(move || {
        let mut pending: Pending = HashMap::new();
        for mut req in srv.incoming_requests() {
            if req.method().as_str() == "POST" && !admitted(&conn, &req, &pending) {
                let msg: &[u8] = if req.url() == "/v1/pair" || req.url() == "/v1/pake" { b"pairing code used or expired (or never issued)" } else { b"unknown machine (re-pair it)" };
                reply(req, 403, msg.to_vec());
                continue;
            }
            let limit = if req.url() == "/v1/pair" || req.url() == "/v1/pake" { MAX_PAIR_BODY } else { MAX_BODY };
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
                ("POST", "/v1/pake") => handle_pake(&conn, &body, &mut pending),
                ("POST", "/v1/pair") if header(&req, "X-Tokenhog-Pake").is_some() => handle_pake_pair(&conn, &req, &body, &local_name, &mut pending),
                ("POST", "/v1/pair") => handle_pair(&conn, &mut req, &body, &local_name),
                ("POST", "/v1/ingest") => handle_ingest(&mut conn, &req, &body),
                ("POST", "/v1/ping") => handle_ping(&conn, &req, &body),
                _ => (404, vec![]),
            };
            reply(req, code, out);
        }
    })?;
    Ok(Running { addr: bind.to_owned(), server, thread: Some(thread), finder })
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
    let relay = tokenhog_core::relay::Owner::from_config(&cfg).is_some();
    let short = !public && host.is_none();
    if port_from(&cfg).is_none() && relay && short {
        // relay only: nothing listens here, the code is the only way in
        let conn = db::open(&paths::db_path())?;
        let code = tokenhog_core::code::create(&conn, name.as_deref(), ttl_min)?;
        anyhow::ensure!(tokenhog_core::code::parse(&code).is_some_and(|(n, _)| n.is_some()),
            "the relay can't be reached, and this machine doesn't accept direct connections: try again, or `tokenhog hub enable`");
        print_code(&code, ttl_min);
        return Ok(());
    }
    let port = port_from(&cfg).context("the hub is not enabled: run `tokenhog hub enable` (same network) or `tokenhog relay enable` (any network) first")?;
    let host = match host {
        Some(h) => h,
        None if public => tokenhog_core::expose::public_url(&cfg)
            .context("no public address yet: run `tokenhog hub expose ngrok` (or bore, cloudflared), then `tokenhog doctor`")?,
        None => net::default_host()?,
    };
    let conn = db::open(&paths::db_path())?;
    let url = net::create_pairing(&conn, name.as_deref(), &net::host_port(&host, port), ttl_min)?;
    if short {
        let code = tokenhog_core::code::create(&conn, name.as_deref(), ttl_min)?;
        print_code(&code, ttl_min);
        println!("If it can't find this machine, use the full join line instead:\n");
    } else {
        println!("Run this on the other machine (valid {ttl_min} min, one use):\n");
    }
    println!("  tokenhog join '{url}' --install-agent\n");
    println!("Not installed there yet? Install tokenhog first, then run the line above.");
    println!("Different network? `tokenhog hub pair --ssh user@host` sets up a tunnel and pairs in one go;");
    println!("`tokenhog doctor` lists every option.");
    Ok(())
}

fn print_code(code: &str, ttl_min: i64) {
    let anywhere = tokenhog_core::code::parse(code).is_some_and(|(n, _)| n.is_some());
    let (where_, ttl) = if anywhere { ("any network", ttl_min.min(10)) } else { ("same network", ttl_min) };
    println!("Pairing code ({where_}, valid {ttl} min, one use):\n\n  {code}\n");
    println!("On the other machine, tell Claude Code \"join Tokenhog with code {code}\"");
    println!("(with the Tokenhog plugin), or run:  tokenhog join {code} --install-agent\n");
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

#[cfg(test)]
mod tests {
    use super::*;
    use tokenhog_core::code::{self, Attempt};

    /// A real hub on loopback, in a home of its own: find it, guess wrong, pair, and the code is spent.
    #[test]
    fn short_code_pairing_end_to_end() {
        let home = std::env::temp_dir().join(format!("tokenhog-hubtest-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        // SAFETY: the only test in this binary that touches the environment
        unsafe { std::env::set_var("TOKENHOG_HOME", &home) };
        let conn = db::open(&paths::db_path()).unwrap();
        let port = 47_900 + (std::process::id() % 90) as u16;
        let run = spawn("127.0.0.1", port, "main-mac".into()).unwrap();
        let base = format!("http://127.0.0.1:{port}");

        // nothing open: no answer to a broadcast, and step 1 is refused
        assert!(code::discover(port, Duration::from_millis(600)).is_empty());
        let c = code::create(&conn, Some("linux-box"), 15).unwrap();
        let found = code::discover(port, Duration::from_millis(900));
        assert_eq!(found.iter().map(|f| f.base.as_str()).collect::<Vec<_>>(), [base.as_str()], "{found:?}");
        assert_eq!(found[0].name, "main-mac");

        // a wrong code doesn't pair, and counts against the code
        let hello = code::hello("joiner");
        assert!(matches!(code::try_hub(&base, "AAAA-AAAA", &hello).unwrap(), Attempt::WrongCode));
        let fails: i64 = conn.query_row("SELECT failures FROM pairings WHERE code = ?1", [&c], |r| r.get(0)).unwrap();
        assert_eq!(fails, 1);

        // the right one does, with the name chosen on the hub, and only once
        let Attempt::Paired(reply) = code::try_hub(&base, &c.to_lowercase().replace('-', " "), &hello).unwrap() else { panic!("not paired") };
        let mid = reply["machine_id"].as_str().unwrap().to_owned();
        assert_eq!(reply["name"], "linux-box");
        assert_eq!(reply["hub"], "main-mac");
        let name: String = conn.query_row("SELECT name FROM machines WHERE machine_id = ?1", [&mid], |r| r.get(0)).unwrap();
        assert_eq!(name, "linux-box");
        assert!(matches!(code::try_hub(&base, &c, &hello).unwrap(), Attempt::WrongCode));
        assert!(code::discover(port, Duration::from_millis(600)).is_empty());

        // three wrong guesses cancel a code
        let c2 = code::create(&conn, None, 15).unwrap();
        for _ in 0..3 {
            assert!(matches!(code::try_hub(&base, "BBBB-BBBB", &hello).unwrap(), Attempt::WrongCode));
        }
        assert!(matches!(code::try_hub(&base, &c2, &hello).unwrap(), Attempt::WrongCode));
        run.stop();
        let _ = std::fs::remove_dir_all(&home);
    }
}
