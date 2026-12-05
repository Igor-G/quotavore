//! Agent side of multi-machine: `tokenhog join`, and shipping new rows to the hub.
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
//! With a relay (`hub.relay`), batches go there first, every 5 minutes, compressed and
//! sealed. The hub collects them when it's awake and leaves a sealed receipt; only then do the
//! watermarks move. If the relay is full or can't be reached, the batch goes directly instead;
//! if neither works it stays here. A machine paired through the relay starts with its last 3
//! days (`hub.since`).

use anyhow::{Context, Result};
use serde_json::{json, Map, Value};
use std::time::{Duration, Instant};

use tokenhog_core::rusqlite::Connection;
use tokenhog_core::relay::{self, Sender, Sent};
use tokenhog_core::rusqlite::OptionalExtension;
use tokenhog_core::wire::{aad, key_from_hex, open_json, open_json_relayed, seal_json, seal_json_z, Pairing};
use tokenhog_core::db;

const BATCH: usize = 2000;
/// How often a machine sends through the relay while it has something new (each send uses
/// part of the relay's shared daily allowance), checks for receipts while it waits for some,
/// and, after the relay refused or failed, sends directly before trying it again.
/// 5 minutes; `TOKENHOG_RELAY_EVERY_S` changes it for tests.
fn relay_every() -> Duration {
    let s = std::env::var("TOKENHOG_RELAY_EVERY_S").ok().and_then(|v| v.parse().ok()).unwrap_or(300);
    Duration::from_secs(s)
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
    let (status, bytes) = tokenhog_core::net::request_url("POST", url, &[header], body, timeout)?;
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
            urls: tokenhog_core::wire::clean_urls(h.get("urls")),
            machine_id: h.get("machine_id")?.as_str()?.to_owned(),
            key: key_from_hex(h.get("key")?.as_str()?)?,
        })
    }
}

pub struct Shipper {
    hub: Hub,
    next_try: Instant,
    backoff: u64,
    last_live: Option<Instant>,
    last_error: Option<String>,
    relay: Option<Sender>,
    since: Option<i64>,
    next_relay: Instant,
    last_receipts: Instant,
    relay_error: Option<String>,
    /// when something last reached the main machine (or the relay for it)
    sent_at: Option<i64>,
}

enum Relayed {
    /// sent this many rows; more are waiting
    Sent(usize, bool),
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
               relay: Sender::from_config(&cfg), since, next_relay: Instant::now(),
               last_receipts: Instant::now() - relay_every(), relay_error: None,
               sent_at: tokenhog_core::connect::read_send_status().get("sent_at").and_then(Value::as_i64) }
    }

    /// What the app shows: how this machine sends, when it last did, and what's wrong if anything.
    fn report(&mut self, via: &str, sent: bool, error: Option<&str>) {
        if sent {
            self.sent_at = Some(now());
        }
        tokenhog_core::connect::write_status(&tokenhog_core::connect::send_status_path(),
            &json!({ "via": via, "sent_at": self.sent_at, "error": error, "at": now() }));
    }

    /// Ship whatever is new. Cheap when idle: a few indexed `rowid >` lookups.
    pub fn tick(&mut self, conn: &Connection, machine: &str) {
        if self.relay.is_some() {
            if Instant::now() < self.next_relay {
                return;
            }
            match self.ship_relay(conn, machine) {
                Ok(Relayed::Sent(n, more)) => {
                    if self.relay_error.take().is_some() {
                        eprintln!("tokenhog agent: the relay takes batches again");
                    }
                    eprintln!("tokenhog agent: sent {n} rows through the relay");
                    self.report("relay", true, None);
                    self.next_relay = Instant::now() + if more { Duration::from_secs(1) } else { relay_every() };
                    return;
                }
                Ok(Relayed::Idle) => {
                    if self.sent_at.is_none() {
                        self.report("relay", false, None);
                    }
                    // checking for something new is free; sending isn't
                    self.next_relay = Instant::now() + Duration::from_secs(10);
                    return;
                }
                Ok(Relayed::Refused(why)) => self.relay_down(why),
                Err(e) => self.relay_down(format!("{e:#}")),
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
                    eprintln!("tokenhog agent: hub reachable again");
                    self.report("direct", false, None);
                }
                if n > 0 {
                    self.report("direct", true, None);
                    eprintln!("tokenhog agent: shipped {n} rows to {}", self.hub.url);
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
                    eprintln!("tokenhog agent: hub unreachable ({msg}); keeping data locally, retrying every <= {}s", self.backoff);
                    self.report("direct", false, Some(&msg));
                }
                self.last_error = Some(msg);
                self.next_try = Instant::now() + Duration::from_secs(self.backoff);
            }
        }
    }

    fn relay_down(&mut self, why: String) {
        if self.relay_error.as_deref() != Some(&why) {
            eprintln!("tokenhog agent: relay: {why}; sending directly when the hub can be reached");
            self.report("relay", false, Some(&why));
            self.relay_error = Some(why);
        }
        self.next_relay = Instant::now() + relay_every();
    }

    /// One relay round: settle receipts, then send the next batch if there's something new.
    fn ship_relay(&mut self, conn: &Connection, machine: &str) -> Result<Relayed> {
        // the relay drops what waited a week; send it again
        conn.execute("DELETE FROM relay_out WHERE sent_at < ?1", [now() - relay::EXPIRY_S])?;
        let pending: Option<String> = conn.query_row("SELECT marks FROM relay_out ORDER BY batch DESC LIMIT 1", [], |r| r.get(0)).optional()?;
        let sent: Map<String, Value> = pending.as_deref().and_then(|m| serde_json::from_str(m).ok()).unwrap_or_default();
        let mut from: Vec<(&str, i64)> = Vec::new();
        for t in db::SHIP_TABLES {
            let confirmed = db::ship_watermark(conn, t)?;
            from.push((t, confirmed.max(sent.get(*t).and_then(Value::as_i64).unwrap_or(0))));
        }
        let mut limit = BATCH;
        let (sealed, marks, total) = loop {
            let (body, marks, total) = self.export(conn, machine, &from, limit)?;
            if total == 0 {
                if pending.is_some() && self.last_receipts.elapsed() >= relay_every() {
                    self.last_receipts = Instant::now();
                    let r = self.relay.as_ref().unwrap().receipts()?;
                    self.settle(conn, r)?;
                }
                return Ok(Relayed::Idle);
            }
            let batch = db::ship_watermark(conn, COUNTER)? + 1;
            let mut body = body;
            body["batch"] = json!(batch);
            let sealed = seal_json_z(&self.hub.key, &aad("ingest", &self.hub.machine_id), &body, now());
            if sealed.len() <= relay::MAX_ITEM - 1024 || limit <= 25 {
                break (sealed, marks, total);
            }
            limit /= 2;
        };
        anyhow::ensure!(sealed.len() <= relay::MAX_ITEM, "a batch is too large for the relay even with 25 rows");
        // counted before it leaves: a batch number is never reused, even after a crash
        let batch = db::ship_watermark(conn, COUNTER)? + 1;
        db::set_ship_watermark(conn, COUNTER, batch)?;
        let receipts = match self.relay.as_ref().unwrap().send(&sealed)? {
            Sent::Full => return Ok(Relayed::Refused("the relay is full until the main machine collects".into())),
            Sent::Stored(r) => r,
        };
        conn.execute("INSERT OR REPLACE INTO relay_out(batch, marks, sent_at) VALUES (?1, ?2, ?3)",
                     tokenhog_core::rusqlite::params![batch, Value::Object(marks).to_string(), now()])?;
        self.last_live = Some(Instant::now());
        self.settle(conn, receipts)?;
        Ok(Relayed::Sent(total, total >= limit))
    }

    /// Rows after `from`, at most `limit`: (body, the watermarks it reaches, rows).
    fn export(&self, conn: &Connection, machine: &str, from: &[(&str, i64)], limit: usize) -> Result<(Value, Map<String, Value>, usize)> {
        let (mut tables, mut marks, mut total) = (Map::new(), Map::new(), 0);
        for (t, after) in from {
            marks.insert((*t).to_owned(), json!(after));
            if total >= limit {
                continue;
            }
            let filter = self.since.map(|s| since_filter(conn, t, s)).transpose()?.unwrap_or_default();
            let (rows, max) = db::export_rows(conn, t, *after, limit - total, &filter)?;
            if !rows.is_empty() {
                total += rows.len();
                tables.insert((*t).to_owned(), Value::Array(rows.into_iter().map(Value::Object).collect()));
                marks.insert((*t).to_owned(), json!(max));
            }
        }
        let quoted = machine.replace('\'', "''");
        let (live, _) = db::export_rows(conn, "live", 0, 500, &format!("AND machine = '{quoted}'"))?;
        Ok((json!({ "tables": tables, "live": live, "version": env!("CARGO_PKG_VERSION") }), marks, total))
    }

    /// The hub's receipts: move the watermarks to where the newest confirmed batch left them.
    fn settle(&mut self, conn: &Connection, receipts: Vec<(i64, Vec<u8>)>) -> Result<()> {
        let Some(upto) = receipts.iter().map(|(s, _)| *s).max() else { return Ok(()) };
        for (_, data) in receipts {
            let Some((_, body)) = open_json_relayed(&self.hub.key, &aad("ingest-ok", &self.hub.machine_id), &data) else {
                eprintln!("tokenhog agent: a receipt failed authentication; ignored");
                continue;
            };
            let Some(top) = body.get("batches").and_then(Value::as_array).and_then(|b| b.iter().filter_map(Value::as_i64).max()) else { continue };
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
        self.relay.as_ref().unwrap().ack(upto)
    }

    /// The address in use failed: is the hub answering at another one it advertised? Only an
    /// address that proves it holds this machine's key counts: anything on a strange network can
    /// answer the unauthenticated health check at a familiar private address.
    fn switch_address(&mut self) -> bool {
        let cur = self.hub.url.clone();
        let Some(alt) = self.hub.urls.iter().find(|u| u.trim_end_matches('/') != cur && self.proves_hub(u)).cloned() else { return false };
        eprintln!("tokenhog agent: hub not answering at {cur}; switching to {alt}");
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
        let body = seal_json(&self.hub.key, &aad("ping", &id), &json!({}), t);
        match tokenhog_core::net::request_url("POST", &format!("{}/v1/ping", url.trim_end_matches('/')), &[("X-Tokenhog-Machine", &id)], &body, Duration::from_secs(6)) {
            Ok((200, resp)) => open_json(&self.hub.key, &aad("pong", &id), &resp, t).is_some(),
            _ => false,
        }
    }

    /// Follow what the hub says about itself: its addresses, and whether it has a relay.
    fn remember_urls(&mut self, ack: &Value) {
        if ack.get("urls").and_then(Value::as_array).is_none() {
            return;
        }
        let urls = tokenhog_core::wire::clean_urls(ack.get("urls"));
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
                    eprintln!("tokenhog agent: the hub has a relay; sending through {url} from now on");
                }
                None => {
                    cfg["hub"].as_object_mut().map(|h| h.remove("relay"));
                    eprintln!("tokenhog agent: the hub no longer uses a relay; sending directly");
                }
            }
            let _ = crate::save_config(&cfg);
            self.relay = Sender::from_config(&cfg);
            self.next_relay = Instant::now();
        }
    }

    fn ship_once(&mut self, conn: &Connection, machine: &str) -> Result<(usize, bool)> {
        anyhow::ensure!(!self.hub.url.is_empty(), "no direct address for the hub");
        let mut tables = Map::new();
        let mut marks: Vec<(&str, i64)> = Vec::new();
        let mut total = 0;
        for t in db::SHIP_TABLES {
            if total >= BATCH {
                break;
            }
            let after = db::ship_watermark(conn, t)?;
            // the same "only the last days" as through the relay, when it was set at joining
            let filter = self.since.map(|s| since_filter(conn, t, s)).transpose()?.unwrap_or_default();
            let (rows, max) = db::export_rows(conn, t, after, BATCH - total, &filter)?;
            if !rows.is_empty() {
                total += rows.len();
                tables.insert((*t).to_owned(), Value::Array(rows.into_iter().map(Value::Object).collect()));
                marks.push((t, max));
            }
        }
        let live_due = self.last_live.is_none_or(|t| t.elapsed() >= Duration::from_secs(30));
        if total == 0 && !live_due {
            return Ok((0, false));
        }
        let quoted = machine.replace('\'', "''");
        let (live, _) = db::export_rows(conn, "live", 0, 500, &format!("AND machine = '{quoted}'"))?;
        // a fresh nonce the hub echoes in its sealed reply: an earlier reply replayed by someone
        // in the path can't confirm this batch
        let nonce = tokenhog_core::wire::hex(&tokenhog_core::wire::random_bytes::<16>());
        let body = json!({ "tables": tables, "live": live, "version": env!("CARGO_PKG_VERSION"), "nonce": nonce });

        let id = self.hub.machine_id.clone();
        let sealed = seal_json(&self.hub.key, &aad("ingest", &id), &body, now());
        let resp = post(&format!("{}/v1/ingest", self.hub.url), ("X-Tokenhog-Machine", &id), &sealed)?;
        let ack = open_json(&self.hub.key, &aad("ingest-ok", &id), &resp, now())
            .context("hub reply failed authentication (is this the hub you paired with?)")?;
        anyhow::ensure!(ack.get("ok").and_then(Value::as_bool) == Some(true), "hub did not acknowledge");
        // 0.4 hubs don't echo it; every newer one does, so a reply without it is either old or not ours
        if let Some(n) = ack.get("nonce") {
            anyhow::ensure!(n.as_str() == Some(nonce.as_str()), "the hub's reply was for another batch; sending again");
        }
        self.remember_urls(&ack);
        for (t, m) in marks {
            db::set_ship_watermark(conn, t, m)?;
        }
        self.last_live = Some(Instant::now());
        Ok((total, total >= BATCH))
    }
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

/// `tokenhog join K7QM-4TZP` or `tokenhog join 'tokenhog://host:port/SECRET'` on a non-main machine.
pub fn join(url: &str, name: Option<String>, host: Option<String>, relay_url: Option<String>, install_agent: bool) -> Result<()> {
    if let Some((plate, _)) = tokenhog_core::code::parse(url) {
        if host.is_none() {
            println!("{}", if plate.is_some() { "meeting the main machine at the relay…" } else { "looking for the main machine on this network…" });
        }
        let j = tokenhog_core::code::join(url, name, host.as_deref(), relay_url.as_deref())?;
        let shown = j.base.split_once("://").map_or(j.base.as_str(), |(_, h)| h);
        let how = if plate.is_some() && host.is_none() { "through the relay at" } else { "at" };
        println!("paired with hub '{}' {how} {shown} as '{}'.", j.hub, j.machine);
        return start_shipping(install_agent);
    }
    let (base, pairing) = Pairing::parse(url).context("that is not a tokenhog join line (expected tokenhog://host:port/CODE)")?;
    let host = base.split_once("://").map_or(base.as_str(), |(_, h)| h).to_owned();
    let name = name.unwrap_or_else(crate::machine_name);
    let id = pairing.id();
    let hello = json!({ "name": name, "os": std::env::consts::OS, "arch": std::env::consts::ARCH,
                        "version": env!("CARGO_PKG_VERSION") });
    let sealed = seal_json(&pairing.key(), &aad("pair", &id), &hello, now());
    let resp = match post(&format!("{base}/v1/pair"), ("X-Tokenhog-Pairing", &id), &sealed) {
        Ok(r) => r,
        Err(e) if format!("{e}").contains("answered 403") => {
            anyhow::bail!("the hub refused this join line ({e:#}). Get a new one on the main machine: tokenhog hub pair")
        }
        Err(e) => return Err(e).with_context(|| {
            format!("could not pair with the hub at {host}. Is `tokenhog agent` running there with the hub enabled, \
                     and is {host} reachable from here? (try: curl {base}/v1/health)")
        }),
    };
    let reply = open_json(&pairing.key(), &aad("pair-ok", &id), &resp, now())
        .context("the hub's reply failed authentication: not the machine that created this code")?;
    let (my_name, hub) = tokenhog_core::code::remember(&base, &reply)?;
    println!("paired with hub '{hub}' at {host} as '{my_name}'.");
    start_shipping(install_agent)
}

pub(crate) fn start_shipping(install_agent: bool) -> Result<()> {
    if tokenhog_core::service::installed() {
        tokenhog_core::service::restart()?;
        println!("the agent is shipping this machine's usage now.");
    } else if install_agent {
        tokenhog_core::service::install()?;
        println!("the agent is shipping this machine's usage now, and at every login.");
    } else {
        println!("next: tokenhog agent install   (ships history now, then live, and at every login)");
    }
    Ok(())
}
