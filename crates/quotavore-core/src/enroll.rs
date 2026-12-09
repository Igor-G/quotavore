//! Joining without a code: an invite.
//!
//! The main machine (the hub) makes one invite and you add it to your claude.ai account once, as a
//! small private skill. Claude Code copies your account's skills to every machine you sign in on,
//! so a new machine with Quotavore finds the invite there and joins by itself.
//!
//! What an invite holds: the relay and box to meet at, the hub's public key (X25519), a 256-bit
//! secret, and the Claude account the hub runs under. It lets its holder *ask to join*, and
//! nothing else: machines only ever send, so a machine that joined can't read anything from the
//! hub or from other machines.
//!
//! The exchange, through the relay:
//! 1. The machine makes a one-time key pair and seals its hello (name, OS, Claude account) with a
//!    key from X25519(its one-time key, the hub's public key), mixed with the invite's secret. It
//!    leaves that under a random 128-bit ID in the hub's box, with a key derived from the secret
//!    (so only invite holders can leave requests, and only one per ID).
//! 2. The hub opens it (only the hub's private key can), checks it, adds the machine and answers
//!    under the same ID with the machine's key, sealed the same way. Only the machine that asked
//!    can open that.
//!
//! So the relay sees neither the hello nor the answer, someone with the invite but not the
//! hub's private key can't pose as the hub, and someone watching can't read either side, even
//! with the invite.
//!
//! A machine joins by itself, with no question asked, when it finds an invite for the Claude
//! account it's signed in with. Invites are only looked for where claude.ai's skills arrive.
//! Whoever writes an invite picks its hub, and the account in it is whatever its writer put
//! there, so someone who can put a skill on the user's account (an organisation's admin) could
//! point a machine at their own hub. The user chose joining by itself over asking first; the
//! machine shows a notification and its Quotavore says where it sends, and `quotavore leave`
//! undoes it.

use anyhow::{Context, Result};
use base64::Engine;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use x25519_dalek::{PublicKey, StaticSecret};

use crate::relay;
use crate::wire::{self, aad, hex, key_from_hex, open_json, seal_json};

/// The invite as text: this, then base64url of its JSON.
pub const PREFIX: &str = "quotavore-invite-v1.";
/// The skill's name (and its folder's) on claude.ai and on disk.
pub const SKILL: &str = "quotavore-invite";
/// Largest SKILL.md read while looking for an invite.
const MAX_SKILL: u64 = 64 * 1024;

const B64URL: base64::engine::GeneralPurpose = base64::engine::general_purpose::URL_SAFE_NO_PAD;

#[derive(Clone, Debug, PartialEq)]
pub struct Invite {
    pub relay: String,
    pub box_id: String,
    pub hub: String,
    pub hub_pub: [u8; 32],
    pub secret: [u8; 32],
    /// The hub's Claude account (its ID, not an email). Machines join by themselves only when
    /// they're signed in to the same one.
    pub account: Option<String>,
}

fn is_account(s: &str) -> bool {
    s.len() == 36 && s.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
}

impl Invite {
    pub fn to_text(&self) -> String {
        let v = json!({ "r": self.relay, "b": self.box_id, "h": self.hub, "p": hex(&self.hub_pub), "s": hex(&self.secret), "a": self.account });
        format!("{PREFIX}{}", B64URL.encode(serde_json::to_vec(&v).expect("serializable")))
    }

    /// The first invite in `s` (it may be a whole SKILL.md).
    pub fn parse(s: &str) -> Option<Self> {
        let at = s.find(PREFIX)?;
        let tok: String = s[at + PREFIX.len()..].chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_').collect();
        if tok.len() > 2048 {
            return None;
        }
        let v: Value = serde_json::from_slice(&B64URL.decode(tok).ok()?).ok()?;
        let (relay, box_id) = relay::from_value(Some(&json!({ "url": v.get("r")?, "box": v.get("b")? })))?;
        let hub = crate::net::sanitize_name(v.get("h")?.as_str()?);
        let hub_pub = key_from_hex(v.get("p")?.as_str()?)?;
        // a low-order key would make the session key computable from the invite alone
        if !StaticSecret::from(wire::random_bytes::<32>()).diffie_hellman(&PublicKey::from(hub_pub)).was_contributory() {
            return None;
        }
        let account = match v.get("a") {
            Some(Value::String(a)) if is_account(a) => Some(a.to_ascii_lowercase()),
            None | Some(Value::Null) => None,
            _ => return None,
        };
        Some(Self { relay, box_id, hub, hub_pub, secret: key_from_hex(v.get("s")?.as_str()?)?, account })
    }

    /// The key that lets an invite holder leave requests in the box (the relay keeps its hash).
    pub fn enroll_key(&self) -> String {
        enroll_key(&self.secret)
    }

    /// A short name for the hub's key, like `3f9a-c210`: what a user's yes is pinned to.
    pub fn fingerprint(&self) -> String {
        fingerprint(&self.hub_pub)
    }
}

pub fn fingerprint(hub_pub: &[u8; 32]) -> String {
    let h = hex(&wire::derive("invite-fingerprint", hub_pub));
    format!("{}-{}", &h[..4], &h[4..8])
}

pub fn enroll_key(secret: &[u8; 32]) -> String {
    hex(&wire::derive("relay-enroll", secret))
}

/// The key both sides seal with: from the X25519 result, both public keys and the invite's
/// secret, so it takes the hub's private key *and* the invite to make.
fn session_key(shared: &[u8; 32], machine_pub: &[u8; 32], hub_pub: &[u8; 32], secret: &[u8; 32]) -> [u8; 32] {
    let mut m = Vec::with_capacity(128);
    for part in [shared, machine_pub, hub_pub, secret] {
        m.extend_from_slice(part);
    }
    wire::derive("enroll-key", &m)
}

fn aad_for(box_id: &str, id: &str) -> (Vec<u8>, Vec<u8>) {
    let who = format!("{box_id}:{id}");
    (aad("enroll", &who), aad("enroll-ok", &who))
}

// ---- the hub's side ---------------------------------------------------------------------------

/// The hub's invite, kept in its config as `invite: {secret, key, accounts}`.
pub struct HubInvite {
    pub secret: [u8; 32],
    key: [u8; 32],
    /// The hub's Claude account(s): the invite names the first, so machines signed in to it join
    /// by themselves. (What a machine says about its account proves nothing, so the hub doesn't check it.)
    pub accounts: Vec<String>,
}

/// A request the hub opened: what the machine said, and how to answer it.
pub struct Opened {
    pub hello: Value,
    pub machine_pub: String,
    key: [u8; 32],
    reply_aad: Vec<u8>,
}

impl Opened {
    pub fn answer(&self, body: &Value, now: i64) -> Vec<u8> {
        seal_json(&self.key, &self.reply_aad, body, now)
    }
}

impl HubInvite {
    pub fn new(accounts: Vec<String>) -> Self {
        Self { secret: wire::random_bytes(), key: wire::random_bytes(), accounts }
    }

    pub fn from_config(cfg: &Value) -> Option<Self> {
        let v = cfg.get("invite")?;
        let accounts = v.get("accounts").and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).filter(|s| is_account(s)).map(str::to_ascii_lowercase).collect())
            .unwrap_or_default();
        Some(Self { secret: key_from_hex(v.get("secret")?.as_str()?)?, key: key_from_hex(v.get("key")?.as_str()?)?, accounts })
    }

    pub fn to_config(&self) -> Value {
        json!({ "secret": hex(&self.secret), "key": hex(&self.key), "accounts": self.accounts })
    }

    pub fn public(&self) -> [u8; 32] {
        PublicKey::from(&StaticSecret::from(self.key)).to_bytes()
    }

    pub fn invite(&self, relay: &str, box_id: &str, hub: &str) -> Invite {
        Invite { relay: relay.to_owned(), box_id: box_id.to_owned(), hub: hub.to_owned(), hub_pub: self.public(),
                 secret: self.secret, account: self.accounts.first().cloned() }
    }

    /// Open a request left in the box (`data` is the machine's public key, then the sealed hello).
    /// None if it wasn't made with this invite, or is more than 10 minutes old.
    pub fn open(&self, box_id: &str, id: &str, data: &[u8], now: i64) -> Option<Opened> {
        if data.len() < 32 {
            return None;
        }
        let machine_pub: [u8; 32] = data[..32].try_into().ok()?;
        let shared = StaticSecret::from(self.key).diffie_hellman(&PublicKey::from(machine_pub));
        // a low-order point gives everyone the same result: refuse it
        if !shared.was_contributory() {
            return None;
        }
        let key = session_key(shared.as_bytes(), &machine_pub, &self.public(), &self.secret);
        let (ask, ok) = aad_for(box_id, id);
        let hello = open_json(&key, &ask, &data[32..], now)?;
        hello.is_object().then(|| Opened { hello, machine_pub: hex(&machine_pub), key, reply_aad: ok })
    }
}

// ---- the joining machine's side ------------------------------------------------------------------

/// A request left in the box, waiting for the hub.
pub struct Pending {
    pub id: String,
    pub at: i64,
    key: [u8; 32],
    reply_aad: Vec<u8>,
}

/// The sealed request for `invite` (the machine's public key, then the sealed hello) and what's
/// needed to read the answer.
pub fn request(invite: &Invite, hello: &Value, now: i64) -> Option<(Pending, Vec<u8>)> {
    let id = hex(&wire::random_bytes::<16>());
    let mine = StaticSecret::from(wire::random_bytes::<32>());
    let machine_pub = PublicKey::from(&mine).to_bytes();
    let shared = mine.diffie_hellman(&PublicKey::from(invite.hub_pub));
    if !shared.was_contributory() {
        return None;
    }
    let key = session_key(shared.as_bytes(), &machine_pub, &invite.hub_pub, &invite.secret);
    let (ask, ok) = aad_for(&invite.box_id, &id);
    let mut data = machine_pub.to_vec();
    data.extend(seal_json(&key, &ask, hello, now));
    Some((Pending { id, at: now, key, reply_aad: ok }, data))
}

pub enum Answer {
    /// The hub took this machine: its pairing reply (machine ID, key, name, relay).
    Joined(Value),
    /// The hub said no, and why ("account", "busy", "off").
    Refused(String),
    /// Nothing yet.
    Waiting,
}

/// Leave a request in the hub's box.
pub fn ask(invite: &Invite, hello: &Value) -> Result<Pending> {
    let (pending, data) = request(invite, hello, chrono::Utc::now().timestamp()).context("the invite's key is unusable")?;
    relay::enroll_post(&invite.relay, &invite.box_id, &invite.enroll_key(), &pending.id, &data)?;
    Ok(pending)
}

/// Read the hub's answer, if there is one.
pub fn answer(invite: &Invite, p: &Pending) -> Result<Answer> {
    let Some(sealed) = relay::enroll_get(&invite.relay, &invite.box_id, &invite.enroll_key(), &p.id)? else { return Ok(Answer::Waiting) };
    // the hub answered, but not with something this request can open: it couldn't read the request
    let Some(v) = open_json(&p.key, &p.reply_aad, &sealed, chrono::Utc::now().timestamp()) else {
        return Ok(Answer::Refused("unreadable".into()));
    };
    match v.get("refused").and_then(Value::as_str) {
        Some(why) => Ok(Answer::Refused(why.chars().filter(|c| c.is_ascii_alphanumeric()).take(32).collect())),
        None => Ok(Answer::Joined(v)),
    }
}

/// Ask and wait up to `wait` for the answer.
pub fn join(invite: &Invite, hello: &Value, wait: std::time::Duration) -> Result<Answer> {
    let p = ask(invite, hello)?;
    let t0 = std::time::Instant::now();
    loop {
        match answer(invite, &p)? {
            Answer::Waiting if t0.elapsed() < wait => std::thread::sleep(answer_poll(t0.elapsed())),
            a => return Ok(a),
        }
    }
}

/// How long to wait before looking for the answer again. Every look counts against the main
/// machine's daily relay allowance: a main machine that's there answers within seconds, so look
/// often only at first (a 3-minute wait costs 20 looks, not 60).
pub fn answer_poll(waited: std::time::Duration) -> std::time::Duration {
    std::time::Duration::from_secs(if waited.as_secs() < 30 { 3 } else { 15 })
}

// ---- where invites come from -----------------------------------------------------------------

/// The Claude account Claude Code is signed in with on this machine: only its ID, from
/// `.claude.json` (nothing else in that file is read or kept).
pub fn claude_account() -> Option<String> {
    let p = match std::env::var_os("CLAUDE_CONFIG_DIR").filter(|s| !s.is_empty()) {
        Some(d) => PathBuf::from(d).join(".claude.json"),
        None => dirs::home_dir()?.join(".claude.json"),
    };
    let v: Value = serde_json::from_slice(&std::fs::read(p).ok()?).ok()?;
    let id = v.get("oauthAccount")?.get("accountUuid")?.as_str()?;
    is_account(id).then(|| id.to_ascii_lowercase())
}

/// Invites in Claude Code's skills folder, as (file, invite). Only where claude.ai's skills are
/// copied (`skills/synced/<account>/quotavore-invite/`) and where a user puts one by hand
/// (`skills/quotavore-invite/`): not project skills, plugins or anywhere deeper. Links aren't followed.
pub fn find() -> Vec<(PathBuf, Invite)> {
    find_in(&crate::paths::claude_dir().join("skills"))
}

pub fn find_in(root: &Path) -> Vec<(PathBuf, Invite)> {
    let is_dir = |p: &Path| std::fs::symlink_metadata(p).is_ok_and(|m| m.is_dir());
    let mut dirs = vec![root.join(SKILL)];
    let synced = root.join("synced");
    if is_dir(&synced) {
        if let Ok(rd) = std::fs::read_dir(&synced) {
            dirs.extend(rd.flatten().take(64).map(|e| e.path()).filter(|p| is_dir(p)).map(|p| p.join(SKILL)));
        }
    }
    let mut out = Vec::new();
    for d in dirs.into_iter().filter(|d| is_dir(d)) {
        let f = d.join("SKILL.md");
        let small = std::fs::symlink_metadata(&f).is_ok_and(|m| m.is_file() && m.len() <= MAX_SKILL);
        if let Some(inv) = small.then(|| std::fs::read_to_string(&f).ok()).flatten().and_then(|s| Invite::parse(&s)) {
            out.push((f, inv));
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// The invite this machine joins with: the one for the account it's signed in with.
/// Err says why not (for the log), once there is an invite at all.
pub fn pick(found: &[(PathBuf, Invite)], account: Option<&str>) -> Result<Option<Invite>, String> {
    if found.is_empty() {
        return Ok(None);
    }
    let Some(me) = account else {
        return Err("found an invite, but Claude Code isn't signed in to a claude.ai account here, so it doesn't join by itself. Join by hand: quotavore join <invite>".into());
    };
    let mut theirs = found.iter().filter(|(_, i)| i.account.as_deref() == Some(me)).map(|(_, i)| i);
    match (theirs.next(), theirs.next()) {
        (Some(i), None) => Ok(Some(i.clone())),
        (Some(_), Some(_)) => Err("found more than one invite for this Claude account; remove the old ones on claude.ai".into()),
        (None, _) => Err("found an invite, but it's for another Claude account than this machine is signed in with; not joining with it".into()),
    }
}

/// The skill to add on claude.ai: SKILL.md with the invite in it.
pub fn skill_md(inv: &Invite) -> String {
    format!(
"---
name: {SKILL}
description: Lets Quotavore on the machines you sign in to with this Claude account join your main machine ({hub}) by themselves. It holds a key, not instructions; there is nothing for Claude to do with it.
disable-model-invocation: true
user-invocable: false
---

# Quotavore invite

Quotavore finds this file on each machine where Claude Code is signed in to your account and
joins your main machine ({hub}, key {fp}) by itself, so that machine's usage shows up there.
It says so when it does; `quotavore leave` on that machine undoes it.

Keep this skill to yourself: don't share it or publish it to an organisation. Anyone with it
could add a machine to yours (they couldn't read anything from it). To stop it working, run
`quotavore hub invite --off` (or `--new` for a fresh one) on the main machine.

{text}
", hub = inv.hub, fp = inv.fingerprint(), text = inv.to_text())
}

/// The skill as a zip to upload on claude.ai: one folder, one file (stored, not compressed).
pub fn skill_zip(inv: &Invite) -> Vec<u8> {
    zip_one(&format!("{SKILL}/SKILL.md"), skill_md(inv).as_bytes())
}

fn zip_one(name: &str, data: &[u8]) -> Vec<u8> {
    let crc = crc32fast::hash(data);
    let (n, len) = (name.len() as u16, data.len() as u32);
    let mut out = Vec::new();
    let le16 = |o: &mut Vec<u8>, v: u16| o.extend_from_slice(&v.to_le_bytes());
    let le32 = |o: &mut Vec<u8>, v: u32| o.extend_from_slice(&v.to_le_bytes());
    // local header
    le32(&mut out, 0x0403_4b50);
    for v in [20u16, 0x0800, 0, 0, 0x21] {
        le16(&mut out, v); // version, flags (UTF-8 names), stored, time, date (1980-01-01)
    }
    le32(&mut out, crc);
    le32(&mut out, len);
    le32(&mut out, len);
    le16(&mut out, n);
    le16(&mut out, 0);
    out.extend_from_slice(name.as_bytes());
    out.extend_from_slice(data);
    let central = out.len() as u32;
    le32(&mut out, 0x0201_4b50);
    for v in [20u16, 20, 0x0800, 0, 0, 0x21] {
        le16(&mut out, v);
    }
    le32(&mut out, crc);
    le32(&mut out, len);
    le32(&mut out, len);
    for v in [n, 0, 0, 0, 0] {
        le16(&mut out, v);
    }
    le32(&mut out, 0o100644 << 16); // a regular file, rw-r--r--
    le32(&mut out, 0); // offset of the local header
    out.extend_from_slice(name.as_bytes());
    let size = out.len() as u32 - central;
    le32(&mut out, 0x0605_4b50);
    for v in [0u16, 0, 1, 1] {
        le16(&mut out, v);
    }
    le32(&mut out, size);
    le32(&mut out, central);
    le16(&mut out, 0);
    out
}

/// What a joining machine says about itself (the same as with a code: name, OS, version).
pub fn hello(name: &str) -> Value {
    crate::code::hello(name)
}

/// Save the hub's answer as this machine's hub (the same as pairing with a code). An invite
/// joins through the relay, so the answer must name one: then only the last 3 days are sent.
pub fn remember(reply: &Value) -> Result<(String, String)> {
    anyhow::ensure!(relay::from_value(reply.get("relay")).is_some(), "the main machine's answer didn't name its relay");
    let r = crate::code::remember("", reply).context("the main machine's answer was incomplete")?;
    let mut cfg = crate::config::load();
    cfg["hub"]["joined"] = json!("invite");
    cfg["hub"]["joined_at"] = json!(chrono::Utc::now().timestamp());
    crate::config::save(&cfg)?;
    Ok(r)
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_joining_machine_looks_for_the_answer_often_only_at_first() {
        let s = std::time::Duration::from_secs;
        let mut waited = s(0);
        let mut looks = 0;
        while waited < s(180) {
            waited += super::answer_poll(waited);
            looks += 1;
        }
        assert_eq!(super::answer_poll(s(0)), s(3));
        assert_eq!(super::answer_poll(s(60)), s(15));
        assert!(looks <= 20, "{looks} looks in 3 minutes");
    }

    use super::*;

    const ACCT: &str = "0f8fad5b-d9cb-469f-a165-70867728950e";

    fn hub() -> (HubInvite, Invite) {
        let h = HubInvite::new(vec![ACCT.into()]);
        let inv = h.invite("https://relay.example", "0123456789abcdef0123456789abcdef", "studio");
        (h, inv)
    }

    #[test]
    fn invite_text_roundtrips_and_rejects_junk() {
        let (_, inv) = hub();
        let t = inv.to_text();
        assert!(t.starts_with(PREFIX));
        assert_eq!(Invite::parse(&t), Some(inv.clone()));
        assert_eq!(Invite::parse(&format!("some text\n\n{t}\nmore")), Some(inv.clone()));
        assert_eq!(Invite::parse(&skill_md(&inv)), Some(inv.clone()));
        assert!(Invite::parse("quotavore-invite-v1.").is_none());
        assert!(Invite::parse(&t[..t.len() - 5]).is_none());
        // a relay that isn't https, an odd account: refused
        let bad = |v: Value| Invite::parse(&format!("{PREFIX}{}", B64URL.encode(serde_json::to_vec(&v).unwrap())));
        let ok = json!({"r": "https://r.example", "b": "0123456789abcdef0123456789abcdef", "h": "x", "p": hex(&[1; 32]), "s": hex(&[2; 32]), "a": ACCT});
        assert!(bad(ok.clone()).is_some());
        let mut v = ok.clone();
        v["r"] = json!("http://r.example");
        assert!(bad(v).is_none());
        let mut v = ok.clone();
        v["a"] = json!("not-an-account");
        assert!(bad(v).is_none());
        let mut v = ok;
        v["h"] = json!("../../etc");
        assert_eq!(bad(v).unwrap().hub, crate::net::sanitize_name("../../etc"));
    }

    #[test]
    fn only_the_hub_opens_a_request_and_only_the_asker_opens_the_answer() {
        let (h, inv) = hub();
        let now = 1_000_000;
        let (p, data) = request(&inv, &json!({"name": "laptop"}), now).unwrap();
        let o = h.open(&inv.box_id, &p.id, &data, now).expect("the hub opens it");
        assert_eq!(o.hello["name"], "laptop");
        let sealed = o.answer(&json!({"machine_id": "m"}), now);
        assert_eq!(open_json(&p.key, &p.reply_aad, &sealed, now).unwrap()["machine_id"], "m");

        // another hub (another private key), even with the same secret and public key claimed
        let mut other = HubInvite::new(vec![]);
        other.secret = h.secret;
        assert!(other.open(&inv.box_id, &p.id, &data, now).is_none());
        // a request made with the right public key but the wrong secret
        let mut forged = inv.clone();
        forged.secret = [9; 32];
        let (q, d2) = request(&forged, &json!({"name": "x"}), now).unwrap();
        assert!(h.open(&inv.box_id, &q.id, &d2, now).is_none());
        // moved to another ID or box, stale, tampered, a low-order key
        assert!(h.open(&inv.box_id, &q.id, &data, now).is_none());
        assert!(h.open("fedcba9876543210fedcba9876543210", &p.id, &data, now).is_none());
        assert!(h.open(&inv.box_id, &p.id, &data, now + wire::MAX_SKEW_S + 1).is_none());
        let mut t = data.clone();
        t[40] ^= 1;
        assert!(h.open(&inv.box_id, &p.id, &t, now).is_none());
        let mut zero = vec![0u8; 32];
        zero.extend_from_slice(&data[32..]);
        assert!(h.open(&inv.box_id, &p.id, &zero, now).is_none());
        assert!(h.open(&inv.box_id, &p.id, &data[..20], now).is_none());

        // an invite holder who saw the request can't read the answer
        let (q2, _) = request(&inv, &json!({}), now).unwrap();
        assert!(open_json(&q2.key, &p.reply_aad, &sealed, now).is_none());

        // an invite whose hub key is a low-order point: refused when read, and when used
        let mut weak = inv.clone();
        weak.hub_pub = [0; 32];
        assert!(request(&weak, &json!({}), now).is_none());
        assert!(Invite::parse(&weak.to_text()).is_none());
    }

    #[test]
    fn hub_invite_survives_its_config() {
        let (h, inv) = hub();
        let back = HubInvite::from_config(&json!({ "invite": h.to_config() })).unwrap();
        assert_eq!(back.public(), inv.hub_pub);
        assert_eq!(back.accounts, vec![ACCT.to_owned()]);
        assert_ne!(inv.enroll_key(), hex(&inv.secret));
        assert_eq!(inv.enroll_key().len(), 64);
    }

    #[test]
    fn joins_by_itself_only_with_an_invite_for_its_own_account() {
        let (_, inv) = hub();
        let mut other = inv.clone();
        other.account = Some("11111111-2222-3333-4444-555555555555".into());
        let mut none = inv.clone();
        none.account = None;
        let f = |v: Vec<Invite>| v.into_iter().map(|i| (PathBuf::from("x"), i)).collect::<Vec<_>>();
        assert_eq!(pick(&[], Some(ACCT)), Ok(None));
        assert_eq!(pick(&f(vec![inv.clone()]), Some(ACCT)), Ok(Some(inv.clone())));
        assert_eq!(pick(&f(vec![other.clone(), inv.clone()]), Some(ACCT)), Ok(Some(inv.clone())));
        assert!(pick(&f(vec![other.clone()]), Some(ACCT)).is_err());
        assert!(pick(&f(vec![none]), Some(ACCT)).is_err());
        assert!(pick(&f(vec![inv.clone()]), None).is_err());
        assert!(pick(&f(vec![inv.clone(), inv]), Some(ACCT)).is_err());
    }

    #[test]
    fn finds_invites_in_the_skills_folder_only_under_their_name() {
        let d = std::env::temp_dir().join(format!("th-enroll-{}", hex(&wire::random_bytes::<6>())));
        let (_, inv) = hub();
        let put = |rel: &str, text: &str| {
            let p = d.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, text).unwrap();
        };
        put("synced/acct_user/quotavore-invite/SKILL.md", &skill_md(&inv));
        put("quotavore-invite/SKILL.md", &skill_md(&inv));
        put("synced/acct_user/other-skill/SKILL.md", &skill_md(&inv));
        put("other/quotavore-invite/SKILL.md", &skill_md(&inv));
        put("synced/a/b/quotavore-invite/SKILL.md", &skill_md(&inv));
        put("synced/big/quotavore-invite/SKILL.md", &"x".repeat(70 * 1024));
        let found = find_in(&d);
        assert!(found.iter().all(|(_, i)| i.secret == inv.secret));
        let mut got: Vec<_> = found.into_iter().map(|(f, _)| f).collect();
        got.sort();
        let skill = |at: &str| at.split('/').fold(d.clone(), |p, part| p.join(part)).join("SKILL.md");
        assert_eq!(got, [skill("quotavore-invite"), skill("synced/acct_user/quotavore-invite")]);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn skill_zip_is_a_valid_one_file_zip() {
        let (_, inv) = hub();
        let z = skill_zip(&inv);
        assert_eq!(&z[..4], b"PK\x03\x04");
        assert_eq!(&z[z.len() - 22..z.len() - 18], b"PK\x05\x06");
        let md = skill_md(&inv);
        let at = z.windows(md.len()).position(|w| w == md.as_bytes()).expect("stored as is");
        assert_eq!(&z[at - format!("{SKILL}/SKILL.md").len()..at], format!("{SKILL}/SKILL.md").as_bytes());
    }
}
