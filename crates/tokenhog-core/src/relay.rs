//! Client for the relay (github.com/Igor-G/tokenhog-relay): a mailbox on the internet that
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

/// The relay Tokenhog uses unless told otherwise (a Cloudflare Worker; anyone can run their own).
pub const DEFAULT_URL: &str = "https://relay.tokenhog.dev";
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
}

fn call(method: &str, url: &str, bearer: Option<&str>, machine: Option<&str>, body: Option<&Value>) -> Result<Resp> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(30)))
        .http_status_as_error(false)
        // never followed: a redirect could send keys and batches somewhere else
        .max_redirects(0)
        .user_agent(concat!("tokenhog/", env!("CARGO_PKG_VERSION")))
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
            if let Some(m) = machine {
                r = r.header("X-Machine", m);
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
    let raw = resp.body_mut().with_config().limit(8 * 1024 * 1024).read_to_vec()?;
    Ok(Resp { status, body: serde_json::from_slice(&raw).unwrap_or(Value::Null) })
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

    /// Create a box on the relay at `url`.
    pub fn create(url: &str) -> Result<Self> {
        let url = clean_url(url).context("a relay address is https://host (or http://127.0.0.1:port for a local one)")?;
        let read_key = hex(&wire::random_bytes::<32>());
        let v = call("POST", &format!("{url}/v1/box"), None, None, Some(&json!({ "read_hash": key_hash(&read_key) })))?
            .ok("a new box")?;
        let box_id = v.get("box").and_then(Value::as_str).context("the relay didn't return a box")?.to_owned();
        Ok(Self { url, box_id, read_key })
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
        call(method, &self.at(path), Some(&self.read_key), None, body)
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
            .ok("registering a machine")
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
    pub fn fetch(&self, after: i64) -> Result<(Vec<(i64, String, Vec<u8>)>, bool)> {
        let v = self.req("GET", &format!("/in?after={after}"), None)?.ok("collecting")?;
        let items = v.get("items").and_then(Value::as_array).cloned().unwrap_or_default();
        let mut out = Vec::new();
        for it in items {
            let seq = it.get("seq").and_then(Value::as_i64).context("item without seq")?;
            let mid = it.get("machine").and_then(Value::as_str).unwrap_or_default().to_owned();
            let data = it.get("data").and_then(Value::as_str).and_then(unb64).unwrap_or_default();
            out.push((seq, mid, data));
        }
        Ok((out, v.get("more").and_then(Value::as_bool).unwrap_or(false)))
    }

    /// Delete what was collected (seq <= upto) and leave each machine its sealed receipt.
    pub fn done(&self, upto: i64, receipts: &[(String, Vec<u8>)]) -> Result<()> {
        let r: serde_json::Map<String, Value> = receipts.iter().map(|(m, d)| (m.clone(), Value::String(b64(d)))).collect();
        self.req("POST", "/done", Some(&json!({ "upto": upto, "receipts": r })))?.ok("confirming").map(drop)
    }

    /// A nameplate for pairing a machine across the internet.
    pub fn nameplate(&self) -> Result<u32> {
        let v = self.req("POST", "/nameplate", None)?.ok("a pairing number")?;
        v.get("nameplate").and_then(Value::as_u64).map(|n| n as u32).context("no nameplate")
    }

    pub fn release(&self, nameplate: u32) {
        let _ = call("DELETE", &format!("{}/v1/nameplate/{nameplate}", self.url), Some(&self.read_key), None, None);
    }

    /// Let holders of the invite whose key this is leave join requests (replaces any earlier one).
    pub fn set_enroll(&self, enroll_key: &str) -> Result<()> {
        self.req("PUT", "/enroll", Some(&json!({ "enroll_hash": key_hash(enroll_key) })))?.ok("the invite").map(drop)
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
        let v = self.req("GET", "/enrollments", None)?.ok("reading join requests")?;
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
}

/// A machine's handle on its hub's box.
pub struct Sender {
    pub url: String,
    pub box_id: String,
    pub machine_id: String,
    send_key: String,
}

pub enum Sent {
    /// Stored; carries receipts that were waiting: [(seq, sealed)].
    Stored(Vec<(i64, Vec<u8>)>),
    /// This machine (or the box) is at its cap: keep the data and try later.
    Full,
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
        call(method, &format!("{}/v1/box/{}{path}", self.url, self.box_id), Some(&self.send_key), Some(&self.machine_id), body)
    }

    pub fn send(&self, sealed: &[u8]) -> Result<Sent> {
        let r = self.req("POST", "/in", Some(&json!({ "data": b64(sealed) })))?;
        if r.status == 507 {
            return Ok(Sent::Full);
        }
        Ok(Sent::Stored(receipts_of(&r.ok("the batch")?)))
    }

    pub fn receipts(&self) -> Result<Vec<(i64, Vec<u8>)>> {
        Ok(receipts_of(&self.req("GET", "/receipts", None)?.ok("reading receipts")?))
    }

    pub fn ack(&self, upto: i64) -> Result<()> {
        self.req("POST", "/receipts/ack", Some(&json!({ "upto": upto })))?.ok("clearing receipts").map(drop)
    }
}

// ---- invites: a machine asking to join --------------------------------------------------------

/// Leave a join request in a box, with the invite's key.
pub fn enroll_post(url: &str, box_id: &str, enroll_key: &str, id: &str, data: &[u8]) -> Result<()> {
    let r = call("POST", &format!("{url}/v1/box/{box_id}/enroll"), Some(enroll_key), None, Some(&json!({ "id": id, "data": b64(data) })))?;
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
    let r = call("GET", &format!("{url}/v1/box/{box_id}/enroll/{id}"), Some(enroll_key), None, None)?;
    anyhow::ensure!(r.status != 404, "the join request expired before the main machine answered");
    let v = r.ok("reading the answer")?;
    Ok(v.get("reply").and_then(Value::as_str).and_then(unb64))
}

// ---- nameplates: the meeting place for pairing across the internet -------------------------

/// Post one pairing message. `side` is "hub" (with the read key) or "joiner" (no key).
pub fn plate_post(url: &str, n: u32, side: &str, key: Option<&str>, msg: &Value) -> Result<Resp> {
    let data = b64(&serde_json::to_vec(msg).expect("serializable"));
    call("POST", &format!("{url}/v1/nameplate/{n}/{side}"), key, None, Some(&json!({ "data": data })))
}

/// The hub's message for one joiner (`to`: the tag the relay gave it).
pub fn plate_post_for(url: &str, n: u32, key: Option<&str>, msg: &Value, to: &str) -> Result<Resp> {
    let data = b64(&serde_json::to_vec(msg).expect("serializable"));
    call("POST", &format!("{url}/v1/nameplate/{n}/hub"), key, None, Some(&json!({ "data": data, "to": to })))
}

/// The joiners' messages after `after`, for the hub: [(i, the joiner's tag, or "" from a relay
/// that doesn't tag, message)]. Tags are 16 hex characters; anything else is dropped.
pub fn plate_get_tagged(url: &str, n: u32, key: Option<&str>, after: i64) -> Result<(u16, Vec<(i64, String, Value)>)> {
    let r = call("GET", &format!("{url}/v1/nameplate/{n}/hub?after={after}"), key, None, None)?;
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
pub fn plate_get(url: &str, n: u32, side: &str, key: Option<&str>, after: i64) -> Result<(u16, Vec<(i64, Value)>)> {
    let r = call("GET", &format!("{url}/v1/nameplate/{n}/{side}?after={after}"), key, None, None)?;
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
        assert_eq!(clean_url("https://relay.tokenhog.dev/").as_deref(), Some("https://relay.tokenhog.dev"));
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
}
