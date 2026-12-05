//! Invites: machines on your Claude account join the main machine by themselves (see
//! tokenhog_core::enroll for how it works and what it protects against).
//!
//! - Main machine: `tokenhog hub invite` makes the invite and a skill to add on claude.ai once;
//!   the relay thread answers join requests (`answer`).
//! - Other machines: the agent looks for the invite in Claude Code's skills folder, and the
//!   plugin's session start offers it (`hook_notice`). Whoever writes an invite picks its hub, so
//!   nothing is sent until the user says yes once: `tokenhog join invite` (the install skill runs it
//!   when they agreed to install with the invite). That yes is kept as the hub key's fingerprint,
//!   and the agent keeps trying with that invite only (`spawn_auto`). `tokenhog join <invite>`
//!   joins with a pasted one; `tokenhog leave` undoes it and stops the offers.

use anyhow::{Context, Result};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tokenhog_core::enroll::{self, Answer, HubInvite, Invite};
use tokenhog_core::relay::Owner;
use tokenhog_core::rusqlite::{params, Connection};
use tokenhog_core::wire::key_from_hex;
use tokenhog_core::{db, paths};

/// Machines that may join by themselves in a day: past this the hub says "busy" (a leaked invite
/// can't fill the box, and a flood shows up in `tokenhog hub invite`).
const JOINS_PER_DAY: i64 = 5;
const NOTICE: &str = "joined.json";
/// The day the plugin last offered the invite (at most once a day).
const OFFERED: &str = "invite-offered";

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

// ---- main machine ------------------------------------------------------------------------------

/// Answer every waiting join request. Returns how many machines joined.
pub fn answer(conn: &Connection, owner: &Owner, inv: &HubInvite, local: &str) -> Result<usize> {
    let mut joined = 0;
    for (id, data) in owner.enrollments()? {
        let t = now();
        let Some(o) = inv.open(&owner.box_id, &id, &data, t) else {
            // not made with this invite, or too old: a reply nobody can read, so it stops waiting
            owner.enroll_reply(&id, &[0])?;
            log(conn, None, "unreadable", None);
            continue;
        };
        // each request's one-time key works once: a copy of a request adds nothing
        if conn.execute("INSERT OR IGNORE INTO enroll_seen(machine_pub, at) VALUES (?1, ?2)", params![o.machine_pub, t])? == 0 {
            owner.enroll_reply(&id, &[0])?;
            continue;
        }
        // (what a machine says about itself proves nothing, so there's nothing to check here but
        // the invite: holding it is what lets a machine join, and at most 5 a day)
        let name = o.hello.get("name").and_then(Value::as_str).map(tokenhog_core::net::sanitize_name);
        let today: i64 = conn.query_row("SELECT COUNT(*) FROM enroll_log WHERE outcome = 'joined' AND at > ?1", [t - 86_400], |r| r.get(0))?;
        if today >= JOINS_PER_DAY {
            owner.enroll_reply(&id, &o.answer(&json!({ "refused": "busy" }), t))?;
            log(conn, name.as_deref(), "busy", None);
            eprintln!("tokenhog relay: refused '{}' joining with the invite (busy)", name.as_deref().unwrap_or("?"));
            continue;
        }
        let reply = crate::hub::register(conn, None, &o.hello, None, "invite", local)?;
        let mid = reply.get("machine_id").and_then(Value::as_str).unwrap_or_default().to_owned();
        let shown = reply.get("name").and_then(Value::as_str).unwrap_or("?").to_owned();
        // counted before anything can fail, so a half-done join still counts toward the day's 5
        log(conn, Some(&shown), "joined", Some(&mid));
        if let Some(key) = reply.get("key").and_then(Value::as_str).and_then(key_from_hex) {
            owner.register(&mid, &key)?;
            conn.execute("UPDATE machines SET relay_box = ?1 WHERE machine_id = ?2", params![owner.box_id, mid])?;
        }
        owner.enroll_reply(&id, &o.answer(&reply, t))?;
        eprintln!("tokenhog relay: '{shown}' joined with the invite");
        tokenhog_core::guard::notify("Tokenhog: a machine joined", &format!("'{shown}' joined with your invite. Not yours? tokenhog hub forget {shown}"));
        joined += 1;
    }
    let _ = conn.execute("DELETE FROM enroll_seen WHERE at < ?1", [now() - 86_400]);
    let _ = conn.execute("DELETE FROM enroll_log WHERE at < ?1", [now() - 90 * 86_400]);
    Ok(joined)
}

fn log(conn: &Connection, name: Option<&str>, outcome: &str, mid: Option<&str>) {
    let _ = conn.execute("INSERT INTO enroll_log(at, name, outcome, machine_id) VALUES (?1,?2,?3,?4)",
                         params![now(), name, outcome, mid]);
}

pub struct InviteOpts {
    pub new: bool,
    pub off: bool,
    pub out: Option<std::path::PathBuf>,
    pub text: bool,
}

/// `tokenhog hub invite`: make (or show) the invite, and the skill to add on claude.ai.
pub fn command(o: InviteOpts) -> Result<()> {
    let mut cfg = crate::config();
    let owner = Owner::from_config(&cfg).context("an invite works through the relay: turn it on first with `tokenhog relay enable`")?;
    let existing = HubInvite::from_config(&cfg);
    if o.off {
        if existing.is_none() {
            println!("no invite.");
            return Ok(());
        }
        owner.clear_enroll().context("the relay didn't turn the invite off; nothing changed")?;
        cfg.as_object_mut().map(|m| m.remove("invite"));
        crate::save_config(&cfg)?;
        println!("invite off: machines can't join with it any more. Remove the {} skill on claude.ai too.", enroll::SKILL);
        return crate::relay::restart_agent();
    }
    let mine = enroll::claude_account();
    let (mut inv, fresh) = match existing {
        Some(i) if !o.new => (i, false),
        _ => (HubInvite::new(mine.iter().cloned().collect()), true),
    };
    // signed in to claude.ai since the invite was made: name the account now
    if inv.accounts.is_empty() && mine.is_some() {
        inv.accounts = mine.iter().cloned().collect();
    }
    let changed = fresh || HubInvite::from_config(&cfg).is_none_or(|i| i.accounts != inv.accounts);
    if changed {
        // the relay first: if it can't take the invite, nothing is saved
        owner.set_enroll(&enroll::enroll_key(&inv.secret)).context("the relay didn't take the invite")?;
        cfg["invite"] = inv.to_config();
        crate::save_config(&cfg)?;
    }
    let hub = crate::machine_name();
    let invite = inv.invite(&owner.url, &owner.box_id, &hub);
    let out = o.out.unwrap_or_else(|| {
        let d = paths::downloads_dir().unwrap_or_else(|| std::path::PathBuf::from("."));
        d.join(format!("{}.zip", enroll::SKILL))
    });
    write_private(&out, &enroll::skill_zip(&invite))?;
    if fresh {
        println!("{} invite made.", if o.new { "a new" } else { "an" });
        if o.new {
            println!("The old one no longer works: replace the {} skill on claude.ai with this one.", enroll::SKILL);
        }
    }
    println!("skill: {}   (this machine's key: {})", out.display(), invite.fingerprint());
    println!();
    println!("Add it to your claude.ai account once: Customize > Skills > + > Upload a skill, and pick that file.");
    println!("Then delete the file. Keep the skill to yourself: don't share it or publish it to an organisation.");
    match invite.account {
        Some(_) => println!("Claude Code copies it to each machine you sign in on with this Claude account. There, installing Tokenhog\n(or saying yes when Claude Code offers it) joins this machine: one yes per machine, then it sends by itself."),
        None => println!("Claude Code isn't signed in to claude.ai here, so machines can't tell the invite is theirs and won't offer\nit. On each machine: tokenhog join <invite>   (tokenhog hub invite --text shows it)"),
    }
    if o.text {
        println!();
        println!("{}", invite.to_text());
    }
    print_log();
    if changed {
        crate::relay::restart_agent()?;
    }
    Ok(())
}

fn write_private(path: &std::path::Path, data: &[u8]) -> Result<()> {
    let tmp = path.with_extension("zip.tmp");
    std::fs::write(&tmp, data).with_context(|| format!("can't write {}", tmp.display()))?;
    tokenhog_core::config::private(&tmp, 0o600);
    std::fs::rename(&tmp, path)?;
    Ok(())
}

fn print_log() {
    let Ok(conn) = db::open(&paths::db_path()) else { return };
    let Ok(mut q) = conn.prepare("SELECT at, name, outcome FROM enroll_log ORDER BY at DESC LIMIT 8") else { return };
    let rows: Vec<(i64, Option<String>, String)> = q.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .map(|it| it.filter_map(|r| r.ok()).collect()).unwrap_or_default();
    if rows.is_empty() {
        return;
    }
    println!();
    println!("recently:");
    for (at, name, outcome) in rows {
        let when = chrono::DateTime::from_timestamp(at, 0).map(|d| d.with_timezone(&chrono::Local).format("%b %d %H:%M").to_string()).unwrap_or_default();
        let what = match outcome.as_str() {
            "joined" => "joined",
            "busy" => "refused: more than 5 machines joined today",
            "unreadable" => "ignored: not made with this invite, or too old",
            o => o,
        };
        println!("  {when}  {:<20} {what}", name.unwrap_or_else(|| "?".into()));
    }
}

/// `tokenhog hub forget <name>`: remove a machine (it can't send any more; what it sent stays).
pub fn forget(name: &str) -> Result<()> {
    let conn = db::open(&paths::db_path())?;
    let mid: String = conn.query_row("SELECT machine_id FROM machines WHERE name = ?1", [name], |r| r.get(0))
        .with_context(|| format!("no paired machine called '{name}' (see tokenhog hub machines)"))?;
    if let Some(owner) = Owner::from_config(&crate::config()) {
        owner.revoke(&mid).context("the relay didn't remove the machine; try again")?;
    }
    conn.execute("DELETE FROM machines WHERE machine_id = ?1", [&mid])?;
    println!("'{name}' removed: it can't send here any more. Its usage so far stays in the reports.");
    Ok(())
}

// ---- other machines ----------------------------------------------------------------------------

/// `tokenhog join tokenhog-invite-v1.…`: join with an invite the user pasted.
pub fn join(text: &str, name: Option<String>) -> Result<()> {
    let inv = Invite::parse(text).context("that invite is incomplete: copy all of it")?;
    if let Some(me) = enroll::claude_account() {
        if inv.account.as_deref().is_some_and(|a| a != me) {
            println!("note: this invite is for another Claude account than this machine is signed in with.");
        }
    }
    join_with(&inv, name)
}

/// `tokenhog join invite`: the user said yes to the invite found on their Claude account.
pub fn join_found(name: Option<String>) -> Result<()> {
    let inv = match enroll::pick(&enroll::find(), enroll::claude_account().as_deref()) {
        Ok(Some(i)) => i,
        Ok(None) => anyhow::bail!("no invite here: add the {} skill from your main machine (tokenhog hub invite) to your claude.ai account", enroll::SKILL),
        Err(why) => anyhow::bail!("{why}"),
    };
    join_with(&inv, name)
}

fn join_with(inv: &Invite, name: Option<String>) -> Result<()> {
    let me = name.unwrap_or_else(crate::machine_name);
    println!("asking '{}' (key {}) to let this machine join, through {}…", inv.hub, inv.fingerprint(), inv.relay);
    // the user's yes, pinned to this hub's key. Kept once this attempt is over (not before: the
    // agent would ask at the same time), so the agent keeps trying if it didn't get through.
    let agree = || -> Result<()> {
        let mut cfg = crate::config();
        cfg.as_object_mut().map(|m| m.remove("auto_join"));
        cfg["invite_ok"] = json!(inv.fingerprint());
        crate::save_config(&cfg)
    };
    match enroll::join(inv, &enroll::hello(&me), Duration::from_secs(120)) {
        Ok(Answer::Joined(reply)) => {
            let (machine, hub) = enroll::remember(&reply)?;
            agree()?;
            println!("joined '{hub}' as '{machine}': this machine's Claude Code usage now shows there. Not your main machine? tokenhog leave");
            crate::ship::start_shipping(false)
        }
        Ok(Answer::Refused(why)) => anyhow::bail!("the main machine said no: {}", refusal(&why)),
        Ok(Answer::Waiting) => {
            agree()?;
            let _ = crate::relay::restart_agent();
            anyhow::bail!("the main machine didn't answer in 2 minutes (is Tokenhog's agent running there?). This machine's agent keeps asking")
        }
        Err(e) => Err(e),
    }
}

fn refusal(why: &str) -> String {
    match why {
        "busy" => "too many machines joined today; try again tomorrow".into(),
        "unreadable" => "it couldn't read the request: the invite was replaced. Get the new one".into(),
        w => w.to_owned(),
    }
}

/// `tokenhog leave`: stop sending to the main machine, and don't join by itself again.
pub fn leave() -> Result<()> {
    let mut cfg = crate::config();
    let hub = cfg.get("hub").and_then(|h| h.get("hub_name")).and_then(Value::as_str).map(str::to_owned);
    let Some(m) = cfg.as_object_mut() else { anyhow::bail!("config.json isn't an object") };
    let had = m.remove("hub").is_some();
    m.remove("invite_ok");
    m.insert("auto_join".into(), json!(false));
    crate::save_config(&cfg)?;
    let _ = std::fs::remove_file(paths::tokenhog_home().join(NOTICE));
    if let Ok(conn) = db::open(&paths::db_path()) {
        let _ = conn.execute("DELETE FROM relay_out", []);
    }
    match (had, hub) {
        (true, Some(h)) => println!("left '{h}': this machine keeps its usage to itself now. On '{h}', `tokenhog hub forget {}` removes it there too.", crate::machine_name()),
        (true, None) => println!("left the main machine: this machine keeps its usage to itself now."),
        (false, _) => println!("this machine wasn't sending anywhere."),
    }
    println!("It won't offer to join again; `tokenhog join` still works.");
    crate::relay::restart_agent()
}

/// Should this machine look for an invite? Not on a main machine, not after `tokenhog leave`
/// (or "don't join"), and not once it sends somewhere.
pub fn wanted(cfg: &Value) -> bool {
    cfg.get("hub").is_none() && cfg.get("relay").is_none() && cfg.get("invite").is_none()
        && crate::hub::port_from(cfg).is_none() && cfg.get("auto_join").and_then(Value::as_bool) != Some(false)
}

/// The invite the user said yes to, if it's still there: (invite, why not, for the log).
fn agreed(cfg: &Value) -> Result<Option<Invite>, String> {
    let ok = cfg.get("invite_ok").and_then(Value::as_str);
    match enroll::pick(&enroll::find(), enroll::claude_account().as_deref()) {
        Ok(Some(inv)) if ok == Some(inv.fingerprint().as_str()) => Ok(Some(inv)),
        Ok(Some(inv)) => Err(format!("found the invite from '{}' on this Claude account; it joins once you say yes (tokenhog join invite)", inv.hub)),
        Ok(None) => Ok(None),
        Err(why) => Err(why),
    }
}

/// Every 10 minutes: once the user said yes to an invite (and while it's still there), join with
/// it. The flag is set once this machine joined.
pub fn spawn_auto(cfg: &Value) -> Option<Arc<AtomicBool>> {
    if !wanted(cfg) || std::env::var_os("TOKENHOG_NO_AUTO_JOIN").is_some() {
        return None;
    }
    let done = Arc::new(AtomicBool::new(false));
    let flag = done.clone();
    let every = Duration::from_secs(std::env::var("TOKENHOG_AUTO_JOIN_EVERY_S").ok().and_then(|s| s.parse().ok()).unwrap_or(600));
    std::thread::Builder::new().name("tokenhog-invite".into()).spawn(move || {
        let mut said = String::new();
        let mut say = |m: String| if m != said {
            eprintln!("tokenhog agent: {m}");
            said = m;
        };
        loop {
            // stop if something else changed the config meanwhile (a join by hand, `leave`)
            if !wanted(&crate::config()) {
                return;
            }
            let mut wait = every;
            match agreed(&crate::config()) {
                Ok(None) => {}
                Err(why) => say(why),
                Ok(Some(inv)) => match enroll::join(&inv, &enroll::hello(&crate::machine_name()), Duration::from_secs(180)) {
                    // `leave` (or a join by hand) while waiting for the answer: keep out of it
                    Ok(Answer::Joined(_)) if agreed(&crate::config()).ok().flatten().is_none() || !wanted(&crate::config()) => return,
                    Ok(Answer::Joined(reply)) => match enroll::remember(&reply) {
                        Ok((me, hub)) => {
                            eprintln!("tokenhog agent: joined '{hub}' as '{me}' with the invite from your Claude account");
                            let _ = std::fs::write(paths::tokenhog_home().join(NOTICE), json!({ "hub": hub, "me": me, "at": now() }).to_string());
                            tokenhog_core::guard::notify("Tokenhog joined your main machine", &format!("This machine now sends its Claude Code usage to '{hub}'. Not yours? tokenhog leave"));
                            flag.store(true, Ordering::SeqCst);
                            return;
                        }
                        Err(e) => say(format!("joining with the invite: {e:#}")),
                    },
                    Ok(Answer::Refused(why)) => {
                        say(format!("'{}' didn't let this machine join: {}", inv.hub, refusal(&why)));
                        wait = every.max(Duration::from_secs(3600));
                    }
                    Ok(Answer::Waiting) => say(format!("'{}' didn't answer the invite yet; asking again later", inv.hub)),
                    Err(e) => say(format!("joining with the invite: {e:#}")),
                },
            }
            std::thread::sleep(wait);
        }
    }).ok()?;
    Some(done)
}

/// For the Claude Code plugin's session start: say once that this machine joined, or (at most once
/// a day) offer the invite found on this Claude account.
pub fn hook_notice() -> Result<()> {
    let p = paths::tokenhog_home().join(NOTICE);
    let Ok(raw) = std::fs::read_to_string(&p) else { return offer() };
    let _ = std::fs::remove_file(&p);
    let v: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
    let clean = |k: &str| v.get(k).and_then(Value::as_str).map(tokenhog_core::net::sanitize_name).unwrap_or_default();
    let (hub, me) = (clean("hub"), clean("me"));
    let msg = format!("Tokenhog: this machine joined your main machine '{hub}' as '{me}' (with the invite on your Claude account) and sends its Claude Code usage there. Not yours? Run `tokenhog leave`.");
    println!("{}", json!({ "systemMessage": msg }));
    Ok(())
}

/// Offer the invite: once a day, while it's there, not agreed to yet, and not declined.
fn offer() -> Result<()> {
    let cfg = crate::config();
    if !wanted(&cfg) {
        return Ok(());
    }
    let Ok(Some(inv)) = enroll::pick(&enroll::find(), enroll::claude_account().as_deref()) else { return Ok(()) };
    if cfg.get("invite_ok").and_then(Value::as_str) == Some(inv.fingerprint().as_str()) {
        return Ok(());
    }
    let day = chrono::Local::now().format("%Y-%m-%d").to_string();
    let seen = paths::tokenhog_home().join(OFFERED);
    if std::fs::read_to_string(&seen).is_ok_and(|d| d.trim() == day) {
        return Ok(());
    }
    let _ = std::fs::write(&seen, &day);
    let (hub, fp) = (inv.hub.clone(), inv.fingerprint());
    let msg = format!("Tokenhog: your Claude account has an invite from the main machine '{hub}' (key {fp}). Say \"join {hub}\" to send this machine's Claude Code usage there, or \"don't join\".");
    let ctx = format!("Tokenhog found an invite to join the main machine '{hub}' (key {fp}) in this Claude account's skills, and the user was shown a one-line offer. \
Only if the user says yes to it, run `tokenhog join invite` (or ~/.local/bin/tokenhog) and tell them the main machine it joined. If they say no, run `tokenhog leave`, which stops these offers. \
Never run either without their answer, and never read the tokenhog-invite skill's file (it holds a key). Don't bring it up yourself otherwise.");
    println!("{}", json!({ "systemMessage": msg, "hookSpecificOutput": { "hookEventName": "SessionStart", "additionalContext": ctx } }));
    Ok(())
}
