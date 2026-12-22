//! Agent side of multi-machine: `quotavore join`, and shipping new rows to the hub.
//!
//! Store-and-forward: the agent's own SQLite database IS the buffer. Each table
//! has a rowid watermark; rows go out in sealed batches and the watermark only
//! advances after the hub's sealed ack. Laptop asleep or unreachable -> back off
//! and retry; nothing is lost and nothing double counts (imports are upserts).
//!
//! The hub sends its current addresses (public tunnel, LAN) with every ack; they're
//! kept in config as `hub.urls`. When the address in use stops answering, the others
//! are tried and the first that works becomes the address in use.
//!
//! With a relay (`hub.relay`), batches go there first, compressed and sealed: a new Claude Code
//! session within a minute, the rest every 10 minutes, less often as the box's day fills (`pace`). Each batch says where it starts and ends (`from`/`to`, per table). The hub collects
//! them when it's awake and leaves a sealed receipt saying how far it has everything from this
//! machine (`marks`); only then do the watermarks move, to exactly there. A batch the hub didn't
//! take (one before it never arrived, say, because the relay dropped it after a week) is sent
//! again from the hub's marks, never skipped. If the relay is full or can't be reached, the batch
//! goes directly instead; if neither works it stays here. If the relay asks us to wait (429), no
//! call goes to it until the time it gave (a day at most), and batches go directly meanwhile. A
//! machine paired through the relay starts with its last 3 days (`hub.since`).
//!
//! Settings travel too (`quotavore_core::sync`): each batch carries the settings this machine
//! changed, and a change alone is reason enough to send one; every reply and receipt carries the
//! main machine's, which this machine takes when they're at least as new as its own. Receipts are
//! read when the agent starts and every 6 hours, so a machine nobody uses still catches up.

use anyhow::{Context, Result};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap};
use std::time::{Duration, Instant};

use quotavore_core::rusqlite::Connection;
use quotavore_core::relay::{self, Sender, Sent};
use quotavore_core::rusqlite::OptionalExtension;
use quotavore_core::wire::{aad, key_from_hex, open_json, open_json_relayed, seal_json, seal_json_z, Pairing};
use quotavore_core::db;

const BATCH: usize = 2000;
/// A batch's JSON, before sealing, stays under this: the hub opens nothing larger.
const MAX_PLAIN: usize = quotavore_core::wire::MAX_PLAIN as usize / 2;
/// How often a machine that sends through the relay checks for receipts while it waits for some,
/// and, after the relay refused or failed, sends directly before trying it again.
const RELAY_RETRY: Duration = Duration::from_secs(1800);

/// How soon a machine sends through the relay after its last send (`relay::pace`, by how much of
/// the box's day the relay last said is used). The first change after a quiet spell longer than
/// that goes at once. `QUOTAVORE_RELAY_EVERY_S` fixes both, for tests.
fn pace(used: Option<i64>) -> (Duration, Duration) {
    match std::env::var("QUOTAVORE_RELAY_EVERY_S").ok().and_then(|v| v.parse().ok()) {
        Some(s) => (Duration::from_secs(s), Duration::from_secs(s)),
        None => relay::pace(used),
    }
}

/// [`pace`] while batches go over this machine's socket (`relay::pace_live`).
/// `QUOTAVORE_RELAY_LIVE_S` fixes both, for tests.
fn pace_live(used: Option<i64>) -> (Duration, Duration) {
    match std::env::var("QUOTAVORE_RELAY_LIVE_S").ok().and_then(|v| v.parse().ok()) {
        Some(s) => (Duration::from_secs(s), Duration::from_secs(s)),
        None => relay::pace_live(used),
    }
}

/// The Claude Code sessions running on this machine as its `live` rows have them: id -> status.
fn live_now(conn: &Connection, machine: &str) -> Result<BTreeMap<String, (String, bool)>> {
    let mut q = conn.prepare(
        "SELECT session_id, COALESCE(status, ''), COALESCE(kind, 'interactive') = 'interactive' FROM live
         WHERE machine = ?1 AND session_id IS NOT NULL")?;
    let rows = q.query_map([machine], |r| Ok((r.get::<_, String>(0)?, (r.get::<_, String>(1)?, r.get::<_, bool>(2)?))))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// What a relay round should do, given what's waiting and when the last batch went.
#[derive(Debug, PartialEq)]
enum Due {
    /// send now
    Send,
    /// something is waiting, but not yet: look again soon
    Wait,
    /// nothing to send
    Nothing,
}

/// `rows`: rows waiting; `live`/`sent`: the sessions now and as the main machine last got them
/// (`None`: not known since this agent started); `settings`: changed settings waiting; `backlog`:
/// the last batch left more behind it; `since`: how long ago the last batch went.
#[cfg(test)]
fn due(rows: usize, live: &BTreeMap<String, (String, bool)>, sent: Option<&BTreeMap<String, (String, bool)>>,
       settings: bool, backlog: bool, since: Option<Duration>, used: Option<i64>) -> Due {
    due_by(pace, rows, live, sent, settings, backlog, since, used)
}

/// [`due`], paced by `pace` ([`pace_live`] while batches go over the machine's socket).
#[allow(clippy::too_many_arguments)]
fn due_by(pace: fn(Option<i64>) -> (Duration, Duration), rows: usize, live: &BTreeMap<String, (String, bool)>,
          sent: Option<&BTreeMap<String, (String, bool)>>, settings: bool, backlog: bool, since: Option<Duration>,
          used: Option<i64>) -> Due {
    let changed = sent != Some(live);
    if rows == 0 && !changed && !settings {
        return Due::Nothing;
    }
    // a session started that the main machine hasn't seen (a `claude -p` run doesn't count)
    let new = live.iter().any(|(id, (_, interactive))| *interactive && !sent.is_some_and(|s| s.contains_key(id)));
    let (quick, steady) = pace(used);
    let after = |gap: Duration| since.is_none_or(|s| s >= gap);
    if backlog || after(steady) || ((new || settings) && after(quick)) { Due::Send } else { Due::Wait }
}
/// How often a machine that sends through the relay sends when nothing is new (or only readings
/// that repeat): the main machine hears it's there, and the answer brings the receipts, for the
/// main machine's settings and an update asked for there. One call an hour, or as seldom as the
/// box's day asks (`relay::pace`). `QUOTAVORE_RELAY_CHECK_S` changes it, for tests.
fn settings_every() -> Duration {
    Duration::from_secs(std::env::var("QUOTAVORE_RELAY_CHECK_S").ok().and_then(|v| v.parse().ok()).unwrap_or(3600))
}
/// The batch counter lives with the watermarks.
const COUNTER: &str = "#relay-batch";

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

fn post(url: &str, header: (&str, &str), body: &[u8]) -> Result<Vec<u8>> {
    post_t(url, header, body, Duration::from_secs(20))
}

fn post_t(url: &str, header: (&str, &str), body: &[u8], timeout: Duration) -> Result<Vec<u8>> {
    let (status, bytes) = quotavore_core::net::request_url("POST", url, &[header], body, timeout)?;
    if status != 200 {
        anyhow::bail!("hub answered {status}: {}", String::from_utf8_lossy(&bytes));
    }
    Ok(bytes)
}

pub struct Hub {
    pub url: String,
    /// other addresses the hub advertised
    pub urls: Vec<String>,
    pub machine_id: String,
    pub key: [u8; 32],
}

impl Hub {
    pub fn from_config(cfg: &Value) -> Option<Self> {
        let h = cfg.get("hub")?;
        Some(Self {
            url: h.get("url")?.as_str()?.trim_end_matches('/').to_owned(),
            urls: quotavore_core::wire::clean_urls(h.get("urls")),
            machine_id: h.get("machine_id")?.as_str()?.to_owned(),
            key: key_from_hex(h.get("key")?.as_str()?)?,
        })
    }
}

/// How a relay round sends.
#[derive(Clone, Copy, PartialEq, Debug)]
enum How {
    /// stored in the box, for the main machine to collect
    Stored,
    /// stored, while the main machine has been away a while: only what's new, and no sooner than
    /// [`HOLD`] after the last
    Held,
    /// over this machine's socket, passed straight to the main machine
    Live,
}

/// What the box says of the main machine, on this machine's socket.
#[derive(Clone, Copy, PartialEq, Debug)]
enum HubIs {
    /// its socket takes batches: send over ours
    Live,
    /// an older app, which collects stored batches: store them
    Old,
    /// asleep or offline: keep them here
    Away,
}

/// While the main machine is away, batches wait here; after this long, one is stored in the box
/// (all that's new, and at most one per this long), so what this machine did still reaches the
/// main machine if the two are never on at the same time.
const HOLD: Duration = Duration::from_secs(3 * 3600);
/// A batch sent over the socket with no receipt this long after was lost (the main machine went
/// to sleep with it, or the connection dropped): it goes again.
const RECEIPT_WAIT: Duration = Duration::from_secs(90);
/// While the main machine is away, a machine with something new tries its socket again this often:
/// a main machine that woke from sleep on the same connection isn't announced again. The box passes
/// the batch on, or says it's still away.
const PROBE: Duration = Duration::from_secs(300);
/// A relay without machine sockets (older than 0.10.15): asked again after this long.
const LIVE_RETRY: Duration = Duration::from_secs(6 * 3600);
/// Receipts are at most 16 KiB, in base64.
const LIVE_MAX: usize = 64 * 1024;
const LIVE_PING: Duration = Duration::from_secs(50);

/// This machine's own WebSocket to the box. While the main machine's is there too, batches go
/// over it and the box passes them on without storing them (a tenth of a call per batch and its
/// receipt, instead of about two and five rows); while the main machine is away, nothing is sent.
struct Live {
    ws: Option<crate::relay::Socket>,
    next_dial: Instant,
    wait: Duration,
    hub: Option<HubIs>,
    away_since: Option<Instant>,
    /// when the box last said the main machine is away
    away_said: Option<Instant>,
    /// the batch sent over the socket, waiting for its receipt: (number, when, the settings
    /// version it carried if they were due, whether it carried an update report)
    awaiting: Option<(i64, Instant, Option<i64>, bool)>,
    last_ping: Instant,
    /// the socket can't be had: the relay is older, or opening it failed (batches are stored
    /// meanwhile); not while one that dropped is being reopened
    failing: bool,
}

impl Live {
    fn new() -> Self {
        Self { ws: None, next_dial: Instant::now(), wait: Duration::from_secs(5), hub: None, away_since: None, away_said: None, awaiting: None, last_ping: Instant::now(), failing: false }
    }

    /// How the next batch goes: `None` while it waits here.
    fn how(&self) -> Option<How> {
        if self.ws.is_none() && !self.failing {
            return None; // reopening it
        }
        route(self.ws.is_some(), self.hub, self.away_since.map(|t| t.elapsed()), self.away_said.map(|t| t.elapsed()))
    }

    fn drop_socket(&mut self, after: Duration) {
        self.ws = None;
        self.hub = None;
        self.next_dial = Instant::now() + after;
    }
}

/// How the next batch goes, by whether this machine's socket is open, what the box last said of
/// the main machine, how long it has been away and since the box last said so: `None` while
/// batches wait here.
fn route(connected: bool, hub: Option<HubIs>, away_for: Option<Duration>, said: Option<Duration>) -> Option<How> {
    match (connected, hub) {
        (true, Some(HubIs::Live)) => Some(How::Live),
        // just connected: the box's first word comes at once
        (true, None) => None,
        (true, Some(HubIs::Away)) if said.is_none_or(|t| t >= PROBE) => Some(How::Live),
        (true, Some(HubIs::Away)) if away_for.is_some_and(|t| t >= HOLD) => Some(How::Held),
        (true, Some(HubIs::Away)) => None,
        // an older main machine, or no socket (an older relay, or it can't connect): as before
        _ => Some(How::Stored),
    }
}

pub struct Shipper {
    hub: Hub,
    next_try: Instant,
    backoff: u64,
    last_live: Option<Instant>,
    last_error: Option<String>,
    relay: Option<Sender>,
    /// when the last batch went through the relay, and whether it left more behind it
    relay_sent: Option<Instant>,
    /// when a batch was last stored in the box: while the main machine is away, the next one
    /// waits HOLD from it (trying the socket in between doesn't count)
    stored_at: Option<Instant>,
    relay_backlog: bool,
    /// how much of the box's day is used, as the relay last said
    relay_used: Option<i64>,
    /// the sessions as the last batch through the relay carried them
    relay_live: Option<BTreeMap<String, (String, bool)>>,
    since: Option<i64>,
    next_relay: Instant,
    relay_error: Option<String>,
    /// batches go directly until then: the relay refused or asked us to wait
    direct_until: Option<Instant>,
    /// when something last reached the main machine (or the relay for it)
    sent_at: Option<i64>,
    /// when a batch goes through the relay with nothing new (`settings_every`)
    next_settings: Instant,
    live: Live,
}

enum Relayed {
    /// sent this many rows; more are waiting; it carried changed settings
    Sent(usize, bool, bool),
    /// nothing new
    Idle,
    /// the relay is full or refused: send directly meanwhile
    Refused(String),
}

impl Shipper {
    pub fn new(hub: Hub) -> Self {
        let cfg = crate::config();
        let since = cfg.get("hub").and_then(|h| h.get("since")).and_then(Value::as_i64);
        Self { hub, next_try: Instant::now(), backoff: 0, last_live: None, last_error: None,
               relay: Sender::from_config(&cfg), relay_sent: None, stored_at: None, relay_backlog: false, relay_used: None, relay_live: None,
               since, next_relay: Instant::now(),
               relay_error: None, direct_until: None,
               sent_at: quotavore_core::connect::read_send_status().get("sent_at").and_then(Value::as_i64),
               next_settings: Instant::now(), live: Live::new() }
    }

    /// What the app shows: how this machine sends, when it last did, and what's wrong if anything.
    fn report(&mut self, via: &str, sent: bool, error: Option<&str>) {
        if sent {
            self.sent_at = Some(now());
        }
        quotavore_core::connect::write_status(&quotavore_core::connect::send_status_path(),
            &json!({ "via": via, "sent_at": self.sent_at, "error": error, "at": now() }));
    }

    /// Ship whatever is new. Cheap when idle: a few indexed `rowid >` lookups.
    pub fn tick(&mut self, conn: &Connection, machine: &str) {
        // after the relay refused, was full or asked us to wait, batches go directly until it's
        // tried again
        let direct = self.direct_until.is_some_and(|t| Instant::now() < t);
        if self.relay.is_some() && !(direct && Instant::now() < self.next_relay) {
            self.pump(conn);
            if Instant::now() < self.next_relay {
                return;
            }
            let how = match self.live.how() {
                Some(How::Held) if !held_due(self.stored_at.map(|t| t.elapsed())) => None,
                h => h,
            };
            let Some(how) = how else {
                self.next_relay = Instant::now() + Duration::from_secs(5);
                return;
            };
            match self.ship_relay(conn, machine, how) {
                Ok(Relayed::Sent(n, more, settings)) => {
                    self.direct_until = None;
                    if self.relay_error.take().is_some() {
                        eprintln!("quotavore agent: the relay takes batches again");
                    }
                    if n > 0 {
                        eprintln!("quotavore agent: sent {n} rows through the relay");
                    } else if settings {
                        eprintln!("quotavore agent: sent changed settings through the relay");
                    }
                    // (over the socket, it counts as sent when its receipt comes)
                    if how != How::Live {
                        self.report("relay", true, None);
                    }
                    // what's new is looked for every few seconds; `due` says when it goes
                    self.next_relay = Instant::now() + Duration::from_secs(if more { 1 } else { 5 });
                    return;
                }
                Ok(Relayed::Idle) => {
                    if self.sent_at.is_none() {
                        self.report("relay", false, None);
                    }
                    // checking for something new is free; sending isn't
                    self.next_relay = Instant::now() + Duration::from_secs(5);
                    return;
                }
                Ok(Relayed::Refused(why)) => self.relay_down(why, None),
                Err(e) => match relay::waiting(&e) {
                    Some(b) => {
                        let wait = Duration::from_millis(b.until_ms.saturating_sub(chrono::Utc::now().timestamp_millis()).max(0) as u64);
                        self.relay_down(b.to_string(), Some(wait));
                    }
                    None => self.relay_down(format!("{e:#}"), None),
                },
            }
        }
        if self.hub.url.is_empty() && self.hub.urls.is_empty() {
            return; // paired through the relay, and the hub has no address to reach it directly
        }
        if Instant::now() < self.next_try {
            return;
        }
        match self.ship_once(conn, machine) {
            Ok((n, full)) => {
                if self.last_error.take().is_some() {
                    eprintln!("quotavore agent: hub reachable again");
                    self.report("direct", false, None);
                }
                if n > 0 {
                    self.report("direct", true, None);
                    eprintln!("quotavore agent: shipped {n} rows to {}", self.hub.url);
                }
                self.backoff = 0;
                self.next_try = Instant::now() + if full { Duration::ZERO } else { Duration::from_secs(2) };
            }
            Err(e) => {
                if self.switch_address() {
                    self.next_try = Instant::now();
                    return;
                }
                let msg = format!("{e:#}");
                self.backoff = (self.backoff * 2).clamp(5, 300);
                if self.last_error.as_deref() != Some(&msg) {
                    eprintln!("quotavore agent: hub unreachable ({msg}); keeping data locally, retrying every <= {}s", self.backoff);
                    self.report("direct", false, Some(&msg));
                }
                self.last_error = Some(msg);
                self.next_try = Instant::now() + Duration::from_secs(self.backoff);
            }
        }
    }

    /// The relay didn't take a batch: say so once, and try it again in 30 minutes, or when it
    /// said (`wait`, a day at most). Meanwhile batches go directly.
    fn relay_down(&mut self, why: String, wait: Option<Duration>) {
        if self.relay_error.as_deref() != Some(&why) {
            eprintln!("quotavore agent: relay: {why}; sending directly when the hub can be reached");
            self.report("relay", false, Some(&why));
            self.relay_error = Some(why);
        }
        self.next_relay = Instant::now() + wait.map_or(RELAY_RETRY, |w| w.min(Duration::from_millis(relay::MAX_WAIT_MS as u64)));
        self.direct_until = Some(self.next_relay);
    }

    /// This machine's socket: (re)connect when due, take what the box said, ping now and then,
    /// and give up on a batch whose receipt didn't come.
    fn pump(&mut self, conn: &Connection) {
        let Some(sender) = self.relay.as_ref() else { return };
        if self.live.ws.is_none() && Instant::now() >= self.live.next_dial {
            let (url, headers) = sender.live();
            match crate::relay::Socket::open(&sender.url, &url, &headers, LIVE_MAX, Duration::from_millis(5)) {
                Ok(s) => {
                    self.live.ws = Some(s);
                    self.live.failing = false;
                    self.live.wait = Duration::from_secs(5);
                    self.live.last_ping = Instant::now();
                }
                // a relay from before machine sockets (or the box is gone, which sending finds out)
                Err(e) if relay::gone(&e) => (self.live.next_dial, self.live.failing) = (Instant::now() + LIVE_RETRY, true),
                Err(e) => {
                    self.live.failing = true;
                    let until = relay::waiting(&e).map(|b| Duration::from_millis(b.until_ms.saturating_sub(chrono::Utc::now().timestamp_millis()).max(0) as u64));
                    self.live.next_dial = Instant::now() + until.unwrap_or(self.live.wait);
                    self.live.wait = (self.live.wait * 2).min(Duration::from_secs(900));
                }
            }
        }
        let mut said = Vec::new();
        if let Some(s) = self.live.ws.as_mut() {
            let mut dead = false;
            loop {
                match s.next() {
                    Ok(Some(v)) => said.push(v),
                    Ok(None) => break,
                    Err(_) => {
                        dead = true;
                        break;
                    }
                }
            }
            if !dead && self.live.last_ping.elapsed() >= LIVE_PING {
                self.live.last_ping = Instant::now();
                dead = s.ping().is_err();
            }
            if dead {
                self.live.drop_socket(Duration::from_secs(5));
            }
        }
        for v in said {
            if let Err(e) = self.heard(conn, &v) {
                eprintln!("quotavore agent: relay: {e:#}");
            }
        }
        if self.live.awaiting.is_some_and(|(_, at, ..)| at.elapsed() >= RECEIPT_WAIT) {
            let _ = self.lost(conn);
            // most likely the connection is gone without saying so
            self.live.drop_socket(Duration::from_secs(5));
        }
    }

    /// What the box said on this machine's socket.
    fn heard(&mut self, conn: &Connection, v: &Value) -> Result<()> {
        if let Some(u) = v.get("u").and_then(Value::as_i64) {
            self.relay_used = Some(u.clamp(0, 100));
        }
        match v.get("t").and_then(Value::as_str) {
            Some("hub") => {
                let is = match v.get("s").and_then(Value::as_str) {
                    Some("live") => HubIs::Live,
                    Some("away") => HubIs::Away,
                    _ => HubIs::Old,
                };
                if is == HubIs::Away {
                    // a batch on its way came back: it wasn't passed on
                    self.lost(conn)?;
                    self.live.away_said = Some(Instant::now());
                    if self.live.away_since.is_none() {
                        eprintln!("quotavore agent: the main machine is away; keeping batches here until it's back");
                        self.live.away_since = Some(Instant::now());
                    }
                } else {
                    if self.live.away_since.take().is_some() {
                        eprintln!("quotavore agent: the main machine is back");
                    }
                    // what waited goes now
                    self.next_relay = Instant::now();
                }
                self.live.hub = Some(is);
            }
            Some("receipt") => {
                let data = v.get("data").and_then(Value::as_str).and_then(relay::unb64).context("a receipt without data")?;
                // a batch sent to try whether the main machine is back: it is
                if self.live.hub == Some(HubIs::Away) && self.live.awaiting.is_some() {
                    eprintln!("quotavore agent: the main machine is back");
                    (self.live.hub, self.live.away_since) = (Some(HubIs::Live), None);
                }
                if let Some((_, _, version, report)) = self.live.awaiting.take() {
                    if let Some(version) = version {
                        quotavore_core::sync::sent(version);
                    }
                    if report {
                        quotavore_core::update::REPORT.store(false, std::sync::atomic::Ordering::SeqCst);
                    }
                    self.report("relay", true, None);
                    self.last_live = Some(Instant::now());
                }
                self.settle(conn, vec![(0, data)])?;
                // more may be waiting behind it
                self.next_relay = Instant::now();
            }
            Some("busy") => {
                self.lost(conn)?;
                let until = v.get("until").and_then(Value::as_i64).unwrap_or(0);
                let wait = Duration::from_millis(until.saturating_sub(chrono::Utc::now().timestamp_millis()).max(0) as u64);
                self.relay_down("the relay is busy".into(), Some(wait));
            }
            _ => {}
        }
        Ok(())
    }

    /// The batch sent over the socket won't get a receipt: the next one starts where it did (the
    /// main machine takes rows it already has without counting them twice).
    fn lost(&mut self, conn: &Connection) -> Result<()> {
        if let Some((batch, ..)) = self.live.awaiting.take() {
            conn.execute("DELETE FROM relay_out WHERE batch = ?1", [batch])?;
            self.relay_sent = None;
        }
        Ok(())
    }

    /// One relay round: settle receipts, then send the next batch if there's something new.
    fn ship_relay(&mut self, conn: &Connection, machine: &str, how: How) -> Result<Relayed> {
        if how == How::Live && self.live.awaiting.is_some() {
            return Ok(Relayed::Idle);
        }
        let pace = if how == How::Live { pace_live } else { self::pace };
        // the relay drops what waited a week: start again from what the hub confirmed (later
        // batches still waiting would follow on from the dropped one, so they go again too)
        let stale: bool = conn.query_row("SELECT EXISTS(SELECT 1 FROM relay_out WHERE sent_at < ?1)", [now() - relay::EXPIRY_S], |r| r.get(0))?;
        if stale {
            eprintln!("quotavore agent: batches waited in the relay for a week; sending them again");
            conn.execute("DELETE FROM relay_out", [])?;
        }
        let pending: Option<String> = conn.query_row("SELECT marks FROM relay_out ORDER BY batch DESC LIMIT 1", [], |r| r.get(0)).optional()?;
        let sent: Map<String, Value> = pending.as_deref().and_then(|m| serde_json::from_str(m).ok()).unwrap_or_default();
        let mut from: Vec<(&str, i64)> = Vec::new();
        for t in db::SHIP_TABLES {
            let confirmed = db::ship_watermark(conn, t)?;
            from.push((t, confirmed.max(sent.get(*t).and_then(Value::as_i64).unwrap_or(0))));
        }
        let (settings, version, due) = settings();
        // why an update asked for didn't install: news like a changed setting
        let report = quotavore_core::update::REPORT.load(std::sync::atomic::Ordering::SeqCst);
        let live = live_now(conn, machine)?;
        let since = self.relay_sent.map(|t| t.elapsed());
        // nothing may go yet, whatever is waiting: no need to read it (this runs every few seconds)
        // (held: whatever is new goes, the wait was HOLD)
        if how != How::Held && due_by(pace, 1, &live, self.relay_live.as_ref(), due || report, self.relay_backlog, since, self.relay_used) == Due::Wait {
            return Ok(Relayed::Idle);
        }
        let mut limit = BATCH;
        let (sealed, marks, total) = loop {
            let (body, marks, total) = self.export(conn, machine, &from, limit)?;
            // readings that only repeat the one before them aren't news
            let news = total.saturating_sub(repeats(conn, &body, &from)?);
            match due_by(pace, news, &live, self.relay_live.as_ref(), due || report, self.relay_backlog, since, self.relay_used) {
                Due::Send => {}
                Due::Wait if how == How::Held => {}
                Due::Wait => return Ok(Relayed::Idle),
                // over the socket or held, nothing new is nothing to send: the main machine
                // sees this one's socket, and receipts come over it
                Due::Nothing if how != How::Stored => return Ok(Relayed::Idle),
                // nothing new: once an hour (less often as the box's day fills) a batch goes
                // anyway, with whatever repeats waited. The main machine hears this one is
                // there, and the answer brings its receipts (settings, an update asked for):
                // one call, where reading the receipts alone was one too
                Due::Nothing if Instant::now() < self.next_settings => return Ok(Relayed::Idle),
                Due::Nothing => {}
            }
            let batch = db::ship_watermark(conn, COUNTER)? + 1;
            let mut body = body;
            body["batch"] = json!(batch);
            if !settings.is_empty() {
                body["settings"] = Value::Object(settings.clone());
            }
            body["about"] = quotavore_core::update::about();
            let plain = serde_json::to_vec(&body)?.len();
            let sealed = seal_json_z(&self.hub.key, &aad("ingest", &self.hub.machine_id), &body, now());
            if (sealed.len() <= relay::MAX_ITEM - 1024 && plain <= MAX_PLAIN) || limit <= 25 {
                break (sealed, marks, total);
            }
            limit /= 2;
        };
        anyhow::ensure!(sealed.len() <= relay::MAX_ITEM, "a batch is too large for the relay even with 25 rows");
        // counted before it leaves: a batch number is never reused, even after a crash
        let batch = db::ship_watermark(conn, COUNTER)? + 1;
        db::set_ship_watermark(conn, COUNTER, batch)?;
        if how == How::Live {
            let sent = self.live.ws.as_mut().context("no socket")?.send(&json!({ "t": "batch", "data": relay::b64(&sealed) }));
            if let Err(e) = sent {
                self.live.drop_socket(Duration::from_secs(5));
                return Err(e);
            }
            // done with when its receipt comes (`heard`)
            self.live.awaiting = Some((batch, Instant::now(), due.then_some(version), report));
            self.relay_sent = Some(Instant::now());
            self.relay_backlog = total >= limit;
            self.relay_live = Some(live);
            conn.execute("INSERT OR REPLACE INTO relay_out(batch, marks, sent_at) VALUES (?1, ?2, ?3)",
                         quotavore_core::rusqlite::params![batch, Value::Object(marks).to_string(), now()])?;
            return Ok(Relayed::Sent(total, total >= limit, due));
        }
        let receipts = match self.relay.as_ref().unwrap().send(&sealed)? {
            Sent::Full => return Ok(Relayed::Refused("the relay is full until the main machine collects".into())),
            Sent::Stored(r, used) => {
                self.relay_used = used.or(self.relay_used);
                r
            }
        };
        self.relay_sent = Some(Instant::now());
        self.stored_at = self.relay_sent;
        self.next_settings = Instant::now() + settings_every().max(self::pace(self.relay_used).1);
        self.relay_backlog = total >= limit;
        self.relay_live = Some(live);
        conn.execute("INSERT OR REPLACE INTO relay_out(batch, marks, sent_at) VALUES (?1, ?2, ?3)",
                     quotavore_core::rusqlite::params![batch, Value::Object(marks).to_string(), now()])?;
        if due {
            quotavore_core::sync::sent(version);
        }
        if report {
            quotavore_core::update::REPORT.store(false, std::sync::atomic::Ordering::SeqCst);
        }
        self.last_live = Some(Instant::now());
        self.settle(conn, receipts)?;
        Ok(Relayed::Sent(total, total >= limit, due))
    }

    /// Rows after `from`, at most `limit`: (body, the watermarks it reaches, rows). The body says
    /// where it starts and ends (`from`, `to`), so the hub can tell if anything before it is missing.
    fn export(&self, conn: &Connection, machine: &str, from: &[(&str, i64)], limit: usize) -> Result<(Value, Map<String, Value>, usize)> {
        export(conn, machine, from, limit, self.since)
    }

    /// The hub's receipts. From a 0.6 hub a receipt says how far it has everything (`marks`): the
    /// watermarks move to exactly there. A receipt is kept in the relay until the next replaces
    /// it, so the same one is read again and again: that changes nothing.
    fn settle(&mut self, conn: &Connection, receipts: Vec<(i64, Vec<u8>)>) -> Result<()> {
        for (_, data) in receipts {
            let Some((_, body)) = open_json_relayed(&self.hub.key, &aad("ingest-ok", &self.hub.machine_id), &data) else {
                eprintln!("quotavore agent: a receipt failed authentication; ignored");
                continue;
            };
            quotavore_core::sync::take(body.get("settings"), true, "the main machine");
            quotavore_core::update::learn(body.get("latest"));
            quotavore_core::update::take_ask(body.get("update"));
            let top = body.get("batches").and_then(Value::as_array).and_then(|b| b.iter().filter_map(Value::as_i64).max());
            if let Some(hub) = body.get("marks").and_then(Value::as_object) {
                settle_marks(conn, hub, top)?;
                self.remember_urls(&body);
                continue;
            }
            // a hub from before 0.6: jump to where its newest confirmed batch left off
            let Some(top) = top else { continue };
            let marks: Option<String> = conn.query_row("SELECT marks FROM relay_out WHERE batch <= ?1 ORDER BY batch DESC LIMIT 1", [top], |r| r.get(0)).optional()?;
            if let Some(m) = marks.and_then(|m| serde_json::from_str::<Map<String, Value>>(&m).ok()) {
                for (t, v) in m {
                    let v = v.as_i64().unwrap_or(0);
                    if db::SHIP_TABLES.contains(&t.as_str()) && v > db::ship_watermark(conn, &t)? {
                        db::set_ship_watermark(conn, &t, v)?;
                    }
                }
            }
            conn.execute("DELETE FROM relay_out WHERE batch <= ?1", [top])?;
            self.remember_urls(&body);
        }
        Ok(())
    }

    /// The address in use failed: is the hub answering at another one it advertised? Only an
    /// address that proves it holds this machine's key counts: anything on a strange network can
    /// answer the unauthenticated health check at a familiar private address.
    fn switch_address(&mut self) -> bool {
        let cur = self.hub.url.clone();
        let Some(alt) = self.hub.urls.iter().find(|u| u.trim_end_matches('/') != cur && self.proves_hub(u)).cloned() else { return false };
        eprintln!("quotavore agent: hub not answering at {cur}; switching to {alt}");
        self.hub.url = alt.trim_end_matches('/').to_owned();
        let mut cfg = crate::config();
        cfg["hub"]["url"] = Value::String(self.hub.url.clone());
        let _ = crate::save_config(&cfg);
        true
    }

    /// An authenticated ping: the answer is sealed with this machine's key, so only the hub can give it.
    fn proves_hub(&self, url: &str) -> bool {
        let id = self.hub.machine_id.clone();
        let t = now();
        let nonce = quotavore_core::wire::hex(&quotavore_core::wire::random_bytes::<16>());
        let body = seal_json(&self.hub.key, &aad("ping", &id), &json!({ "nonce": nonce }), t);
        match quotavore_core::net::request_url("POST", &format!("{}/v1/ping", url.trim_end_matches('/')), &[("X-Quotavore-Machine", &id)], &body, Duration::from_secs(6)) {
            // a 0.5 hub doesn't echo the nonce; a newer one must echo this one
            Ok((200, resp)) => open_json(&self.hub.key, &aad("pong", &id), &resp, t)
                .is_some_and(|p| p.get("nonce").is_none_or(|n| n.as_str() == Some(nonce.as_str()))),
            _ => false,
        }
    }

    /// Follow what the hub says about itself: its addresses, and whether it has a relay.
    fn remember_urls(&mut self, ack: &Value) {
        if ack.get("urls").and_then(Value::as_array).is_none() {
            return;
        }
        let urls = quotavore_core::wire::clean_urls(ack.get("urls"));
        if urls != self.hub.urls {
            self.hub.urls = urls.clone();
            let mut cfg = crate::config();
            cfg["hub"]["urls"] = json!(urls);
            let _ = crate::save_config(&cfg);
        }
        let theirs = relay::from_value(ack.get("relay"));
        let ours = self.relay.as_ref().map(|r| (r.url.clone(), r.box_id.clone()));
        if theirs != ours {
            let mut cfg = crate::config();
            match &theirs {
                Some((url, bx)) => {
                    cfg["hub"]["relay"] = json!({ "url": url, "box": bx });
                    eprintln!("quotavore agent: the hub has a relay; sending through {url} from now on");
                }
                None => {
                    cfg["hub"].as_object_mut().map(|h| h.remove("relay"));
                    eprintln!("quotavore agent: the hub no longer uses a relay; sending directly");
                }
            }
            let _ = crate::save_config(&cfg);
            self.relay = Sender::from_config(&cfg);
            self.next_relay = Instant::now();
        }
    }

    fn ship_once(&mut self, conn: &Connection, machine: &str) -> Result<(usize, bool)> {
        anyhow::ensure!(!self.hub.url.is_empty(), "no direct address for the hub");
        let from: Vec<(&str, i64)> = db::SHIP_TABLES.iter().map(|t| Ok((*t, db::ship_watermark(conn, t)?))).collect::<Result<_>>()?;
        let live_due = self.last_live.is_none_or(|t| t.elapsed() >= Duration::from_secs(30));
        let id = self.hub.machine_id.clone();
        // a fresh nonce the hub echoes in its sealed reply: an earlier reply replayed by someone
        // in the path can't confirm this batch
        let nonce = quotavore_core::wire::hex(&quotavore_core::wire::random_bytes::<16>());
        let (settings, version, due) = settings();
        let report = quotavore_core::update::REPORT.load(std::sync::atomic::Ordering::SeqCst);
        let mut limit = BATCH;
        let (sealed, marks, total) = loop {
            let (mut body, marks, total) = self.export(conn, machine, &from, limit)?;
            if total == 0 && !live_due && !due && !report {
                return Ok((0, false));
            }
            body["nonce"] = json!(nonce);
            if !settings.is_empty() {
                body["settings"] = Value::Object(settings.clone());
            }
            body["about"] = quotavore_core::update::about();
            let sealed = seal_json(&self.hub.key, &aad("ingest", &id), &body, now());
            // the hub takes up to 16 MiB; half of it leaves room
            if sealed.len() <= MAX_PLAIN || limit <= 25 {
                break (sealed, marks, total);
            }
            limit /= 2;
        };
        let resp = post(&format!("{}/v1/ingest", self.hub.url), ("X-Quotavore-Machine", &id), &sealed)?;
        let ack = open_json(&self.hub.key, &aad("ingest-ok", &id), &resp, now())
            .context("hub reply failed authentication (is this the hub you paired with?)")?;
        anyhow::ensure!(ack.get("ok").and_then(Value::as_bool) == Some(true), "hub did not acknowledge");
        // a relay receipt (sealed the same way) isn't an answer to this batch
        anyhow::ensure!(ack.get("batches").is_none(), "the hub's reply was for another batch; sending again");
        // 0.4 hubs don't echo it; every newer one does (and 0.6 hubs, which send marks, always),
        // so a reply without it is either old or not ours
        match ack.get("nonce") {
            Some(n) => anyhow::ensure!(n.as_str() == Some(nonce.as_str()), "the hub's reply was for another batch; sending again"),
            None => anyhow::ensure!(ack.get("marks").is_none(), "the hub's reply was for another batch; sending again"),
        }
        if due {
            quotavore_core::sync::sent(version);
        }
        if report {
            quotavore_core::update::REPORT.store(false, std::sync::atomic::Ordering::SeqCst);
        }
        quotavore_core::sync::take(ack.get("settings"), true, "the main machine");
        quotavore_core::update::learn(ack.get("latest"));
        quotavore_core::update::take_ask(ack.get("update"));
        self.remember_urls(&ack);
        for (t, m) in &marks {
            if let Some(m) = m.as_i64() {
                db::set_ship_watermark(conn, t, m)?;
            }
        }
        self.last_live = Some(Instant::now());
        Ok((total, total >= BATCH))
    }
}

/// The settings this machine changed (to send with the next batch), its newest change, and
/// whether the main machine is yet to hear of it.
fn settings() -> (Map<String, Value>, i64, bool) {
    let cfg = quotavore_core::sync::refresh();
    let mine = quotavore_core::sync::mine(&cfg).as_object().cloned().unwrap_or_default();
    (mine, quotavore_core::sync::version(&cfg), quotavore_core::sync::pending(&cfg))
}

/// Rows after `from`, at most `limit`: (body, the watermarks it reaches, rows). The body says
/// where it starts and ends (`from`, `to`), so the hub can tell if anything before it is missing.
fn export(conn: &Connection, machine: &str, from: &[(&str, i64)], limit: usize, since: Option<i64>) -> Result<(Value, Map<String, Value>, usize)> {
    let (mut tables, mut marks, mut total) = (Map::new(), Map::new(), 0);
    let starts: Map<String, Value> = from.iter().map(|(t, v)| ((*t).to_owned(), json!(v))).collect();
    for (t, after) in from {
        marks.insert((*t).to_owned(), json!(after));
        if total >= limit {
            continue;
        }
        let filter = since.map(|s| since_filter(conn, t, s)).transpose()?.unwrap_or_default();
        let (rows, max) = db::export_rows(conn, t, *after, limit - total, &filter)?;
        if !rows.is_empty() {
            total += rows.len();
            tables.insert((*t).to_owned(), Value::Array(rows.into_iter().map(Value::Object).collect()));
            marks.insert((*t).to_owned(), json!(max));
        }
    }
    let quoted = machine.replace('\'', "''");
    let (live, _) = db::export_rows(conn, "live", 0, 500, &format!("AND machine = '{quoted}'"))?;
    Ok((json!({ "tables": tables, "live": live, "version": env!("CARGO_PKG_VERSION"), "from": starts, "to": marks.clone() }), marks, total))
}

/// What a meter reading says, without when: two readings alike in these are the same news.
const METER_SAYS: [&str; 13] = ["model", "effort", "five_pct", "five_reset", "week_pct", "week_reset", "spend_used",
    "spend_limit", "session_cost", "ctx_pct", "cache_warm", "cache_misses", "cc_version"];

/// The meter readings in a batch that only repeat the reading before them in their session: the
/// status line of a session left open writes one a minute, all alike. They go with the next batch
/// due for something else (or the hourly one), not on their own. The reading before a batch's
/// first is looked for among the 2,000 before it.
fn repeats(conn: &Connection, body: &Value, from: &[(&str, i64)]) -> Result<usize> {
    let Some(rows) = body.pointer("/tables/meter").and_then(Value::as_array) else { return Ok(0) };
    let after = from.iter().find(|(t, _)| *t == "meter").map_or(0, |(_, v)| *v);
    let says = |r: &Map<String, Value>| METER_SAYS.iter().map(|c| r.get(*c).cloned().unwrap_or(Value::Null)).collect::<Vec<_>>();
    let mut last: HashMap<Option<String>, Vec<Value>> = HashMap::new();
    let mut n = 0;
    for r in rows.iter().filter_map(Value::as_object) {
        let sid = r.get("session_id").and_then(Value::as_str).map(str::to_owned);
        let now = says(r);
        let before = match last.get(&sid) {
            Some(b) => Some(b.clone()),
            None => {
                let which = sid.as_deref().map_or("IS NULL".to_owned(), |s| format!("= '{}'", s.replace('\'', "''")));
                let (earlier, _) = db::export_rows(conn, "meter", (after - 2000).max(0), 2000, &format!("AND rowid <= {after} AND session_id {which}"))?;
                earlier.last().map(says)
            }
        };
        if before.as_ref() == Some(&now) {
            n += 1;
        }
        last.insert(sid, now);
    }
    Ok(n)
}

/// A 0.6 hub's receipt: it has everything from this machine up to `hub` (per table), and it dealt
/// with every batch numbered up to `top`. A batch it dealt with that those marks don't cover was
/// refused (something before it never arrived): everything waiting is sent again from the hub's
/// marks. Otherwise the watermarks move up to the marks and the confirmed batches are forgotten.
pub(crate) fn settle_marks(conn: &Connection, hub: &Map<String, Value>, top: Option<i64>) -> Result<()> {
    let mark = |m: &Map<String, Value>, t: &str| m.get(t).and_then(Value::as_i64).unwrap_or(0);
    let dealt: Vec<String> = match top {
        Some(top) => conn.prepare("SELECT marks FROM relay_out WHERE batch <= ?1")?
            .query_map([top], |r| r.get(0))?.collect::<Result<_, _>>()?,
        None => Vec::new(),
    };
    let covered = |raw: &str| {
        serde_json::from_str::<Map<String, Value>>(raw).is_ok_and(|m| m.iter().all(|(t, v)| v.as_i64().unwrap_or(0) <= mark(hub, t)))
    };
    if dealt.iter().any(|m| !covered(m)) {
        eprintln!("quotavore agent: the main machine is missing a batch; sending again from where it has everything");
        conn.execute("DELETE FROM relay_out", [])?;
        for t in db::SHIP_TABLES {
            // a table the hub has no mark for, it has nothing of: from the start
            db::set_ship_watermark(conn, t, mark(hub, t))?;
        }
        return Ok(());
    }
    for t in db::SHIP_TABLES {
        if mark(hub, t) > db::ship_watermark(conn, t)? {
            db::set_ship_watermark(conn, t, mark(hub, t))?;
        }
    }
    if let Some(top) = top {
        conn.execute("DELETE FROM relay_out WHERE batch <= ?1", [top])?;
    }
    // the hub has everything up to its marks: a batch they cover is done with, whether or not
    // this receipt names it (one that only passes on settings names none)
    let waiting: Vec<(i64, String)> = conn.prepare("SELECT batch, marks FROM relay_out")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<Result<_, _>>()?;
    for (b, m) in waiting {
        if covered(&m) {
            conn.execute("DELETE FROM relay_out WHERE batch = ?1", [b])?;
        }
    }
    Ok(())
}

/// Only rows from after `since` (unix seconds), for a table: by its own time column, or by
/// the time of its session's requests.
fn since_filter(conn: &Connection, table: &str, since: i64) -> Result<String> {
    let has = |c: &str| -> Result<bool> {
        Ok(conn.prepare(&format!("SELECT 1 FROM pragma_table_info('{table}') WHERE name = '{c}'"))?.exists([])?)
    };
    let iso = chrono::DateTime::from_timestamp(since, 0).unwrap_or_default().format("%Y-%m-%dT%H:%M:%S").to_string();
    Ok(if has("ts")? {
        format!("AND (ts IS NULL OR ts >= '{iso}')")
    } else if has("ts_ms")? {
        format!("AND ts_ms >= {}", since * 1000)
    } else if has("session_id")? {
        format!("AND session_id IN (SELECT session_id FROM requests WHERE ts >= '{iso}')")
    } else {
        String::new()
    })
}

/// `quotavore join K7QM-4TZP` or `quotavore join 'quotavore://host:port/SECRET'` on a non-main machine.
pub fn join(url: &str, name: Option<String>, host: Option<String>, relay_url: Option<String>, install_agent: bool) -> Result<()> {
    if let Some((plate, _)) = quotavore_core::code::parse(url) {
        if host.is_none() {
            println!("{}", if plate.is_some() { "meeting the main machine at the relay…" } else { "looking for the main machine on this network…" });
        }
        let j = quotavore_core::code::join(url, name, host.as_deref(), relay_url.as_deref())?;
        let shown = j.base.split_once("://").map_or(j.base.as_str(), |(_, h)| h);
        let how = if plate.is_some() && host.is_none() { "through the relay at" } else { "at" };
        println!("paired with hub '{}' {how} {shown} as '{}'.", j.hub, j.machine);
        return start_shipping(install_agent);
    }
    let (base, pairing) = Pairing::parse(url).context("that is not a quotavore join line (expected quotavore://host:port/CODE)")?;
    let host = base.split_once("://").map_or(base.as_str(), |(_, h)| h).to_owned();
    let name = name.unwrap_or_else(crate::machine_name);
    let id = pairing.id();
    let (one_time, offer) = quotavore_core::wire::fs_offer();
    let hello = json!({ "name": name, "os": std::env::consts::OS, "arch": std::env::consts::ARCH,
                        "version": env!("CARGO_PKG_VERSION"), "epk": offer });
    let sealed = seal_json(&pairing.key(), &aad("pair", &id), &hello, now());
    let resp = match post(&format!("{base}/v1/pair"), ("X-Quotavore-Pairing", &id), &sealed) {
        Ok(r) => r,
        Err(e) if format!("{e}").contains("answered 403") => {
            anyhow::bail!("the hub refused this join line ({e:#}). Get a new one on the main machine: quotavore hub pair")
        }
        Err(e) => return Err(e).with_context(|| {
            format!("could not pair with the hub at {host}. Is `quotavore agent` running there with the hub enabled, \
                     and is {host} reachable from here? (try: curl {base}/v1/health)")
        }),
    };
    let mut reply = open_json(&pairing.key(), &aad("pair-ok", &id), &resp, now())
        .context("the hub's reply failed authentication: not the machine that created this code")?;
    // a 0.6 hub seals the machine key with the one-time exchange too; an older one sends it as is
    if let (Some(hub_epk), Some(sealed)) = (reply.get("hub_epk").and_then(Value::as_str), reply.get("key_sealed").and_then(Value::as_str)) {
        let key = quotavore_core::wire::fs_unwrap(&pairing.key(), &id, &one_time, hub_epk, sealed)
            .context("the hub's reply failed authentication: not the machine that created this code")?;
        reply["key"] = json!(String::from_utf8(key).context("bad key from the hub")?);
    }
    let (my_name, hub) = quotavore_core::code::remember(&base, &reply)?;
    println!("paired with hub '{hub}' at {host} as '{my_name}'.");
    start_shipping(install_agent)
}

pub(crate) fn start_shipping(install_agent: bool) -> Result<()> {
    if quotavore_core::service::installed() {
        quotavore_core::service::restart()?;
        println!("the agent is shipping this machine's usage now.");
    } else if install_agent {
        quotavore_core::service::install()?;
        println!("the agent is shipping this machine's usage now, and at every login.");
    } else {
        println!("next: quotavore agent install   (ships history now, then live, and at every login)");
    }
    Ok(())
}

/// While the main machine is away, whether another batch goes to the box: the first one, then one
/// every HOLD after the last that was stored there.
fn held_due(since_stored: Option<Duration>) -> bool {
    since_stored.is_none_or(|t| t >= HOLD)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_batch_is_stored_every_few_hours_while_the_main_machine_is_away() {
        assert!(held_due(None));
        assert!(!held_due(Some(Duration::from_secs(300))), "trying the socket since then changes nothing");
        assert!(held_due(Some(HOLD)));
    }

    fn temp_db(tag: &str) -> Connection {
        let dir = std::env::temp_dir().join(format!("quotavore-shiptest-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        db::open(&dir.join("t.db")).unwrap()
    }

    fn hit(conn: &Connection, i: i64) {
        conn.execute("INSERT INTO limit_hits(ts, session_id, kind) VALUES (?1, 's', 'five')", [format!("2026-01-01T00:00:{i:02}")]).unwrap();
    }

    /// What the machine sends next: from its watermarks, or after the newest batch still waiting.
    fn next(conn: &Connection, batch: i64, limit: usize) -> Value {
        let pending: Option<String> = conn.query_row("SELECT marks FROM relay_out ORDER BY batch DESC LIMIT 1", [], |r| r.get(0)).optional().unwrap();
        let sent: Map<String, Value> = pending.as_deref().and_then(|m| serde_json::from_str(m).ok()).unwrap_or_default();
        let from: Vec<(&str, i64)> = db::SHIP_TABLES.iter()
            .map(|t| (*t, db::ship_watermark(conn, t).unwrap().max(sent.get(*t).and_then(Value::as_i64).unwrap_or(0))))
            .collect();
        let (mut body, marks, _) = export(conn, "laptop", &from, limit, None).unwrap();
        body["batch"] = json!(batch);
        conn.execute("INSERT INTO relay_out(batch, marks, sent_at) VALUES (?1, ?2, ?3)",
                     quotavore_core::rusqlite::params![batch, Value::Object(marks).to_string(), now()]).unwrap();
        body
    }

    #[test]
    fn readings_that_only_repeat_are_not_news() {
        let conn = temp_db("repeats");
        let read = |ts: i64, sid: &str, five: f64| {
            conn.execute("INSERT INTO meter(ts_ms, machine, session_id, model, five_pct, week_pct) VALUES (?1, 'laptop', ?2, 'm', ?3, 20)",
                         quotavore_core::rusqlite::params![ts, sid, five]).unwrap();
        };
        // sent already: one reading of session a
        read(1, "a", 5.0);
        let sent: i64 = conn.query_row("SELECT MAX(rowid) FROM meter", [], |r| r.get(0)).unwrap();
        // since: a repeats twice, then moves; b is new, then repeats
        read(2, "a", 5.0);
        read(3, "a", 5.0);
        read(4, "a", 6.0);
        read(5, "b", 1.0);
        read(6, "b", 1.0);
        let from = vec![("meter", sent)];
        let (body, _, total) = export(&conn, "laptop", &from, 100, None).unwrap();
        assert_eq!(total, 5);
        assert_eq!(repeats(&conn, &body, &from).unwrap(), 3, "a twice at 5%, b once");
        // nothing but repeats: no batch is due for them
        let (body, _, total) = export(&conn, "laptop", &[("meter", sent)], 2, None).unwrap();
        assert_eq!(total - repeats(&conn, &body, &[("meter", sent)]).unwrap(), 0);
    }

    /// The hub's side of one relayed batch, as `relay::collect` does it: the receipt's marks.
    fn collect(hub: &mut Connection, body: &Value) -> Map<String, Value> {
        let (from, to) = crate::hub::span(body).unwrap();
        let stored = crate::hub::stored_marks(hub, "m1").unwrap();
        if crate::hub::follows(stored.as_ref(), &from) {
            crate::hub::import_batch(hub, "m1", "laptop", body, None).unwrap();
            crate::hub::advance(hub, "m1", stored, &to).unwrap();
        }
        crate::hub::stored_marks(hub, "m1").unwrap().unwrap()
    }

    fn rows(conn: &Connection) -> i64 {
        conn.query_row("SELECT COUNT(*) FROM limit_hits", [], |r| r.get(0)).unwrap()
    }

    /// A batch dropped on the way (the relay deletes what waited a week) is sent again, not
    /// skipped: the hub refuses the batch after it, and the machine starts over from the hub's marks.
    #[test]
    fn a_lost_batch_is_sent_again_not_skipped() {
        let member = temp_db("member");
        let mut hub = temp_db("hub");
        hub.execute("INSERT INTO machines(machine_id, name, key_hex, ship_marks) VALUES ('m1', 'laptop', '00', '{}')", []).unwrap();
        for i in 0..5 {
            hit(&member, i);
        }
        let b1 = next(&member, 1, 2); // rows 1-2
        let b2 = next(&member, 2, 2); // rows 3-4
        let b3 = next(&member, 3, 2); // row 5
        assert_eq!(crate::hub::span(&b2).unwrap().0["limit_hits"], json!(2));

        // b1 arrives; b2 is lost; b3 arrives and is refused (it starts after rows the hub lacks)
        let m = collect(&mut hub, &b1);
        assert_eq!(m["limit_hits"], json!(2));
        let m = collect(&mut hub, &b3);
        assert_eq!(m["limit_hits"], json!(2), "b3 doesn't follow on from b1");
        assert_eq!(rows(&hub), 2);

        // the receipt for that collection: batches 1 and 3 dealt with, marks at 2
        settle_marks(&member, &m, Some(3)).unwrap();
        assert_eq!(db::ship_watermark(&member, "limit_hits").unwrap(), 2);
        let left: i64 = member.query_row("SELECT COUNT(*) FROM relay_out", [], |r| r.get(0)).unwrap();
        assert_eq!(left, 0, "everything waiting goes again");

        // the next batch starts at 2 and carries rows 3-5
        let b4 = next(&member, 4, 2000);
        let m = collect(&mut hub, &b4);
        assert_eq!(m["limit_hits"], json!(5));
        assert_eq!(rows(&hub), 5, "nothing was lost");
        settle_marks(&member, &m, Some(4)).unwrap();
        assert_eq!(db::ship_watermark(&member, "limit_hits").unwrap(), 5);
    }

    /// A receipt that only passes on settings names no batch: what the hub's marks cover is done
    /// with all the same, and what they don't cover keeps waiting.
    #[test]
    fn a_settings_receipt_clears_what_the_marks_cover() {
        let member = temp_db("member3");
        let mut hub = temp_db("hub3");
        hub.execute("INSERT INTO machines(machine_id, name, key_hex, ship_marks) VALUES ('m1', 'laptop', '00', '{}')", []).unwrap();
        for i in 0..4 {
            hit(&member, i);
        }
        let b1 = next(&member, 1, 2);
        let _b2 = next(&member, 2, 2);
        let m = collect(&mut hub, &b1);
        settle_marks(&member, &m, None).unwrap();
        assert_eq!(db::ship_watermark(&member, "limit_hits").unwrap(), 2);
        let left: Vec<i64> = member.prepare("SELECT batch FROM relay_out").unwrap()
            .query_map([], |r| r.get(0)).unwrap().collect::<Result<_, _>>().unwrap();
        assert_eq!(left, vec![2]);
    }

    /// The usual case: receipts confirm what arrived; batches still in the relay stay pending, and
    /// reading the same receipt again changes nothing.
    #[test]
    fn receipts_confirm_what_arrived_and_leave_the_rest_waiting() {
        let member = temp_db("member2");
        let mut hub = temp_db("hub2");
        hub.execute("INSERT INTO machines(machine_id, name, key_hex, ship_marks) VALUES ('m1', 'laptop', '00', '{}')", []).unwrap();
        for i in 0..4 {
            hit(&member, i);
        }
        let b1 = next(&member, 1, 2);
        let _b2 = next(&member, 2, 2); // still in the relay
        let m = collect(&mut hub, &b1);
        for _ in 0..2 {
            settle_marks(&member, &m, Some(1)).unwrap();
            assert_eq!(db::ship_watermark(&member, "limit_hits").unwrap(), 2);
            let left: Vec<i64> = member.prepare("SELECT batch FROM relay_out").unwrap()
                .query_map([], |r| r.get(0)).unwrap().collect::<Result<_, _>>().unwrap();
            assert_eq!(left, vec![2]);
        }
        // a batch that overlaps what the hub has (sent again after a rewind) is welcome
        assert!(crate::hub::follows(Some(&m), &crate::hub::span(&_b2).unwrap().0));
        assert!(crate::hub::follows(None, &json!({ "limit_hits": 99 }).as_object().unwrap().clone()));
        assert!(!crate::hub::follows(Some(&Map::new()), &json!({ "limit_hits": 1 }).as_object().unwrap().clone()));
    }

    fn sessions(list: &[(&str, &str, bool)]) -> BTreeMap<String, (String, bool)> {
        list.iter().map(|(id, st, i)| ((*id).to_owned(), ((*st).to_owned(), *i))).collect()
    }

    /// A machine paired through the relay shows a new session on the main machine within a
    /// minute, sends the rest on a steady beat, and slows down as the box's day fills.
    #[test]
    fn a_new_session_goes_soon_and_the_rest_on_a_beat_that_slows_as_the_day_fills() {
        let m = |s: u64| Some(Duration::from_secs(s * 60));
        let a = sessions(&[("a", "busy", true)]);
        let ab = sessions(&[("a", "busy", true), ("b", "idle", true)]);
        let a_idle = sessions(&[("a", "idle", true)]);
        // nothing new: nothing to send, however long ago the last batch went
        assert_eq!(due(0, &a, Some(&a), false, false, m(600), Some(0)), Due::Nothing);
        // just started: whatever there is goes at once
        assert_eq!(due(0, &a, None, false, false, None, None), Due::Send);
        // a session started: a minute after the last batch while the day has room
        assert_eq!(due(0, &ab, Some(&a), false, false, Some(Duration::from_secs(30)), Some(10)), Due::Wait);
        assert_eq!(due(0, &ab, Some(&a), false, false, m(1), Some(10)), Due::Send);
        // later in the day, later
        assert_eq!(due(0, &ab, Some(&a), false, false, m(1), Some(49)), Due::Send);
        assert_eq!(due(0, &ab, Some(&a), false, false, m(4), Some(60)), Due::Wait);
        assert_eq!(due(0, &ab, Some(&a), false, false, m(5), Some(60)), Due::Send);
        assert_eq!(due(0, &ab, Some(&a), false, false, m(200), Some(90)), Due::Wait);
        // a `claude -p` run doesn't hurry anything
        let headless = sessions(&[("a", "busy", true), ("p", "busy", false)]);
        assert_eq!(due(0, &headless, Some(&a), false, false, m(1), Some(10)), Due::Wait);
        // new rows, or a session going idle: every 10 minutes, then 30, an hour, four
        for (used, every) in [(Some(0), 10), (Some(49), 10), (None, 10), (Some(50), 30), (Some(70), 60), (Some(85), 240), (Some(100), 240)] {
            assert_eq!(due(5, &a, Some(&a), false, false, m(every - 1), used), Due::Wait, "{used:?}");
            assert_eq!(due(5, &a, Some(&a), false, false, m(every), used), Due::Send, "{used:?}");
            assert_eq!(due(0, &a_idle, Some(&a), false, false, m(every - 1), used), Due::Wait, "{used:?}");
            assert_eq!(due(0, &a_idle, Some(&a), false, false, m(every), used), Due::Send, "{used:?}");
        }
        // the first change after a quiet spell goes at once
        assert_eq!(due(3, &a, Some(&a), false, false, m(15), Some(40)), Due::Send);
        // a long history goes batch after batch
        assert_eq!(due(2000, &a, Some(&a), false, true, Some(Duration::from_secs(1)), Some(60)), Due::Send);
        // changed settings: as soon as a new session would
        assert_eq!(due(0, &a, Some(&a), true, false, m(1), Some(10)), Due::Send);
        assert_eq!(due(0, &a, Some(&a), true, false, Some(Duration::from_secs(5)), Some(10)), Due::Wait);
    }

    #[test]
    fn batches_wait_here_while_the_main_machine_is_away() {
        let mut l = Live::new();
        assert_eq!(l.how(), None, "not tried yet");
        l.failing = true;
        assert_eq!(l.how(), Some(How::Stored), "no socket to be had: as before");
        let mins = |m: u64| Some(Duration::from_secs(m * 60));
        assert_eq!(route(true, Some(HubIs::Live), None, None), Some(How::Live));
        assert_eq!(route(true, None, None, None), None, "waits for the box's first word");
        assert_eq!(route(true, Some(HubIs::Away), mins(1), mins(1)), None);
        assert_eq!(route(true, Some(HubIs::Away), mins(179), mins(4)), None);
        // the box may not know it woke: something new tries again now and then
        assert_eq!(route(true, Some(HubIs::Away), mins(179), mins(5)), Some(How::Live));
        // away for hours: stored, in case the two are never on together
        assert_eq!(route(true, Some(HubIs::Away), mins(180), mins(1)), Some(How::Held));
        assert_eq!(route(true, Some(HubIs::Away), mins(180), mins(5)), Some(How::Live));
        assert_eq!(route(true, Some(HubIs::Old), None, None), Some(How::Stored));
        assert_eq!(route(false, Some(HubIs::Live), None, None), Some(How::Stored));
    }

    #[test]
    fn live_pacing_is_quicker_while_the_day_has_room() {
        let (q, s) = relay::pace_live(Some(10));
        assert!(q < relay::pace(Some(10)).0 && s < relay::pace(Some(10)).1);
        // and slows down as the day fills, like the stored kind
        assert!(relay::pace_live(Some(90)).1 >= relay::pace_live(Some(60)).1);
    }
}
