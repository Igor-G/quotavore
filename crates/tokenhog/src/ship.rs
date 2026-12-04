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

use anyhow::{Context, Result};
use serde_json::{json, Map, Value};
use std::time::{Duration, Instant};

use tokenhog_core::rusqlite::Connection;
use tokenhog_core::wire::{aad, key_from_hex, open_json, seal_json, Pairing};
use tokenhog_core::db;

const BATCH: usize = 2000;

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
}

impl Shipper {
    pub fn new(hub: Hub) -> Self {
        Self { hub, next_try: Instant::now(), backoff: 0, last_live: None, last_error: None }
    }

    /// Ship whatever is new. Cheap when idle: a few indexed `rowid >` lookups.
    pub fn tick(&mut self, conn: &Connection, machine: &str) {
        if Instant::now() < self.next_try {
            return;
        }
        match self.ship_once(conn, machine) {
            Ok((n, full)) => {
                if self.last_error.take().is_some() {
                    eprintln!("tokenhog agent: hub reachable again");
                }
                if n > 0 {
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
                }
                self.last_error = Some(msg);
                self.next_try = Instant::now() + Duration::from_secs(self.backoff);
            }
        }
    }

    /// The address in use failed: is the hub answering at another one it advertised?
    fn switch_address(&mut self) -> bool {
        let cur = self.hub.url.clone();
        let Some(alt) = self.hub.urls.iter().find(|u| u.trim_end_matches('/') != cur
            && tokenhog_core::net::probe_url(u, Duration::from_secs(6)).ok).cloned() else { return false };
        eprintln!("tokenhog agent: hub not answering at {cur}; switching to {alt}");
        self.hub.url = alt.trim_end_matches('/').to_owned();
        let mut cfg = crate::config();
        cfg["hub"]["url"] = Value::String(self.hub.url.clone());
        let _ = crate::save_config(&cfg);
        true
    }

    fn remember_urls(&mut self, ack: &Value) {
        let Some(urls) = ack.get("urls").and_then(Value::as_array) else { return };
        let _ = urls;
        let urls = tokenhog_core::wire::clean_urls(ack.get("urls"));
        if urls != self.hub.urls {
            self.hub.urls = urls.clone();
            let mut cfg = crate::config();
            cfg["hub"]["urls"] = json!(urls);
            let _ = crate::save_config(&cfg);
        }
    }

    fn ship_once(&mut self, conn: &Connection, machine: &str) -> Result<(usize, bool)> {
        let mut tables = Map::new();
        let mut marks: Vec<(&str, i64)> = Vec::new();
        let mut total = 0;
        for t in db::SHIP_TABLES {
            if total >= BATCH {
                break;
            }
            let after = db::ship_watermark(conn, t)?;
            let (rows, max) = db::export_rows(conn, t, after, BATCH - total, "")?;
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
        let body = json!({ "tables": tables, "live": live, "version": env!("CARGO_PKG_VERSION") });

        let id = self.hub.machine_id.clone();
        let sealed = seal_json(&self.hub.key, &aad("ingest", &id), &body, now());
        let resp = post(&format!("{}/v1/ingest", self.hub.url), ("X-Tokenhog-Machine", &id), &sealed)?;
        let ack = open_json(&self.hub.key, &aad("ingest-ok", &id), &resp, now())
            .context("hub reply failed authentication (is this the hub you paired with?)")?;
        anyhow::ensure!(ack.get("ok").and_then(Value::as_bool) == Some(true), "hub did not acknowledge");
        self.remember_urls(&ack);
        for (t, m) in marks {
            db::set_ship_watermark(conn, t, m)?;
        }
        self.last_live = Some(Instant::now());
        Ok((total, total >= BATCH))
    }
}

/// `tokenhog join K7QM-4TZP` or `tokenhog join 'tokenhog://host:port/SECRET'` on a non-main machine.
pub fn join(url: &str, name: Option<String>, host: Option<String>, install_agent: bool) -> Result<()> {
    if tokenhog_core::code::looks_like_code(url) {
        if host.is_none() {
            println!("looking for the main machine on this network…");
        }
        let j = tokenhog_core::code::join(url, name, host.as_deref())?;
        let shown = j.base.split_once("://").map_or(j.base.as_str(), |(_, h)| h);
        println!("paired with hub '{}' at {shown} as '{}'.", j.hub, j.machine);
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

fn start_shipping(install_agent: bool) -> Result<()> {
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
