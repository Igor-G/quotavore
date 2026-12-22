//! Invites: machines on your Claude account join the main machine by themselves (see
//! quotavore_core::enroll for how it works and what it protects against).
//!
//! - Main machine: `quotavore hub invite` makes the invite and a skill to add on claude.ai once;
//!   the relay thread answers join requests (`answer`).
//! - Other machines: the agent looks for the invite in Claude Code's skills folder and joins by
//!   itself (`spawn_auto`), then says so (a notification, the app, the next Claude Code session).
//!   `quotavore join invite` does it now; `quotavore join <invite>` joins with a pasted one;
//!   `quotavore leave` undoes it and keeps it from joining again.

use anyhow::{Context, Result};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use quotavore_core::enroll::{self, Answer, HubInvite, Invite};
use quotavore_core::relay::Owner;
use quotavore_core::rusqlite::{params, Connection};
use quotavore_core::transcript::printable_line;
use quotavore_core::wire::key_from_hex;
use quotavore_core::{connect, db, paths};

/// Machines that may join by themselves in a day: past this the hub says "busy" (a leaked invite
/// can't fill the box, and a flood shows up in `quotavore hub invite`).
const JOINS_PER_DAY: i64 = 5;
const NOTICE: &str = "joined.json";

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
        let name = o.hello.get("name").and_then(Value::as_str).map(quotavore_core::net::sanitize_name);
        let today: i64 = conn.query_row("SELECT COUNT(*) FROM enroll_log WHERE outcome = 'joined' AND at > ?1", [t - 86_400], |r| r.get(0))?;
        if today >= JOINS_PER_DAY {
            owner.enroll_reply(&id, &o.answer(&json!({ "refused": "busy" }), t))?;
            log(conn, name.as_deref(), "busy", None);
            eprintln!("quotavore relay: refused '{}' joining with the invite (busy)", printable_line(name.as_deref().unwrap_or("?")));
            continue;
        }
        let reply = crate::hub::register(conn, None, &o.hello, None, "invite", local)?;
        let mid = reply.get("machine_id").and_then(Value::as_str).unwrap_or_default().to_owned();
        let shown = reply.get("name").and_then(Value::as_str).unwrap_or("?").to_owned();
        // noted before anything can fail
        log(conn, Some(&shown), "joined", Some(&mid));
        let tell = || -> Result<()> {
            if let Some(key) = reply.get("key").and_then(Value::as_str).and_then(key_from_hex) {
                owner.register(&mid, &key)?;
                conn.execute("UPDATE machines SET relay_box = ?1 WHERE machine_id = ?2", params![owner.box_id, mid])?;
            }
            owner.enroll_reply(&id, &o.answer(&reply, t))
        };
        if let Err(e) = tell() {
            // the machine never heard: forget this try, so the same request is answered next time
            // rather than taken for a copy
            take_back(conn, &mid, &o.machine_pub)?;
            let _ = owner.revoke(&mid);
            return Err(e);
        }
        eprintln!("quotavore relay: '{}' joined with the invite", printable_line(&shown));
        quotavore_core::guard::notify("Quotavore: a machine joined", &format!("'{shown}' joined with your invite. Not yours? quotavore hub forget {shown}"));
        joined += 1;
    }
    let _ = conn.execute("DELETE FROM enroll_seen WHERE at < ?1", [now() - 86_400]);
    let _ = conn.execute("DELETE FROM enroll_log WHERE at < ?1", [now() - 90 * 86_400]);
    Ok(joined)
}

/// Forget a join whose answer couldn't be sent. (Each answer that does go out counts toward the
/// day's joins, and only this machine's own trouble reaching the relay ends up here.)
fn take_back(conn: &Connection, mid: &str, machine_pub: &str) -> Result<()> {
    conn.execute("DELETE FROM machines WHERE machine_id = ?1", [mid])?;
    conn.execute("DELETE FROM enroll_seen WHERE machine_pub = ?1", [machine_pub])?;
    conn.execute("DELETE FROM enroll_log WHERE machine_id = ?1", [mid])?;
    Ok(())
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

/// `quotavore hub invite`: show the invite (writing its skill again if it isn't on the account
/// yet), make a new one, or turn it off. `quotavore relay enable` makes the first one.
pub fn command(o: InviteOpts) -> Result<()> {
    let mut cfg = crate::config();
    let owner = Owner::from_config(&cfg).context("an invite works through the relay: turn it on first with `quotavore relay enable`")?;
    if o.off {
        if connect::invite_off()? {
            println!("invite off: machines can't join with it any more. Remove the {} skill on claude.ai too.", enroll::SKILL);
            joined_note();
            return crate::relay::restart_agent();
        }
        println!("no invite.");
        return Ok(());
    }
    let changed = connect::make_invite(&mut cfg, &owner, o.new)?;
    let inv = connect::invite(&cfg).context("no invite")?;
    if o.new {
        println!("a new invite. The old one no longer works: replace the {} skill on claude.ai with this one.", enroll::SKILL);
        joined_note();
    }
    let zip = if o.out.is_some() || o.new || connect::on_account(&inv) != Some(true) { Some(connect::write_zip(&inv, o.out)?) } else { None };
    explain(Some(&inv), zip.as_deref());
    if o.text {
        println!();
        println!("{}", inv.to_text());
    }
    print_log();
    if changed {
        crate::relay::restart_agent()?;
    }
    Ok(())
}

/// Replacing or turning off the invite stops new machines, not ones that already joined: if the
/// old one got out, those are the ones to check.
fn joined_note() {
    let Ok(conn) = quotavore_core::db::open(&quotavore_core::paths::db_path()) else { return };
    let names: Vec<String> = conn.prepare("SELECT name FROM machines ORDER BY paired_at")
        .and_then(|mut q| q.query_map([], |r| r.get(0))?.collect())
        .unwrap_or_default();
    if !names.is_empty() {
        println!("machines that already joined stay: {}. Remove any you don't recognise with `quotavore hub forget <name>`.", printable_line(&names.join(", ")));
    }
}

/// Where the invite is, and the one step left if it isn't on the claude.ai account yet.
pub fn explain(inv: Option<&Invite>, zip: Option<&std::path::Path>) {
    let Some(inv) = inv else { return };
    match (connect::on_account(inv), zip) {
        (Some(true), _) => println!("The invite is on your claude.ai account: machines signed in to it join this one by themselves."),
        (_, Some(z)) => {
            println!();
            println!("One step, once: add the invite to your claude.ai account. On claude.ai, click Plugins in the");
            println!("sidebar (claude.ai/plugins), then Add › Upload plugin, and pick");
            println!("  {}", z.display());
            println!("(A sidebar with Customize instead: Customize › Skills › + › Create skill › Upload a skill.) Check the");
            println!("skill is switched on.");
            println!("Claude Code then brings it to every machine you sign in on, and Quotavore there joins this one by");
            println!("itself. Quotavore deletes the file once the skill shows up here. Don't share it with anyone.");
        }
        _ => {}
    }
    if inv.account.is_none() {
        println!("Claude Code isn't signed in to claude.ai on this machine, so other machines can't tell the invite is");
        println!("theirs. On each: quotavore join <invite>   (quotavore hub invite --text shows it)");
    }
}

fn print_log() {
    let Ok(conn) = db::open(&paths::db_path()) else { return };
    let Ok(mut q) = conn.prepare(quotavore_core::db::RECENT_JOINS) else { return };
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
        println!("  {when}  {:<20} {}", printable_line(&name.unwrap_or_else(|| "?".into())), printable_line(what));
    }
}

/// `quotavore hub forget <name>`: remove a machine (it can't send any more; what it sent stays).
pub fn forget(name: &str) -> Result<()> {
    let conn = db::open(&paths::db_path())?;
    let mid: String = conn.query_row("SELECT machine_id FROM machines WHERE name = ?1", [name], |r| r.get(0))
        .with_context(|| format!("no paired machine called '{name}' (see quotavore hub machines)"))?;
    if let Some(owner) = Owner::from_config(&crate::config()) {
        owner.revoke(&mid).context("the relay didn't remove the machine; try again")?;
    }
    conn.execute("DELETE FROM machines WHERE machine_id = ?1", [&mid])?;
    println!("'{name}' removed: it can't send here any more. Its usage so far stays in the reports.");
    Ok(())
}

// ---- other machines ----------------------------------------------------------------------------

/// `quotavore join quotavore-invite-v1.…`: join with an invite the user pasted.
pub fn join(text: &str, name: Option<String>) -> Result<()> {
    let inv = Invite::parse(text).context("that invite is incomplete: copy all of it")?;
    if let Some(me) = enroll::claude_account() {
        if inv.account.as_deref().is_some_and(|a| a != me) {
            println!("note: this invite is for another Claude account than this machine is signed in with.");
        }
    }
    join_with(&inv, name)
}

/// `quotavore join invite`: join now with the invite on this Claude account (the agent would too).
pub fn join_found(name: Option<String>) -> Result<()> {
    let inv = match enroll::pick(&enroll::find(), enroll::claude_account().as_deref()) {
        Ok(Some(i)) => i,
        Ok(None) => anyhow::bail!("no invite here. On the main machine, `quotavore relay enable` makes one to add to your claude.ai account"),
        Err(why) => anyhow::bail!("{why}"),
    };
    join_with(&inv, name)
}

fn join_with(inv: &Invite, name: Option<String>) -> Result<()> {
    let me = name.unwrap_or_else(crate::machine_name);
    println!("asking '{}' to let this machine join, through {}…", printable_line(&inv.hub), printable_line(&inv.relay));
    match enroll::join(inv, &enroll::hello(&me), Duration::from_secs(120))? {
        Answer::Joined(reply) => {
            let (machine, hub) = enroll::remember(&reply)?;
            connect::allow_auto_join()?;
            println!("joined '{}' as '{}': this machine's Claude Code usage now shows there.", printable_line(&hub), printable_line(&machine));
            crate::ship::start_shipping(false)
        }
        Answer::Refused(why) => anyhow::bail!("the main machine said no: {}", refusal(&why)),
        Answer::Waiting => anyhow::bail!("the main machine didn't answer in 2 minutes: is Quotavore's agent running there?"),
    }
}

fn refusal(why: &str) -> String {
    match why {
        "busy" => "too many machines joined today; try again tomorrow".into(),
        "unreadable" => "it couldn't read the request: the invite was replaced. Get the new one".into(),
        w => w.to_owned(),
    }
}

/// `quotavore leave`: stop sending to the main machine, and don't join by itself again.
pub fn leave() -> Result<()> {
    match connect::leave()? {
        Some(h) => {
            let h = printable_line(&h);
            println!("left '{h}': this machine keeps its usage to itself now. On '{h}', `quotavore hub forget {}` removes it there too.",
                     printable_line(&crate::machine_name()))
        }
        None => println!("this machine wasn't sending anywhere."),
    }
    println!("It won't join by itself again; `quotavore join` still works.");
    crate::relay::restart_agent()
}

/// Should this machine look for an invite? Not on a main machine, not after `quotavore leave`,
/// and not once it sends somewhere.
pub fn wanted(cfg: &Value) -> bool {
    cfg.get("hub").is_none() && cfg.get("relay").is_none() && cfg.get("invite").is_none()
        && crate::hub::port_from(cfg).is_none() && cfg.get("auto_join").and_then(Value::as_bool) != Some(false)
}

/// Every 10 minutes: join with the invite on this Claude account, if there is one. The flag is
/// set once this machine joined.
pub fn spawn_auto(cfg: &Value) -> Option<Arc<AtomicBool>> {
    if !wanted(cfg) || std::env::var_os("QUOTAVORE_NO_AUTO_JOIN").is_some() {
        return None;
    }
    let done = Arc::new(AtomicBool::new(false));
    let flag = done.clone();
    let every = Duration::from_secs(std::env::var("QUOTAVORE_AUTO_JOIN_EVERY_S").ok().and_then(|s| s.parse().ok()).unwrap_or(600));
    std::thread::Builder::new().name("quotavore-invite".into()).spawn(move || {
        let mut said = String::new();
        let mut say = |m: String| if m != said {
            eprintln!("quotavore agent: {}", printable_line(&m));
            said = m;
        };
        // tries in a row the main machine didn't answer
        let mut unanswered = 0u32;
        loop {
            // stop if something else changed the config meanwhile (a join by hand, `leave`)
            if !wanted(&crate::config()) {
                return;
            }
            let mut wait = every;
            match enroll::pick(&enroll::find(), enroll::claude_account().as_deref()) {
                Ok(None) => {}
                Err(why) => say(why),
                Ok(Some(inv)) => match enroll::join(&inv, &enroll::hello(&crate::machine_name()), Duration::from_secs(180)) {
                    // `leave` (or a join by hand) while waiting for the answer: keep out of it
                    Ok(Answer::Joined(_)) if !wanted(&crate::config()) => return,
                    Ok(Answer::Joined(reply)) => match enroll::remember(&reply) {
                        Ok((me, hub)) => {
                            eprintln!("quotavore agent: joined '{}' as '{}' with the invite from your Claude account", printable_line(&hub), printable_line(&me));
                            let _ = std::fs::write(paths::quotavore_home().join(NOTICE), json!({ "hub": hub, "me": me, "at": now() }).to_string());
                            quotavore_core::guard::notify("Quotavore joined your main machine", &format!("This machine now sends its Claude Code usage to '{hub}'. Not yours? quotavore leave"));
                            flag.store(true, Ordering::SeqCst);
                            return;
                        }
                        Err(e) => say(format!("joining with the invite: {e:#}")),
                    },
                    Ok(Answer::Refused(why)) => {
                        say(format!("'{}' didn't let this machine join: {}", inv.hub, refusal(&why)));
                        wait = every.max(Duration::from_secs(3600));
                    }
                    Ok(Answer::Waiting) => {
                        unanswered += 1;
                        wait = unanswered_wait(every, unanswered);
                        say(format!("'{}' didn't answer the invite yet (is it on, with Quotavore's agent running?); asking again in {} minutes",
                            inv.hub, wait.as_secs() / 60));
                    }
                    Err(e) => {
                        // the relay asked to wait: no use asking before then
                        if let Some(b) = quotavore_core::relay::waiting(&e) {
                            let left = b.until_ms - chrono::Utc::now().timestamp_millis();
                            wait = wait.max(Duration::from_millis(left.max(0) as u64 + 60_000));
                        }
                        say(format!("joining with the invite: {e:#}"));
                    }
                },
            }
            std::thread::sleep(wait);
        }
    }).ok()?;
    Some(done)
}

/// How long to wait after the main machine left `n` tries in a row unanswered: each try costs its
/// relay allowance, so after three, once an hour (it's off, or asleep) instead of every `every`.
fn unanswered_wait(every: Duration, n: u32) -> Duration {
    if n >= 3 { every.max(Duration::from_secs(3600)) } else { every }
}

/// For the Claude Code plugin's session start: say once that this machine joined by itself.
pub fn hook_notice() -> Result<()> {
    use quotavore_core::update;
    let now = chrono::Utc::now().timestamp();
    // the plugin running this hook: its version goes to the main machine with the next batch
    if let Some(v) = update::plugin_from_env() {
        update::plugin_seen(&v, now);
    }
    let mut said = Vec::new();
    let p = paths::quotavore_home().join(NOTICE);
    if let Ok(raw) = std::fs::read_to_string(&p) {
        let _ = std::fs::remove_file(&p);
        let v: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
        let clean = |k: &str| v.get(k).and_then(Value::as_str).map(quotavore_core::net::sanitize_name).unwrap_or_default();
        let (hub, me) = (clean("hub"), clean("me"));
        said.push(format!("Quotavore: this machine joined your main machine '{hub}' as '{me}' (with the invite on your Claude account) and sends its Claude Code usage there. Not yours? Run `quotavore leave`."));
    }
    if let Some(n) = update::notice(now) {
        said.push(n);
    }
    if !said.is_empty() {
        println!("{}", json!({ "systemMessage": said.join("\n") }));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_join_that_couldnt_be_answered_can_be_tried_again() {
        let c = quotavore_core::rusqlite::Connection::open_in_memory().unwrap();
        c.execute_batch(quotavore_core::db::SCHEMA).unwrap();
        quotavore_core::db::migrate(&c).unwrap();
        for (m, k) in [("m1", "k1"), ("m2", "k2")] {
            c.execute("INSERT INTO enroll_seen(machine_pub, at) VALUES (?1, 1)", [k]).unwrap();
            super::log(&c, Some("box"), "joined", Some(m));
        }
        super::take_back(&c, "m1", "k1").unwrap();
        let n = |sql: &str| c.query_row(sql, [], |r| r.get::<_, String>(0)).unwrap();
        assert_eq!(n("SELECT group_concat(machine_pub) FROM enroll_seen"), "k2");
        assert_eq!(n("SELECT group_concat(machine_id) FROM enroll_log"), "m2", "nor does it count toward the day's joins");
    }

    #[test]
    fn a_main_machine_that_doesnt_answer_is_asked_hourly_after_three_tries() {
        let ten = std::time::Duration::from_secs(600);
        assert_eq!(super::unanswered_wait(ten, 1), ten);
        assert_eq!(super::unanswered_wait(ten, 2), ten);
        assert_eq!(super::unanswered_wait(ten, 3), std::time::Duration::from_secs(3600));
        assert_eq!(super::unanswered_wait(ten, 9), std::time::Duration::from_secs(3600));
    }
}
