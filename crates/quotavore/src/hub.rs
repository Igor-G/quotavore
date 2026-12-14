//! The hub: a small HTTP server inside `quotavore agent` on the main machine.
//!
//!   GET  /v1/health   unauthenticated liveness probe (no data)
//!   POST /v1/pair     sealed with the one-time pairing key  -> sealed machine key
//!   POST /v1/pake     a short code's first step (SPAKE2)    -> the hub's SPAKE2 message
//!   UDP  <port>       `quotavore-v1 find` -> port and name, only while a short code is open
//!   POST /v1/ingest   sealed with that machine's key        -> sealed ack
//!
//! Everything except /health is sealed (see quotavore_core::wire). The hub binds all
//! interfaces only when `quotavore hub enable` was run; by default nothing listens.
//!
//! Anyone on the network can reach it, so every request is checked against a known machine
//! or a live pairing code BEFORE its body is read: strangers get a 403 or 404 without costing
//! a read, bodies have a deadline, and only pairing gets a small body limit.

use anyhow::{Context, Result};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::httpd::{self, Head};
use quotavore_core::rusqlite::{params, Connection, OptionalExtension};
use quotavore_core::wire::{self, aad, hex, key_from_hex, open_json, seal_json};
use quotavore_core::{db, meter, net, paths};

/// A direct batch (machines keep theirs to half of this).
const MAX_BODY: u64 = 16 * 1024 * 1024;
const MAX_PAIR_BODY: u64 = 64 * 1024;
/// What one machine may send in a day. A month of heavy history is well under it; it stops one
/// machine (or its stolen key) from filling the main machine's disk.
pub(crate) const DAILY_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// Short-code key exchanges between their two steps: session -> (key, pairing id, started, source).
type Pending = HashMap<String, ([u8; 32], String, Instant, String)>;
/// Wrong short-code guesses per (pairing id, address): a stranger spends only their own tries.
type Guesses = HashMap<(String, String), u32>;
const PENDING_MAX: usize = 32;
/// key exchanges one address may have between their steps
const PENDING_PER_SOURCE: usize = 4;
const PENDING_TTL: Duration = Duration::from_secs(60);

/// Bytes each machine sent today, directly or through the relay: machine id -> (UTC day, bytes).
static SENT: Mutex<Option<HashMap<String, (i64, u64)>>> = Mutex::new(None);

/// Would `n` more bytes take this machine past its daily allowance?
pub(crate) fn over_daily(mid: &str, n: u64) -> bool {
    let sent = SENT.lock().unwrap_or_else(|p| p.into_inner());
    sent.as_ref().and_then(|m| m.get(mid)).is_some_and(|&(day, used)| day == now() / 86_400 && used.saturating_add(n) > DAILY_BYTES)
}

/// Bytes a machine sent today.
#[cfg(test)]
pub(crate) fn sent_today(mid: &str) -> u64 {
    let sent = SENT.lock().unwrap_or_else(|p| p.into_inner());
    sent.as_ref().and_then(|m| m.get(mid)).filter(|&&(day, _)| day == now() / 86_400).map_or(0, |&(_, n)| n)
}

/// Counts `n` bytes a machine sent (only batches that opened with its key are counted).
pub(crate) fn count_sent(mid: &str, n: u64) {
    let mut sent = SENT.lock().unwrap_or_else(|p| p.into_inner());
    let day = now() / 86_400;
    let m = sent.get_or_insert_with(HashMap::new);
    m.retain(|_, (d, _)| *d == day);
    let e = m.entry(mid.to_owned()).or_insert((day, 0));
    e.1 = e.1.saturating_add(n);
}

// ---- how far the hub has everything from a machine ----
//
// A batch says, per table, which watermark it starts after (`from`) and which it reaches (`to`).
// The hub keeps, per machine, how far it has everything (`machines.ship_marks`). A batch that
// starts within that is imported and moves it on; one that starts beyond it means something
// before it never arrived (a batch the relay dropped after a week): it is refused, and the
// machine, seeing the hub's marks in its receipt, sends again from there. Imports are upserts,
// so a batch that overlaps what the hub has does no harm.

/// A batch's (from, to) marks, or None for a machine from before 0.6.
pub(crate) fn span(batch: &Value) -> Option<(Map<String, Value>, Map<String, Value>)> {
    let clean = |k: &str| -> Option<Map<String, Value>> {
        let m = batch.get(k)?.as_object()?;
        Some(m.iter().filter(|(t, v)| db::SHIP_TABLES.contains(&t.as_str()) && v.as_i64().is_some_and(|v| v >= 0))
              .map(|(t, v)| (t.clone(), v.clone())).collect())
    };
    Some((clean("from")?, clean("to")?))
}

fn mark(m: &Map<String, Value>, t: &str) -> i64 {
    m.get(t).and_then(Value::as_i64).unwrap_or(0)
}

/// The machine's marks, or None before its first batch with marks.
pub(crate) fn stored_marks(conn: &Connection, mid: &str) -> Result<Option<Map<String, Value>>> {
    let raw: Option<String> = conn.query_row("SELECT ship_marks FROM machines WHERE machine_id = ?1", [mid], |r| r.get(0)).optional()?.flatten();
    Ok(raw.and_then(|r| serde_json::from_str(&r).ok()))
}

/// Does a batch starting at `from` follow on from what the hub has? Always, before the first.
pub(crate) fn follows(stored: Option<&Map<String, Value>>, from: &Map<String, Value>) -> bool {
    stored.is_none_or(|s| from.iter().all(|(t, v)| v.as_i64().unwrap_or(0) <= mark(s, t)))
}

/// Does a batch reaching `to` bring nothing the hub doesn't have? (A copy of a batch it took
/// before: sent twice, or replayed by the relay.)
pub(crate) fn nothing_new(stored: Option<&Map<String, Value>>, to: &Map<String, Value>) -> bool {
    stored.is_some_and(|s| to.iter().all(|(t, v)| v.as_i64().unwrap_or(0) <= mark(s, t)))
}

/// Did an import fail only because the database was busy? (Worth trying again; anything else
/// would fail again the same way.)
pub(crate) fn transient(e: &anyhow::Error) -> bool {
    use quotavore_core::rusqlite::{Error, ErrorCode};
    e.chain().any(|c| matches!(c.downcast_ref::<Error>(),
        Some(Error::SqliteFailure(f, _)) if matches!(f.code, ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked)))
}

/// Moves the machine's marks on to `to` (never back). Returns the new marks.
pub(crate) fn advance(conn: &Connection, mid: &str, stored: Option<Map<String, Value>>, to: &Map<String, Value>) -> Result<Map<String, Value>> {
    let mut m = stored.unwrap_or_default();
    for (t, v) in to {
        let v = v.as_i64().unwrap_or(0);
        if v > mark(&m, t) {
            m.insert(t.clone(), json!(v));
        }
    }
    conn.execute("UPDATE machines SET ship_marks = ?1 WHERE machine_id = ?2", params![Value::Object(m.clone()).to_string(), mid])?;
    Ok(m)
}

/// Is this caller allowed to send a body at all? (Cheap indexed lookups.)
fn admitted(conn: &Connection, req: &Head, pending: &Pending) -> bool {
    match req.path.as_str() {
        "/v1/pake" => quotavore_core::code::open_code(conn, now()).is_some(),
        "/v1/pair" if header(req, "X-Quotavore-Pake").is_some() => header(req, "X-Quotavore-Pake").is_some_and(|s| pending.contains_key(&s)),
        "/v1/pair" => header(req, "X-Quotavore-Pairing").is_some_and(|id| {
            conn.query_row("SELECT 1 FROM pairings WHERE pairing_id = ?1 AND used_at IS NULL AND expires_at >= ?2",
                           params![id, now()], |_| Ok(())).optional().ok().flatten().is_some()
        }),
        "/v1/ingest" | "/v1/ping" => header(req, "X-Quotavore-Machine").is_some_and(|id| {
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

use quotavore_core::net::sanitize_name;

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
    let Some(id) = header(req, "X-Quotavore-Pairing") else { return (400, b"missing pairing id".to_vec()) };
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

    // a joiner from 0.6 offers a one-time key: the machine key then goes sealed with it too, so
    // a copy of the join line found later can't open a recording of this. A bad one is refused
    // before the machine is added or the line spent.
    let offer = hello.get("epk").and_then(Value::as_str).map(str::to_owned);
    if offer.as_deref().is_some_and(|o| !wire::fs_check(o)) {
        return (400, b"bad one-time key".to_vec());
    }
    match register(conn, req.remote.map(|a| a.ip().to_string()), &hello, name, &id, local) {
        Ok(mut v) => {
            if let Some(offer) = offer {
                let mkey = v.get("key").and_then(Value::as_str).unwrap_or_default().to_owned();
                let Some((hub_epk, wrapped)) = wire::fs_wrap(&key, &id, &offer, mkey.as_bytes()) else {
                    return (400, b"bad one-time key".to_vec());
                };
                v["key"] = Value::Null;
                v["hub_epk"] = json!(hub_epk);
                v["key_sealed"] = json!(wrapped);
            }
            (200, seal_json(&key, &aad("pair-ok", &id), &v, now()))
        }
        Err(e) => (500, format!("{e}").into_bytes()),
    }
}

/// Short code, step 1: the joiner's SPAKE2 message in, ours out. The key is kept for step 2.
fn handle_pake(conn: &Connection, req: &Head, body: &[u8], pending: &mut Pending, guesses: &Guesses) -> (u16, Vec<u8>) {
    let Some((pairing_id, code)) = quotavore_core::code::open_code(conn, now()) else { return (403, b"no open code".to_vec()) };
    if guesses.get(&(pairing_id.clone(), source(req))).is_some_and(|&n| n >= quotavore_core::code::MAX_FAILURES_PER_SOURCE) {
        return (429, b"too many wrong tries from this machine: create a new code on the main machine".to_vec());
    }
    let msg = serde_json::from_slice::<Value>(body).ok()
        .and_then(|v| v.get("msg").and_then(Value::as_str).and_then(wire::unhex));
    let Some(msg) = msg else { return (400, b"bad request".to_vec()) };
    let Some((ours, key)) = quotavore_core::code::hub_exchange(&code, &msg) else { return (400, b"bad key message".to_vec()) };
    pending.retain(|_, (_, _, at, _)| at.elapsed() < PENDING_TTL);
    let src = source(req);
    if pending.len() >= PENDING_MAX || pending.values().filter(|p| p.3 == src).count() >= PENDING_PER_SOURCE {
        return (429, b"busy, try again".to_vec());
    }
    let session = hex(&wire::random_bytes::<12>());
    pending.insert(session.clone(), (key, pairing_id, Instant::now(), src));
    (200, json!({ "session": session, "msg": hex(&ours) }).to_string().into_bytes())
}

/// Short code, step 2: the hello sealed with the agreed key. If it doesn't open, the
/// joiner had another code: that counts as a wrong guess.
fn handle_pake_pair(conn: &Connection, req: &Head, body: &[u8], local: &str, pending: &mut Pending, guesses: &mut Guesses) -> (u16, Vec<u8>) {
    let Some(session) = header(req, "X-Quotavore-Pake") else { return (400, vec![]) };
    let Some((key, pairing_id, started, _)) = pending.remove(&session) else { return (403, b"unknown session".to_vec()) };
    if started.elapsed() >= PENDING_TTL {
        return (403, b"the key exchange expired: try again".to_vec());
    }
    // checked again here: an address may have opened several exchanges before its first wrong guess
    if guesses.get(&(pairing_id.clone(), source(req))).is_some_and(|&n| n >= quotavore_core::code::MAX_FAILURES_PER_SOURCE) {
        return (429, b"too many wrong tries from this machine: create a new code on the main machine".to_vec());
    }
    let Some(hello) = open_json(&key, &aad("pair", &session), body, now()) else {
        quotavore_core::code::failed(conn, &pairing_id, now());
        if guesses.len() > 1024 {
            guesses.clear(); // old codes' counts; the open code's own limit still holds
        }
        *guesses.entry((pairing_id, source(req))).or_insert(0) += 1;
        return (403, b"wrong code".to_vec());
    };
    // still open? (it may have been used, cancelled or replaced since step 1)
    if quotavore_core::code::open_code(conn, now()).is_none_or(|(id, _)| id != pairing_id) {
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
            // marks start empty: its first batch must start at the beginning (a machine paired
            // before 0.6 has none, and its first batch with marks is taken as the start)
            "INSERT INTO machines(machine_id, name, key_hex, os, version, paired_at, last_seen, last_ip, ship_marks)
             VALUES (?1,?2,?3,?4,?5,?6,?6,?7,'{}')",
            params![machine_id, name, hex(&mkey),
                    hello.get("os").and_then(Value::as_str).map(short), hello.get("version").and_then(Value::as_str).map(short),
                    now(), ip],
        )?;
        // an invite stays usable; a code or join line is spent, and the other one `hub pair`
        // showed with it (a short code next to a join line) has done its job too
        if id != "invite" {
            spend(conn, id, now())?;
        }
        eprintln!("quotavore hub: paired machine '{name}' ({machine_id})");
        // with a relay, the agent registers the new machine's send key there within seconds
        Ok(ack(json!({ "machine_id": machine_id, "key": hex(&mkey), "name": name, "hub": local })))
    }
}

/// Mark a code or join line used, and expire what was offered with it: a join line spends every
/// open short code; a short code spends the join lines made in the same second or so (`hub pair`
/// makes both, and the app's add-a-machine too).
pub(crate) fn spend(conn: &Connection, id: &str, t: i64) -> Result<()> {
    let row: Option<(Option<String>, Option<i64>)> = conn
        .query_row("SELECT code, created_at FROM pairings WHERE pairing_id = ?1", [id], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?;
    conn.execute("UPDATE pairings SET used_at = ?1 WHERE pairing_id = ?2", params![t, id])?;
    match row {
        Some((Some(_), Some(made))) => conn.execute(
            "UPDATE pairings SET expires_at = ?1 WHERE code IS NULL AND used_at IS NULL AND expires_at > ?1 AND created_at BETWEEN ?2 - 5 AND ?2 + 5",
            params![t, made])?,
        _ => conn.execute("UPDATE pairings SET expires_at = ?1 WHERE code IS NOT NULL AND used_at IS NULL AND expires_at > ?1", [t])?,
    };
    Ok(())
}

fn handle_ingest(conn: &mut Connection, req: &Head, body: &[u8]) -> (u16, Vec<u8>) {
    let Some(mid) = header(req, "X-Quotavore-Machine") else { return (400, vec![]) };
    let row: Option<(String, String)> = conn
        .query_row("SELECT key_hex, name FROM machines WHERE machine_id = ?1", [&mid], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()
        .unwrap_or(None);
    let Some((key_hex, name)) = row else { return (403, b"unknown machine (re-pair it)".to_vec()) };
    let Some(key) = key_from_hex(&key_hex) else { return (500, vec![]) };
    let Some(batch) = open_json(&key, &aad("ingest", &mid), body, now()) else { return (403, b"bad or stale message".to_vec()) };
    quotavore_core::sync::take(batch.get("settings"), false, &name);
    let ip = req.remote.map(|a| a.ip().to_string());
    let imported = import_batch(conn, &mid, &name, &batch, ip).and_then(|n| {
        // a direct batch is confirmed on the spot, so it's imported whatever it starts at; the
        // marks move only if it follows on (if not, the next relayed batch is refused and the
        // machine sends the gap again)
        let mut marks = None;
        if let Some((from, to)) = span(&batch) {
            let stored = stored_marks(conn, &mid)?;
            marks = Some(if follows(stored.as_ref(), &from) { advance(conn, &mid, stored, &to)? } else { stored.unwrap_or_default() });
        }
        Ok((n, marks))
    });
    match imported {
        // the hub's current addresses: machines follow a changed LAN address with these
        Ok((n, marks)) => {
            let mut v = json!({ "ok": true, "imported": n });
            if let Some(nonce) = batch.get("nonce").and_then(Value::as_str).filter(|n| n.len() <= 64) {
                v["nonce"] = json!(nonce);
            }
            if let Some(m) = marks {
                v["marks"] = Value::Object(m);
            }
            ask_for(conn, &mid, &mut v);
            (200, seal_json(&key, &aad("ingest-ok", &mid), &ack(v), now()))
        }
        Err(e) => (500, format!("{e}").into_bytes()),
    }
}

/// An update asked for on this machine (`connect::ask_update`) that `mid` hasn't installed yet goes
/// in its reply or receipt as `update`.
pub(crate) fn ask_for(conn: &Connection, mid: &str, v: &mut Value) {
    let row: Option<(Option<String>, Option<i64>, Option<String>)> = conn
        .query_row("SELECT update_to, update_at, version FROM machines WHERE machine_id = ?1", [mid], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .optional()
        .unwrap_or(None);
    if let Some((Some(to), Some(at), version)) = row {
        if version.as_deref().is_none_or(|v| quotavore_core::update::newer(&to, v)) {
            v["update"] = json!({ "to": to, "at": at });
        }
    }
}

/// When an update was last asked for, any machine: a later one is passed on through the relay at once.
pub(crate) fn last_ask(conn: &Connection) -> i64 {
    conn.query_row("SELECT COALESCE(MAX(update_at), 0) FROM machines", [], |r| r.get(0)).unwrap_or(0)
}

/// What every confirmation tells a machine besides its own news: the hub's addresses, and
/// its relay, so machines follow a changed LAN address and learn about a new relay; and its
/// settings, which the machines follow (`quotavore_core::sync`).
pub(crate) fn ack(mut v: Value) -> Value {
    let cfg = quotavore_core::sync::refresh();
    v["settings"] = quotavore_core::sync::all(&cfg);
    if let Some(l) = quotavore_core::update::latest() {
        v["latest"] = json!(l);
    }
    v["urls"] = json!(net::advertised(&cfg));
    if let Some(r) = quotavore_core::relay::Owner::from_config(&cfg) {
        v["relay"] = r.public();
    }
    v
}

/// Import one machine's batch (from a direct send or from the relay), in one transaction: all of
/// it or nothing, so marks never move past rows that weren't imported. Rows that break a
/// constraint are skipped (`import_rows`); a table this hub doesn't ship (from a newer machine)
/// is left out, and its marks aren't counted either (`span`).
pub(crate) fn import_batch(conn: &mut Connection, mid: &str, name: &str, batch: &Value, ip: Option<String>) -> Result<usize> {
    {
        let tx = conn.transaction()?;
        let mut n = 0;
        if let Some(tables) = batch.get("tables").and_then(Value::as_object) {
            for (t, rows) in tables {
                if let Some(rows) = rows.as_array().filter(|_| db::SHIP_TABLES.contains(&t.as_str())) {
                    n += db::import_rows(&tx, t, rows, name).with_context(|| format!("importing {t}"))?;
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
        // its Claude Code plugin (from 0.8), when the plugin last said so there
        let about = batch.get("about");
        let plugin = about.and_then(|a| a.get("plugin")).and_then(Value::as_str).filter(|v| quotavore_core::update::parse(v).is_some());
        let plugin_at = about.and_then(|a| a.get("plugin_at")).and_then(Value::as_i64);
        if let (Some(v), Some(at)) = (plugin, plugin_at) {
            tx.execute("UPDATE machines SET plugin_version = ?1, plugin_at = ?2 WHERE machine_id = ?3 AND COALESCE(plugin_at, 0) <= ?2",
                       params![v, at, mid])?;
        }
        // the plugin installed there (from 0.10.14), which its next session runs
        if let Some(i) = about.and_then(|a| a.get("plugin_installed")).and_then(Value::as_str).filter(|v| quotavore_core::update::parse(v).is_some()) {
            tx.execute("UPDATE machines SET plugin_installed = ?1 WHERE machine_id = ?2", params![i, mid])?;
        }
        // its disk use (from 0.9): only the sizes are kept, whatever else the block holds
        if let Some(s) = about.and_then(|a| a.get("storage")).and_then(quotavore_core::storage::plausible_summary) {
            tx.execute("UPDATE machines SET storage = ?1 WHERE machine_id = ?2", params![s.to_string(), mid])?;
        }
        // why an update asked for here didn't install there (from 0.10.12; none: it hasn't failed)
        if let Some(a) = about {
            let e = a.get("update_error").filter(|e| e.get("why").and_then(Value::as_str).is_some())
                .map(|e| json!({ "to": e.get("to"), "at": e.get("at"), "why": e.get("why") }).to_string());
            tx.execute("UPDATE machines SET update_error = ?1 WHERE machine_id = ?2", params![e, mid])?;
        }
        tx.commit()?;

        // a remote machine's fresher reading lifts the shared meter every local status line shows
        if let Some(rows) = batch.get("tables").and_then(|t| t.get("meter")).and_then(Value::as_array).filter(|r| !r.is_empty()) {
            let t = now();
            // only plausible readings (the same check as the import): a reading from the future, or
            // a window resetting further ahead than its length, would stick on every status line
            for r in rows.iter().filter_map(Value::as_object).filter_map(|r| db::plausible_meter(r, t)) {
                let s = meter::MeterSample {
                    ts_ms: r.get("ts_ms").and_then(Value::as_i64).unwrap_or(0),
                    // which session showed it, and its cost: a session that just got a response can
                    // say the plan's limits changed (meter::Current)
                    machine: name.to_owned(),
                    session_id: r.get("session_id").and_then(Value::as_str).map(str::to_owned),
                    session_cost: r.get("session_cost").and_then(Value::as_f64),
                    five_pct: r.get("five_pct").and_then(Value::as_f64),
                    five_reset: r.get("five_reset").and_then(Value::as_i64),
                    week_pct: r.get("week_pct").and_then(Value::as_f64),
                    week_reset: r.get("week_reset").and_then(Value::as_i64),
                    ..Default::default()
                };
                meter::Current::update_file_remote(&paths::current_meter(), &s, now());
            }
            if let Err(e) = quotavore_core::limits::refresh(conn) {
                eprintln!("quotavore hub: limit changes: {e:#}");
            }
        }
        Ok(n)
    }
}

/// Authenticated reachability check for `quotavore doctor`: proves the machine key
/// still works without sending data.
fn handle_ping(conn: &Connection, req: &Head, body: &[u8]) -> (u16, Vec<u8>) {
    let Some(mid) = header(req, "X-Quotavore-Machine") else { return (400, vec![]) };
    let key = conn
        .query_row("SELECT key_hex FROM machines WHERE machine_id = ?1", [&mid], |r| r.get::<_, String>(0))
        .optional()
        .unwrap_or(None)
        .and_then(|k| key_from_hex(&k));
    let Some(key) = key else { return (403, b"unknown machine (re-pair it)".to_vec()) };
    let Some(ping) = open_json(&key, &aad("ping", &mid), body, now()) else {
        return (403, b"bad or stale message".to_vec());
    };
    // echo the asker's nonce, so an earlier answer can't be passed off as this one
    let mut pong = json!({ "ok": true });
    if let Some(n) = ping.get("nonce").and_then(Value::as_str).filter(|n| n.len() <= 64) {
        pong["nonce"] = json!(n);
    }
    (200, seal_json(&key, &aad("pong", &mid), &pong, now()))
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
    /// batches received in the last minutes: a copy someone replays within the freshness window
    /// is neither imported again nor counted against the machine
    seen: Seen,
}

/// How long a batch's nonce is remembered: longer than a sealed message stays fresh.
const SEEN_TTL: Duration = Duration::from_secs(2 * wire::MAX_SKEW_S as u64 + 60);
/// Nonces remembered at most (a few MiB); past it the oldest is forgotten first.
const SEEN_MAX: usize = 100_000;

/// Batches received lately, by (machine, the seal's random nonce), oldest first.
struct Seen {
    keys: std::collections::HashSet<(String, Vec<u8>)>,
    order: VecDeque<((String, Vec<u8>), Instant)>,
    max: usize,
}

impl Seen {
    fn new(max: usize) -> Self {
        Self { keys: Default::default(), order: VecDeque::new(), max }
    }

    fn forget_old(&mut self) {
        while self.order.front().is_some_and(|(_, at)| at.elapsed() >= SEEN_TTL) {
            if let Some((k, _)) = self.order.pop_front() {
                self.keys.remove(&k);
            }
        }
    }

    fn contains(&mut self, mid: &str, nonce: &[u8]) -> bool {
        self.forget_old();
        self.keys.contains(&(mid.to_owned(), nonce.to_vec()))
    }

    /// Always records: when full, the oldest is forgotten instead.
    fn insert(&mut self, mid: &str, nonce: Vec<u8>) {
        self.forget_old();
        let k = (mid.to_owned(), nonce);
        if !self.keys.insert(k.clone()) {
            return;
        }
        self.order.push_back((k, Instant::now()));
        while self.order.len() > self.max {
            if let Some((old, _)) = self.order.pop_front() {
                self.keys.remove(&old);
            }
        }
    }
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
                if p == "/v1/ingest" && over_daily(&header(req, "X-Quotavore-Machine").unwrap_or_default(), req.length()) {
                    return Err((429, b"this machine sent its daily limit; the rest waits until tomorrow".to_vec()));
                }
                Ok(if p == "/v1/pair" || p == "/v1/pake" { MAX_PAIR_BODY } else { MAX_BODY })
            }
            _ => Err((404, vec![])),
        }
    }

    fn handle(&mut self, req: &Head, body: &[u8]) -> (u16, Vec<u8>) {
        let (conn, local_name, pending, guesses) = (&mut self.conn, &self.local_name, &mut self.pending, &mut self.guesses);
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/v1/health") => (200, json!({ "service": wire::HUB_SERVICE, "protocol": wire::PROTOCOL,
                                                   "version": env!("CARGO_PKG_VERSION") }).to_string().into_bytes()),
            ("POST", "/v1/pake") => handle_pake(conn, req, body, pending, guesses),
            ("POST", "/v1/pair") if header(req, "X-Quotavore-Pake").is_some() => handle_pake_pair(conn, req, body, local_name, pending, guesses),
            ("POST", "/v1/pair") => handle_pair(conn, req, body, local_name),
            ("POST", "/v1/ingest") => {
                let nonce = body.get(..24).map(<[u8]>::to_vec).unwrap_or_default();
                let mid = header(req, "X-Quotavore-Machine").unwrap_or_default();
                if self.seen.contains(&mid, &nonce) {
                    return (409, b"this batch was already received".to_vec());
                }
                let out = handle_ingest(conn, req, body);
                if out.0 == 200 {
                    count_sent(&mid, body.len() as u64);
                    self.seen.insert(&mid, nonce);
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
            let t = std::thread::Builder::new().name("quotavore-find".into())
                .spawn(move || quotavore_core::code::responder(sock, c, port, name, s))?;
            Some((stop, t))
        }
        Err(e) => {
            eprintln!("quotavore hub: short codes can't be found on this network (UDP {bind}:{port}: {e})");
            None
        }
    };
    let server = match httpd::Server::start(bind, port, Hub { conn, local_name, pending: HashMap::new(), guesses: HashMap::new(), seen: Seen::new(SEEN_MAX) }) {
        Ok(s) => s,
        Err(e) => {
            if let Some((stop, t)) = finder {
                stop.store(true, std::sync::atomic::Ordering::Relaxed);
                let _ = t.join();
            }
            anyhow::bail!("hub could not listen on {bind}:{port}: {e}");
        }
    };
    eprintln!("quotavore hub: listening on {bind}:{port}");
    Ok(Running { addr: bind.to_owned(), server, finder })
}

// ---- commands ----------------------------------------------------------------------

pub use quotavore_core::net::hub_port as port_from;

pub fn enable(port: u16, bind: &str) -> Result<()> {
    let restarted = net::enable_hub(port, bind)?;
    println!("hub enabled on {bind}:{port}. Other machines can now pair with this one.");
    if !restarted {
        println!("start it with `quotavore agent install` (or run `quotavore agent` in a terminal)");
    } else {
        println!("agent restarted");
    }
    if cfg!(target_os = "macos") && bind != "127.0.0.1" {
        println!("macOS may ask whether `quotavore` may accept incoming connections: allow it for pairing to work.");
    }
    println!("next: quotavore hub pair --name <other-machine>    (other network? quotavore relay enable)");
    Ok(())
}

pub fn disable() -> Result<()> {
    net::disable_hub()?;
    println!("hub disabled: nothing listens for other machines any more (paired machines are kept).");
    Ok(())
}

pub fn pair(name: Option<String>, host: Option<String>, ttl_min: i64) -> Result<()> {
    let cfg = crate::config();
    let relay = quotavore_core::relay::Owner::from_config(&cfg).is_some();
    let short = host.is_none();
    if port_from(&cfg).is_none() && relay && short {
        // relay only: nothing listens here, the code is the only way in
        let conn = db::open(&paths::db_path())?;
        let code = quotavore_core::code::create(&conn, name.as_deref(), ttl_min)?;
        anyhow::ensure!(quotavore_core::code::parse(&code).is_some_and(|(n, _)| n.is_some()),
            "the relay can't be reached, and this machine doesn't accept direct connections: try again, or `quotavore hub enable`");
        print_code(&code, ttl_min);
        return Ok(());
    }
    let port = port_from(&cfg).context("the hub is not enabled: run `quotavore hub enable` (same network) or `quotavore relay enable` (any network) first")?;
    let host = match host {
        Some(h) => h,
        None => net::default_host()?,
    };
    let conn = db::open(&paths::db_path())?;
    let url = net::create_pairing(&conn, name.as_deref(), &net::host_port(&host, port), ttl_min)?;
    if short {
        let code = quotavore_core::code::create(&conn, name.as_deref(), ttl_min)?;
        print_code(&code, ttl_min);
        println!("If it can't find this machine, use the full join line instead:\n");
    } else {
        println!("Run this on the other machine (valid {ttl_min} min, one use):\n");
    }
    println!("  quotavore join '{url}' --install-agent\n");
    println!("Not installed there yet? Install quotavore first, then run the line above.");
    if !relay {
        println!("Different network? `quotavore relay enable` makes codes work from anywhere.");
    }
    Ok(())
}

fn print_code(code: &str, ttl_min: i64) {
    let anywhere = quotavore_core::code::parse(code).is_some_and(|(n, _)| n.is_some());
    let (where_, ttl) = if anywhere { ("any network", ttl_min.min(10)) } else { ("same network", ttl_min) };
    println!("Pairing code ({where_}, valid {ttl} min, one use):\n\n  {code}\n");
    println!("On the other machine, tell Claude Code \"join Quotavore with code {code}\"");
    println!("(with the Quotavore plugin), or run:  quotavore join {code} --install-agent\n");
}


/// `quotavore hub update NAME` / `--all`: ask paired machines to install the newest release; with
/// `--all`, this machine installs it too.
pub fn update(name: Option<&str>, all: bool) -> Result<()> {
    anyhow::ensure!(name.is_some() != all, "name a machine, or --all for every machine");
    let conn = db::open(&paths::db_path())?;
    let (latest, asked) = quotavore_core::connect::ask_update(&conn, name, now())?;
    let p = quotavore_core::transcript::printable_line;
    for (n, r) in &asked {
        match r {
            Ok(()) => println!("{}: asked to install {latest}; it does within a minute of hearing from this machine.", p(n)),
            Err(why) => println!("{}: not asked, {why}.", p(n)),
        }
    }
    if all {
        if asked.is_empty() {
            println!("Every paired machine runs {latest} already.");
        }
        if quotavore_core::update::newer(&latest, quotavore_core::update::current()) {
            return crate::update::run(false, true, false, None);
        }
    }
    Ok(())
}

/// `quotavore hub rename OLD NEW`.
pub fn rename(name: &str, new_name: &str) -> Result<()> {
    let mut conn = db::open(&paths::db_path())?;
    let new = quotavore_core::connect::rename_machine(&mut conn, name, new_name)?;
    println!("'{}' is called '{}' now, its usage so far included.",
             quotavore_core::transcript::printable_line(name), quotavore_core::transcript::printable_line(&new));
    Ok(())
}

pub fn machines() -> Result<()> {
    let conn = db::open(&paths::db_path())?;
    let mut q = conn.prepare("SELECT name, os, version, last_seen, last_ip FROM machines ORDER BY last_seen DESC")?;
    let rows: Vec<(String, Option<String>, Option<String>, Option<i64>, Option<String>)> =
        q.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?.filter_map(|r| r.ok()).collect();
    if rows.is_empty() {
        println!("no paired machines yet: `quotavore hub pair --name <machine>`");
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
    use quotavore_core::code::{self, Attempt};

    /// The replay cache keeps recording when full: the oldest is forgotten, never the newest.
    #[test]
    fn the_replay_cache_forgets_the_oldest_when_full() {
        let mut seen = Seen::new(3);
        for i in 0..5u8 {
            seen.insert("m1", vec![i; 24]);
        }
        assert!(!seen.contains("m1", &[0; 24]) && !seen.contains("m1", &[1; 24]));
        assert!((2..5u8).all(|i| seen.contains("m1", &[i; 24])), "the latest are all remembered");
        // by machine and nonce: the same nonce from another machine is another batch
        assert!(!seen.contains("m2", &[4; 24]));
        seen.insert("m1", vec![4; 24]); // again: still one entry
        assert_eq!((seen.keys.len(), seen.order.len()), (3, 3));
    }

    /// A short code used spends the join line `hub pair` showed with it; a join line used spends
    /// open short codes. A join line made at another time is left alone.
    #[test]
    fn a_code_and_its_join_line_are_spent_together() {
        let conn = db::open(&std::env::temp_dir().join(format!("quotavore-spend-{}.db", std::process::id()))).unwrap();
        conn.execute_batch("DELETE FROM pairings").unwrap();
        let t = now();
        let add = |id: &str, code: Option<&str>, made: i64| {
            conn.execute("INSERT INTO pairings(pairing_id, key_hex, created_at, expires_at, code, failures) VALUES (?1, '', ?2, ?3, ?4, 0)",
                         params![id, made, t + 900, code]).unwrap();
        };
        add("line", None, t);
        add("code-1", Some("K7QM-4TZP"), t + 1);
        add("older-line", None, t - 600);
        spend(&conn, "code-1", t + 10).unwrap();
        let exp = |id: &str| conn.query_row("SELECT expires_at FROM pairings WHERE pairing_id = ?1", [id], |r| r.get::<_, i64>(0)).unwrap();
        assert_eq!(exp("line"), t + 10);
        assert_eq!(exp("older-line"), t + 900);
        add("code-2", Some("ABCD-EFGH"), t + 20);
        spend(&conn, "older-line", t + 30).unwrap();
        assert_eq!(exp("code-2"), t + 30);
    }

    /// An update asked for here rides on the machine's replies until it runs that release; why it
    /// couldn't install it comes back with its next batch, and a batch without one clears it.
    #[test]
    fn an_asked_update_rides_on_replies_until_it_lands() {
        let mut conn = db::open(&std::env::temp_dir().join(format!("quotavore-ask-{}.db", std::process::id()))).unwrap();
        conn.execute_batch("DELETE FROM machines").unwrap();
        conn.execute("INSERT INTO machines(machine_id, name, key_hex, version) VALUES ('m1', 'box', 'k', '0.10.12')", []).unwrap();
        let reply = |c: &Connection| { let mut v = json!({}); ask_for(c, "m1", &mut v); v.get("update").cloned() };
        assert_eq!(reply(&conn), None, "nothing asked");
        assert_eq!(last_ask(&conn), 0);
        conn.execute("UPDATE machines SET update_to = '0.10.13', update_at = 1000 WHERE machine_id = 'm1'", []).unwrap();
        assert_eq!(reply(&conn), Some(json!({ "to": "0.10.13", "at": 1000 })));
        assert_eq!(last_ask(&conn), 1000);

        let err = |c: &Connection| c.query_row("SELECT update_error FROM machines WHERE machine_id = 'm1'", [], |r| r.get::<_, Option<String>>(0)).unwrap();
        let batch = json!({ "version": "0.10.12", "about": { "update_error": { "to": "0.10.13", "at": 1001, "why": "no login service", "extra": "dropped" } } });
        import_batch(&mut conn, "m1", "box", &batch, None).unwrap();
        let e: Value = serde_json::from_str(&err(&conn).unwrap()).unwrap();
        assert_eq!(e, json!({ "to": "0.10.13", "at": 1001, "why": "no login service" }));
        import_batch(&mut conn, "m1", "box", &json!({ "version": "0.10.12", "about": {} }), None).unwrap();
        assert_eq!(err(&conn), None, "it stopped failing");

        // it runs the release now: nothing more to say
        import_batch(&mut conn, "m1", "box", &json!({ "version": "0.10.13", "about": {} }), None).unwrap();
        assert_eq!(reply(&conn), None);
    }

    /// A real hub on loopback, in a home of its own: find it, guess wrong, pair, and the code is spent.
    #[test]
    fn short_code_pairing_end_to_end() {
        let home = std::env::temp_dir().join(format!("quotavore-hubtest-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        // SAFETY: the only test in this binary that touches the environment
        unsafe { std::env::set_var("QUOTAVORE_HOME", &home) };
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
