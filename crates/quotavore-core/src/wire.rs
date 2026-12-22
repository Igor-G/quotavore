//! Wire protocol between agents and the hub ("quotavore-v1").
//!
//! Model (same idea as magic-wormhole, without the PAKE because the code is
//! pasted, not typed, so it can carry a full-strength secret):
//!
//! 1. The hub mints a one-time 128-bit pairing secret and shows a join line:
//!    `quotavore://<host>:<port>/<SECRET>`. The secret never crosses the network.
//! 2. Both sides derive `pairing_id` (public lookup handle) and `pairing_key`
//!    from it. The joining agent sends a sealed hello; the hub answers with a
//!    sealed per-machine 256-bit key. A sniffer sees only ciphertext; anyone
//!    without the secret can neither read nor forge either message.
//! 3. Every later batch is sealed with that machine key.
//!
//! Sealing: XChaCha20-Poly1305 (AEAD, random 192-bit nonce per message). The
//! AAD binds each message to its purpose and machine, and the plaintext carries
//! a timestamp so stale captures are rejected. Replays inside the window are
//! harmless by design: every import is an idempotent upsert.
//!
//! No certificates, so nothing breaks when the laptop's IP address changes.

use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

pub const PROTOCOL: &str = "quotavore-v1";
/// What `/v1/health` and the network search answer with, to say "a hub is here".
pub const HUB_SERVICE: &str = "quotavore-hub";
pub const DEFAULT_PORT: u16 = 47800;
/// Reject sealed messages whose timestamp is further than this from our clock.
pub const MAX_SKEW_S: i64 = 600;

pub fn random_bytes<const N: usize>() -> [u8; N] {
    let mut b = [0u8; N];
    getrandom::fill(&mut b).expect("OS random number generator unavailable");
    b
}

/// SHA-256 as `sha256sum` prints it.
pub fn sha256_hex(b: &[u8]) -> String {
    hex(&Sha256::digest(b))
}

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

pub fn unhex(s: &str) -> Option<Vec<u8>> {
    if s.len() % 2 != 0 {
        return None;
    }
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok()).collect()
}

pub fn key_from_hex(s: &str) -> Option<[u8; 32]> {
    unhex(s)?.try_into().ok()
}

const B32: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";

/// RFC 4648 base32, no padding. Case-insensitive on decode; easy to paste.
pub fn b32(data: &[u8]) -> String {
    let mut out = String::new();
    let (mut buf, mut bits) = (0u32, 0u32);
    for &b in data {
        buf = (buf << 8) | b as u32;
        bits += 8;
        while bits >= 5 {
            out.push(B32[((buf >> (bits - 5)) & 31) as usize] as char);
            bits -= 5;
        }
    }
    if bits > 0 {
        out.push(B32[((buf << (5 - bits)) & 31) as usize] as char);
    }
    out
}

pub fn unb32(s: &str) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let (mut buf, mut bits) = (0u32, 0u32);
    for c in s.trim().chars().filter(|c| *c != '-') {
        let v = B32.iter().position(|&x| x as char == c.to_ascii_uppercase())? as u32;
        buf = (buf << 5) | v;
        bits += 5;
        if bits >= 8 {
            out.push((buf >> (bits - 8)) as u8);
            bits -= 8;
        }
    }
    Some(out)
}

pub fn derive(label: &str, secret: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(PROTOCOL.as_bytes());
    h.update([0]);
    h.update(label.as_bytes());
    h.update([0]);
    h.update(secret);
    h.finalize().into()
}

/// Hub addresses from a sealed message, kept only if they are plain http(s) addresses:
/// at most 8, no credentials, nothing but a host and port. Sealing already proves the hub
/// sent them; this keeps a buggy or odd value from ever being dialled.
pub fn clean_urls(v: Option<&Value>) -> Vec<String> {
    let ok = |u: &str| {
        let rest = u.strip_prefix("https://").or_else(|| u.strip_prefix("http://"));
        rest.is_some_and(|r| {
            let r = r.trim_end_matches('/');
            !r.is_empty() && u.len() <= 200
                && r.chars().all(|c| c.is_ascii_alphanumeric() || ".-:[]".contains(c))
        })
    };
    v.and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).filter(|u| ok(u)).take(8).map(str::to_owned).collect()).unwrap_or_default()
}

pub struct Pairing {
    pub secret: [u8; 16],
}

impl Pairing {
    pub fn new() -> Self {
        Self { secret: random_bytes() }
    }
    pub fn id(&self) -> String {
        hex(&derive("pairing-id", &self.secret)[..8])
    }
    pub fn key(&self) -> [u8; 32] {
        derive("pairing-key", &self.secret)
    }
    /// `host:port` (plain HTTP) -> `quotavore://host:port/SECRET`;
    /// `https://host` (a public tunnel) -> `quotavores://host/SECRET`.
    pub fn join_url(&self, addr: &str) -> String {
        let addr = addr.trim_end_matches('/');
        match addr.strip_prefix("https://") {
            Some(h) => format!("quotavores://{h}/{}", b32(&self.secret)),
            None => format!("quotavore://{}/{}", addr.trim_start_matches("http://"), b32(&self.secret)),
        }
    }
    /// Parse a join line -> (hub base URL, pairing).
    pub fn parse(url: &str) -> Option<(String, Self)> {
        let url = url.trim();
        let (scheme, rest) = match url.strip_prefix("quotavores://") {
            Some(r) => ("https", r),
            None => ("http", url.strip_prefix("quotavore://")?),
        };
        let (host, secret) = rest.split_once('/')?;
        let secret: [u8; 16] = unb32(secret.trim_end_matches('/'))?.try_into().ok()?;
        (!host.is_empty()).then(|| (format!("{scheme}://{host}"), Self { secret }))
    }
}

impl Default for Pairing {
    fn default() -> Self {
        Self::new()
    }
}

pub fn seal(key: &[u8; 32], aad: &[u8], plain: &[u8]) -> Vec<u8> {
    let cipher = XChaCha20Poly1305::new_from_slice(key).expect("32-byte key");
    let nonce_bytes: [u8; 24] = random_bytes();
    let nonce = XNonce::from(nonce_bytes);
    let ct = cipher.encrypt(&nonce, Payload { msg: plain, aad }).expect("encryption cannot fail");
    let mut out = nonce_bytes.to_vec();
    out.extend_from_slice(&ct);
    out
}

pub fn open(key: &[u8; 32], aad: &[u8], sealed: &[u8]) -> Option<Vec<u8>> {
    if sealed.len() < 24 + 16 {
        return None;
    }
    let cipher = XChaCha20Poly1305::new_from_slice(key).ok()?;
    let nonce_bytes: [u8; 24] = sealed[..24].try_into().ok()?;
    cipher.decrypt(&XNonce::from(nonce_bytes), Payload { msg: &sealed[24..], aad }).ok()
}

pub fn seal_json(key: &[u8; 32], aad: &[u8], body: &Value, now_s: i64) -> Vec<u8> {
    let env = json!({ "ts": now_s, "body": body });
    seal(key, aad, &serde_json::to_vec(&env).expect("serializable"))
}

pub fn open_json(key: &[u8; 32], aad: &[u8], sealed: &[u8], now_s: i64) -> Option<Value> {
    let mut env: Value = serde_json::from_slice(&open(key, aad, sealed)?).ok()?;
    let ts = env.get("ts")?.as_i64()?;
    if now_s.abs_diff(ts) > MAX_SKEW_S as u64 {
        return None;
    }
    // moved out, not copied: a batch can be large
    env.get_mut("body").map(Value::take)
}

/// Largest plaintext a compressed message may expand to. Senders keep batches to half of it.
pub const MAX_PLAIN: u64 = 16 * 1024 * 1024;

/// Like `seal_json`, but zstd-compressed first: for messages that wait in the relay, where
/// size counts against a cap. Readers tell the two apart by the first byte (`{` is JSON).
pub fn seal_json_z(key: &[u8; 32], aad: &[u8], body: &Value, now_s: i64) -> Vec<u8> {
    let env = serde_json::to_vec(&json!({ "ts": now_s, "body": body })).expect("serializable");
    seal(key, aad, &zstd::bulk::compress(&env, 3).expect("compression cannot fail"))
}

/// Open a message that may have waited in the relay for days: no freshness check here (the hub
/// refuses batches sealed more than 8 days ago, and ones that bring nothing past its marks).
/// Takes compressed or plain JSON. Returns (the sender's timestamp, body).
pub fn open_json_relayed(key: &[u8; 32], aad: &[u8], sealed: &[u8]) -> Option<(i64, Value)> {
    let plain = open(key, aad, sealed)?;
    let mut env: Value = if plain.first() == Some(&b'{') {
        serde_json::from_slice(&plain).ok()?
    } else {
        use std::io::Read;
        let mut out = Vec::new();
        // one byte over the limit tells "too large" from "exactly the limit"
        zstd::stream::read::Decoder::new(&plain[..]).ok()?.take(MAX_PLAIN + 1).read_to_end(&mut out).ok()?;
        if out.len() as u64 > MAX_PLAIN {
            return None;
        }
        drop(plain);
        serde_json::from_slice(&out).ok()?
    };
    let ts = env.get("ts")?.as_i64()?;
    Some((ts, env.get_mut("body").map(Value::take)?))
}

// ---- forward secrecy for join lines ----
//
// A join line carries a secret key, and pairing over it is sealed with that key. A join line can
// end up somewhere it lingers (shell history, a chat). So that a copy found later can't open a
// recorded pairing, the joiner also sends a one-time X25519 public key, the hub answers with its
// own, and the machine's key travels sealed with a key from both: the line's secret AND the
// one-time exchange, whose private halves are gone once pairing ends.

fn fs_key(shared: &[u8; 32], joiner: &[u8; 32], hub: &[u8; 32], line: &[u8; 32]) -> [u8; 32] {
    let mut m = Vec::with_capacity(128);
    for part in [shared, joiner, hub, line] {
        m.extend_from_slice(part);
    }
    derive("pair-fs", &m)
}

/// The joiner's one-time key pair: (private, public as hex for the hello).
pub fn fs_offer() -> ([u8; 32], String) {
    let mine: [u8; 32] = random_bytes();
    let public = x25519_dalek::PublicKey::from(&x25519_dalek::StaticSecret::from(mine));
    (mine, hex(public.as_bytes()))
}

/// Is a joiner's one-time key usable (32 bytes, not a low-order point)? Checked before anything
/// is spent on the pairing.
pub fn fs_check(joiner_hex: &str) -> bool {
    let Some(joiner) = unhex(joiner_hex).and_then(|b| <[u8; 32]>::try_from(b).ok()) else { return false };
    x25519_dalek::StaticSecret::from(random_bytes::<32>()).diffie_hellman(&x25519_dalek::PublicKey::from(joiner)).was_contributory()
}

/// The hub's side: seal `secret` (the machine's key) for the joiner that offered `joiner_hex`.
/// Returns (the hub's one-time public key, the sealed secret), both hex; None if the offer is bad.
pub fn fs_wrap(line: &[u8; 32], id: &str, joiner_hex: &str, secret: &[u8]) -> Option<(String, String)> {
    let joiner: [u8; 32] = unhex(joiner_hex)?.try_into().ok()?;
    let ours = x25519_dalek::StaticSecret::from(random_bytes::<32>());
    let hub = x25519_dalek::PublicKey::from(&ours).to_bytes();
    let shared = ours.diffie_hellman(&x25519_dalek::PublicKey::from(joiner));
    if !shared.was_contributory() {
        return None;
    }
    let k = fs_key(shared.as_bytes(), &joiner, &hub, line);
    Some((hex(&hub), hex(&seal(&k, &aad("pair-key", id), secret))))
}

/// The joiner's side: open what `fs_wrap` sealed.
pub fn fs_unwrap(line: &[u8; 32], id: &str, mine: &[u8; 32], hub_hex: &str, sealed_hex: &str) -> Option<Vec<u8>> {
    let hub: [u8; 32] = unhex(hub_hex)?.try_into().ok()?;
    let secret = x25519_dalek::StaticSecret::from(*mine);
    let joiner = x25519_dalek::PublicKey::from(&secret).to_bytes();
    let shared = secret.diffie_hellman(&x25519_dalek::PublicKey::from(hub));
    if !shared.was_contributory() {
        return None;
    }
    open(&fs_key(shared.as_bytes(), &joiner, &hub, line), &aad("pair-key", id), &unhex(sealed_hex)?)
}

/// AAD labels: bind each message to its purpose and to who it is for.
pub fn aad(kind: &str, id: &str) -> Vec<u8> {
    format!("{PROTOCOL}:{kind}:{id}").into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relayed_messages_open_compressed_or_plain_at_any_age() {
        let k = [7u8; 32];
        let a = aad("ingest", "m1");
        let body = json!({ "tables": { "requests": vec![json!({"x": "y".repeat(50)}); 200] }, "batch": 3 });
        let z = seal_json_z(&k, &a, &body, 1_000);
        let plain = seal_json(&k, &a, &body, 1_000);
        assert!(z.len() * 5 < plain.len(), "compressed {} vs {}", z.len(), plain.len());
        assert_eq!(open_json_relayed(&k, &a, &z), Some((1_000, body.clone())));
        assert_eq!(open_json_relayed(&k, &a, &plain), Some((1_000, body)));
        assert!(open_json_relayed(&k, &aad("ingest", "m2"), &z).is_none());
    }

    #[test]
    fn join_line_keys_need_the_one_time_exchange_too() {
        let line = [9u8; 32];
        let (mine, offer) = fs_offer();
        let (hub, sealed) = fs_wrap(&line, "p1", &offer, b"machine-key").unwrap();
        assert_eq!(fs_unwrap(&line, "p1", &mine, &hub, &sealed).as_deref(), Some(&b"machine-key"[..]));
        // the line alone (a copy found later) doesn't open it, nor does another pairing's id
        let (other, _) = fs_offer();
        assert!(fs_unwrap(&line, "p1", &other, &hub, &sealed).is_none());
        assert!(fs_unwrap(&line, "p2", &mine, &hub, &sealed).is_none());
        assert!(fs_unwrap(&[8u8; 32], "p1", &mine, &hub, &sealed).is_none());
        // a low-order point is refused, and can be told before pairing
        assert!(fs_wrap(&line, "p1", &hex(&[0u8; 32]), b"x").is_none());
        assert!(!fs_check(&hex(&[0u8; 32])) && !fs_check("abcd") && fs_check(&offer));
    }

    #[test]
    fn base32_roundtrip() {
        for n in 0..40 {
            let data: Vec<u8> = (0..n).map(|i| (i * 37 + 11) as u8).collect();
            assert_eq!(unb32(&b32(&data)).unwrap(), data);
        }
        assert_eq!(b32(b"foobar"), "MZXW6YTBOI"); // RFC 4648 test vector
        assert_eq!(unb32("mzxw6ytboi").unwrap(), b"foobar"); // case-insensitive
    }

    #[test]
    fn join_url_roundtrip() {
        let p = Pairing::new();
        let url = p.join_url("192.168.1.20:47800");
        let (host, q) = Pairing::parse(&url).unwrap();
        assert_eq!(host, "http://192.168.1.20:47800");
        assert_eq!(q.secret, p.secret);
        // a public tunnel address keeps https
        let pub_url = p.join_url("https://abc.ngrok-free.app/");
        assert!(pub_url.starts_with("quotavores://abc.ngrok-free.app/"), "{pub_url}");
        assert_eq!(Pairing::parse(&pub_url).unwrap().0, "https://abc.ngrok-free.app");
        assert_eq!(Pairing::parse(&p.join_url("http://bore.pub:4242")).unwrap().0, "http://bore.pub:4242");
        assert_eq!(q.id(), p.id());
        assert!(Pairing::parse("http://x/y").is_none());
        assert!(Pairing::parse("quotavore://host/TOOSHORT").is_none());
        let urls = clean_urls(Some(&json!(["http://10.0.0.2:47800", "https://hub.example.com/", "file:///etc/passwd",
                                           "http://user:pw@evil.example", "https://evil.example/path?x", "javascript:alert(1)", 7])));
        assert_eq!(urls, ["http://10.0.0.2:47800", "https://hub.example.com/"]);
    }

    #[test]
    fn seal_open_and_tamper_detection() {
        let k: [u8; 32] = random_bytes();
        let a = aad("ingest", "m1");
        let s = seal(&k, &a, b"hello");
        assert_eq!(open(&k, &a, &s).unwrap(), b"hello");
        // wrong key, wrong purpose/machine, flipped bit: all rejected
        assert!(open(&random_bytes(), &a, &s).is_none());
        assert!(open(&k, &aad("ingest", "m2"), &s).is_none());
        assert!(open(&k, &aad("pair", "m1"), &s).is_none());
        let mut t = s.clone();
        t[30] ^= 1;
        assert!(open(&k, &a, &t).is_none());
        // two seals of the same message differ (random nonce)
        assert_ne!(seal(&k, &a, b"hello"), s);
    }

    #[test]
    fn stale_messages_rejected() {
        let k: [u8; 32] = random_bytes();
        let a = aad("ingest", "m1");
        let s = seal_json(&k, &a, &json!({"x": 1}), 1_000_000);
        assert_eq!(open_json(&k, &a, &s, 1_000_100).unwrap()["x"], 1);
        assert!(open_json(&k, &a, &s, 1_000_000 + MAX_SKEW_S + 1).is_none());
        // a timestamp at the end of the range doesn't overflow
        let s = seal_json(&k, &a, &json!({"x": 1}), i64::MIN);
        assert!(open_json(&k, &a, &s, i64::MAX).is_none());
    }
}
