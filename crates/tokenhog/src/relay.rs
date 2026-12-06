//! The hub's side of the relay, inside `tokenhog agent`, and `tokenhog relay`.
//!
//! One thread:
//! - holds the relay's WebSocket open; the relay says when something arrives, and the socket
//!   costs nothing while it waits. Without the socket it checks every 15 minutes, with it every
//!   6 hours in case a notice was missed;
//! - collects waiting batches at most every 30 minutes (each call uses part of the relay's shared
//!   daily allowance), imports them like direct ones, and leaves each machine one sealed receipt
//!   saying how far the hub has everything from it (the machine moves its watermarks only then);
//! - registers each paired machine's send key in the box (a hash of it, derived from the
//!   machine's own key);
//! - answers pairing codes with a nameplate (`42-K7QM-4TZP`), the same SPAKE2 exchange as on
//!   a network, with the relay passing the messages.

use anyhow::{Context, Result};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokenhog_core::relay::{self, b64, plate_post, unb64, Owner};
use tokenhog_core::rusqlite::{params, Connection, OptionalExtension};
use tokenhog_core::wire::{aad, hex, key_from_hex, open_json, open_json_relayed, seal_json, unhex};
use tokenhog_core::{code, db, paths};

/// Checking on a timer: without the WebSocket, and with it (in case a notice was missed).
const POLL: Duration = Duration::from_secs(15 * 60);
const POLL_LIVE: Duration = Duration::from_secs(6 * 3600);
/// Collecting at most this often: batches that arrive meanwhile are collected together.
/// `TOKENHOG_RELAY_GATHER_S` changes it for tests.
fn gather() -> Duration {
    Duration::from_secs(std::env::var("TOKENHOG_RELAY_GATHER_S").ok().and_then(|v| v.parse().ok()).unwrap_or(30 * 60))
}
/// Pages one collection reads at most: the relay isn't trusted to stop.
const MAX_PAGES: usize = 8;
/// The relay's notices are a few bytes; nothing bigger is read.
const WS_MAX: usize = 64 * 1024;
const PING: Duration = Duration::from_secs(50);
const TICK: Duration = Duration::from_secs(2);

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

/// Start the hub's relay thread, if this machine has a relay box. It runs as long as the agent.
pub fn spawn(cfg: &Value, local: String) {
    let Some(owner) = Owner::from_config(cfg) else { return };
    eprintln!("tokenhog relay: collecting from {} (box {}…)", owner.url, &owner.box_id[..8]);
    let invite = tokenhog_core::enroll::HubInvite::from_config(cfg);
    if invite.is_some() {
        eprintln!("tokenhog relay: machines with the invite can join");
    }
    let _ = std::thread::Builder::new().name("tokenhog-relay".into()).spawn(move || {
        if let Err(e) = run(owner, invite, local) {
            eprintln!("tokenhog relay: stopped: {e:#}");
        }
    });
}

/// What the app shows about the relay: live (WebSocket open) or checking on a timer, the last
/// error, and when it last collected.
fn report(live: bool, error: Option<&str>, collected: Option<i64>) {
    tokenhog_core::connect::write_status(&tokenhog_core::connect::hub_status_path(),
        &serde_json::json!({ "live": live, "error": error, "collected_at": collected, "at": now() }));
}

fn run(owner: Owner, invite: Option<tokenhog_core::enroll::HubInvite>, local: String) -> Result<()> {
    let mut conn = db::open(&paths::db_path())?;
    let mut ws: Option<Socket> = None;
    let (mut next_ws, mut ws_wait) = (Instant::now(), Duration::from_secs(30));
    let mut next_collect = Instant::now();
    let mut last_collect: Option<Instant> = None;
    let mut next_register = Instant::now();
    let mut last_ping = Instant::now();
    let mut last_err: Option<String> = None;
    let mut serving: Option<(String, std::thread::JoinHandle<()>)> = None;
    // the invite: tell the relay its key (once), then answer requests when the relay says some wait
    let (mut invite_set, mut next_invite) = (invite.is_none(), Instant::now());
    let mut next_answer = Instant::now();
    let shared = tokenhog_core::connect::invite(&crate::config());
    let mut collected: Option<i64> = None;
    report(false, None, None);
    loop {
        if let Some(inv) = invite.as_ref().filter(|_| !invite_set && Instant::now() >= next_invite) {
            match owner.set_enroll(&tokenhog_core::enroll::enroll_key(&inv.secret)) {
                Ok(()) => invite_set = true,
                Err(e) => {
                    eprintln!("tokenhog relay: the invite: {e:#}");
                    next_invite = Instant::now() + Duration::from_secs(60);
                }
            }
        }
        if let Some(inv) = invite.as_ref().filter(|_| invite_set && Instant::now() >= next_answer) {
            next_answer = Instant::now() + if ws.is_some() { POLL_LIVE } else { POLL };
            if let Some(i) = &shared {
                tokenhog_core::connect::tidy_zip(i);
            }
            if let Err(e) = crate::invite::answer(&conn, &owner, inv, &local) {
                eprintln!("tokenhog relay: answering join requests: {e:#}");
                next_answer = Instant::now() + Duration::from_secs(60);
            }
        }
        if Instant::now() >= next_register {
            next_register = Instant::now() + match register_machines(&conn, &owner) {
                Ok(()) => TICK,
                Err(e) => {
                    eprintln!("tokenhog relay: {e:#}");
                    Duration::from_secs(60)
                }
            };
        }
        // a pairing code with a nameplate: answer it through the relay
        if serving.as_ref().is_none_or(|(_, t)| t.is_finished()) {
            serving = None;
            if let Some((pid, code, n, expires)) = code::open_plate(&conn, now()) {
                let (o, l, p) = (owner.clone(), local.clone(), pid.clone());
                if let Ok(t) = std::thread::Builder::new().name("tokenhog-plate".into())
                    .spawn(move || serve_plate(&o, &p, &code, n, expires, &l)) {
                    serving = Some((pid, t));
                }
            }
        }
        if ws.is_none() && Instant::now() >= next_ws {
            match Socket::connect(&owner) {
                Ok(s) => {
                    ws = Some(s);
                    report(true, None, collected);
                    ws_wait = Duration::from_secs(30);
                    next_collect = Instant::now();
                    last_ping = Instant::now();
                }
                Err(e) => {
                    // the relay is down or blocks WebSockets: check on a timer meanwhile
                    let msg = format!("{e:#}");
                    if last_err.as_deref() != Some(&msg) {
                        report(false, Some(&msg), collected);
                        eprintln!("tokenhog relay: no live connection ({msg}); checking every 15 minutes");
                        last_err = Some(msg);
                    }
                    next_ws = Instant::now() + ws_wait;
                    ws_wait = (ws_wait * 2).min(POLL);
                }
            }
        }
        match ws.as_mut() {
            Some(s) => match s.next() {
                Ok(Some((n, e))) => {
                    if n > 0 {
                        // soon, but not more often than every half hour
                        let due = last_collect.map_or(Instant::now(), |t| (t + gather()).max(Instant::now()));
                        next_collect = next_collect.min(due);
                    }
                    if e > 0 {
                        next_answer = Instant::now();
                    }
                }
                Ok(_) => {
                    if last_ping.elapsed() >= PING {
                        last_ping = Instant::now();
                        if s.ping().is_err() {
                            ws = None;
                        }
                    }
                }
                Err(e) => {
                    eprintln!("tokenhog relay: connection closed ({e:#}); reconnecting");
                    report(false, None, collected);
                    ws = None;
                    next_ws = Instant::now() + Duration::from_secs(5);
                }
            },
            None => std::thread::sleep(TICK),
        }
        if Instant::now() >= next_collect {
            next_collect = Instant::now() + if ws.is_some() { POLL_LIVE } else { POLL };
            last_collect = Some(Instant::now());
            match collect(&mut conn, &owner) {
                Ok((n, more)) => {
                    if more {
                        next_collect = Instant::now() + Duration::from_secs(60);
                    }
                    collected = Some(now());
                    report(ws.is_some(), None, collected);
                    if n > 0 {
                        eprintln!("tokenhog relay: imported {n} rows");
                    }
                }
                Err(e) => {
                    report(ws.is_some(), Some(&format!("{e:#}")), collected);
                    eprintln!("tokenhog relay: collecting failed ({e:#}); trying again in a minute");
                    next_collect = Instant::now() + Duration::from_secs(60);
                }
            }
            if last_err.take().is_some() && ws.is_some() {
                eprintln!("tokenhog relay: connected");
            }
        }
    }
}

/// Every paired machine may send into the box: its send key's hash, once per box.
fn register_machines(conn: &Connection, owner: &Owner) -> Result<()> {
    let todo: Vec<(String, String)> = conn
        .prepare("SELECT machine_id, key_hex FROM machines WHERE relay_box IS NULL OR relay_box != ?1")?
        .query_map([&owner.box_id], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<_, _>>()?;
    for (mid, key_hex) in todo {
        let key = key_from_hex(&key_hex).context("bad machine key")?;
        owner.register(&mid, &key)?;
        conn.execute("UPDATE machines SET relay_box = ?1 WHERE machine_id = ?2", params![owner.box_id, mid])?;
    }
    Ok(())
}

/// Collect what's waiting (up to MAX_PAGES pages), import it, confirm it. Returns rows imported,
/// and whether more is waiting.
///
/// A batch with marks (from 0.6) is imported only if it follows on from what the hub has from
/// its machine (see `hub::follows`); one that doesn't is dropped from the relay unimported, and
/// the machine's receipt tells it where to send from again. A batch from an older machine is
/// imported if its number is new. Each machine's receipt says how far the hub has everything
/// (`marks`) and which batches this collection dealt with (`batches`, what 0.5 machines read).
pub fn collect(conn: &mut Connection, owner: &Owner) -> Result<(usize, bool)> {
    let (mut total, mut after) = (0, 0);
    for _ in 0..MAX_PAGES {
        let (items, more) = owner.fetch(after)?;
        // the relay isn't trusted to count: anything at or before what was asked for is ignored,
        // so a relay that repeats itself can't keep this loop busy
        let items: Vec<_> = items.into_iter().filter(|(seq, _, _)| *seq > after).collect();
        if items.is_empty() {
            return Ok((total, false));
        }
        // machine -> (its key, the batches it gets a receipt for)
        let mut got: BTreeMap<String, ([u8; 32], Vec<i64>)> = BTreeMap::new();
        let mut upto = after;
        let mut failed = None;
        for (seq, mid, data) in items {
            let row: Option<(String, String, i64)> = conn
                .query_row("SELECT key_hex, name, relay_batch FROM machines WHERE machine_id = ?1", [&mid],
                           |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .optional()?;
            let Some((key, name, last)) = row.and_then(|(k, n, l)| Some((key_from_hex(&k)?, n, l))) else {
                upto = seq; // a machine this hub no longer knows: drop it
                continue;
            };
            let Some((_, body)) = open_json_relayed(&key, &aad("ingest", &mid), &data) else {
                eprintln!("tokenhog relay: a batch from {name} failed authentication; dropped");
                upto = seq;
                continue;
            };
            let batch = body.get("batch").and_then(Value::as_i64).unwrap_or(0);
            let size = data.len() as u64;
            drop(data);
            let take = match crate::hub::span(&body) {
                Some((from, to)) => {
                    let stored = crate::hub::stored_marks(conn, &mid)?;
                    if !crate::hub::follows(stored.as_ref(), &from) {
                        eprintln!("tokenhog relay: a batch from {name} comes after one that never arrived; asking for it again");
                        None
                    } else if crate::hub::over_daily(&mid, size) {
                        eprintln!("tokenhog relay: {name} sent its daily limit; the rest waits until tomorrow");
                        None
                    } else {
                        Some(Some((stored, to)))
                    }
                }
                // a batch that isn't newer was imported before (sent twice): just confirm it again
                None => (batch > last && !crate::hub::over_daily(&mid, size)).then_some(None),
            };
            if let Some(marks) = take {
                match crate::hub::import_batch(conn, &mid, &name, &body, None) {
                    Ok(n) => total += n,
                    Err(e) => {
                        failed = Some(e);
                        break;
                    }
                }
                crate::hub::count_sent(&mid, size);
                if let Some((stored, to)) = marks {
                    crate::hub::advance(conn, &mid, stored, &to)?;
                }
            }
            if batch > last {
                conn.execute("UPDATE machines SET relay_batch = ?1 WHERE machine_id = ?2", params![batch, mid])?;
            }
            got.entry(mid).or_insert((key, Vec::new())).1.push(batch);
            upto = seq;
        }
        let mut receipts: Vec<(String, Vec<u8>)> = Vec::new();
        for (mid, (key, batches)) in got {
            let mut v = json!({ "ok": true, "batches": batches });
            if let Some(m) = crate::hub::stored_marks(conn, &mid)? {
                v["marks"] = Value::Object(m);
            }
            receipts.push((mid.clone(), seal_json(&key, &aad("ingest-ok", &mid), &crate::hub::ack(v), now())));
        }
        if upto > after {
            owner.done(upto, &receipts)?;
        }
        if let Some(e) = failed {
            return Err(e);
        }
        if !more || upto <= after {
            return Ok((total, false));
        }
        after = upto;
    }
    Ok((total, true))
}

/// The hub's half of pairing through a nameplate. Polls until the exchange ends, or the code is
/// used, cancelled or expired; a nameplate nobody used is given back.
///
/// Anyone may post on a nameplate, so every joining address (the relay tags each one, `from`)
/// gets its own key exchange and its own answers (`to`): a stranger who posts first can't take
/// the real joiner's turn. A tag whose hello doesn't open had another code: a wrong guess; that
/// tag gets no more answers. How far the nameplate was read is saved, so a restart never counts
/// the same guess twice.
fn serve_plate(owner: &Owner, pairing_id: &str, code: &str, n: u32, expires: i64, local: &str) {
    let Ok(conn) = db::open(&paths::db_path()) else { return };
    let key = Some(owner.read_key.as_str());
    let id = n.to_string();
    let send = |to: &str, msg: Value| {
        // a relay from before tags sends none: answer everyone, as then
        let r = if to.is_empty() { plate_post(&owner.url, n, "hub", key, &msg) } else { relay::plate_post_for(&owner.url, n, key, &msg, to) };
        if let Err(e) = r {
            eprintln!("tokenhog relay: pairing {n}: {e:#}");
        }
    };
    let mut after: i64 = conn.query_row("SELECT plate_seen FROM pairings WHERE pairing_id = ?1", [pairing_id], |r| r.get(0)).unwrap_or(0);
    // tag -> the key agreed with it; and tags that guessed wrong
    let mut agreed: HashMap<String, [u8; 32]> = HashMap::new();
    let mut spent: HashSet<String> = HashSet::new();
    while now() < expires && code::open_plate(&conn, now()).is_some_and(|(p, ..)| p == pairing_id) {
        let msgs = match relay::plate_get_tagged(&owner.url, n, key, after) {
            Ok((404, _)) => break,
            Ok((_, m)) => m,
            Err(_) => Vec::new(),
        };
        for (i, from, m) in msgs {
            if i <= after {
                continue; // the relay isn't trusted to count
            }
            after = i;
            let _ = conn.execute("UPDATE pairings SET plate_seen = ?1 WHERE pairing_id = ?2", params![after, pairing_id]);
            if spent.contains(&from) {
                continue;
            }
            match (m.get("t").and_then(Value::as_str), agreed.get(&from).copied()) {
                (Some("pake"), None) => {
                    match m.get("msg").and_then(Value::as_str).and_then(unhex).and_then(|msg| code::hub_exchange(code, &msg)) {
                        Some((ours, k)) => {
                            agreed.insert(from.clone(), k);
                            send(&from, json!({ "t": "pake", "msg": hex(&ours) }));
                        }
                        None => send(&from, json!({ "t": "fail" })),
                    }
                }
                (Some("hello"), Some(k)) => {
                    let sealed = m.get("sealed").and_then(Value::as_str).and_then(unb64).unwrap_or_default();
                    let Some(hello) = open_json(&k, &aad("pair", &id), &sealed, now()) else {
                        // another code: a wrong guess, from this tag only
                        code::failed(&conn, pairing_id, now());
                        agreed.remove(&from);
                        if !from.is_empty() {
                            spent.insert(from.clone());
                        }
                        send(&from, json!({ "t": "fail" }));
                        continue;
                    };
                    match pair(&conn, owner, &hello, pairing_id, local) {
                        Ok(reply) => send(&from, json!({ "t": "reply", "sealed": b64(&seal_json(&k, &aad("pair-ok", &id), &reply, now())) })),
                        Err(e) => {
                            eprintln!("tokenhog relay: pairing failed: {e:#}");
                            send(&from, json!({ "t": "fail" }));
                        }
                    }
                    return; // the code is spent; the joiner still has to read the reply, so the
                            // nameplate expires on its own
                }
                _ => {}
            }
        }
        std::thread::sleep(TICK);
    }
    owner.release(n);
}

/// Add the machine, and let it send into the box before it hears back.
fn pair(conn: &Connection, owner: &Owner, hello: &Value, pairing_id: &str, local: &str) -> Result<Value> {
    let name: Option<String> = conn.query_row("SELECT name FROM pairings WHERE pairing_id = ?1", [pairing_id], |r| r.get(0)).optional()?.flatten();
    let reply = crate::hub::register(conn, None, hello, name, pairing_id, local)?;
    if let (Some(mid), Some(key)) = (reply.get("machine_id").and_then(Value::as_str), reply.get("key").and_then(Value::as_str).and_then(key_from_hex)) {
        if owner.register(mid, &key).is_ok() {
            conn.execute("UPDATE machines SET relay_box = ?1 WHERE machine_id = ?2", params![owner.box_id, mid])?;
        }
    }
    Ok(reply)
}

// ---- the WebSocket ---------------------------------------------------------------------------

enum Stream {
    Plain(TcpStream),
    Tls(Box<rustls::StreamOwned<rustls::ClientConnection, TcpStream>>),
}

impl Stream {
    fn tcp(&self) -> &TcpStream {
        match self {
            Stream::Plain(s) => s,
            Stream::Tls(s) => s.get_ref(),
        }
    }
}

impl Read for Stream {
    fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Stream::Plain(s) => s.read(b),
            Stream::Tls(s) => s.read(b),
        }
    }
}

impl Write for Stream {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        match self {
            Stream::Plain(s) => s.write(b),
            Stream::Tls(s) => s.write(b),
        }
    }
    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Stream::Plain(s) => s.flush(),
            Stream::Tls(s) => s.flush(),
        }
    }
}

struct Socket(tungstenite::WebSocket<Stream>);

impl Socket {
    fn connect(owner: &Owner) -> Result<Self> {
        use tungstenite::client::IntoClientRequest;
        let (url, auth) = owner.ws();
        let (tls, rest) = match url.split_once("://") {
            Some(("wss", r)) => (true, r),
            Some(("ws", r)) => (false, r),
            _ => anyhow::bail!("bad relay address"),
        };
        let hostport = rest.split('/').next().unwrap_or(rest);
        let (host, port) = match hostport.rsplit_once(':') {
            Some((h, p)) if p.chars().all(|c| c.is_ascii_digit()) => (h, p.parse()?),
            _ => (hostport, if tls { 443 } else { 80 }),
        };
        let addr = (host.trim_matches(['[', ']']), port).to_socket_addrs()?.next().context("relay address doesn't resolve")?;
        let tcp = TcpStream::connect_timeout(&addr, Duration::from_secs(10))?;
        tcp.set_read_timeout(Some(Duration::from_secs(15)))?;
        tcp.set_write_timeout(Some(Duration::from_secs(15)))?;
        let stream = if tls {
            let roots = rustls::RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() };
            let cfg = rustls::ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
                .with_safe_default_protocol_versions()?
                .with_root_certificates(roots)
                .with_no_client_auth();
            let name = rustls::pki_types::ServerName::try_from(host.to_owned())?;
            Stream::Tls(Box::new(rustls::StreamOwned::new(rustls::ClientConnection::new(Arc::new(cfg), name)?, tcp)))
        } else {
            Stream::Plain(tcp)
        };
        let mut req = url.as_str().into_client_request()?;
        req.headers_mut().insert("Authorization", auth.parse()?);
        let limits = tungstenite::protocol::WebSocketConfig::default().max_message_size(Some(WS_MAX)).max_frame_size(Some(WS_MAX));
        let (ws, _) = tungstenite::client::client_with_config(req, stream, Some(limits)).map_err(|e| anyhow::anyhow!("{e}"))?;
        ws.get_ref().tcp().set_read_timeout(Some(TICK))?;
        Ok(Self(ws))
    }

    /// The next notice: Some((batches waiting, join requests waiting)), or None when nothing came
    /// within a tick.
    fn next(&mut self) -> Result<Option<(i64, i64)>> {
        match self.0.read() {
            Ok(tungstenite::Message::Text(t)) => {
                let v: Value = serde_json::from_str(t.as_str()).unwrap_or(Value::Null);
                let get = |k: &str| v.get(k).and_then(Value::as_i64).unwrap_or(0);
                Ok(v.is_object().then(|| (get("n"), get("e"))))
            }
            Ok(tungstenite::Message::Close(_)) => anyhow::bail!("closed by the relay"),
            Ok(_) => Ok(None),
            Err(tungstenite::Error::Io(e)) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// Keeps the connection open through proxies; the relay answers without waking up.
    fn ping(&mut self) -> Result<()> {
        self.0.send(tungstenite::Message::text("ping"))?;
        Ok(())
    }
}

// ---- commands ----------------------------------------------------------------------------------

pub fn enable(url: Option<String>) -> Result<()> {
    if let Some(o) = Owner::from_config(&crate::config()) {
        if url.as_deref().is_some_and(|u| relay::clean_url(u).as_deref() != Some(o.url.as_str())) {
            println!("already using {} (box {}…). `tokenhog relay disable` first to change it.", o.url, &o.box_id[..8]);
            return Ok(());
        }
    }
    let e = tokenhog_core::connect::enable(url.as_deref())?;
    println!("relay on: {} (box {}…).", e.owner.url, &e.owner.box_id[..8]);
    println!("Paired machines send through it from their next send. New pairing codes work across the internet (42-K7QM-4TZP).");
    crate::invite::explain(e.invite.as_ref(), e.zip.as_deref());
    agent_note(e.restarted);
    Ok(())
}

pub fn disable() -> Result<()> {
    if Owner::from_config(&crate::config()).is_none() {
        println!("no relay configured.");
        return Ok(());
    }
    let restarted = tokenhog_core::connect::disable()?;
    println!("relay off, and the invite with it. Machines send directly again (when they can reach this one).");
    agent_note(restarted);
    Ok(())
}

pub(crate) fn agent_note(restarted: bool) {
    if restarted {
        println!("agent restarted");
    } else {
        println!("start the agent to use it: tokenhog agent install (or run `tokenhog agent` in a terminal)");
    }
}

pub fn status() -> Result<()> {
    let cfg = crate::config();
    if let Some(o) = Owner::from_config(&cfg) {
        println!("this machine collects from {} (box {}…).", o.url, &o.box_id[..8]);
        let conn = db::open(&paths::db_path())?;
        let (all, reg): (i64, i64) = conn.query_row(
            "SELECT COUNT(*), COUNT(CASE WHEN relay_box = ?1 THEN 1 END) FROM machines", [&o.box_id], |r| Ok((r.get(0)?, r.get(1)?)))?;
        println!("{reg} of {all} paired machines can send through it.");
    }
    match cfg.get("hub").and_then(|h| relay::from_value(h.get("relay"))) {
        Some((url, bx)) => {
            println!("this machine sends through {url} (box {}…), and directly when the relay can't take it.", &bx[..8]);
            let conn = db::open(&paths::db_path())?;
            let waiting: i64 = conn.query_row("SELECT COUNT(*) FROM relay_out", [], |r| r.get(0))?;
            if waiting > 0 {
                println!("{waiting} batch(es) wait for the main machine to collect them.");
            }
        }
        None if cfg.get("relay").is_none() => {
            println!("no relay. On the main machine: tokenhog relay enable   (machines on other networks can then send to it)");
        }
        None => {}
    }
    Ok(())
}

pub(crate) fn restart_agent() -> Result<()> {
    agent_note(tokenhog_core::connect::restart_agent()?);
    Ok(())
}
