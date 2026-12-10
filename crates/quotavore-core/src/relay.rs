//! Client for the relay (github.com/Igor-G/quotavore-relay): a mailbox on the internet that
//! holds sealed batches until the hub collects them, so machines on other networks can send
//! their usage without the hub being reachable. The relay only ever sees sealed bytes, machine
//! ids and sizes; keys are given to it as hashes.
//!
//! Keys:
//! - the hub's read key `R` (random), which lets it manage its box and collect from it;
//! - each machine's send key, derived from that machine's own key, so both ends know it
//!   without it ever being sent: `derive("relay-send", machine_key)`.

use anyhow::{Context, Result};
use base64::Engine;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::time::Duration;

use crate::wire::{self, hex};

/// The relay Quotavore uses unless told otherwise (a Cloudflare Worker; anyone can run their own).
pub const DEFAULT_URL: &str = "https://relay.quotavore.com";
/// Largest sealed batch the relay takes.
pub const MAX_ITEM: usize = 1 << 20;
/// A batch nobody collected is deleted by the relay after this long.
pub const EXPIRY_S: i64 = 7 * 86_400;
/// A machine pairing over the relay sends at most this much history.
pub const FIRST_SYNC_S: i64 = 3 * 86_400;

const B64: base64::engine::GeneralPurpose = base64::engine::general_purpose::STANDARD;

pub fn b64(b: &[u8]) -> String {
    B64.encode(b)
}

pub fn unb64(s: &str) -> Option<Vec<u8>> {
    B64.decode(s).ok()
}

/// What the relay stores in place of a key.
pub fn key_hash(key_hex: &str) -> String {
    hex(&Sha256::digest(key_hex.as_bytes()))
}

/// A machine's send key, from its machine key.
pub fn send_key(machine_key: &[u8; 32]) -> String {
    hex(&wire::derive("relay-send", machine_key))
}

/// A relay address is `https://host[:port]`, or plain http to this machine (for running one
/// locally). Returns it without a trailing slash.
pub fn clean_url(s: &str) -> Option<String> {
    let s = s.trim().trim_end_matches('/');
    let (scheme, rest) = s.split_once("://")?;
    let host = rest.split(['/', '?', '#']).next()?;
    if host.is_empty() || rest.len() != host.len() || host.contains('@') {
        return None;
    }
    let name = host.rsplit_once(':').map_or(host, |(h, p)| if p.chars().all(|c| c.is_ascii_digit()) { h } else { host });
    let ok = match scheme {
        // an address inside a private network isn't a relay: an invite naming one would only
        // make machines knock on things near them
        "https" => !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || ".-[]:".contains(c)) && !inside(name),
        "http" => ["127.0.0.1", "localhost", "[::1]"].contains(&name),
        _ => false,
    };
    ok.then(|| format!("{scheme}://{host}"))
}

/// An IP address (not a name) that belongs to this machine or its network.
fn inside(name: &str) -> bool {
    let Ok(ip) = name.trim_start_matches('[').trim_end_matches(']').parse::<std::net::IpAddr>() else {
        return name.eq_ignore_ascii_case("localhost") || name.to_ascii_lowercase().ends_with(".local");
    };
    match ip {
        std::net::IpAddr::V4(v4) => v4.is_private() || v4.is_loopback() || v4.is_link_local() || v4.is_unspecified()
            || v4.is_broadcast() || (v4.octets()[0] == 100 && (v4.octets()[1] & 0xc0) == 64),
        std::net::IpAddr::V6(v6) => v6.is_loopback() || v6.is_unspecified() || (v6.segments()[0] & 0xfe00) == 0xfc00
            || (v6.segments()[0] & 0xffc0) == 0xfe80 || v6.to_ipv4_mapped().is_some_and(|v4| inside(&v4.to_string())),
    }
}

/// The relay as configured on either side: `{"url", "box"}`.
pub fn from_value(v: Option<&Value>) -> Option<(String, String)> {
    let v = v?;
    let url = clean_url(v.get("url")?.as_str()?)?;
    let bx = v.get("box")?.as_str()?;
    (bx.len() == 32 && bx.bytes().all(|b| b.is_ascii_hexdigit())).then(|| (url, bx.to_ascii_lowercase()))
}

/// A relay answer: the status and its JSON body (Null when empty or not JSON).
pub struct Resp {
    pub status: u16,
    pub body: Value,
}

impl Resp {
    fn ok(self, what: &str) -> Result<Value> {
        if (200..300).contains(&self.status) {
            return Ok(self.body);
        }
        let code = self.body.get("error").and_then(Value::as_str).unwrap_or("");
        anyhow::bail!("relay refused {what}: {} {code}", self.status)
    }

    /// `ok` for a call on the hub's own box, where 404 means the box is gone.
    fn ok_box(self, what: &str) -> Result<Value> {
        if self.status == 404 {
            return Err(Gone.into());
        }
        self.ok(what)
    }
}

// ---- the relay asking us to wait (429) ----------------------------------------------------------

/// The longest the relay can make us wait: a day (its allowance is daily).
pub const MAX_WAIT_MS: i64 = 24 * 3600 * 1000;

/// The relay answered 429: why (`quota`, `busy`, `rate_limited`) and until when (unix ms). Every
/// call to that relay fails at once with this until then, so nothing retries in a loop.
#[derive(Debug, Clone, PartialEq)]
pub struct Busy {
    pub why: String,
    pub until_ms: i64,
}

impl std::fmt::Display for Busy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let at = chrono::DateTime::from_timestamp_millis(self.until_ms).unwrap_or_default().with_timezone(&chrono::Local);
        let why = match self.why.as_str() {
            "quota" => "used up its daily allowance",
            "busy" => "is busy",
            _ => "asked us to slow down",
        };
        write!(f, "the relay {why}; waiting until {}", at.format("%H:%M"))
    }
}

impl std::error::Error for Busy {}

/// The hub's box isn't on the relay any more (it expired, or was made for an older relay).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Gone;

impl std::fmt::Display for Gone {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the relay box no longer exists: run `quotavore relay enable` again on this machine (paired machines then need to pair again)")
    }
}

impl std::error::Error for Gone {}

/// The wait in an error, if the relay asked for one.
pub fn waiting(e: &anyhow::Error) -> Option<Busy> {
    e.chain().find_map(|c| c.downcast_ref::<Busy>()).cloned()
}

/// Is this error the hub's box being gone?
pub fn gone(e: &anyhow::Error) -> bool {
    e.chain().any(|c| c.downcast_ref::<Gone>().is_some())
}

/// A 429's wait: `until` from its JSON body, or `Retry-After` (seconds), whichever is later;
/// a minute if it gives neither; never more than a day.
pub fn busy_from(body: &Value, retry_after: Option<&str>, now_ms: i64) -> Busy {
    let why = body.get("error").and_then(Value::as_str)
        .filter(|w| w.len() <= 20 && w.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'))
        .unwrap_or("rate_limited").to_owned();
    let until = body.get("until").and_then(|u| u.as_i64().or_else(|| u.as_f64().filter(|f| f.is_finite()).map(|f| f as i64)));
    let after = retry_after.and_then(|r| r.trim().parse::<u64>().ok())
        .map(|s| now_ms.saturating_add(s.min(MAX_WAIT_MS as u64 / 1000) as i64 * 1000));
    let until_ms = match (until, after) {
        (None, None) => now_ms.saturating_add(60_000),
        (u, a) => u.into_iter().chain(a).max().unwrap_or(now_ms),
    };
    Busy { why, until_ms: until_ms.clamp(now_ms.saturating_add(1000), now_ms.saturating_add(MAX_WAIT_MS)) }
}

/// Relays that asked us to wait: relay address -> until when.
static WAIT: std::sync::Mutex<Vec<(String, Busy)>> = std::sync::Mutex::new(Vec::new());

/// The relay an endpoint belongs to: everything before `/v1`.
fn relay_of(url: &str) -> &str {
    url.find("/v1").map_or(url, |i| &url[..i])
}

fn wait_for(relay: &str, now_ms: i64) -> Option<Busy> {
    let w = WAIT.lock().unwrap_or_else(|p| p.into_inner());
    w.iter().find(|(r, b)| r == relay && b.until_ms > now_ms).map(|(_, b)| b.clone())
}

/// Is this relay (any of its addresses) asking us to wait?
pub fn blocked(url: &str) -> Option<Busy> {
    wait_for(relay_of(url), chrono::Utc::now().timestamp_millis())
}

/// Remember that a relay asked us to wait (also for a 429 that came some other way, the WebSocket).
pub fn note_busy(url: &str, b: &Busy) {
    let mut w = WAIT.lock().unwrap_or_else(|p| p.into_inner());
    let now_ms = chrono::Utc::now().timestamp_millis();
    w.retain(|(r, x)| r != relay_of(url) && x.until_ms > now_ms);
    w.push((relay_of(url).to_owned(), b.clone()));
}

fn call(method: &str, url: &str, bearer: Option<&str>, extra: &[(&str, &str)], body: Option<&Value>) -> Result<Resp> {
    if let Some(b) = wait_for(relay_of(url), chrono::Utc::now().timestamp_millis()) {
        return Err(b.into()); // asked to wait: not even a request until then
    }
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(30)))
        .http_status_as_error(false)
        // never followed: a redirect could send keys and batches somewhere else
        .max_redirects(0)
        .user_agent(concat!("quotavore/", env!("CARGO_PKG_VERSION")))
        .build()
        .into();
    let auth = bearer.map(|k| format!("Bearer {k}"));
    let bytes = body.map(|b| serde_json::to_vec(b).expect("serializable"));
    macro_rules! with_headers {
        ($r:expr) => {{
            let mut r = $r;
            if let Some(a) = &auth {
                r = r.header("Authorization", a.as_str());
            }
            for (k, v) in extra {
                r = r.header(*k, *v);
            }
            r
        }};
    }
    let mut resp = match (method, bytes) {
        ("GET", _) => with_headers!(agent.get(url)).call()?,
        ("DELETE", _) => with_headers!(agent.delete(url)).call()?,
        ("PUT", b) => with_headers!(agent.put(url)).header("Content-Type", "application/json").send(b.unwrap_or_default())?,
        (_, b) => with_headers!(agent.post(url)).header("Content-Type", "application/json").send(b.unwrap_or_default())?,
    };
    let status = resp.status().as_u16();
    let retry_after = resp.headers().get("retry-after").and_then(|v| v.to_str().ok()).map(str::to_owned);
    let raw = resp.body_mut().with_config().limit(8 * 1024 * 1024).read_to_vec()?;
    let body = serde_json::from_slice(&raw).unwrap_or(Value::Null);
    if status == 429 {
        let b = busy_from(&body, retry_after.as_deref(), chrono::Utc::now().timestamp_millis());
        note_busy(url, &b);
        return Err(b.into());
    }
    Ok(Resp { status, body })
}

// ---- proof of work for a new box ----------------------------------------------------------------

/// What a box's proof hashes: `sha256("quotavore-box:" + read_hash + ":" + day + ":" + nonce)`.
pub fn pow_hash(read_hash: &str, day: i64, nonce: &str) -> [u8; 32] {
    Sha256::digest(format!("quotavore-box:{read_hash}:{day}:{nonce}").as_bytes()).into()
}

/// Leading zero bits of a hash.
pub fn zero_bits(h: &[u8]) -> u32 {
    let mut n = 0;
    for b in h {
        n += b.leading_zeros();
        if *b != 0 {
            break;
        }
    }
    n
}

/// The most work a relay may ask for: 2^32 hashes, about a minute on a laptop's cores.
pub const MAX_POW_BITS: u32 = 32;

/// A nonce (lowercase hex) whose `pow_hash` has at least `bits` leading zero bits, found on all
/// cores. None if the relay asks for more than `MAX_POW_BITS`.
pub fn solve_pow(read_hash: &str, day: i64, bits: u32) -> Option<String> {
    use std::sync::atomic::{AtomicBool, Ordering};
    if bits > MAX_POW_BITS {
        return None;
    }
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get()) as u64;
    let prefix = Sha256::new().chain_update(format!("quotavore-box:{read_hash}:{day}:").as_bytes());
    let done = AtomicBool::new(false);
    let found: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);
    std::thread::scope(|s| {
        for t in 0..threads {
            let (prefix, done, found) = (&prefix, &done, &found);
            s.spawn(move || {
                let mut buf = [0u8; 16];
                let mut i = t;
                while !done.load(Ordering::Relaxed) {
                    // a few thousand tries between looks at the flag
                    for _ in 0..4096 {
                        let nonce = hex_u64(i, &mut buf);
                        let h = prefix.clone().chain_update(nonce).finalize();
                        if zero_bits(&h) >= bits {
                            done.store(true, Ordering::Relaxed);
                            let mut f = found.lock().unwrap_or_else(|p| p.into_inner());
                            if f.is_none() {
                                *f = Some(String::from_utf8_lossy(nonce).into_owned());
                            }
                            return;
                        }
                        i += threads;
                    }
                }
            });
        }
    });
    found.into_inner().unwrap_or_else(|p| p.into_inner())
}

/// `n` in lowercase hex, without leading zeros, in `buf`.
fn hex_u64(n: u64, buf: &mut [u8; 16]) -> &[u8] {
    const D: &[u8; 16] = b"0123456789abcdef";
    let mut i = buf.len();
    let mut v = n;
    loop {
        i -= 1;
        buf[i] = D[(v & 15) as usize];
        v >>= 4;
        if v == 0 {
            break;
        }
    }
    &buf[i..]
}

/// The work a relay asks for before it makes a box: (bits, day), from `GET /v1` or a 403 `pow`
/// answer. None from a relay that asks for none.
fn pow_params(v: &Value) -> Option<(u32, i64)> {
    let p = v.get("pow").unwrap_or(v);
    let bits = p.get("bits")?.as_u64()?;
    Some((u32::try_from(bits).unwrap_or(u32::MAX), p.get("day")?.as_i64()?))
}

/// The hub's handle on its box.
#[derive(Clone)]
pub struct Owner {
    pub url: String,
    pub box_id: String,
    pub read_key: String,
}

impl Owner {
    /// From the hub's config (`relay: {url, box, key}`).
    pub fn from_config(cfg: &Value) -> Option<Self> {
        let r = cfg.get("relay")?;
        let (url, box_id) = from_value(Some(r))?;
        let read_key = r.get("key")?.as_str()?.to_owned();
        Some(Self { url, box_id, read_key })
    }

    /// Create a box on the relay at `url`. The relay first asks for a little work (a proof that
    /// this box isn't one of a flood of fake ones); it takes seconds to a minute, once.
    pub fn create(url: &str) -> Result<Self> {
        let url = clean_url(url).context("a relay address is https://host (or http://127.0.0.1:port for a local one)")?;
        let read_key = hex(&wire::random_bytes::<32>());
        let read_hash = key_hash(&read_key);
        let mut pow = pow_params(&call("GET", &format!("{url}/v1"), None, &[], None)?.ok("its details")?);
        let mut said = false;
        for attempt in 0..2 {
            let mut body = json!({ "read_hash": read_hash });
            if let Some((bits, day)) = pow {
                anyhow::ensure!(bits <= MAX_POW_BITS, "the relay asks for more work than Quotavore does ({bits} bits)");
                if !said {
                    eprintln!("Proving this box isn't one of a flood of fake ones (takes a few seconds to a minute, once)…");
                    said = true;
                }
                let nonce = solve_pow(&read_hash, day, bits).context("no proof found")?;
                body["day"] = json!(day);
                body["nonce"] = json!(nonce);
            }
            let r = call("POST", &format!("{url}/v1/box"), None, &[], Some(&body))?;
            // the relay's day changed while we worked: once more with its new values
            if r.status == 403 && r.body.get("error").and_then(Value::as_str) == Some("pow") && attempt == 0 {
                pow = match pow_params(&r.body) {
                    Some(p) => Some(p),
                    None => pow_params(&call("GET", &format!("{url}/v1"), None, &[], None)?.ok("its details")?),
                };
                continue;
            }
            let v = r.ok("a new box")?;
            let box_id = v.get("box").and_then(Value::as_str).context("the relay didn't return a box")?.to_owned();
            return Ok(Self { url, box_id, read_key });
        }
        anyhow::bail!("the relay didn't accept the proof of work; try again")
    }

    pub fn to_config(&self) -> Value {
        json!({ "url": self.url, "box": self.box_id, "key": self.read_key })
    }

    /// What machines are told: where to send (never the read key).
    pub fn public(&self) -> Value {
        json!({ "url": self.url, "box": self.box_id })
    }

    fn at(&self, path: &str) -> String {
        format!("{}/v1/box/{}{path}", self.url, self.box_id)
    }

    fn req(&self, method: &str, path: &str, body: Option<&Value>) -> Result<Resp> {
        call(method, &self.at(path), Some(&self.read_key), &[], body)
    }

    pub fn delete(&self) -> Result<()> {
        let r = self.req("DELETE", "", None)?;
        if r.status == 404 {
            return Ok(());
        }
        r.ok("deleting the box").map(drop)
    }

    /// Let a paired machine send into this box.
    pub fn register(&self, machine_id: &str, machine_key: &[u8; 32]) -> Result<()> {
        self.req("PUT", &format!("/machines/{machine_id}"), Some(&json!({ "send_hash": key_hash(&send_key(machine_key)) })))?
            .ok_box("registering a machine")
            .map(drop)
    }

    pub fn revoke(&self, machine_id: &str) -> Result<()> {
        let r = self.req("DELETE", &format!("/machines/{machine_id}"), None)?;
        if r.status == 404 {
            return Ok(());
        }
        r.ok("revoking a machine").map(drop)
    }

    /// Waiting batches after `after`, oldest first: ([(seq, machine_id, sealed)], more waiting).
    /// A page ends at a size or at a number of items, whichever comes first.
    pub fn fetch(&self, after: i64) -> Result<Fetched> {
        fetched(&self.req("GET", &format!("/in?after={after}"), None)?.ok_box("collecting")?)
    }

    /// Confirm the last collection (`upto` and the receipts; none is fine) and collect what waits
    /// after `after`, in one call. `None`: the relay doesn't know the call (one from before it,
    /// answering 404 for a path it doesn't have): confirm and collect separately.
    pub fn collect(&self, after: i64, upto: i64, receipts: &[(String, Vec<u8>)]) -> Result<Option<Fetched>> {
        let r: serde_json::Map<String, Value> = receipts.iter().map(|(m, d)| (m.clone(), Value::String(b64(d)))).collect();
        let res = self.req("POST", "/collect", Some(&json!({ "after": after, "upto": upto, "receipts": r })))?;
        if res.status == 404 {
            return Ok(None);
        }
        fetched(&res.ok("collecting")?).map(Some)
    }

    /// Is the box still there? (A page after the last possible item: empty, and cheap.)
    pub fn check(&self) -> Result<()> {
        self.fetch(9_007_199_254_740_991).map(drop)
    }

    /// Delete what was collected (seq <= upto) and leave each machine its sealed receipt.
    pub fn done(&self, upto: i64, receipts: &[(String, Vec<u8>)]) -> Result<()> {
        let r: serde_json::Map<String, Value> = receipts.iter().map(|(m, d)| (m.clone(), Value::String(b64(d)))).collect();
        self.req("POST", "/done", Some(&json!({ "upto": upto, "receipts": r })))?.ok_box("confirming").map(drop)
    }

    /// A nameplate for pairing a machine across the internet.
    pub fn nameplate(&self) -> Result<u32> {
        let v = self.req("POST", "/nameplate", None)?.ok_box("a pairing number")?;
        v.get("nameplate").and_then(Value::as_u64).map(|n| n as u32).context("no nameplate")
    }

    pub fn release(&self, nameplate: u32) {
        let _ = call("DELETE", &format!("{}/v1/nameplate/{nameplate}", self.url), Some(&self.read_key), &[], None);
    }

    /// Let holders of the invite whose key this is leave join requests (replaces any earlier one).
    pub fn set_enroll(&self, enroll_key: &str) -> Result<()> {
        self.req("PUT", "/enroll", Some(&json!({ "enroll_hash": key_hash(enroll_key) })))?.ok_box("the invite").map(drop)
    }

    /// No invite any more: requests are refused, and waiting ones dropped.
    pub fn clear_enroll(&self) -> Result<()> {
        let r = self.req("DELETE", "/enroll", None)?;
        if r.status == 404 {
            return Ok(());
        }
        r.ok("removing the invite").map(drop)
    }

    /// Join requests waiting for an answer: [(id, data)].
    pub fn enrollments(&self) -> Result<Vec<(String, Vec<u8>)>> {
        let v = self.req("GET", "/enrollments", None)?.ok_box("reading join requests")?;
        Ok(v.get("items").and_then(Value::as_array).map(|a| a.iter().filter_map(|it| {
            Some((it.get("id")?.as_str()?.to_owned(), unb64(it.get("data")?.as_str()?)?))
        }).collect()).unwrap_or_default())
    }

    pub fn enroll_reply(&self, id: &str, data: &[u8]) -> Result<()> {
        let r = self.req("POST", &format!("/enroll/{id}/reply"), Some(&json!({ "data": b64(data) })))?;
        if r.status == 404 || r.status == 409 {
            return Ok(()); // expired, or answered already
        }
        r.ok("answering a join request").map(drop)
    }

    /// The WebSocket address the hub listens on, and the header it needs.
    pub fn ws(&self) -> (String, String) {
        let url = self.at("/ws").replacen("https://", "wss://", 1).replacen("http://", "ws://", 1);
        (url, format!("Bearer {}", self.read_key))
    }

    /// The WebSocket that also brings machines' batches as they're sent (`live`), with a relay
    /// that passes them on; an older relay takes it as `ws`.
    pub fn ws_live(&self) -> (String, String) {
        let (url, auth) = self.ws();
        (format!("{url}?live=1"), auth)
    }
}

/// How soon what's new goes through the box, by how much of its day is used (`u`, percent; `None`:
/// the relay didn't say): (a Claude Code session the main machine hasn't seen, anything else). A
/// machine waits that long after its last send; the main machine collects at most every first
/// one. A batch costs the box about four calls and a dozen writes (the send, the collect and its
/// done), so a new session shows on the main machine within a minute or two and the rest every
/// 10 minutes while the day has room, and less often as it fills: the rest is left for the main
/// machine's connection and machines joining. The relay's tests hold the worst day to it (three
/// machines busy around the clock end a new box's day under 90%).
pub fn pace(used: Option<i64>) -> (std::time::Duration, std::time::Duration) {
    let (new, other) = match used {
        // a relay that doesn't say
        None => (120, 600),
        Some(u) if u < 50 => (60, 600),
        Some(u) if u < 70 => (300, 1800),
        Some(u) if u < 85 => (1800, 3600),
        Some(_) => (4 * 3600, 4 * 3600),
    };
    (std::time::Duration::from_secs(new), std::time::Duration::from_secs(other))
}

/// [`pace`] for a machine whose batches go over its WebSocket while the main machine is there
/// (`ship::Live`): a round costs the box two messages, a tenth of a call, and no rows, so the
/// rest goes every 2 minutes and a new session within 15 seconds while the day has room.
pub fn pace_live(used: Option<i64>) -> (std::time::Duration, std::time::Duration) {
    let (new, other) = match used {
        None => (15, 120),
        Some(u) if u < 50 => (15, 120),
        Some(u) if u < 70 => (60, 600),
        Some(u) if u < 85 => (300, 1800),
        Some(_) => (1800, 3600),
    };
    (std::time::Duration::from_secs(new), std::time::Duration::from_secs(other))
}

/// A page of what waits in a box, oldest first.
pub struct Fetched {
    /// (seq, machine, sealed batch)
    pub items: Vec<(i64, String, Vec<u8>)>,
    pub more: bool,
    /// the relay takes `POST /collect` ([`Owner::collect`])
    pub combined: bool,
}

fn fetched(v: &Value) -> Result<Fetched> {
    let mut items = Vec::new();
    for it in v.get("items").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default() {
        let seq = it.get("seq").and_then(Value::as_i64).context("item without seq")?;
        let mid = it.get("machine").and_then(Value::as_str).unwrap_or_default().to_owned();
        let data = it.get("data").and_then(Value::as_str).and_then(unb64).unwrap_or_default();
        items.push((seq, mid, data));
    }
    Ok(Fetched {
        items,
        more: v.get("more").and_then(Value::as_bool).unwrap_or(false),
        combined: v.get("c").and_then(Value::as_i64) == Some(1),
    })
}

/// A machine's handle on its hub's box.
pub struct Sender {
    pub url: String,
    pub box_id: String,
    pub machine_id: String,
    send_key: String,
}

pub enum Sent {
    /// Stored; carries receipts that were waiting: [(seq, sealed)], and how much of the box's day
    /// is used (percent; a relay before 0.10.11 doesn't say).
    Stored(Vec<(i64, Vec<u8>)>, Option<i64>),
    /// This machine (or the box) is at its cap: keep the data and try later.
    Full,
}

/// How much of the box's day is used, in percent, from a relay's answer.
fn used_of(v: &Value) -> Option<i64> {
    v.get("u").and_then(Value::as_i64).map(|u| u.clamp(0, 100))
}

fn receipts_of(v: &Value) -> Vec<(i64, Vec<u8>)> {
    v.get("receipts").and_then(Value::as_array).map(|a| a.iter().filter_map(|r| {
        Some((r.get("seq")?.as_i64()?, unb64(r.get("data")?.as_str()?)?))
    }).collect()).unwrap_or_default()
}

impl Sender {
    /// From this machine's hub config (`hub: {machine_id, key, relay: {url, box}}`).
    pub fn from_config(cfg: &Value) -> Option<Self> {
        let h = cfg.get("hub")?;
        let (url, box_id) = from_value(h.get("relay"))?;
        let key = wire::key_from_hex(h.get("key")?.as_str()?)?;
        Some(Self { url, box_id, machine_id: h.get("machine_id")?.as_str()?.to_owned(), send_key: send_key(&key) })
    }

    fn req(&self, method: &str, path: &str, body: Option<&Value>) -> Result<Resp> {
        call(method, &format!("{}/v1/box/{}{path}", self.url, self.box_id), Some(&self.send_key), &[("X-Machine", self.machine_id.as_str())], body)
    }

    /// This machine's WebSocket (`GET live`): its address and headers.
    pub fn live(&self) -> (String, Vec<(&'static str, String)>) {
        let url = format!("{}/v1/box/{}/live", self.url, self.box_id).replacen("https://", "wss://", 1).replacen("http://", "ws://", 1);
        (url, vec![("Authorization", format!("Bearer {}", self.send_key)), ("X-Machine", self.machine_id.clone())])
    }

    pub fn send(&self, sealed: &[u8]) -> Result<Sent> {
        let r = self.req("POST", "/in", Some(&json!({ "data": b64(sealed) })))?;
        if r.status == 507 {
            return Ok(Sent::Full);
        }
        let v = r.ok("the batch")?;
        Ok(Sent::Stored(receipts_of(&v), used_of(&v)))
    }

    /// The receipts waiting for this machine, and how much of the box's day is used.
    pub fn receipts(&self) -> Result<(Vec<(i64, Vec<u8>)>, Option<i64>)> {
        let v = self.req("GET", "/receipts", None)?.ok("reading receipts")?;
        Ok((receipts_of(&v), used_of(&v)))
    }

    pub fn ack(&self, upto: i64) -> Result<()> {
        self.req("POST", "/receipts/ack", Some(&json!({ "upto": upto })))?.ok("clearing receipts").map(drop)
    }
}

// ---- invites: a machine asking to join --------------------------------------------------------

/// Leave a join request in a box, with the invite's key.
pub fn enroll_post(url: &str, box_id: &str, enroll_key: &str, id: &str, data: &[u8]) -> Result<()> {
    let r = call("POST", &format!("{url}/v1/box/{box_id}/enroll"), Some(enroll_key), &[], Some(&json!({ "id": id, "data": b64(data) })))?;
    match r.status {
        201 => Ok(()),
        401 => anyhow::bail!("the relay doesn't know this invite: it was replaced or turned off on the main machine"),
        404 => anyhow::bail!("the main machine's box is gone from the relay"),
        429 | 507 => anyhow::bail!("the relay is busy with other requests; trying again later"),
        s => anyhow::bail!("the relay refused the request ({s})"),
    }
}

/// The hub's sealed answer to a join request, if there is one yet.
pub fn enroll_get(url: &str, box_id: &str, enroll_key: &str, id: &str) -> Result<Option<Vec<u8>>> {
    let r = call("GET", &format!("{url}/v1/box/{box_id}/enroll/{id}"), Some(enroll_key), &[], None)?;
    anyhow::ensure!(r.status != 404, "the join request expired before the main machine answered");
    let v = r.ok("reading the answer")?;
    Ok(v.get("reply").and_then(Value::as_str).and_then(unb64))
}

// ---- nameplates: the meeting place for pairing across the internet -------------------------

/// A joiner's tag for one attempt at a code (16 lowercase hex), sent as `X-Joiner` with each of
/// its nameplate calls.
pub fn joiner_tag() -> String {
    hex(&wire::random_bytes::<8>())
}

fn joiner_header(joiner: Option<&str>) -> Vec<(&str, &str)> {
    joiner.map(|j| ("X-Joiner", j)).into_iter().collect()
}

/// Post one pairing message. `side` is "hub" (with the read key) or "joiner" (no key, its tag).
pub fn plate_post(url: &str, n: u32, side: &str, key: Option<&str>, joiner: Option<&str>, msg: &Value) -> Result<Resp> {
    let data = b64(&serde_json::to_vec(msg).expect("serializable"));
    call("POST", &format!("{url}/v1/nameplate/{n}/{side}"), key, &joiner_header(joiner), Some(&json!({ "data": data })))
}

/// The hub's message for one joiner (`to`: the tag the relay gave it).
pub fn plate_post_for(url: &str, n: u32, key: Option<&str>, msg: &Value, to: &str) -> Result<Resp> {
    let data = b64(&serde_json::to_vec(msg).expect("serializable"));
    call("POST", &format!("{url}/v1/nameplate/{n}/hub"), key, &[], Some(&json!({ "data": data, "to": to })))
}

/// The joiners' messages after `after`, for the hub: [(i, the joiner's tag, or "" from a relay
/// that doesn't tag, message)]. Tags are 16 hex characters; anything else is dropped.
pub fn plate_get_tagged(url: &str, n: u32, key: Option<&str>, after: i64) -> Result<(u16, Vec<(i64, String, Value)>)> {
    let r = call("GET", &format!("{url}/v1/nameplate/{n}/hub?after={after}"), key, &[], None)?;
    let msgs = r.body.get("msgs").and_then(Value::as_array).map(|a| a.iter().filter_map(|m| {
        let data = unb64(m.get("data")?.as_str()?)?;
        let from = match m.get("from") {
            None | Some(Value::Null) => String::new(),
            Some(f) => f.as_str().filter(|f| f.len() == 16 && f.bytes().all(|b| b.is_ascii_hexdigit()))?.to_owned(),
        };
        Some((m.get("i")?.as_i64()?, from, serde_json::from_slice(&data).ok()?))
    }).collect()).unwrap_or_default();
    Ok((r.status, msgs))
}

/// The other side's messages after `after`: [(i, message)].
pub fn plate_get(url: &str, n: u32, side: &str, key: Option<&str>, joiner: Option<&str>, after: i64) -> Result<(u16, Vec<(i64, Value)>)> {
    let r = call("GET", &format!("{url}/v1/nameplate/{n}/{side}?after={after}"), key, &joiner_header(joiner), None)?;
    let msgs = r.body.get("msgs").and_then(Value::as_array).map(|a| a.iter().filter_map(|m| {
        let data = unb64(m.get("data")?.as_str()?)?;
        Some((m.get("i")?.as_i64()?, serde_json::from_slice(&data).ok()?))
    }).collect()).unwrap_or_default();
    Ok((r.status, msgs))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relay_addresses_are_https_or_this_machine() {
        assert_eq!(clean_url("https://relay.quotavore.com/").as_deref(), Some("https://relay.quotavore.com"));
        assert_eq!(clean_url("http://127.0.0.1:8787").as_deref(), Some("http://127.0.0.1:8787"));
        assert_eq!(clean_url("http://localhost:8787").as_deref(), Some("http://localhost:8787"));
        assert!(clean_url("http://relay.example.com").is_none());
        assert!(clean_url("https://relay.example.com/path").is_none());
        assert!(clean_url("https://user@relay.example.com").is_none());
        assert!(clean_url("ftp://relay.example.com").is_none());
        for near in ["https://10.0.0.1", "https://192.168.1.5:8443", "https://[fd00::1]", "https://169.254.169.254", "https://router.local", "https://[::ffff:10.1.1.1]"] {
            assert!(clean_url(near).is_none(), "{near}");
        }
        assert!(clean_url("https://203.0.113.7").is_some());
        assert!(from_value(Some(&json!({"url": "https://r.example", "box": "ab"}))).is_none());
        assert!(from_value(Some(&json!({"url": "https://r.example", "box": "0123456789abcdef0123456789abcdef"}))).is_some());
    }

    #[test]
    fn both_ends_derive_the_same_send_key_and_only_its_hash_travels() {
        let k = [9u8; 32];
        assert_eq!(send_key(&k), send_key(&k));
        assert_ne!(send_key(&k), hex(&k));
        assert_eq!(key_hash("ab").len(), 64);
        assert_eq!(key_hash("ab"), "fb8e20fc2e4c3f248c60c39bd652f3c1347298bb977b8b4d5903b85055620603");
    }

    #[test]
    fn proof_of_work_follows_the_relays_rule() {
        // the exact string the relay hashes (printf 'quotavore-box:abc:20430:1f' | shasum -a 256)
        assert_eq!(hex(&pow_hash("abc", 20430, "1f")), "f2fa2fd5a9d2b056e47f4cc483b87dd658bb30dc16d3b945f2dded999b733a49");
        assert_eq!(zero_bits(&[0, 0, 0x10, 0xff]), 19);
        assert_eq!(zero_bits(&[0x80]), 0);
        assert_eq!(zero_bits(&[0; 4]), 32);
        let rh = key_hash("k");
        let nonce = solve_pow(&rh, 20430, 12).unwrap();
        assert!(nonce.len() <= 32 && nonce.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)), "{nonce}");
        assert!(zero_bits(&pow_hash(&rh, 20430, &nonce)) >= 12);
        assert!(solve_pow(&rh, 1, MAX_POW_BITS + 1).is_none(), "more work than we do is refused");
        assert_eq!(pow_params(&json!({"relay": "quotavore", "v": 1, "pow": {"bits": 22, "day": 20430}})), Some((22, 20430)));
        assert_eq!(pow_params(&json!({"error": "pow", "bits": 23, "day": 20431})), Some((23, 20431)));
        assert_eq!(pow_params(&json!({"relay": "quotavore", "v": 1})), None);
        let mut b = [0u8; 16];
        assert_eq!(hex_u64(0, &mut b), b"0");
        assert_eq!(hex_u64(u64::MAX, &mut b), b"ffffffffffffffff");
    }

    #[test]
    fn a_429_says_until_when_and_every_call_waits() {
        let now = 1_800_000_000_000;
        let b = busy_from(&json!({"error": "quota", "until": now + 3_600_000}), None, now);
        assert_eq!(b, Busy { why: "quota".into(), until_ms: now + 3_600_000 });
        // Retry-After in seconds; the later of the two wins
        assert_eq!(busy_from(&Value::Null, Some("120"), now).until_ms, now + 120_000);
        assert_eq!(busy_from(&json!({"error": "busy", "until": now + 1000}), Some("30"), now).until_ms, now + 30_000);
        // nothing usable: a minute; never more than a day, never in the past
        assert_eq!(busy_from(&json!({"error": "<script>"}), Some("soon"), now), Busy { why: "rate_limited".into(), until_ms: now + 60_000 });
        assert_eq!(busy_from(&json!({"until": now + 30 * MAX_WAIT_MS}), None, now).until_ms, now + MAX_WAIT_MS);
        assert_eq!(busy_from(&json!({"until": 5}), None, now).until_ms, now + 1000);
        assert_eq!(busy_from(&Value::Null, Some("99999999999999"), now).until_ms, now + MAX_WAIT_MS);
        // once noted, calls to that relay fail at once (no request), and say why
        let url = "http://127.0.0.1:9";
        let t = chrono::Utc::now().timestamp_millis();
        note_busy(&format!("{url}/v1/box/x/in"), &Busy { why: "quota".into(), until_ms: t + 60_000 });
        let e = call("GET", &format!("{url}/v1/box/x/in"), None, &[], None).err().unwrap();
        assert_eq!(waiting(&e).map(|b| b.why), Some("quota".into()));
        assert!(e.to_string().contains("daily allowance"), "{e}");
        assert!(!gone(&e));
        assert!(wait_for("http://127.0.0.1:10", t).is_none(), "another relay isn't held up");
        assert!(gone(&anyhow::Error::from(Gone).context("collecting")));
    }
}
