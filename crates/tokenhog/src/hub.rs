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
//! Anyone on the network can reach it, so every request is checked against a known machine
//! or a live pairing code BEFORE its body is read: strangers get a 403 or 404 without costing
//! a read, bodies have a deadline, and only pairing gets a small body limit.

use anyhow::{Context, Result};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::time::{Duration, Instant};

use crate::httpd::{self, Head};
use tokenhog_core::rusqlite::{params, Connection, OptionalExtension};
use tokenhog_core::wire::{self, aad, hex, key_from_hex, open_json, seal_json};
use tokenhog_core::{db, meter, net, paths};

const MAX_BODY: u64 = 32 * 1024 * 1024;
const MAX_PAIR_BODY: u64 = 64 * 1024;
/// What one machine may send in a day. A month of heavy history is well under it; it stops one
/// machine (or its stolen key) from filling the main machine's disk.
const DAILY_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// Short-code key exchanges between their two steps: session -> (key, pairing id, started).
type Pending = HashMap<String, ([u8; 32], String, Instant)>;
/// Wrong short-code guesses per (pairing id, address): a stranger spends only their own tries.
type Guesses = HashMap<(String, String), u32>;
const PENDING_MAX: usize = 32;
const PENDING_TTL: Duration = Duration::from_secs(60);

/// Is this caller allowed to send a body at all? (Cheap indexed lookups.)
fn admitted(conn: &Connection, req: &Head, pending: &Pending) -> bool {
    match req.path.as_str() {
        "/v1/pake" => tokenhog_core::code::open_code(conn, now()).is_some(),
        "/v1/pair" if header(req, "X-Tokenhog-Pake").is_some() => header(req, "X-Tokenhog-Pake").is_some_and(|s| pending.contains_key(&s)),
        "/v1/pair" => header(req, "X-Tokenhog-Pairing").is_some_and(|id| {
            conn.query_row("SELECT 1 FROM pairings WHERE pairing_id = ?1 AND used_at IS NULL AND expires_at >= ?2",
                           params![id, now()], |_| Ok(())).optional().ok().flatten().is_some()
        }),
        "/v1/ingest" | "/v1/ping" => header(req, "X-Tokenhog-Machine").is_some_and(|id| {
            conn.query_row("SELECT 1 FROM machines WHERE machine_id = ?1", [id], |_| Ok(())).optional().ok().flatten().is_some()
        }),
        _ => false,
    }
}

/// Who is asking, for per-address limits: the IP, IPv6 by its /64 (one machine has many).
fn source(req: &Head) -> String {
    match req.remote.map(|a| a.ip()) {
        Some(std::net::IpAddr::V6(v6)) => match v6.to_ipv4_mapped() {
            Some(v4) => v4.to_string(),
            None => { let s = v6.segments(); format!("{:x}:{:x}:{:x}:{:x}::/64", s[0], s[1], s[2], s[3]) }
        },
        Some(ip) => ip.to_string(),
        None => String::new(),
    }
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

fn header(req: &Head, name: &'static str) -> Option<String> {
    req.header(name)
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

fn handle_pair(conn: &Connection, req: &Head, body: &[u8], local: &str) -> (u16, Vec<u8>) {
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

    match register(conn, req.remote.map(|a| a.ip().to_string()), &hello, name, &id, local) {
        Ok(v) => (200, seal_json(&key, &aad("pair-ok", &id), &v, now())),
        Err(e) => (500, format!("{e}").into_bytes()),
    }
}

/// Short code, step 1: the joiner's SPAKE2 message in, ours out. The key is kept for step 2.
fn handle_pake(conn: &Connection, req: &Head, body: &[u8], pending: &mut Pending, guesses: &Guesses) -> (u16, Vec<u8>) {
    let Some((pairing_id, code)) = tokenhog_core::code::open_code(conn, now()) else { return (403, b"no open code".to_vec()) };
    if guesses.get(&(pairing_id.clone(), source(req))).is_some_and(|&n| n >= tokenhog_core::code::MAX_FAILURES_PER_SOURCE) {
        return (429, b"too many wrong tries from this machine: create a new code on the main machine".to_vec());
    }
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
fn handle_pake_pair(conn: &Connection, req: &Head, body: &[u8], local: &str, pending: &mut Pending, guesses: &mut Guesses) -> (u16, Vec<u8>) {
    let Some(session) = header(req, "X-Tokenhog-Pake") else { return (400, vec![]) };
    let Some((key, pairing_id, _)) = pending.remove(&session) else { return (403, b"unknown session".to_vec()) };
    let Some(hello) = open_json(&key, &aad("pair", &session), body, now()) else {
        tokenhog_core::code::failed(conn, &pairing_id, now());
        if guesses.len() > 1024 {
            guesses.clear(); // old codes' counts; the open code's own limit still holds
        }
        *guesses.entry((pairing_id, source(req))).or_insert(0) += 1;
        return (403, b"wrong code".to_vec());
    };
    // still open? (it may have been used, cancelled or replaced since step 1)
    if tokenhog_core::code::open_code(conn, now()).is_none_or(|(id, _)| id != pairing_id) {
        return (403, b"code used or expired".to_vec());
    }
    let name: Option<String> = conn.query_row("SELECT name FROM pairings WHERE pairing_id = ?1", [&pairing_id], |r| r.get(0)).optional().ok().flatten().flatten();
    match register(conn, req.remote.map(|a| a.ip().to_string()), &hello, name, &pairing_id, local) {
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

fn handle_ingest(conn: &mut Connection, req: &Head, body: &[u8]) -> (u16, Vec<u8>) {
    let Some(mid) = header(req, "X-Tokenhog-Machine") else { return (400, vec![]) };
    let row: Option<(String, String)> = conn
        .query_row("SELECT key_hex, name FROM machines WHERE machine_id = ?1", [&mid], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()
        .unwrap_or(None);
    let Some((key_hex, name)) = row else { return (403, b"unknown machine (re-pair it)".to_vec()) };
    let Some(key) = key_from_hex(&key_hex) else { return (500, vec![]) };
    let Some(batch) = open_json(&key, &aad("ingest", &mid), body, now()) else { return (403, b"bad or stale message".to_vec()) };
    let ip = req.remote.map(|a| a.ip().to_string());
    match import_batch(conn, &mid, &name, &batch, ip) {
        // the hub's current addresses: machines follow a changed LAN address with these
        Ok(n) => {
            let mut v = json!({ "ok": true, "imported": n });
            if let Some(nonce) = batch.get("nonce").and_then(Value::as_str).filter(|n| n.len() <= 64) {
                v["nonce"] = json!(nonce);
            }
            (200, seal_json(&key, &aad("ingest-ok", &mid), &ack(v), now()))
        }
        Err(e) => (500, format!("{e}").into_bytes()),
    }
}

/// What every confirmation tells a machine besides its own news: the hub's addresses, and
/// its relay, so machines follow a changed LAN address and learn about a new relay.
pub(crate) fn ack(mut v: Value) -> Value {
    let cfg = tokenhog_core::config::load();
    v["urls"] = json!(net::advertised(&cfg));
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
fn handle_ping(conn: &Connection, req: &Head, body: &[u8]) -> (u16, Vec<u8>) {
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
    server: httpd::Server,
    finder: Option<(std::sync::Arc<std::sync::atomic::AtomicBool>, std::thread::JoinHandle<()>)>,
}

impl Running {
    pub fn stop(mut self) {
        if let Some((stop, t)) = self.finder.take() {
            stop.store(true, std::sync::atomic::Ordering::Relaxed);
            let _ = t.join();
        }
        self.server.stop();
    }
}

/// The hub's side of the server: owns the database connection; runs on one thread.
struct Hub {
    conn: Connection,
    local_name: String,
    pending: Pending,
    guesses: Guesses,
    /// machine id -> (UTC day, bytes it sent that day)
    sent: HashMap<String, (i64, u64)>,
}

impl httpd::Handler for Hub {
    fn admit(&mut self, req: &Head) -> Result<u64, (u16, Vec<u8>)> {
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/v1/health") => Ok(0),
            ("POST", p @ ("/v1/pair" | "/v1/pake" | "/v1/ingest" | "/v1/ping")) => {
                if !admitted(&self.conn, req, &self.pending) {
                    let msg: &[u8] = if p == "/v1/pair" || p == "/v1/pake" { b"pairing code used or expired (or never issued)" } else { b"unknown machine (re-pair it)" };
                    return Err((403, msg.to_vec()));
                }
                // only batches that opened with the machine's key count (see `handle`): its id
                // alone, which anyone on the network can see, can't use up its allowance
                if p == "/v1/ingest" {
                    let mid = header(req, "X-Tokenhog-Machine").unwrap_or_default();
                    if self.sent.get(&mid).is_some_and(|&(day, n)| day == now() / 86_400 && n + req.length() > DAILY_BYTES) {
                        return Err((429, b"this machine sent its daily limit; the rest waits until tomorrow".to_vec()));
                    }
                }
                Ok(if p == "/v1/pair" || p == "/v1/pake" { MAX_PAIR_BODY } else { MAX_BODY })
            }
            _ => Err((404, vec![])),
        }
    }

    fn handle(&mut self, req: &Head, body: &[u8]) -> (u16, Vec<u8>) {
        let (conn, local_name, pending, guesses) = (&mut self.conn, &self.local_name, &mut self.pending, &mut self.guesses);
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/v1/health") => (200, json!({ "service": "tokenhog-hub", "protocol": wire::PROTOCOL,
                                                   "version": env!("CARGO_PKG_VERSION") }).to_string().into_bytes()),
            ("POST", "/v1/pake") => handle_pake(conn, req, body, pending, guesses),
            ("POST", "/v1/pair") if header(req, "X-Tokenhog-Pake").is_some() => handle_pake_pair(conn, req, body, local_name, pending, guesses),
            ("POST", "/v1/pair") => handle_pair(conn, req, body, local_name),
            ("POST", "/v1/ingest") => {
                let out = handle_ingest(conn, req, body);
                if out.0 == 200 {
                    let day = now() / 86_400;
                    let e = self.sent.entry(header(req, "X-Tokenhog-Machine").unwrap_or_default()).or_insert((day, 0));
                    if e.0 != day {
                        *e = (day, 0);
                    }
                    e.1 += body.len() as u64;
                }
                out
            }
            ("POST", "/v1/ping") => handle_ping(conn, req, body),
            _ => (404, vec![]),
        }
    }
}

/// Start the hub server on its own threads (with its own database connection).
pub fn spawn(bind: &str, port: u16, local_name: String) -> Result<Running> {
    let conn = db::open(&paths::db_path())?;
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
    let server = match httpd::Server::start(bind, port, Hub { conn, local_name, pending: HashMap::new(), guesses: HashMap::new(), sent: HashMap::new() }) {
        Ok(s) => s,
        Err(e) => {
            if let Some((stop, t)) = finder {
                stop.store(true, std::sync::atomic::Ordering::Relaxed);
                let _ = t.join();
            }
            anyhow::bail!("hub could not listen on {bind}:{port}: {e}");
        }
    };
    eprintln!("tokenhog hub: listening on {bind}:{port}");
    Ok(Running { addr: bind.to_owned(), server, finder })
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
    println!("next: tokenhog hub pair --name <other-machine>    (other network? tokenhog relay enable)");
    Ok(())
}

pub fn disable() -> Result<()> {
    net::disable_hub()?;
    println!("hub disabled: nothing listens for other machines any more (paired machines are kept).");
    Ok(())
}

pub fn pair(name: Option<String>, host: Option<String>, ttl_min: i64) -> Result<()> {
    let cfg = crate::config();
    let relay = tokenhog_core::relay::Owner::from_config(&cfg).is_some();
    let short = host.is_none();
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
    if !relay {
        println!("Different network? `tokenhog relay enable` makes codes work from anywhere.");
    }
    Ok(())
}

fn print_code(code: &str, ttl_min: i64) {
    let anywhere = tokenhog_core::code::parse(code).is_some_and(|(n, _)| n.is_some());
    let (where_, ttl) = if anywhere { ("any network", ttl_min.min(10)) } else { ("same network", ttl_min) };
    println!("Pairing code ({where_}, valid {ttl} min, one use):\n\n  {code}\n");
    println!("On the other machine, tell Claude Code \"join Tokenhog with code {code}\"");
    println!("(with the Tokenhog plugin), or run:  tokenhog join {code} --install-agent\n");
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

        // three wrong guesses lock out the address they came from, not the code: a stranger can't
        // spend the real joiner's tries
        let c2 = code::create(&conn, None, 15).unwrap();
        for _ in 0..code::MAX_FAILURES_PER_SOURCE {
            assert!(matches!(code::try_hub(&base, "BBBB-BBBB", &hello).unwrap(), Attempt::WrongCode));
        }
        let e = code::try_hub(&base, &c2, &hello).err().expect("this address is out of tries");
        assert!(e.to_string().contains("too many wrong tries"), "{e}");
        assert_eq!(code::open_code(&conn, now()).map(|(_, c)| c), Some(c2), "the code stays open for others");
        run.stop();
        let _ = std::fs::remove_dir_all(&home);
    }
}
