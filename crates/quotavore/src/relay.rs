//! The hub's side of the relay, inside `quotavore agent`, and `quotavore relay`.
//!
//! One thread:
//! - holds the relay's WebSocket open; the relay says when something arrives, and the socket
//!   costs nothing while it waits. Without the socket it checks every 15 minutes, with it every
//!   6 hours in case a notice was missed;
//! - collects waiting batches soon after they arrive, less often as the box's day fills (each
//!   call uses part of its daily allowance), imports them like direct ones, and leaves each machine one sealed receipt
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

use quotavore_core::relay::{self, b64, plate_post, unb64, Owner};
use quotavore_core::rusqlite::{params, Connection, OptionalExtension};
use quotavore_core::wire::{aad, hex, key_from_hex, open_json, open_json_relayed, seal_json, unhex};
use quotavore_core::{code, db, paths};

/// Checking on a timer: without the WebSocket, and with it (in case a notice was missed).
const POLL: Duration = Duration::from_secs(15 * 60);
const POLL_LIVE: Duration = Duration::from_secs(6 * 3600);
/// Collecting at most this often: batches that arrive meanwhile are collected together. As soon as
/// a machine sends a new session (`relay::pace`): a minute while the box's day has room, longer as
/// it fills. `QUOTAVORE_RELAY_GATHER_S` fixes it for tests.
fn gather() -> Duration {
    match std::env::var("QUOTAVORE_RELAY_GATHER_S").ok().and_then(|v| v.parse().ok()) {
        Some(s) => Duration::from_secs(s),
        None => relay::pace(used_today()).0,
    }
}
/// Pages one collection reads at most: the relay isn't trusted to stop.
const MAX_PAGES: usize = 8;
/// The hub's socket brings whole batches (up to `relay::MAX_ITEM`, in base64).
const WS_MAX: usize = 2 * 1024 * 1024;
const PING: Duration = Duration::from_secs(50);
/// A connection that held this long was fine: after it drops, reconnect almost at once.
const STEADY: Duration = Duration::from_secs(60);
/// The longest wait before reconnecting, for a connection that keeps dropping right away.
const REDIAL_MAX: Duration = Duration::from_secs(5 * 60);

/// After a live connection dropped, having held for `lived`: how long until reconnecting, and the
/// wait to use if the next one drops soon too. Cloudflare closes WebSockets now and then (a
/// restart, a deploy): those come back in 5 seconds. Only one that drops again and again within a
/// minute backs off, doubling up to 5 minutes: each connection is a call from the box's daily
/// allowance, so that's at most about 300 a day however bad the network.
fn redial(lived: Duration, wait: Duration) -> (Duration, Duration) {
    let first = Duration::from_secs(5);
    if lived >= STEADY {
        (first, first * 2)
    } else {
        (wait, (wait * 2).min(REDIAL_MAX))
    }
}
const TICK: Duration = Duration::from_secs(2);

/// How long to wait before looking at a pairing code's nameplate again, by how long it has been
/// quiet: quick while someone is typing the code or pairing, slower while nobody has. Every look
/// counts against the relay's pairing allowance, shared by everyone (a code left open its ten
/// minutes costs about 100 calls instead of 300).
fn plate_poll(quiet: Duration) -> Duration {
    match quiet.as_secs() {
        0..30 => TICK,
        30..120 => Duration::from_secs(4),
        _ => Duration::from_secs(8),
    }
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

/// Start the hub's relay thread, if this machine has a relay box. It runs as long as the agent.
pub fn spawn(cfg: &Value, local: String) {
    let Some(owner) = Owner::from_config(cfg) else { return };
    eprintln!("quotavore relay: collecting from {} (box {}…)", owner.url, &owner.box_id[..8]);
    let invite = quotavore_core::enroll::HubInvite::from_config(cfg);
    if invite.is_some() {
        eprintln!("quotavore relay: machines with the invite can join");
    }
    let _ = std::thread::Builder::new().name("quotavore-relay".into()).spawn(move || {
        if let Err(e) = run(owner, invite, local) {
            eprintln!("quotavore relay: stopped: {e:#}");
        }
    });
}

/// What the app shows about the relay: live (WebSocket open) or checking on a timer, the last
/// error, and when it last collected.
/// How much of today's allowance the relay last said the box has used, in percent (-1: not known),
/// or how hard the whole relay's day is being spent, whichever is more (`u`): what machines pace by.
static USED: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(-1);
/// The box's own use of today's allowance (`o`, from relays since 0.10.15's; -1: not said), for
/// showing: `USED` above it means the relay as a whole is busy.
static OWN: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(-1);
/// The UTC day it was said on: the relay's day starts over at midnight UTC.
static USED_DAY: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(-1);

/// What the relay last said today's use is, if it said today.
fn used_today() -> Option<i64> {
    let today = USED_DAY.load(std::sync::atomic::Ordering::Relaxed) == now().div_euclid(86_400);
    Some(USED.load(std::sync::atomic::Ordering::Relaxed)).filter(|u| *u >= 0 && today)
}

fn report(live: bool, error: Option<&str>, collected: Option<i64>) {
    let pace = used_today();
    let own = pace.and(Some(OWN.load(std::sync::atomic::Ordering::Relaxed)).filter(|o| *o >= 0)).or(pace);
    quotavore_core::connect::write_status(&quotavore_core::connect::hub_status_path(),
        &serde_json::json!({ "live": live, "error": error, "collected_at": collected, "used_pct": own, "pace_pct": pace, "at": now() }));
}

/// Notes what the relay said the box has used today (`u`, and `o` when it says), and says so in the
/// log when the box's own use passes 50% and 80%, or the relay as a whole gets busy. True if it
/// changed.
fn note_used(u: i64, own: Option<i64>) -> bool {
    use std::sync::atomic::Ordering::Relaxed;
    let day = now().div_euclid(86_400);
    let (old, old_own) = if USED_DAY.swap(day, Relaxed) == day {
        (USED.swap(u, Relaxed), OWN.swap(own.unwrap_or(-1), Relaxed))
    } else {
        USED.store(u, Relaxed);
        OWN.store(own.unwrap_or(-1), Relaxed);
        (0, 0)
    };
    // what the box itself has used: `u` itself from a relay that doesn't say
    let (shown, was) = (own.unwrap_or(u), if own.is_some() { old_own } else { old });
    for mark in [50, 80] {
        if shown >= mark && was < mark && was >= 0 {
            eprintln!("quotavore relay: {shown}% of today's relay allowance used (it starts over at {})", reset_at());
        }
    }
    if own.is_some_and(|o| o < 50) && u >= 50 && old < 50 {
        eprintln!("quotavore relay: the relay is busy today, so machines send less often");
    }
    old != u || old_own != own.unwrap_or(-1)
}

/// When the relay's day starts over (midnight UTC), local time.
fn reset_at() -> String {
    let next = (chrono::Utc::now() + chrono::Duration::days(1)).date_naive().and_hms_opt(0, 0, 0).unwrap_or_default().and_utc();
    next.with_timezone(&chrono::Local).format("%H:%M").to_string()
}

/// When to try again after `e`: when the relay said, if it asked us to wait; else after `default`.
fn retry_at(e: &anyhow::Error, default: Duration) -> Instant {
    match relay::waiting(e) {
        Some(b) => Instant::now() + Duration::from_millis(b.until_ms.saturating_sub(chrono::Utc::now().timestamp_millis()).max(0) as u64),
        None => Instant::now() + default,
    }
}

/// Says once that the relay asked us to wait (each wait once, however many calls it stops).
struct Waits(i64);

impl Waits {
    /// True if `e` is a wait, logged (and shown in the app) if it's a new one.
    fn note(&mut self, e: &anyhow::Error, live: bool, collected: Option<i64>) -> bool {
        let Some(b) = relay::waiting(e) else { return false };
        if b.until_ms != self.0 {
            self.0 = b.until_ms;
            eprintln!("quotavore relay: {b}");
            report(live, Some(&b.to_string()), collected);
        }
        true
    }
}

/// The box is gone from the relay: say so once, where the app shows it, and stop using it.
fn box_gone(collected: Option<i64>) -> Result<()> {
    let msg = relay::Gone.to_string();
    eprintln!("quotavore relay: {msg}");
    report(false, Some(&msg), collected);
    Ok(())
}

fn run(owner: Owner, invite: Option<quotavore_core::enroll::HubInvite>, local: String) -> Result<()> {
    let mut conn = db::open(&paths::db_path())?;
    let mut ws: Option<Socket> = None;
    let (mut next_ws, mut ws_wait) = (Instant::now(), Duration::from_secs(5));
    let mut next_collect = Instant::now();
    let mut last_collect: Option<Instant> = None;
    let mut next_register = Instant::now();
    let mut last_ping = Instant::now();
    let mut connected_at = Instant::now();
    let mut last_err: Option<String> = None;
    let mut serving: Option<(String, std::thread::JoinHandle<()>)> = None;
    // the invite: tell the relay its key (once), then answer requests when the relay says some wait
    let (mut invite_set, mut next_invite) = (invite.is_none(), Instant::now());
    let mut next_answer = Instant::now();
    let shared = quotavore_core::connect::invite(&crate::config());
    let mut collected: Option<i64> = None;
    let mut col = Collector::default();
    let mut waits = Waits(0);
    // the settings machines last heard of, and the last update asked for: when either changes,
    // every machine gets a new receipt
    let mut pushed = quotavore_core::sync::version(&quotavore_core::sync::refresh());
    let mut asked = crate::hub::last_ask(&conn);
    let mut next_push = Instant::now() + SETTINGS_CHECK;
    // machines with their own socket open to the box: batches and receipts go over the sockets
    let mut present: HashSet<String> = HashSet::new();
    let mut next_seen = Instant::now();
    let mut turned = now();
    report(false, None, None);
    loop {
        // back from sleep: the box may have taken this machine for gone, and told machines to keep
        // their batches. A new connection tells them it's back (the old one may look fine)
        if now() - std::mem::replace(&mut turned, now()) > 120 && ws.take().is_some() {
            eprintln!("quotavore relay: back from sleep; reconnecting");
            present.clear();
            next_ws = Instant::now();
        }
        if Instant::now() >= next_push {
            next_push = Instant::now() + SETTINGS_CHECK;
            let v = quotavore_core::sync::version(&quotavore_core::sync::refresh());
            let a = crate::hub::last_ask(&conn);
            if v > pushed || a > asked {
                match push_settings(&conn, &owner, &mut col, ws.as_mut().map(|s| (s, &present))) {
                    Ok(n) => {
                        if n > 0 {
                            let what = if v > pushed { "settings changed" } else { "an update was asked for" };
                            eprintln!("quotavore relay: {what}; told {n} machine{}", if n == 1 { "" } else { "s" });
                        }
                        (pushed, asked) = (v, a);
                    }
                    Err(e) if relay::gone(&e) => return box_gone(collected),
                    Err(e) => {
                        if !waits.note(&e, ws.is_some(), collected) {
                            eprintln!("quotavore relay: passing on settings: {e:#}");
                        }
                        next_push = retry_at(&e, Duration::from_secs(60)).max(next_push);
                    }
                }
            }
        }
        if let Some(inv) = invite.as_ref().filter(|_| !invite_set && Instant::now() >= next_invite) {
            match owner.set_enroll(&quotavore_core::enroll::enroll_key(&inv.secret)) {
                Ok(()) => invite_set = true,
                Err(e) if relay::gone(&e) => return box_gone(collected),
                Err(e) => {
                    if !waits.note(&e, ws.is_some(), collected) {
                        eprintln!("quotavore relay: the invite: {e:#}");
                    }
                    next_invite = retry_at(&e, Duration::from_secs(60));
                }
            }
        }
        if let Some(inv) = invite.as_ref().filter(|_| invite_set && Instant::now() >= next_answer) {
            next_answer = Instant::now() + if ws.is_some() { POLL_LIVE } else { POLL };
            if let Some(i) = &shared {
                quotavore_core::connect::tidy_zip(i);
            }
            if let Err(e) = crate::invite::answer(&conn, &owner, inv, &local) {
                if relay::gone(&e) {
                    return box_gone(collected);
                }
                if !waits.note(&e, ws.is_some(), collected) {
                    eprintln!("quotavore relay: answering join requests: {e:#}");
                }
                next_answer = retry_at(&e, Duration::from_secs(60));
            }
        }
        if Instant::now() >= next_register {
            next_register = match register_machines(&conn, &owner) {
                Ok(()) => Instant::now() + TICK,
                Err(e) if relay::gone(&e) => return box_gone(collected),
                Err(e) => {
                    if !waits.note(&e, ws.is_some(), collected) {
                        eprintln!("quotavore relay: {e:#}");
                    }
                    retry_at(&e, Duration::from_secs(60))
                }
            };
        }
        // a pairing code with a nameplate: answer it through the relay
        if serving.as_ref().is_none_or(|(_, t)| t.is_finished()) {
            serving = None;
            if let Some((pid, code, n, expires)) = code::open_plate(&conn, now()) {
                let (o, l, p) = (owner.clone(), local.clone(), pid.clone());
                if let Ok(t) = std::thread::Builder::new().name("quotavore-plate".into())
                    .spawn(move || serve_plate(&o, &p, &code, n, expires, &l)) {
                    serving = Some((pid, t));
                }
            }
        }
        if ws.is_none() && Instant::now() >= next_ws {
            match Socket::connect(&owner) {
                Ok(s) => {
                    // no collect here: the relay's first message says whether anything waits
                    ws = Some(s);
                    report(true, None, collected);
                    connected_at = Instant::now();
                    last_ping = Instant::now();
                }
                Err(e) if relay::gone(&e) => return box_gone(collected),
                Err(e) if waits.note(&e, false, collected) => {
                    next_ws = retry_at(&e, ws_wait);
                }
                Err(e) => {
                    // the relay is down or blocks WebSockets: check on a timer meanwhile
                    let msg = format!("{e:#}");
                    if last_err.as_deref() != Some(&msg) {
                        report(false, Some(&msg), collected);
                        eprintln!("quotavore relay: no live connection ({msg}); checking every 15 minutes");
                        last_err = Some(msg);
                    }
                    next_ws = Instant::now() + ws_wait;
                    ws_wait = (ws_wait * 2).min(POLL);
                }
            }
        }
        match ws.as_mut() {
            Some(s) => match s.next() {
                Ok(Some(v)) if v.get("t").is_some() => {
                    match live_message(&mut conn, s, &v, &mut present) {
                        Ok(0) => {}
                        Ok(n) => {
                            collected = Some(now());
                            report(true, None, collected);
                            eprintln!("quotavore relay: imported {n} rows");
                        }
                        Err(e) => eprintln!("quotavore relay: a batch sent live: {e:#}"),
                    }
                    if v.get("t").and_then(Value::as_str) == Some("on") {
                        next_seen = Instant::now();
                    }
                }
                Ok(Some(v)) => {
                    let (n, e, u, own) = notice(&v);
                    // (only a socket that takes batches hears which machines are there)
                    if let Some(m) = v.get("m").and_then(Value::as_array) {
                        present = m.iter().filter_map(Value::as_str).map(str::to_owned).collect();
                        next_seen = Instant::now();
                    }
                    if u.is_some_and(|u| note_used(u, own)) {
                        report(true, None, collected);
                    }
                    if n > 0 {
                        // soon, but not more often than `gather`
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
                            present.clear();
                            let (after, wait) = redial(connected_at.elapsed(), ws_wait);
                            (next_ws, ws_wait) = (Instant::now() + after, wait);
                        }
                    }
                }
                Err(e) => {
                    present.clear();
                    let (after, wait) = redial(connected_at.elapsed(), ws_wait);
                    eprintln!("quotavore relay: connection closed ({e:#}); reconnecting in {}s", after.as_secs());
                    report(false, None, collected);
                    ws = None;
                    (next_ws, ws_wait) = (Instant::now() + after, wait);
                }
            },
            None => std::thread::sleep(TICK),
        }
        // a machine with its socket open is there, whether or not it has sent anything
        if Instant::now() >= next_seen {
            next_seen = Instant::now() + SEEN_EVERY;
            if let Err(e) = seen(&conn, &present) {
                eprintln!("quotavore relay: {e:#}");
            }
        }
        // a confirmation nothing new came to carry: it goes on its own
        if col.due() {
            match col.settle(&conn, &owner) {
                Ok(()) => {}
                Err(e) if relay::gone(&e) => return box_gone(collected),
                Err(e) => {
                    if !waits.note(&e, ws.is_some(), collected) {
                        eprintln!("quotavore relay: confirming: {e:#}");
                    }
                    // the next collection or settings push takes it, or this again in a while
                    if let Some(o) = col.owed.as_mut() {
                        o.by = retry_at(&e, Duration::from_secs(60));
                    }
                }
            }
        }
        if Instant::now() >= next_collect {
            next_collect = Instant::now() + if ws.is_some() { POLL_LIVE } else { POLL };
            match collect(&mut conn, &owner, &mut col) {
                Ok((n, more, took)) => {
                    // the gap counts from a collect that took something: after one that found
                    // nothing (at start, or a timed check), what arrives next is collected at once
                    if took {
                        last_collect = Some(Instant::now());
                    }
                    if more {
                        next_collect = Instant::now() + Duration::from_secs(60);
                    }
                    collected = Some(now());
                    report(ws.is_some(), None, collected);
                    if n > 0 {
                        eprintln!("quotavore relay: imported {n} rows");
                    }
                }
                Err(e) if relay::gone(&e) => return box_gone(collected),
                Err(e) if waits.note(&e, ws.is_some(), collected) => {
                    // the relay said until when: not a call before then
                    next_collect = retry_at(&e, Duration::from_secs(60));
                }
                Err(e) => {
                    report(ws.is_some(), Some(&format!("{e:#}")), collected);
                    eprintln!("quotavore relay: collecting failed ({e:#}); trying again in a minute");
                    next_collect = Instant::now() + Duration::from_secs(60);
                }
            }
            if last_err.take().is_some() && ws.is_some() {
                eprintln!("quotavore relay: connected");
            }
        }
    }
}

/// The relay refuses a receipt over 16 KiB, and with it the whole call that confirms a page: keep
/// well under, so settings can never stall a machine's sending.
const RECEIPT_MAX: usize = 15 * 1024;

/// One machine's sealed receipt: `v` with what every reply carries (`hub::ack`). If that would be
/// too big for the relay, the settings and addresses are left out (the machine keeps its own until
/// a receipt fits) rather than the receipt.
fn receipt(key: &[u8; 32], mid: &str, v: Value) -> Vec<u8> {
    let full = crate::hub::ack(v);
    let sealed = seal_json(key, &aad("ingest-ok", mid), &full, now());
    if sealed.len() <= RECEIPT_MAX {
        return sealed;
    }
    eprintln!("quotavore relay: settings too big for a receipt ({} bytes); sent without them", sealed.len());
    let mut lean = full;
    if let Some(o) = lean.as_object_mut() {
        o.remove("settings");
        o.remove("urls");
    }
    seal_json(key, &aad("ingest-ok", mid), &lean, now())
}

/// How often the main machine looks for changed settings to pass on through the relay.
const SETTINGS_CHECK: Duration = Duration::from_secs(30);

/// A fresh receipt for every machine paired through the relay, carrying this machine's settings
/// (`hub::ack`) and the marks it already has. A confirmation still owed goes with it, its batches
/// named in their machines' receipts (a receipt replaces the one before, so a separate one would
/// be lost); otherwise nothing is confirmed or deleted: a receipt only ever says how far the hub
/// has everything, so replacing one loses nothing. Returns how many machines it was for.
fn push_settings(conn: &Connection, owner: &Owner, col: &mut Collector, live: Option<(&mut Socket, &HashSet<String>)>) -> Result<usize> {
    let machines: Vec<(String, String)> = conn
        .prepare("SELECT machine_id, key_hex FROM machines WHERE relay_box = ?1")?
        .query_map([&owner.box_id], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<_, _>>()?;
    let owed = col.owed.take();
    let mut got = owed.as_ref().map(|o| o.got.clone()).unwrap_or_default();
    for (mid, key_hex) in machines {
        let Some(key) = key_from_hex(&key_hex) else { continue };
        got.entry(mid).or_insert((key, Vec::new()));
    }
    let n = got.len();
    // a machine with its socket open gets its receipt over it: no rows stored
    if let Some((s, present)) = live {
        let here: Vec<String> = got.keys().filter(|m| present.contains(*m)).cloned().collect();
        let mut sent = BTreeMap::new();
        for m in here {
            sent.insert(m.clone(), got.remove(&m).expect("listed"));
        }
        for (mid, r) in receipts_for(conn, &sent)? {
            s.send(&json!({ "t": "receipt", "m": mid, "data": b64(&r) }))?;
        }
    }
    if !got.is_empty() || owed.is_some() {
        let sent = receipts_for(conn, &got).and_then(|r| owner.done(owed.as_ref().map_or(0, |o| o.upto), &r));
        if let Err(e) = sent {
            col.owed = owed;
            return Err(e);
        }
    }
    Ok(n)
}

/// How often the machines with a socket open are marked seen.
const SEEN_EVERY: Duration = Duration::from_secs(5 * 60);

fn seen(conn: &Connection, present: &HashSet<String>) -> Result<()> {
    for m in present {
        conn.execute("UPDATE machines SET last_seen = ?1 WHERE machine_id = ?2", params![now(), m])?;
    }
    Ok(())
}

/// A message on the hub's socket from a relay that passes machines' batches on (`t`): a batch
/// (imported like a collected one, and its receipt sent straight back), or a machine whose socket
/// opened (`on`) or closed (`off`). Returns the rows imported.
fn live_message(conn: &mut Connection, s: &mut Socket, v: &Value, present: &mut HashSet<String>) -> Result<usize> {
    let mid = v.get("m").and_then(Value::as_str).unwrap_or_default().to_owned();
    match v.get("t").and_then(Value::as_str) {
        Some("on") => {
            seen(conn, &HashSet::from([mid.clone()]))?;
            present.insert(mid);
            Ok(0)
        }
        Some("off") => {
            present.remove(&mid);
            Ok(0)
        }
        Some("batch") => {
            let data = v.get("data").and_then(Value::as_str).and_then(unb64).context("a batch without data")?;
            // (the sequence number only matters to collecting: one batch, page of one)
            let page = take_page(conn, vec![(1, mid, data)], 0, &mut |c, mid, name, body| crate::hub::import_batch(c, mid, name, body, None))?;
            // one not named (dropped, or the database was busy) has no receipt: the machine sends it again
            for (mid, r) in receipts_for(conn, &page.got)? {
                s.send(&json!({ "t": "receipt", "m": mid, "data": b64(&r) }))?;
            }
            if let Some(e) = page.stopped {
                return Err(e);
            }
            Ok(page.total)
        }
        _ => Ok(0),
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

/// Batches sealed longer ago than this are refused: the relay deletes what waited a week, so an
/// older one can only be a copy someone kept.
const MAX_AGE_S: i64 = relay::EXPIRY_S + 86_400;

/// A confirmation held back: the relay may delete up to `upto`, and each machine gets a receipt
/// naming its batches. Through a relay that takes `POST /collect` it goes with the next collection
/// (one call instead of two), with a settings push, or on its own after [`owed_for`].
pub struct Owed {
    upto: i64,
    /// machine -> (its key, the batches its receipt names)
    got: BTreeMap<String, ([u8; 32], Vec<i64>)>,
    /// when it goes on its own if nothing else has taken it
    by: Instant,
}

/// How long a confirmation waits for the next collection. A machine sending every 10 minutes
/// finds it there with each send; one that went quiet hears within the quarter hour, or with its
/// hourly check. `QUOTAVORE_RELAY_OWED_S` changes it, for tests.
fn owed_for() -> Duration {
    Duration::from_secs(std::env::var("QUOTAVORE_RELAY_OWED_S").ok().and_then(|v| v.parse().ok()).unwrap_or(15 * 60))
}

/// How this hub collects from its box: whether the relay takes `POST /collect` (learnt from its
/// first page), and what it hasn't confirmed yet.
#[derive(Default)]
pub struct Collector {
    combined: Option<bool>,
    owed: Option<Owed>,
}

impl Collector {
    /// A confirmation waited long enough: it goes now, on its own.
    fn due(&self) -> bool {
        self.owed.as_ref().is_some_and(|o| Instant::now() >= o.by)
    }

    /// Confirm what's owed. On failure it stays owed.
    fn settle(&mut self, conn: &Connection, owner: &Owner) -> Result<()> {
        let Some(o) = self.owed.take() else { return Ok(()) };
        let receipts = match receipts_for(conn, &o.got) {
            Ok(r) => r,
            Err(e) => {
                self.owed = Some(o);
                return Err(e);
            }
        };
        if let Err(e) = owner.done(o.upto, &receipts) {
            self.owed = Some(o);
            return Err(e);
        }
        Ok(())
    }
}

/// Each machine's sealed receipt: the batches it names, the marks the hub has, and what every
/// reply carries. Sealed when sent, so the marks are the newest.
fn receipts_for(conn: &Connection, got: &BTreeMap<String, ([u8; 32], Vec<i64>)>) -> Result<Vec<(String, Vec<u8>)>> {
    let mut out = Vec::new();
    for (mid, (key, batches)) in got {
        let mut v = json!({ "ok": true, "batches": batches });
        if let Some(m) = crate::hub::stored_marks(conn, mid)? {
            v["marks"] = Value::Object(m);
        }
        crate::hub::ask_for(conn, mid, &mut v);
        out.push((mid.clone(), receipt(key, mid, v)));
    }
    Ok(out)
}

/// Collect what's waiting (up to MAX_PAGES pages, each cut by size or by number of items), import
/// it, confirm it: through a relay that takes `POST /collect`, each page with the call that fetches
/// the next, and the last one with the next collection (`Collector::owed`). Returns rows imported,
/// whether more is waiting, and whether any batch was taken.
pub fn collect(conn: &mut Connection, owner: &Owner, col: &mut Collector) -> Result<(usize, bool, bool)> {
    let (mut total, mut after) = (0, 0);
    for _ in 0..MAX_PAGES {
        let fetched = if col.combined == Some(true) {
            let owed = col.owed.take();
            let (upto, receipts) = match &owed {
                Some(o) => match receipts_for(conn, &o.got) {
                    Ok(r) => (o.upto, r),
                    Err(e) => {
                        col.owed = owed;
                        return Err(e);
                    }
                },
                None => (0, Vec::new()),
            };
            match owner.collect(after, upto, &receipts) {
                Ok(Some(f)) => f,
                Ok(None) => {
                    // the relay went back to one without the call: as before it
                    col.combined = Some(false);
                    col.owed = owed;
                    col.settle(conn, owner)?;
                    owner.fetch(after)?
                }
                Err(e) => {
                    col.owed = owed;
                    return Err(e);
                }
            }
        } else {
            let f = owner.fetch(after)?;
            col.combined = Some(f.combined);
            f
        };
        let more = fetched.more;
        // the relay isn't trusted to count: anything at or before what was asked for is ignored,
        // so a relay that repeats itself can't keep this loop busy
        let items: Vec<_> = fetched.items.into_iter().filter(|(seq, _, _)| *seq > after).collect();
        if items.is_empty() {
            return Ok((total, false, after > 0));
        }
        let page = take_page(conn, items, after, &mut |c, mid, name, body| crate::hub::import_batch(c, mid, name, body, None))?;
        total += page.total;
        if page.upto > after {
            if col.combined == Some(true) {
                col.owed = Some(Owed { upto: page.upto, got: page.got, by: Instant::now() + owed_for() });
            } else {
                owner.done(page.upto, &receipts_for(conn, &page.got)?)?;
            }
        }
        if let Some(e) = page.stopped {
            return Err(e);
        }
        if !more || page.upto <= after {
            return Ok((total, false, page.upto > 0));
        }
        after = page.upto;
    }
    Ok((total, true, true))
}

/// How a batch is imported (`hub::import_batch`; tests pass their own).
type Import<'a> = dyn FnMut(&mut Connection, &str, &str, &Value) -> Result<usize> + 'a;

/// One page of collected batches, dealt with.
struct Page {
    /// rows imported
    total: usize,
    /// the relay may delete up to here
    upto: i64,
    /// machine -> (its key, the batches its receipt names)
    got: BTreeMap<String, ([u8; 32], Vec<i64>)>,
    /// the database was busy: the rest waits for the next collection
    stopped: Option<anyhow::Error>,
}

/// Deal with one page of batches.
///
/// A batch with marks (from 0.6) is imported only if it follows on from what the hub has from its
/// machine (see `hub::follows`) and brings something past it; one that doesn't follow on, or that
/// can't be imported, is refused: its receipt names it, and as the marks don't cover it the
/// machine sends again from the marks. One that brings nothing new (a copy: sent twice, or the
/// relay replaying it) is confirmed without being imported or counted. A batch from an older
/// machine is imported if its number is new. Batches sealed more than 8 days ago are dropped, as
/// are batches that don't open.
///
/// Every batch is dealt with, so one bad batch can't hold up the rest; only a busy database stops
/// the page where it is.
fn take_page(conn: &mut Connection, items: Vec<(i64, String, Vec<u8>)>, after: i64, import: &mut Import) -> Result<Page> {
    let mut page = Page { total: 0, upto: after, got: BTreeMap::new(), stopped: None };
    for (seq, mid, data) in items {
        let row: Option<(String, String, i64)> = conn
            .query_row("SELECT key_hex, name, relay_batch FROM machines WHERE machine_id = ?1", [&mid],
                       |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .optional()?;
        let Some((key, name, last)) = row.and_then(|(k, n, l)| Some((key_from_hex(&k)?, n, l))) else {
            page.upto = seq; // a machine this hub no longer knows: drop it
            continue;
        };
        let Some((sealed_at, body)) = open_json_relayed(&key, &aad("ingest", &mid), &data) else {
            eprintln!("quotavore relay: a batch from {name} failed authentication; dropped");
            page.upto = seq;
            continue;
        };
        if sealed_at < now() - MAX_AGE_S {
            eprintln!("quotavore relay: a batch from {name} was sealed more than 8 days ago; dropped");
            page.upto = seq;
            continue;
        }
        // a setting changed there (only one newer than this machine's is taken)
        quotavore_core::sync::take(body.get("settings"), false, &name);
        let batch = body.get("batch").and_then(Value::as_i64).unwrap_or(0);
        let size = data.len() as u64;
        drop(data);
        let mut try_import = |conn: &mut Connection, body: &Value| -> Option<Result<usize>> {
            match import(conn, &mid, &name, body) {
                Ok(n) => Some(Ok(n)),
                Err(e) if crate::hub::transient(&e) => Some(Err(e)),
                Err(e) => {
                    eprintln!("quotavore relay: a batch from {name} couldn't be imported ({e:#}); refused");
                    None
                }
            }
        };
        let listed = match crate::hub::span(&body) {
            Some((from, to)) => {
                let stored = crate::hub::stored_marks(conn, &mid)?;
                if crate::hub::nothing_new(stored.as_ref(), &to) {
                    // the hub has all its rows: confirmed again, nothing imported or counted. A
                    // newer one (not a copy) still says which sessions run there now: a session
                    // that started or went idle sends a batch with no rows
                    if batch > last {
                        let mut sessions = body.clone();
                        sessions["tables"] = json!({});
                        if let Some(Err(e)) = try_import(conn, &sessions) {
                            page.stopped = Some(e);
                            break;
                        }
                    }
                } else if !crate::hub::follows(stored.as_ref(), &from) {
                    eprintln!("quotavore relay: a batch from {name} comes after one that never arrived; asking for it again");
                } else if crate::hub::over_daily(&mid, size) {
                    eprintln!("quotavore relay: {name} sent its daily limit; the rest waits until tomorrow");
                } else {
                    match try_import(conn, &body) {
                        Some(Ok(n)) => {
                            page.total += n;
                            crate::hub::count_sent(&mid, size);
                            crate::hub::advance(conn, &mid, stored, &to)?;
                        }
                        Some(Err(e)) => {
                            page.stopped = Some(e);
                            break;
                        }
                        None => {} // refused: the marks stay, so the machine sends it again
                    }
                }
                if batch > last {
                    conn.execute("UPDATE machines SET relay_batch = ?1 WHERE machine_id = ?2", params![batch, mid])?;
                }
                true
            }
            // a machine from before 0.6: a batch that isn't newer was imported before (sent
            // twice), so it's just confirmed again; one it can't take now isn't named, and waits
            None if batch <= last => true,
            None if crate::hub::over_daily(&mid, size) => {
                eprintln!("quotavore relay: {name} sent its daily limit; the rest waits until tomorrow");
                false
            }
            None => match try_import(conn, &body) {
                Some(Ok(n)) => {
                    page.total += n;
                    crate::hub::count_sent(&mid, size);
                    conn.execute("UPDATE machines SET relay_batch = ?1 WHERE machine_id = ?2", params![batch, mid])?;
                    true
                }
                Some(Err(e)) => {
                    page.stopped = Some(e);
                    break;
                }
                None => false,
            },
        };
        if listed {
            page.got.entry(mid).or_insert((key, Vec::new())).1.push(batch);
        }
        page.upto = seq;
    }
    Ok(page)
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
    let send = |to: &str, msg: Value| {
        // a relay from before tags sends none: answer everyone, as then
        let r = if to.is_empty() { plate_post(&owner.url, n, "hub", key, None, &msg) } else { relay::plate_post_for(&owner.url, n, key, &msg, to) };
        if let Err(e) = r {
            eprintln!("quotavore relay: pairing {n}: {e:#}");
        }
    };
    let mut after: i64 = conn.query_row("SELECT plate_seen FROM pairings WHERE pairing_id = ?1", [pairing_id], |r| r.get(0)).unwrap_or(0);
    let mut plate = Plate::new(&conn, pairing_id, code, n);
    let mut heard = std::time::Instant::now();
    'poll: while now() < expires && plate.open() {
        let msgs = match relay::plate_get_tagged(&owner.url, n, key, after) {
            Ok((404, _)) => break,
            Ok((_, m)) => m,
            Err(e) => match relay::waiting(&e) {
                // the relay asked us to wait: past the code's life there's nothing to wait for
                Some(b) if b.until_ms / 1000 >= expires => break,
                Some(b) => {
                    std::thread::sleep(Duration::from_millis(b.until_ms.saturating_sub(chrono::Utc::now().timestamp_millis()).max(0) as u64));
                    continue;
                }
                None => Vec::new(),
            },
        };
        for (i, from, m) in msgs {
            if i <= after {
                continue; // the relay isn't trusted to count
            }
            after = i;
            heard = std::time::Instant::now();
            let _ = conn.execute("UPDATE pairings SET plate_seen = ?1 WHERE pairing_id = ?2", params![after, pairing_id]);
            match plate.step(&from, &m) {
                PlateStep::Nothing => {}
                PlateStep::Answer(msg) => send(&from, msg),
                PlateStep::Stop => break 'poll,
                PlateStep::Hello(k, hello) => {
                    match pair(&conn, owner, &hello, pairing_id, local) {
                        Ok(reply) => send(&from, json!({ "t": "reply", "sealed": b64(&seal_json(&k, &aad("pair-ok", &plate.id), &reply, now())) })),
                        Err(e) => {
                            eprintln!("quotavore relay: pairing failed: {e:#}");
                            send(&from, json!({ "t": "fail" }));
                        }
                    }
                    return; // the code is spent; the joiner still has to read the reply, so the
                            // nameplate expires on its own
                }
            }
        }
        std::thread::sleep(plate_poll(heard.elapsed()));
    }
    owner.release(n);
}

/// One code's exchanges through a nameplate, message by message.
struct Plate<'a> {
    conn: &'a Connection,
    pairing_id: &'a str,
    code: &'a str,
    /// the nameplate, as the AAD names it
    id: String,
    /// tag -> the key agreed with it
    agreed: HashMap<String, [u8; 32]>,
    /// tags that guessed wrong
    spent: HashSet<String>,
}

enum PlateStep {
    Nothing,
    /// answer the tag that sent the message
    Answer(Value),
    /// the code was used, cancelled or expired: stop serving it
    Stop,
    /// a hello that opened: pair it (with the key agreed with its tag)
    Hello([u8; 32], Value),
}

impl<'a> Plate<'a> {
    fn new(conn: &'a Connection, pairing_id: &'a str, code: &'a str, n: u32) -> Self {
        Self { conn, pairing_id, code, id: n.to_string(), agreed: HashMap::new(), spent: HashSet::new() }
    }

    /// Is this code still the open one?
    fn open(&self) -> bool {
        code::open_plate(self.conn, now()).is_some_and(|(p, ..)| p == self.pairing_id)
    }

    fn step(&mut self, from: &str, m: &Value) -> PlateStep {
        if self.spent.contains(from) {
            return PlateStep::Nothing;
        }
        match (m.get("t").and_then(Value::as_str), self.agreed.get(from).copied()) {
            (Some("pake"), None) => match m.get("msg").and_then(Value::as_str).and_then(unhex).and_then(|msg| code::hub_exchange(self.code, &msg)) {
                Some((ours, k)) => {
                    self.agreed.insert(from.to_owned(), k);
                    PlateStep::Answer(json!({ "t": "pake", "msg": hex(&ours) }))
                }
                None => PlateStep::Answer(json!({ "t": "fail" })),
            },
            (Some("hello"), Some(k)) => {
                // checked before every guess, not once a poll: one poll can bring many, and the
                // tenth wrong one cancels the code
                if !self.open() {
                    return PlateStep::Stop;
                }
                let sealed = m.get("sealed").and_then(Value::as_str).and_then(unb64).unwrap_or_default();
                match open_json(&k, &aad("pair", &self.id), &sealed, now()) {
                    Some(hello) => PlateStep::Hello(k, hello),
                    None => {
                        // another code: a wrong guess, from this tag only
                        code::failed(self.conn, self.pairing_id, now());
                        self.agreed.remove(from);
                        if !from.is_empty() {
                            self.spent.insert(from.to_owned());
                        }
                        PlateStep::Answer(json!({ "t": "fail" }))
                    }
                }
            }
            _ => PlateStep::Nothing,
        }
    }
}

/// Add the machine, and let it send into the box before it hears back. Only while the code is
/// still the open one: it may have been used, cancelled or expired since the hello arrived.
fn pair(conn: &Connection, owner: &Owner, hello: &Value, pairing_id: &str, local: &str) -> Result<Value> {
    anyhow::ensure!(code::open_plate(conn, now()).is_some_and(|(p, ..)| p == pairing_id), "the code was used, cancelled or expired");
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

pub(crate) struct Socket(tungstenite::WebSocket<Stream>);

impl Socket {
    /// The hub's: it says when something waits, and brings batches machines send while it's open.
    fn connect(owner: &Owner) -> Result<Self> {
        let (url, auth) = owner.ws_live();
        Self::open(&owner.url, &url, &[("Authorization", auth)], WS_MAX, TICK)
    }

    /// A WebSocket to `url` on the relay at `relay`, reading at most `wait` at a time.
    pub(crate) fn open(relay: &str, url: &str, headers: &[(&'static str, String)], max: usize, wait: Duration) -> Result<Self> {
        use tungstenite::client::IntoClientRequest;
        if let Some(b) = relay::blocked(relay) {
            return Err(b.into()); // asked to wait: not even a request until then
        }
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
            // ring has no post-quantum key exchange (deprecated for that in rustls 0.23.48); aws-lc-rs
            // would add a C toolchain to every cross-build, and what goes through the relay is
            // already sealed end to end inside the TLS.
            #[allow(deprecated)]
            let provider = rustls::crypto::ring::default_provider();
            let cfg = rustls::ClientConfig::builder_with_provider(Arc::new(provider))
                .with_safe_default_protocol_versions()?
                .with_root_certificates(roots)
                .with_no_client_auth();
            let name = rustls::pki_types::ServerName::try_from(host.to_owned())?;
            Stream::Tls(Box::new(rustls::StreamOwned::new(rustls::ClientConnection::new(Arc::new(cfg), name)?, tcp)))
        } else {
            Stream::Plain(tcp)
        };
        let mut req = url.into_client_request()?;
        for (k, v) in headers {
            req.headers_mut().insert(*k, v.parse()?);
        }
        // like every other call, so the relay's edge can tell Quotavore from everything else
        req.headers_mut().insert("User-Agent", concat!("quotavore/", env!("CARGO_PKG_VERSION")).parse()?);
        let limits = tungstenite::protocol::WebSocketConfig::default().max_message_size(Some(max)).max_frame_size(Some(max));
        let (ws, _) = tungstenite::client::client_with_config(req, stream, Some(limits)).map_err(|e| match e {
            tungstenite::HandshakeError::Failure(tungstenite::Error::Http(r)) if r.status().as_u16() == 404 => relay::Gone.into(),
            tungstenite::HandshakeError::Failure(tungstenite::Error::Http(r)) if r.status().as_u16() == 429 => {
                let body: Value = r.body().as_deref().and_then(|b| serde_json::from_slice(b).ok()).unwrap_or(Value::Null);
                let after = r.headers().get("retry-after").and_then(|v| v.to_str().ok());
                let b = relay::busy_from(&body, after, chrono::Utc::now().timestamp_millis());
                relay::note_busy(relay, &b);
                b.into()
            }
            e => anyhow::anyhow!("{e}"),
        })?;
        ws.get_ref().tcp().set_read_timeout(Some(wait))?;
        Ok(Self(ws))
    }

    /// The relay's next message (a JSON object), or None when nothing came within the wait.
    pub(crate) fn next(&mut self) -> Result<Option<Value>> {
        match self.0.read() {
            Ok(tungstenite::Message::Text(t)) => Ok(serde_json::from_str::<Value>(t.as_str()).ok().filter(Value::is_object)),
            Ok(tungstenite::Message::Close(_)) => anyhow::bail!("closed by the relay"),
            Ok(_) => Ok(None),
            Err(tungstenite::Error::Io(e)) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    pub(crate) fn send(&mut self, v: &Value) -> Result<()> {
        self.0.send(tungstenite::Message::text(v.to_string()))?;
        Ok(())
    }

    /// Keeps the connection open through proxies; the relay answers without waking up.
    pub(crate) fn ping(&mut self) -> Result<()> {
        self.0.send(tungstenite::Message::text("ping"))?;
        Ok(())
    }
}

/// What the relay's notice says: items waiting, invite requests waiting, what to pace by (`u`),
/// and the box's own use of today's allowance (`o`), in percent (older relays leave them out).
fn notice(v: &Value) -> (i64, i64, Option<i64>, Option<i64>) {
    let get = |k: &str| v.get(k).and_then(Value::as_i64).unwrap_or(0);
    let pct = |k: &str| v.get(k).and_then(Value::as_i64).filter(|u| (0..=100).contains(u));
    (get("n"), get("e"), pct("u"), pct("o"))
}

// ---- commands ----------------------------------------------------------------------------------

pub fn enable(url: Option<String>) -> Result<()> {
    if let Some(o) = Owner::from_config(&crate::config()) {
        // a box the relay no longer has (made before 0.6.1, or expired): start over with a new one
        if o.check().err().is_some_and(|e| relay::gone(&e)) {
            println!("the relay box {}… no longer exists; making a new one. Paired machines that send through the relay need to pair again.", &o.box_id[..8]);
            quotavore_core::connect::disable()?;
        } else if url.as_deref().is_some_and(|u| relay::clean_url(u).as_deref() != Some(o.url.as_str())) {
            println!("already using {} (box {}…). `quotavore relay disable` first to change it.", o.url, &o.box_id[..8]);
            return Ok(());
        }
    }
    let e = quotavore_core::connect::enable(url.as_deref())?;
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
    let restarted = quotavore_core::connect::disable()?;
    println!("relay off, and the invite with it. Machines send directly again (when they can reach this one).");
    agent_note(restarted);
    Ok(())
}

pub(crate) fn agent_note(restarted: bool) {
    if restarted {
        println!("agent restarted");
    } else {
        println!("start the agent to use it: quotavore agent install (or run `quotavore agent` in a terminal)");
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
        let st: Value = std::fs::read(quotavore_core::connect::hub_status_path()).ok()
            .and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or(Value::Null);
        let today = |t: i64| t.div_euclid(86_400) == now().div_euclid(86_400);
        if let (Some(u), Some(at)) = (st.get("used_pct").and_then(Value::as_i64), st.get("at").and_then(Value::as_i64)) {
            if today(at) {
                println!("today it has used {u}% of its relay allowance (starts over at {}).", reset_at());
                if st.get("pace_pct").and_then(Value::as_i64).is_some_and(|p| p >= 50 && p > u) {
                    println!("the relay is busy today, so machines send less often.");
                }
            }
        }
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
            println!("no relay. On the main machine: quotavore relay enable   (machines on other networks can then send to it)");
        }
        None => {}
    }
    Ok(())
}

pub(crate) fn restart_agent() -> Result<()> {
    agent_note(quotavore_core::connect::restart_agent()?);
    Ok(())
}

#[cfg(test)]
mod tests {

    #[test]
    fn a_connection_that_keeps_dropping_backs_off() {
        let s = Duration::from_secs;
        // one that held: back in 5 s, and the backoff starts over
        assert_eq!(redial(s(3600), s(300)), (s(5), s(10)));
        assert_eq!(redial(s(60), s(300)), (s(5), s(10)));
        // ones that drop right away: 5, 10, 20, 40 s… then every 5 minutes, never faster
        let (mut after, mut wait) = redial(s(3600), s(300));
        let mut waits = vec![after.as_secs()];
        for _ in 0..8 {
            (after, wait) = redial(s(20), wait);
            waits.push(after.as_secs());
        }
        assert_eq!(waits, [5, 10, 20, 40, 80, 160, 300, 300, 300]);
        // a day of nothing but that stays well inside a new box's 600 calls
        assert!(86_400 / 300 + 9 < 300);
    }

    #[test]
    fn a_quiet_code_is_looked_at_less_often() {
        assert_eq!(plate_poll(Duration::from_secs(5)), TICK);
        assert_eq!(plate_poll(Duration::from_secs(60)), Duration::from_secs(4));
        assert_eq!(plate_poll(Duration::from_secs(300)), Duration::from_secs(8));
        // a code left open its ten minutes: about 100 looks, not 300
        let (mut t, mut looks) = (0u64, 0);
        while t < 600 {
            t += plate_poll(Duration::from_secs(t)).as_secs();
            looks += 1;
        }
        assert!(looks <= 100, "{looks}");
    }

    #[test]
    fn a_receipt_too_big_for_the_relay_goes_without_settings() {
        let key = [7u8; 32];
        let small = receipt(&key, "m1", json!({ "ok": true, "batches": [] }));
        assert!(small.len() <= RECEIPT_MAX);
        let open = |s: &[u8]| quotavore_core::wire::open_json(&key, &aad("ingest-ok", "m1"), s, now()).unwrap();
        assert!(open(&small).get("settings").is_some(), "settings travel when they fit");
        // too big: what's left out is what can wait (here the padding stands in for big settings)
        let big = receipt(&key, "m1", json!({ "ok": true, "batches": [], "pad": "x".repeat(20_000) }));
        let v = open(&big);
        assert!(v.get("settings").is_none() && v.get("urls").is_none());
        assert_eq!(v["ok"], json!(true));
    }
    use super::*;
    use quotavore_core::wire::{random_bytes, seal_json_z};

    fn temp_db(tag: &str) -> Connection {
        let dir = std::env::temp_dir().join(format!("quotavore-relaytest-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        db::open(&dir.join("t.db")).unwrap()
    }

    /// A paired machine with its key; `marks`: '{}' (paired from 0.6) or NULL (before).
    fn machine(conn: &Connection, mid: &str, name: &str, marks: Option<&str>) -> [u8; 32] {
        let key: [u8; 32] = random_bytes();
        conn.execute("INSERT INTO machines(machine_id, name, key_hex, ship_marks, last_seen) VALUES (?1, ?2, ?3, ?4, 1)",
                     params![mid, name, hex(&key), marks]).unwrap();
        key
    }

    /// limit_hits rows, under a session named after the machine (the table has no machine column)
    fn hits(mid: &str, from: i64, to: i64) -> Value {
        Value::Array((from + 1..=to).map(|i| json!({ "ts": format!("2026-01-01T00:00:{i:02}"), "session_id": mid, "kind": "five" })).collect())
    }

    /// A batch with marks: limit_hits rows after `from` up to `to`.
    fn batch(key: &[u8; 32], mid: &str, n: i64, from: i64, to: i64, sealed_at: i64) -> Vec<u8> {
        let from_m = if from == 0 { json!({}) } else { json!({ "limit_hits": from }) };
        let body = json!({ "batch": n, "from": from_m, "to": { "limit_hits": to }, "tables": { "limit_hits": hits(mid, from, to) }, "live": [] });
        seal_json_z(key, &aad("ingest", mid), &body, sealed_at)
    }

    fn count(conn: &Connection, mid: &str) -> i64 {
        conn.query_row("SELECT COUNT(*) FROM limit_hits WHERE session_id = ?1", [mid], |r| r.get(0)).unwrap()
    }

    fn real(c: &mut Connection, mid: &str, name: &str, body: &Value) -> Result<usize> {
        crate::hub::import_batch(c, mid, name, body, None)
    }

    /// A batch that can't be imported doesn't hold up the batches after it: it is refused, named in
    /// its machine's receipt with the marks unmoved, and the machine sends again from there. Only
    /// a busy database stops the page.
    #[test]
    fn a_batch_that_cant_be_imported_doesnt_block_the_rest() {
        let mut hub = temp_db("poison");
        let k1 = machine(&hub, "a1a1a1a1a1a1a1a1", "laptop", Some("{}"));
        let k2 = machine(&hub, "b2b2b2b2b2b2b2b2", "desktop", Some("{}"));
        let t = now();
        let items = vec![
            (1, "a1a1a1a1a1a1a1a1".to_owned(), batch(&k1, "a1a1a1a1a1a1a1a1", 1, 0, 2, t)),
            (2, "b2b2b2b2b2b2b2b2".to_owned(), batch(&k2, "b2b2b2b2b2b2b2b2", 1, 0, 3, t)),
            (3, "a1a1a1a1a1a1a1a1".to_owned(), batch(&k1, "a1a1a1a1a1a1a1a1", 2, 2, 4, t)),
        ];
        // laptop's first batch fails to import, as a batch that breaks the database would
        let mut import = |c: &mut Connection, mid: &str, name: &str, body: &Value| -> Result<usize> {
            if name == "laptop" && body["batch"] == 1 {
                anyhow::bail!("NOT NULL constraint failed");
            }
            real(c, mid, name, body)
        };
        let page = take_page(&mut hub, items.clone(), 0, &mut import).unwrap();
        assert!(page.stopped.is_none());
        assert_eq!(page.upto, 3, "every batch dealt with");
        assert_eq!(count(&hub, "b2b2b2b2b2b2b2b2"), 3, "the other machine's batch went in");
        assert_eq!(count(&hub, "a1a1a1a1a1a1a1a1"), 0, "nothing from after the refused batch either");
        assert_eq!(page.got["a1a1a1a1a1a1a1a1"].1, vec![1, 2]);
        let marks = crate::hub::stored_marks(&hub, "a1a1a1a1a1a1a1a1").unwrap().unwrap();
        assert!(marks.is_empty(), "the marks didn't move: {marks:?}");

        // the laptop reads that receipt: batches 1 and 2 dealt with, marks not covering them, so
        // everything waiting goes again from the marks
        let member = temp_db("poison-member");
        for i in 0..4 {
            member.execute("INSERT INTO limit_hits(ts, session_id, kind) VALUES (?1, 's', 'five')", [format!("2026-01-01T00:00:{i:02}")]).unwrap();
        }
        member.execute("INSERT INTO relay_out(batch, marks, sent_at) VALUES (1, '{\"limit_hits\":2}', ?1), (2, '{\"limit_hits\":4}', ?1)", [t]).unwrap();
        db::set_ship_watermark(&member, "limit_hits", 0).unwrap();
        crate::ship::settle_marks(&member, &marks, Some(2)).unwrap();
        let left: i64 = member.query_row("SELECT COUNT(*) FROM relay_out", [], |r| r.get(0)).unwrap();
        assert_eq!((left, db::ship_watermark(&member, "limit_hits").unwrap()), (0, 0), "sent again from the start");

        // a busy database stops the page where it is: nothing past it is deleted from the relay
        let mut hub = temp_db("busy");
        let k1 = machine(&hub, "a1a1a1a1a1a1a1a1", "laptop", Some("{}"));
        let mut busy = |_: &mut Connection, _: &str, _: &str, _: &Value| -> Result<usize> {
            Err(quotavore_core::rusqlite::Error::SqliteFailure(quotavore_core::rusqlite::ffi::Error::new(5), None).into())
        };
        let page = take_page(&mut hub, vec![(7, "a1a1a1a1a1a1a1a1".to_owned(), batch(&k1, "a1a1a1a1a1a1a1a1", 1, 0, 2, t))], 6, &mut busy).unwrap();
        assert!(page.stopped.is_some() && page.upto == 6 && page.got.is_empty());
    }

    /// The batch from the report: `{"from":{},"to":{},"live":[{}]}`, which used to fail the import.
    #[test]
    fn the_empty_live_row_batch_is_harmless() {
        let mut hub = temp_db("live");
        let k = machine(&hub, "c3c3c3c3c3c3c3c3", "old-box", None);
        let poison = seal_json_z(&k, &aad("ingest", "c3c3c3c3c3c3c3c3"), &json!({ "batch": 1, "from": {}, "to": {}, "live": [{}] }), now());
        let items = vec![(1, "c3c3c3c3c3c3c3c3".to_owned(), poison), (2, "c3c3c3c3c3c3c3c3".to_owned(), batch(&k, "c3c3c3c3c3c3c3c3", 2, 0, 2, now()))];
        let page = take_page(&mut hub, items, 0, &mut real).unwrap();
        assert!(page.stopped.is_none());
        assert_eq!((page.upto, count(&hub, "c3c3c3c3c3c3c3c3")), (2, 2));
        assert_eq!(page.got["c3c3c3c3c3c3c3c3"].1, vec![1, 2]);
    }

    /// The relay keeps a copy of a batch and hands it over again (or later): it brings nothing past
    /// the marks, so it's confirmed without being imported, counted or touching the machine's
    /// state. One sealed more than 8 days ago is dropped.
    #[test]
    fn a_replayed_batch_is_confirmed_not_imported() {
        let mut hub = temp_db("replay");
        let mid = "d4d4d4d4d4d4d4d4";
        let k = machine(&hub, mid, "replayed", Some("{}"));
        let b1 = batch(&k, mid, 1, 0, 2, now());
        let page = take_page(&mut hub, vec![(1, mid.to_owned(), b1.clone())], 0, &mut real).unwrap();
        assert_eq!((page.total, count(&hub, mid)), (2, 2));
        let sent = crate::hub::sent_today(mid);
        assert_eq!(sent, b1.len() as u64);
        hub.execute("UPDATE machines SET last_seen = 1, version = 'v' WHERE machine_id = ?1", [mid]).unwrap();
        hub.execute("DELETE FROM limit_hits", []).unwrap();

        let old = batch(&k, mid, 2, 2, 3, now() - 9 * 86_400);
        let page = take_page(&mut hub, vec![(5, mid.to_owned(), b1), (6, mid.to_owned(), old)], 4, &mut real).unwrap();
        assert_eq!(page.total, 0);
        assert_eq!(page.upto, 6);
        assert_eq!(page.got[mid].1, vec![1], "the copy is confirmed; the old one isn't named");
        assert_eq!(count(&hub, mid), 0, "nothing imported again");
        assert_eq!(crate::hub::sent_today(mid), sent, "nor counted");
        let (seen, ver): (i64, String) = hub.query_row("SELECT last_seen, version FROM machines WHERE machine_id = ?1", [mid], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!((seen, ver.as_str()), (1, "v"));
        assert_eq!(crate::hub::stored_marks(&hub, mid).unwrap().unwrap()["limit_hits"], json!(2));
    }

    /// A session starting or going idle sends a batch with no new rows: the main machine takes
    /// which sessions run there from it, though it has all the rows. A copy of an older batch
    /// doesn't bring back sessions that have ended.
    #[test]
    fn a_batch_with_only_sessions_shows_them() {
        let mut hub = temp_db("sessions");
        let mid = "f6f6f6f6f6f6f6f6";
        let k = machine(&hub, mid, "server", Some("{}"));
        let t = now();
        let with = |n: i64, sessions: Value| {
            let body = json!({ "batch": n, "from": {}, "to": {}, "tables": {}, "live": sessions });
            seal_json_z(&k, &aad("ingest", mid), &body, t)
        };
        let live = |hub: &Connection| -> Vec<(String, String)> {
            hub.prepare("SELECT session_id, status FROM live WHERE machine = 'server' ORDER BY session_id").unwrap()
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().map(Result::unwrap).collect()
        };
        let s = |id: &str, st: &str| json!({ "pid": id.len() as i64 * 100 + id.as_bytes()[0] as i64, "session_id": id, "status": st, "kind": "interactive" });
        let one = with(1, json!([s("a", "busy")]));
        let page = take_page(&mut hub, vec![(1, mid.to_owned(), one.clone())], 0, &mut real).unwrap();
        assert!(page.stopped.is_none());
        assert_eq!(live(&hub), vec![("a".to_owned(), "busy".to_owned())]);
        // a new session, the first idle
        let two = with(2, json!([s("a", "idle"), s("b", "busy")]));
        take_page(&mut hub, vec![(2, mid.to_owned(), two)], 1, &mut real).unwrap();
        assert_eq!(live(&hub), vec![("a".to_owned(), "idle".to_owned()), ("b".to_owned(), "busy".to_owned())]);
        // the relay hands over the first again: nothing changes
        let page = take_page(&mut hub, vec![(3, mid.to_owned(), one)], 2, &mut real).unwrap();
        assert_eq!(page.upto, 3);
        assert_eq!(live(&hub).len(), 2);
    }

    /// A machine from before 0.6 (no marks) over its daily limit: its batch isn't named as dealt
    /// with and its number isn't taken, so it comes again tomorrow.
    #[test]
    fn an_old_machine_over_its_limit_isnt_confirmed() {
        let mut hub = temp_db("limit");
        let mid = "e5e5e5e5e5e5e5e5";
        let k = machine(&hub, mid, "busy-box", None);
        crate::hub::count_sent(mid, crate::hub::DAILY_BYTES);
        let body = json!({ "batch": 4, "tables": { "limit_hits": hits(mid, 0, 1) } });
        let page = take_page(&mut hub, vec![(1, mid.to_owned(), seal_json_z(&k, &aad("ingest", mid), &body, now()))], 0, &mut real).unwrap();
        assert!(page.got.is_empty());
        assert_eq!(page.upto, 1);
        let last: i64 = hub.query_row("SELECT relay_batch FROM machines WHERE machine_id = ?1", [mid], |r| r.get(0)).unwrap();
        assert_eq!((last, count(&hub, mid)), (0, 0));
    }

    /// Ten wrong guesses cancel a code even when they all arrive in one poll; nothing pairs after.
    #[test]
    fn a_nameplate_takes_no_more_than_ten_wrong_guesses() {
        let conn = temp_db("plate");
        let t = now();
        conn.execute("INSERT INTO pairings(pairing_id, key_hex, created_at, expires_at, code, failures, nameplate) VALUES ('code-p', '', ?1, ?2, 'K7QM-4TZP', 0, 42)",
                     params![t, t + 600]).unwrap();
        let mut plate = Plate::new(&conn, "code-p", "K7QM-4TZP", 42);
        let mut stopped = 0;
        for i in 0..12 {
            let tag = format!("{i:016x}");
            let (_, msg) = code::JoinerPake::start("AAAA-AAAA");
            assert!(matches!(plate.step(&tag, &json!({ "t": "pake", "msg": hex(&msg) })), PlateStep::Answer(_)));
            let hello = seal_json(&random_bytes(), &aad("pair", "42"), &json!({ "name": "x" }), t);
            match plate.step(&tag, &json!({ "t": "hello", "sealed": b64(&hello) })) {
                PlateStep::Answer(a) => assert_eq!(a["t"], "fail"),
                PlateStep::Stop => stopped += 1,
                _ => panic!("a wrong code paired"),
            }
        }
        let fails: i64 = conn.query_row("SELECT failures FROM pairings WHERE pairing_id = 'code-p'", [], |r| r.get(0)).unwrap();
        assert_eq!((fails, stopped), (code::MAX_FAILURES, 2));
        // and a hello that opened after that still doesn't pair
        let owner = Owner { url: "http://127.0.0.1:9".into(), box_id: "0".repeat(32), read_key: "k".into() };
        assert!(pair(&conn, &owner, &json!({ "name": "late" }), "code-p", "hub").is_err());
        let machines: i64 = conn.query_row("SELECT COUNT(*) FROM machines", [], |r| r.get(0)).unwrap();
        assert_eq!(machines, 0);
    }
}
