//! Short pairing codes, like `K7QM-4TZP`: typed or read out, not pasted.
//!
//! A join line (`quotavore://host:port/SECRET`) carries a 128-bit secret and the hub's
//! address. A short code carries neither, so:
//!
//! - **Finding the hub:** the joining machine broadcasts `quotavore-v1 find` on the local
//!   network (UDP, the hub's port). A hub answers only while it has an open code, with
//!   its port and name. Nothing about the code is in either packet.
//! - **Agreeing on a key:** SPAKE2 with the code as the password. A short code can't be
//!   brute-forced offline from what crosses the network: each run tests exactly one guess.
//!   Each address (on the relay: each joining address's tag) gets 3 wrong guesses, and the
//!   code is cancelled after 10 in all: 40 random bits, 10 guesses, a stranger's chance is
//!   about 1 in 110 billion. A stranger's guess can't spend the real joiner's tries.
//! - Then the same exchange as a join line: a sealed hello, a sealed per-machine key.
//!
//! One short code is open at a time per hub (a new one cancels the old), so the hub
//! always knows which password to use.
//!
//! **Across the internet** (a hub with a relay): the code gets a number in front, like
//! `42-K7QM-4TZP`. The number is a nameplate on the relay, the meeting place where the two
//! machines leave each other the same SPAKE2 messages instead of finding each other with a
//! broadcast. Only the number reaches the relay; the code is still the password, so the relay
//! sees nothing it could guess from and gets one guess per attempt, like anyone else.

use anyhow::{Context, Result};
use serde_json::{json, Value};
use spake2::{Ed25519Group, Identity, Password, Spake2};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::time::{Duration, Instant};

use crate::rusqlite::{params, Connection, OptionalExtension};
use crate::wire::{self, aad, hex, open_json, seal_json, unhex};

/// Crockford base32: no I, L, O or U, so nothing reads as something else.
const ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
const LEN: usize = 8;
/// Wrong guesses against one code, from everyone, before it is cancelled.
pub const MAX_FAILURES: i64 = 10;
/// Wrong guesses from one address (or relay tag) before it may not try that code again.
pub const MAX_FAILURES_PER_SOURCE: u32 = 3;
pub const FIND: &[u8] = b"quotavore-v1 find";
const ID_JOINER: &[u8] = b"quotavore-v1 joiner";
const ID_HUB: &[u8] = b"quotavore-v1 hub";

/// A fresh code, grouped for reading: `K7QM-4TZP`.
pub fn new_code() -> String {
    let b = wire::random_bytes::<LEN>();
    let s: String = b.iter().map(|x| ALPHABET[(*x & 31) as usize] as char).collect();
    format!("{}-{}", &s[..4], &s[4..])
}

/// Canonical form of what someone typed, or None if it can't be a code.
/// Case, spaces and dashes don't matter; O reads as 0, I and L as 1.
pub fn normalize(s: &str) -> Option<String> {
    let mut out = String::new();
    for ch in s.trim().chars() {
        let c = match ch.to_ascii_uppercase() {
            ' ' | '-' | '_' => continue,
            'O' => '0',
            'I' | 'L' => '1',
            c if ALPHABET.contains(&(c as u8)) && c.is_ascii() => c,
            _ => return None,
        };
        out.push(c);
    }
    (out.len() == LEN).then(|| format!("{}-{}", &out[..4], &out[4..]))
}

/// A code as typed: (its nameplate if it has one, the code in canonical form).
pub fn parse(s: &str) -> Option<(Option<u32>, String)> {
    if let Some(c) = normalize(s) {
        return Some((None, c));
    }
    let (n, rest) = s.trim().split_once(['-', ' '])?;
    let n: u32 = (n.len() <= 4 && n.bytes().all(|b| b.is_ascii_digit())).then(|| n.parse().ok()).flatten()?;
    (n > 0).then_some(())?;
    Some((Some(n), normalize(rest)?))
}

/// Does this look like a short code (rather than a join line)?
pub fn looks_like_code(s: &str) -> bool {
    parse(s).is_some()
}

fn aead_key(shared: &[u8]) -> [u8; 32] {
    wire::derive("pake-key", shared)
}

// ---- hub side -------------------------------------------------------------------------------

/// Open a short code on this hub (cancels any other open one). Returns the code. With a
/// relay, it also works across the internet and has a nameplate in front (`42-K7QM-4TZP`);
/// if the relay can't be reached, it's a code for this network only.
pub fn create(conn: &Connection, name: Option<&str>, ttl_min: i64) -> Result<String> {
    let now = chrono::Utc::now().timestamp();
    conn.execute("UPDATE pairings SET expires_at = ?1 WHERE code IS NOT NULL AND used_at IS NULL AND expires_at > ?1", [now])?;
    let code = new_code();
    // a nameplate lives 10 minutes on the relay; the code doesn't outlive it
    let relay = crate::relay::Owner::from_config(&crate::config::load());
    let plate = relay.as_ref().and_then(|r| r.nameplate().map_err(|e| eprintln!("quotavore: the relay gave no pairing number ({e:#}); this code works on this network only")).ok());
    let ttl_min = if plate.is_some() { ttl_min.min(10) } else { ttl_min };
    conn.execute(
        "INSERT INTO pairings(pairing_id, key_hex, name, created_at, expires_at, code, failures, nameplate) VALUES (?1,'',?2,?3,?4,?5,0,?6)",
        params![format!("code-{}", hex(&wire::random_bytes::<8>())), name.map(crate::net::sanitize_name), now, now.saturating_add(ttl_min.saturating_mul(60)), code, plate],
    )?;
    Ok(match plate {
        Some(n) => format!("{n}-{code}"),
        None => code,
    })
}

/// The open code's nameplate, if it has one: (pairing_id, code, nameplate, expires_at).
pub fn open_plate(conn: &Connection, now: i64) -> Option<(String, String, u32, i64)> {
    conn.query_row(
        "SELECT pairing_id, code, nameplate, expires_at FROM pairings
         WHERE code IS NOT NULL AND nameplate IS NOT NULL AND used_at IS NULL AND expires_at > ?1 AND failures < ?2
         ORDER BY created_at DESC LIMIT 1",
        params![now, MAX_FAILURES], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    ).optional().ok().flatten()
}

/// The open code, if any: (pairing_id, code).
pub fn open_code(conn: &Connection, now: i64) -> Option<(String, String)> {
    conn.query_row(
        "SELECT pairing_id, code FROM pairings WHERE code IS NOT NULL AND used_at IS NULL AND expires_at > ?1 AND failures < ?2
         ORDER BY created_at DESC LIMIT 1",
        params![now, MAX_FAILURES], |r| Ok((r.get(0)?, r.get(1)?)),
    ).optional().ok().flatten()
}

/// A wrong guess against `pairing_id`; the tenth cancels the code.
pub fn failed(conn: &Connection, pairing_id: &str, now: i64) {
    let _ = conn.execute(
        "UPDATE pairings SET failures = failures + 1,
                expires_at = CASE WHEN failures + 1 >= ?3 THEN ?2 ELSE expires_at END
         WHERE pairing_id = ?1",
        params![pairing_id, now, MAX_FAILURES],
    );
}

/// The hub's half of SPAKE2 for the joiner's first message: (our message, sealing key).
pub fn hub_exchange(code: &str, joiner_msg: &[u8]) -> Option<(Vec<u8>, [u8; 32])> {
    let (state, msg) = Spake2::<Ed25519Group>::start_b(&Password::new(code.as_bytes()), &Identity::new(ID_JOINER), &Identity::new(ID_HUB));
    let shared = state.finish(joiner_msg).ok()?;
    Some((msg, aead_key(&shared)))
}

/// The joining side of SPAKE2: its first message, then the sealing key from the hub's answer.
pub struct JoinerPake(Spake2<Ed25519Group>);

impl JoinerPake {
    pub fn start(code: &str) -> (Self, Vec<u8>) {
        let (state, msg) = Spake2::<Ed25519Group>::start_a(&Password::new(code.as_bytes()), &Identity::new(ID_JOINER), &Identity::new(ID_HUB));
        (Self(state), msg)
    }

    pub fn finish(self, theirs: &[u8]) -> Result<[u8; 32]> {
        Ok(aead_key(&self.0.finish(theirs).map_err(|e| anyhow::anyhow!("key exchange failed: {e:?}"))?))
    }
}

/// Answer `quotavore-v1 find` broadcasts while a code is open. Runs until `stop` is set.
pub fn responder(sock: UdpSocket, conn: Connection, port: u16, name: String, stop: std::sync::Arc<std::sync::atomic::AtomicBool>) {
    let _ = sock.set_read_timeout(Some(Duration::from_millis(400)));
    let mut buf = [0u8; 64];
    while !stop.load(std::sync::atomic::Ordering::Relaxed) {
        let Ok((n, from)) = sock.recv_from(&mut buf) else { continue };
        if &buf[..n] != FIND || open_code(&conn, chrono::Utc::now().timestamp()).is_none() {
            continue;
        }
        let reply = json!({ "service": wire::HUB_SERVICE, "protocol": wire::PROTOCOL, "port": port, "name": name });
        let _ = sock.send_to(reply.to_string().as_bytes(), from);
    }
}

// ---- joining side ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub struct Found {
    pub base: String,
    pub name: String,
}

/// Hubs on this network that have a code open, nearest first.
pub fn discover(port: u16, wait: Duration) -> Vec<Found> {
    let Ok(sock) = UdpSocket::bind("0.0.0.0:0") else { return vec![] };
    let _ = sock.set_broadcast(true);
    let _ = sock.set_read_timeout(Some(Duration::from_millis(150)));
    let mut targets: Vec<SocketAddr> = vec![SocketAddr::new(IpAddr::V4(Ipv4Addr::BROADCAST), port),
                                            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port)];
    for i in if_addrs::get_if_addrs().unwrap_or_default() {
        if let if_addrs::IfAddr::V4(v4) = &i.addr {
            if let Some(b) = v4.broadcast.filter(|_| !v4.ip.is_loopback()) {
                targets.push(SocketAddr::new(IpAddr::V4(b), port));
            }
        }
    }
    targets.dedup();
    let mut found: Vec<Found> = Vec::new();
    // one answer per address: a machine answering from many ports (or claiming many) gets one try
    let mut heard: std::collections::HashSet<IpAddr> = std::collections::HashSet::new();
    let start = Instant::now();
    let mut sent = 0;
    let mut buf = [0u8; 512];
    while start.elapsed() < wait {
        // send three times: a single datagram can be lost
        if sent < 3 && start.elapsed() >= wait / 4 * sent {
            for t in &targets {
                let _ = sock.send_to(FIND, t);
            }
            sent += 1;
        }
        if let Ok((n, from)) = sock.recv_from(&mut buf) {
            let Ok(v) = serde_json::from_slice::<Value>(&buf[..n]) else { continue };
            if v.get("service").and_then(Value::as_str) != Some(wire::HUB_SERVICE) {
                continue;
            }
            if found.len() >= MAX_FOUND || !heard.insert(from.ip()) {
                continue;
            }
            let p = v.get("port").and_then(Value::as_u64).filter(|&p| (1..=65_535).contains(&p)).unwrap_or(port as u64);
            let base = format!("http://{}", crate::net::host_port(&from.ip().to_string(), p as u16));
            found.push(Found { base, name: v.get("name").and_then(Value::as_str).unwrap_or("").chars().take(64).collect() });
        }
    }
    // a hub on this machine also answers on loopback: keep that only if nothing else answered
    if found.len() > 1 {
        found.retain(|f| !f.base.starts_with("http://127.0.0.1:"));
    }
    found
}

/// Answers kept from one search: a flood of answers only slows the joiner down.
const MAX_FOUND: usize = 16;

pub enum Attempt {
    /// paired: the hub's sealed reply, opened
    Paired(Value),
    /// that hub has a different code (or ours was mistyped)
    WrongCode,
}

fn post(url: &str, header: (&str, &str), body: &[u8]) -> Result<(u16, Vec<u8>)> {
    crate::net::request_url("POST", url, &[header], body, Duration::from_secs(15))
}

/// Try `code` against one hub.
pub fn try_hub(base: &str, code: &str, hello: &Value) -> Result<Attempt> {
    let code = normalize(code).unwrap_or_else(|| code.to_owned());
    let (state, msg) = JoinerPake::start(&code);
    let (status, body) = post(&format!("{base}/v1/pake"), ("X-Quotavore-Pake", "start"), json!({ "msg": hex(&msg) }).to_string().as_bytes())?;
    if status == 403 {
        return Ok(Attempt::WrongCode); // no open code there
    }
    if status == 429 {
        anyhow::bail!("{}", String::from_utf8_lossy(&body)); // this machine's tries are used up, or the hub is busy
    }
    anyhow::ensure!(status == 200, "the hub answered {status}: {}", String::from_utf8_lossy(&body));
    let v: Value = serde_json::from_slice(&body).context("unexpected answer from the hub")?;
    let session = v.get("session").and_then(Value::as_str).context("no session")?.to_owned();
    let theirs = v.get("msg").and_then(Value::as_str).and_then(unhex).context("no key message")?;
    let key = state.finish(&theirs)?;
    let now = chrono::Utc::now().timestamp();
    let (status, body) = post(&format!("{base}/v1/pair"), ("X-Quotavore-Pake", &session), &seal_json(&key, &aad("pair", &session), hello, now))?;
    if status == 403 {
        return Ok(Attempt::WrongCode);
    }
    anyhow::ensure!(status == 200, "the hub answered {status}: {}", String::from_utf8_lossy(&body));
    let reply = open_json(&key, &aad("pair-ok", &session), &body, now).context("the hub's reply failed authentication")?;
    Ok(Attempt::Paired(reply))
}

/// What this machine says about itself when it pairs.
pub fn hello(name: &str) -> Value {
    json!({ "name": name, "os": std::env::consts::OS, "arch": std::env::consts::ARCH, "version": env!("CARGO_PKG_VERSION") })
}

/// Save a hub's pairing reply as this machine's hub. Returns (this machine's name, hub name).
/// A hub with a relay says so in the reply; this machine then sends there first, starting with
/// its last 3 days only.
pub fn remember(base: &str, reply: &Value) -> Result<(String, String)> {
    let got = |k: &str| reply.get(k).and_then(Value::as_str).map(str::to_owned);
    let (mid, key, my_name) = (got("machine_id").context("no id")?, got("key").context("no key")?, got("name").context("no name")?);
    // names come from the other side: keep them to plain names
    let my_name = crate::net::sanitize_name(&my_name);
    let hub_name = got("hub").map(|h| crate::net::sanitize_name(&h));
    let mut cfg = crate::config::load();
    let urls = wire::clean_urls(reply.get("urls"));
    let base = if base.is_empty() { urls.first().cloned().unwrap_or_default() } else { base.to_owned() };
    cfg["hub"] = json!({ "url": base, "machine_id": mid, "key": key, "hub_name": hub_name, "urls": urls });
    if let Some((url, bx)) = crate::relay::from_value(reply.get("relay")) {
        cfg["hub"]["relay"] = json!({ "url": url, "box": bx });
        cfg["hub"]["since"] = json!(chrono::Utc::now().timestamp() - crate::relay::FIRST_SYNC_S);
    }
    cfg["machine"] = Value::String(my_name.clone());
    crate::config::save(&cfg)?;
    Ok((my_name, hub_name.unwrap_or_default()))
}

/// The address to save after pairing with a hub found by broadcast: the one reached if the hub's
/// sealed reply lists it, else the first it lists (anything on the network can answer a broadcast,
/// and pass the exchange on to the real hub).
pub fn kept_address(reached: &str, reply: &Value) -> String {
    let urls = wire::clean_urls(reply.get("urls"));
    let same = |u: &String| u.trim_end_matches('/') == reached.trim_end_matches('/');
    if urls.is_empty() || urls.iter().any(same) {
        return reached.to_owned();
    }
    urls[0].clone()
}

pub struct Joined {
    pub machine: String,
    pub hub: String,
    pub base: String,
}

/// The relay a joining machine meets its hub at: `relay`, else `$QUOTAVORE_RELAY`, else the default.
pub fn relay_url(relay: Option<&str>) -> Result<String> {
    let u = relay.map(str::to_owned).or_else(|| std::env::var("QUOTAVORE_RELAY").ok().filter(|s| !s.is_empty()))
        .unwrap_or_else(|| crate::relay::DEFAULT_URL.to_owned());
    crate::relay::clean_url(&u).with_context(|| format!("{u} isn't a relay address (https://host)"))
}

/// The joining side of a code with a nameplate: the same SPAKE2 exchange as on a network,
/// with the relay passing the messages. Every call of one attempt carries the same tag
/// (`X-Joiner`), so the relay counts this attempt's turns, not its address's.
pub fn try_relay(url: &str, n: u32, code: &str, hello: &Value) -> Result<Attempt> {
    use crate::relay::{b64, plate_get, plate_post, unb64};
    let tag = crate::relay::joiner_tag();
    let wait = |after: i64| -> Result<(i64, Value)> {
        let t0 = Instant::now();
        while t0.elapsed() < Duration::from_secs(90) {
            let (status, msgs) = plate_get(url, n, "joiner", None, Some(&tag), after)?;
            anyhow::ensure!(status != 404, "that code has expired: create a new one on the main machine");
            anyhow::ensure!(status == 200, "the relay answered {status}");
            if let Some(m) = msgs.into_iter().next() {
                return Ok(m);
            }
            std::thread::sleep(Duration::from_millis(1500));
        }
        anyhow::bail!("the main machine didn't answer through the relay: is Quotavore running there?")
    };
    let post = |msg: Value| -> Result<()> {
        let r = plate_post(url, n, "joiner", None, Some(&tag), &msg)?;
        match r.status {
            200 | 201 => Ok(()),
            404 => anyhow::bail!("no such code: check the number in front, or create a new code on the main machine"),
            s => anyhow::bail!("the relay refused the code ({s}): it may have been used already"),
        }
    };
    let (state, msg) = JoinerPake::start(code);
    post(json!({ "t": "pake", "msg": hex(&msg) }))?;
    let (i, m) = wait(0)?;
    let theirs = m.get("msg").and_then(Value::as_str).and_then(unhex).filter(|_| m.get("t").and_then(Value::as_str) == Some("pake"))
        .context("unexpected answer from the main machine")?;
    let key = state.finish(&theirs)?;
    let id = n.to_string();
    post(json!({ "t": "hello", "sealed": b64(&seal_json(&key, &aad("pair", &id), hello, chrono::Utc::now().timestamp())) }))?;
    let (_, m) = wait(i)?;
    match m.get("t").and_then(Value::as_str) {
        Some("reply") => {
            let sealed = m.get("sealed").and_then(Value::as_str).and_then(unb64).context("empty reply")?;
            let reply = open_json(&key, &aad("pair-ok", &id), &sealed, chrono::Utc::now().timestamp())
                .context("the hub's reply failed authentication")?;
            Ok(Attempt::Paired(reply))
        }
        _ => Ok(Attempt::WrongCode),
    }
}

/// Join with a short code: find the hub (or use `host`), agree on a key, save the pairing.
/// A code with a nameplate (`42-K7QM-4TZP`) meets the hub at the relay first; the network is
/// the fallback.
pub fn join(code: &str, name: Option<String>, host: Option<&str>, relay: Option<&str>) -> Result<Joined> {
    let (plate, code) = parse(code).context("that isn't a pairing code: it has 8 letters and digits, like K7QM-4TZP (or 42-K7QM-4TZP)")?;
    let me = name.clone().unwrap_or_else(crate::config::machine_name);
    let mut relay_err = None;
    if let (Some(n), None) = (plate, host) {
        let url = relay_url(relay)?;
        match try_relay(&url, n, &code, &hello(&me)) {
            Ok(Attempt::Paired(reply)) => {
                let (machine, hub) = remember("", &reply)?;
                return Ok(Joined { machine, hub, base: url });
            }
            Ok(Attempt::WrongCode) => anyhow::bail!("the code didn't match: check it, or create a new one on the main machine (each machine gets 3 tries)"),
            Err(e) => relay_err = Some(e),
        }
    }
    let hubs: Vec<String> = match host {
        Some(h) => vec![if h.contains("://") { h.trim_end_matches('/').to_owned() } else { format!("http://{}", crate::net::host_port(h, wire::DEFAULT_PORT)) }],
        None => discover(wire::DEFAULT_PORT, Duration::from_millis(1500)).into_iter().map(|f| f.base).collect(),
    };
    if hubs.is_empty() {
        if let Some(e) = relay_err {
            return Err(e);
        }
    }
    anyhow::ensure!(!hubs.is_empty(),
        "no Quotavore with an open code answered on this network. Check that both machines are on the same network \
         and the code is still showing on the main machine. If they're on different networks, or the main machine's \
         firewall blocks it, use the join line it shows instead (quotavore join 'quotavore://…'), or pass --host <its address>");
    let mut last = None;
    for base in &hubs {
        match try_hub(base, &code, &hello(&me)) {
            Ok(Attempt::Paired(reply)) => {
                // a hub found by broadcast is only where something answered: keep that address only
                // if the hub's sealed reply names it, else one it named (a typed --host is kept)
                let base = if host.is_some() { base.clone() } else { kept_address(base, &reply) };
                let (machine, hub) = remember(&base, &reply)?;
                return Ok(Joined { machine, hub, base });
            }
            Ok(Attempt::WrongCode) => last = Some(anyhow::anyhow!("the code didn't match: check it, or create a new one on the main machine (each machine gets 3 tries)")),
            Err(e) => last = Some(e.context(format!("could not pair with {base}"))),
        }
    }
    Err(last.unwrap())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_read_forgivingly() {
        let c = new_code();
        assert_eq!(c.len(), 9);
        assert_eq!(normalize(&c).as_deref(), Some(c.as_str()));
        assert_eq!(normalize(" k7qm 4tzp ").as_deref(), Some("K7QM-4TZP"));
        assert_eq!(normalize("ko1l-ioo0").as_deref(), Some("K011-1000"));
        assert!(normalize("K7QM-4TZ").is_none());
        assert!(normalize("K7QM-4TZU").is_none());
        assert!(!looks_like_code("quotavore://10.0.0.2:47800/ABCDEFGHJKMNPQRSTVWXYZ234"));
        assert_eq!(parse("K7QM-4TZP"), Some((None, "K7QM-4TZP".into())));
        assert_eq!(parse(" 42-k7qm-4tzp"), Some((Some(42), "K7QM-4TZP".into())));
        assert_eq!(parse("9999 K7QM 4TZP"), Some((Some(9999), "K7QM-4TZP".into())));
        assert_eq!(parse("1234-5678"), Some((None, "1234-5678".into())));
        assert!(parse("0-K7QM-4TZP").is_none());
        assert!(parse("12345-K7QM-4TZP").is_none());
        assert!(parse("42-K7QM-4TZ").is_none());
    }

    #[test]
    fn same_code_same_key_wrong_code_no_key() {
        let code = "K7QM-4TZP";
        let (a, msg_a) = JoinerPake::start(code);
        let (msg_b, hub_key) = hub_exchange(code, &msg_a).unwrap();
        assert_eq!(a.finish(&msg_b).unwrap(), hub_key);

        let (a, msg_a) = Spake2::<Ed25519Group>::start_a(&Password::new(b"K7QM-4TZQ"), &Identity::new(ID_JOINER), &Identity::new(ID_HUB));
        let (msg_b, hub_key) = hub_exchange(code, &msg_a).unwrap();
        let k = aead_key(&a.finish(&msg_b).unwrap());
        assert_ne!(k, hub_key);
        let sealed = seal_json(&k, &aad("pair", "s"), &json!({"x": 1}), 0);
        assert!(open_json(&hub_key, &aad("pair", "s"), &sealed, 0).is_none());
    }

    #[test]
    fn a_hub_found_by_broadcast_is_saved_at_an_address_it_names() {
        let reply = json!({ "urls": ["http://192.168.1.20:47800", "http://100.64.0.3:47800"] });
        assert_eq!(kept_address("http://192.168.1.20:47800", &reply), "http://192.168.1.20:47800");
        // something else on the network answered and passed the exchange on: not saved
        assert_eq!(kept_address("http://192.168.1.66:47800", &reply), "http://192.168.1.20:47800");
        // a hub that names no address: the one reached is all there is
        assert_eq!(kept_address("http://192.168.1.20:47800", &json!({})), "http://192.168.1.20:47800");
    }

    #[test]
    fn one_open_code_and_ten_strikes() {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(crate::db::SCHEMA).unwrap();
        crate::db::migrate(&c).unwrap();
        let now = chrono::Utc::now().timestamp();
        let first = create(&c, Some("box"), 15).unwrap();
        let second = create(&c, None, 15).unwrap();
        let (id, open) = open_code(&c, now + 1).unwrap();
        assert_eq!(open, second);
        assert_ne!(first, second);
        for _ in 1..MAX_FAILURES {
            failed(&c, &id, now);
        }
        assert!(open_code(&c, now).is_some());
        failed(&c, &id, now);
        assert!(open_code(&c, now).is_none());
    }
}
