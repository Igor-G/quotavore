//! Connecting machines over the internet, shared by the CLI and the app: turning the relay on
//! (which also makes the invite), the invite's skill file, leaving, and the status both show.
//!
//! On the main machine, turning the relay on is the whole setup: it opens a box on the relay and
//! makes an invite. The invite reaches the user's other machines as a private skill on their
//! claude.ai account (uploaded once); Quotavore there joins by itself (see `enroll`).

use anyhow::{Context, Result};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

use crate::enroll::{self, HubInvite, Invite};
use crate::relay::{self, Owner};
use crate::{config, db, paths, service};
use rusqlite::OptionalExtension;

/// What the agent's relay thread last saw (the main machine).
pub fn hub_status_path() -> PathBuf {
    paths::quotavore_home().join("relay-status.json")
}

/// What this machine's last send to its main machine did.
pub fn send_status_path() -> PathBuf {
    paths::quotavore_home().join("send-status.json")
}

/// Write one of the status files (best effort: they're only for showing).
pub fn write_status(path: &Path, v: &Value) {
    let tmp = path.with_extension("json.tmp");
    if std::fs::write(&tmp, v.to_string()).is_ok() {
        let _ = std::fs::rename(&tmp, path);
    }
}

fn read_status(path: &Path) -> Value {
    std::fs::read(path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or(Value::Null)
}

pub fn read_send_status() -> Value {
    read_status(&send_status_path())
}

pub fn read_hub_status() -> Value {
    read_status(&hub_status_path())
}

/// Restart the agent so it picks up a change. False if it isn't installed as a service.
pub fn restart_agent() -> Result<bool> {
    if service::installed() {
        service::restart()?;
        return Ok(true);
    }
    Ok(false)
}

pub struct Enabled {
    pub owner: Owner,
    pub invite: Option<Invite>,
    pub zip: Option<PathBuf>,
    pub restarted: bool,
}

/// Turn the relay on: a box on the relay, and the invite (written as the skill to upload).
pub fn enable(url: Option<&str>) -> Result<Enabled> {
    let mut cfg = config::load();
    let owner = match Owner::from_config(&cfg) {
        Some(o) => o,
        None => {
            let url = url.unwrap_or(relay::DEFAULT_URL);
            let o = Owner::create(url).with_context(|| format!("could not open a box on the relay at {url}"))?;
            cfg["relay"] = o.to_config();
            config::save(&cfg)?;
            o
        }
    };
    make_invite(&mut cfg, &owner, false)?;
    let invite = invite(&cfg);
    let zip = match &invite {
        Some(i) if on_account(i) != Some(true) => Some(write_zip(i, None)?),
        _ => None,
    };
    Ok(Enabled { owner, invite, zip, restarted: restart_agent()? })
}

/// Turn the relay off: the box (and the invite with it) is deleted; machines send directly again.
pub fn disable() -> Result<bool> {
    let mut cfg = config::load();
    let Some(owner) = Owner::from_config(&cfg) else { return Ok(false) };
    if let Err(e) = owner.delete() {
        eprintln!("the relay didn't delete the box ({e:#}); it expires on its own after 90 days unused.");
    }
    if let Some(m) = cfg.as_object_mut() {
        m.remove("relay");
        m.remove("invite");
    }
    config::save(&cfg)?;
    let conn = db::open(&paths::db_path())?;
    conn.execute("UPDATE machines SET relay_box = NULL", [])?;
    let _ = std::fs::remove_file(hub_status_path());
    restart_agent()
}

/// Make the invite if there's none (or a new one with `fresh`: the old one stops working), and
/// tell the relay its key. True if it changed.
pub fn make_invite(cfg: &mut Value, owner: &Owner, fresh: bool) -> Result<bool> {
    let mine = enroll::claude_account();
    let (mut inv, made) = match HubInvite::from_config(cfg) {
        Some(i) if !fresh => (i, false),
        _ => (HubInvite::new(mine.iter().cloned().collect()), true),
    };
    // signed in to claude.ai since the invite was made: name the account now
    if inv.accounts.is_empty() && mine.is_some() {
        inv.accounts = mine.into_iter().collect();
    }
    let changed = made || HubInvite::from_config(cfg).is_none_or(|i| i.accounts != inv.accounts);
    if changed {
        // the relay first: if it can't take the invite, nothing is saved
        owner.set_enroll(&enroll::enroll_key(&inv.secret)).context("the relay didn't take the invite")?;
        cfg["invite"] = inv.to_config();
        config::save(cfg)?;
    }
    Ok(changed)
}

/// Turn the invite off (the relay stays on): machines can't join with it any more.
pub fn invite_off() -> Result<bool> {
    let mut cfg = config::load();
    let Some(owner) = Owner::from_config(&cfg) else { return Ok(false) };
    if HubInvite::from_config(&cfg).is_none() {
        return Ok(false);
    }
    owner.clear_enroll().context("the relay didn't turn the invite off; nothing changed")?;
    if let Some(m) = cfg.as_object_mut() {
        m.remove("invite");
    }
    config::save(&cfg)?;
    Ok(true)
}

/// The invite as other machines see it, if this machine has one.
pub fn invite(cfg: &Value) -> Option<Invite> {
    let owner = Owner::from_config(cfg)?;
    Some(HubInvite::from_config(cfg)?.invite(&owner.url, &owner.box_id, &config::machine_name()))
}

/// Where the skill file goes by default: Downloads/quotavore-invite.zip (Quotavore's own folder
/// if there's no Downloads; never the current directory, which may be a repo).
pub fn default_zip() -> PathBuf {
    paths::downloads_dir().unwrap_or_else(paths::quotavore_home).join(format!("{}.zip", enroll::SKILL))
}

/// Write the invite's skill (owner-only: it holds a key).
pub fn write_zip(inv: &Invite, path: Option<PathBuf>) -> Result<PathBuf> {
    let path = path.unwrap_or_else(default_zip);
    let tmp = path.with_extension("zip.tmp");
    std::fs::write(&tmp, enroll::skill_zip(inv)).with_context(|| format!("can't write {}", tmp.display()))?;
    config::private(&tmp, 0o600);
    std::fs::rename(&tmp, &path)?;
    Ok(path)
}

/// Is the invite on the user's claude.ai account yet? Claude Code copies the account's skills to
/// this machine too, so it shows up here once uploaded. None if Claude Code isn't signed in to
/// claude.ai here (then there's no telling).
pub fn on_account(inv: &Invite) -> Option<bool> {
    enroll::claude_account()?;
    Some(enroll::find().iter().any(|(_, i)| i.fingerprint() == inv.fingerprint()))
}

/// Once the invite is on the account, the file in Downloads has done its job: delete it (only if
/// it's still exactly the file Quotavore wrote).
pub fn tidy_zip(inv: &Invite) {
    let p = default_zip();
    if on_account(inv) == Some(true) && std::fs::read(&p).is_ok_and(|b| b == enroll::skill_zip(inv)) {
        let _ = std::fs::remove_file(p);
    }
}

/// Stop sending to the main machine, and don't join by itself again. The hub's name, if it had one.
pub fn leave() -> Result<Option<String>> {
    let mut cfg = config::load();
    let Some(m) = cfg.as_object_mut() else { anyhow::bail!("config.json isn't an object") };
    let hub = m.remove("hub").map(|h| h.get("hub_name").and_then(Value::as_str).unwrap_or("the main machine").to_owned());
    m.insert("auto_join".into(), json!(false));
    config::save(&cfg)?;
    let _ = std::fs::remove_file(paths::quotavore_home().join("joined.json"));
    let _ = std::fs::remove_file(send_status_path());
    if let Ok(conn) = db::open(&paths::db_path()) {
        let _ = conn.execute("DELETE FROM relay_out", []);
    }
    Ok(hub)
}

/// Undo `leave`: this machine may join by itself again.
pub fn allow_auto_join() -> Result<()> {
    let mut cfg = config::load();
    if cfg.get("auto_join").is_some() {
        if let Some(m) = cfg.as_object_mut() {
            m.remove("auto_join");
        }
        config::save(&cfg)?;
    }
    Ok(())
}

/// A name for a machine: printable, at most 40 characters, not this machine's or another's.
pub fn check_machine_name(conn: &rusqlite::Connection, name: &str, except_id: Option<&str>) -> Result<String> {
    let name = name.trim();
    anyhow::ensure!(!name.is_empty(), "give the machine a name");
    anyhow::ensure!(name.chars().count() <= 40, "a machine name is at most 40 characters");
    anyhow::ensure!(!name.chars().any(char::is_control), "a machine name is one line of text");
    anyhow::ensure!(name != config::machine_name(), "that's this machine's name");
    let taken: bool = conn.query_row("SELECT EXISTS(SELECT 1 FROM machines WHERE name = ?1 AND machine_id IS NOT ?2)",
                                     rusqlite::params![name, except_id], |r| r.get(0))?;
    anyhow::ensure!(!taken, "another machine is already called '{name}'");
    Ok(name.to_owned())
}

/// Rename a paired machine here: its usage so far, its sessions, and what it sends from now on
/// show under the new name. The machine itself isn't told (it doesn't need its name). Returns
/// the new name.
pub fn rename_machine(conn: &mut rusqlite::Connection, old: &str, new: &str) -> Result<String> {
    let mid: String = conn.query_row("SELECT machine_id FROM machines WHERE name = ?1", [old], |r| r.get(0))
        .optional()?
        .with_context(|| format!("no paired machine called '{old}' (see quotavore hub machines)"))?;
    let new = check_machine_name(conn, new, Some(&mid))?;
    if new == old {
        return Ok(new);
    }
    let tx = conn.transaction()?;
    tx.execute("UPDATE machines SET name = ?1 WHERE machine_id = ?2", rusqlite::params![new, mid])?;
    // every table that keeps the machine's name with its rows
    let tables: Vec<String> = tx.prepare(
        "SELECT m.name FROM sqlite_master m, pragma_table_info(m.name) p WHERE m.type = 'table' AND p.name = 'machine'")?
        .query_map([], |r| r.get(0))?.collect::<Result<_, _>>()?;
    for t in tables {
        tx.execute(&format!("UPDATE \"{}\" SET machine = ?1 WHERE machine = ?2", t.replace('"', "\"\"")), [&new, old])?;
    }
    tx.commit()?;
    Ok(new)
}

/// Everything the Machines page and `quotavore relay` show about connecting.
pub fn status() -> Value {
    let cfg = config::load();
    let conn = db::open(&paths::db_path()).ok();
    let mut out = json!({ "this": config::machine_name() });
    if let Some(o) = Owner::from_config(&cfg) {
        let live = read_status(&hub_status_path());
        out["relay"] = json!({ "url": o.url, "box": o.box_id.get(..8).unwrap_or(&o.box_id), "live": live });
        if let Some(inv) = invite(&cfg) {
            let zip = default_zip();
            out["invite"] = json!({
                "fingerprint": inv.fingerprint(),
                "account": inv.account.is_some(),
                "on_account": on_account(&inv),
                "zip": zip.is_file().then(|| zip.display().to_string()),
            });
        }
        if let Some(c) = &conn {
            let joins: Vec<Value> = c.prepare(crate::db::RECENT_JOINS)
                .and_then(|mut q| q.query_map([], |r| Ok(json!({ "at": r.get::<_, i64>(0)?, "name": r.get::<_, Option<String>>(1)?, "outcome": r.get::<_, String>(2)? })))
                    .map(|it| it.filter_map(|r| r.ok()).collect()))
                .unwrap_or_default();
            out["joins"] = json!(joins);
            // per machine: does it send through the relay (it has: every machine is registered
            // with the box, so a machine on the same network could), did it join with the invite
            let via: serde_json::Map<String, Value> = c.prepare(
                "SELECT m.name, m.relay_box IS NOT NULL AND m.relay_batch > 0, EXISTS(SELECT 1 FROM enroll_log e WHERE e.machine_id = m.machine_id AND e.outcome = 'joined') FROM machines m")
                .and_then(|mut q| q.query_map([], |r| Ok((r.get::<_, String>(0)?, json!({ "relay": r.get::<_, bool>(1)?, "invite": r.get::<_, bool>(2)? }))))
                    .map(|it| it.filter_map(|r| r.ok()).collect()))
                .unwrap_or_default();
            out["machines"] = Value::Object(via);
        }
    }
    if let Some(h) = cfg.get("hub") {
        let relay = relay::from_value(h.get("relay")).map(|(u, _)| u);
        let waiting: i64 = conn.as_ref().and_then(|c| c.query_row("SELECT COUNT(*) FROM relay_out", [], |r| r.get(0)).ok()).unwrap_or(0);
        out["sends"] = json!({
            "hub": h.get("hub_name"),
            "relay": relay,
            "direct": h.get("url").and_then(Value::as_str).filter(|u| !u.is_empty()),
            "joined": h.get("joined").and_then(Value::as_str).unwrap_or("code"),
            "joined_at": h.get("joined_at"),
            "last": read_status(&send_status_path()),
            "waiting": waiting,
        });
    } else if cfg.get("relay").is_none() {
        // not connected: is there an invite it's about to join with, or did the user say no?
        out["auto_join"] = json!(cfg.get("auto_join").and_then(Value::as_bool) != Some(false));
        if let Ok(Some(inv)) = enroll::pick(&enroll::find(), enroll::claude_account().as_deref()) {
            out["found"] = json!({ "hub": inv.hub, "fingerprint": inv.fingerprint() });
        }
    }
    out
}

/// Ask paired machines to install the newest release: the one called `name`, or every machine
/// behind it. Their next reply or receipt carries the ask (`hub::ask_for`). Returns the release and,
/// per machine, whether it was asked or why not.
pub fn ask_update(conn: &rusqlite::Connection, name: Option<&str>, now: i64) -> Result<(String, Vec<(String, std::result::Result<(), String>)>)> {
    let latest = crate::update::latest().context("no release is known yet: check for updates first (Settings › Updates › Check now)")?;
    Ok((latest.clone(), ask_update_to(conn, name, &latest, now)?))
}

fn ask_update_to(conn: &rusqlite::Connection, name: Option<&str>, latest: &str, now: i64) -> Result<Vec<(String, std::result::Result<(), String>)>> {
    let rows: Vec<(String, String, Option<String>, Option<String>)> = conn
        .prepare("SELECT machine_id, name, version, os FROM machines ORDER BY name")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get::<_, Option<String>>(3)?)))?
        .collect::<rusqlite::Result<_>>()?;
    if let Some(n) = name {
        anyhow::ensure!(rows.iter().any(|r| r.1 == n), "no paired machine called '{n}' (see quotavore hub machines)");
    }
    let mut out = Vec::new();
    for (mid, n, version, os) in rows.into_iter().filter(|r| name.is_none_or(|x| x == r.1)) {
        let v = version.as_deref().unwrap_or("");
        let outcome = if !crate::update::newer(latest, v) && crate::update::parse(v).is_some() {
            if name.is_none() {
                continue;
            }
            Err(format!("it already runs {v}"))
        } else if os.as_deref() == Some("windows") {
            Err("Quotavore doesn't update itself on Windows yet: run `quotavore update` there".into())
        } else if crate::update::parse(v).is_none() || crate::update::newer(crate::update::ASKS_FROM, v) {
            Err(format!("it runs {}, which can't be updated from here: run `quotavore update` there once, or turn on Update automatically",
                        if v.is_empty() { "an old version" } else { v }))
        } else {
            conn.execute("UPDATE machines SET update_to = ?1, update_at = ?2, update_error = NULL WHERE machine_id = ?3",
                         rusqlite::params![latest, now, mid])?;
            Ok(())
        };
        out.push((n, outcome));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A renamed machine's past usage, sessions and readings move with it; other machines'
    /// don't; a name that's taken, empty or too long is refused.
    #[test]
    fn renaming_a_machine_moves_everything_it_sent() {
        let mut c = rusqlite::Connection::open_in_memory().unwrap();
        c.execute_batch(db::SCHEMA).unwrap();
        db::migrate(&c).unwrap();
        c.execute("INSERT INTO machines(machine_id, name, key_hex) VALUES ('m1', 'host-48213', 'k'), ('m2', 'laptop', 'k')", []).unwrap();
        c.execute("INSERT INTO requests(req_id, msg_id, machine, session_id) VALUES ('r1', 'a', 'host-48213', 's1'), ('r2', 'b', 'laptop', 's2')", []).unwrap();
        c.execute("INSERT INTO live(machine, pid, session_id, status) VALUES ('host-48213', 7, 's1', 'busy')", []).unwrap();
        assert_eq!(rename_machine(&mut c, "host-48213", "  server  ").unwrap(), "server");
        let count = |sql: &str| c.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap();
        assert_eq!(count("SELECT COUNT(*) FROM machines WHERE name = 'server' AND machine_id = 'm1'"), 1);
        assert_eq!(count("SELECT COUNT(*) FROM requests WHERE machine = 'server'"), 1);
        assert_eq!(count("SELECT COUNT(*) FROM live WHERE machine = 'server'"), 1);
        assert_eq!(count("SELECT COUNT(*) FROM requests WHERE machine = 'laptop'"), 1, "the other machine's rows stay");
        assert_eq!(count("SELECT COUNT(*) FROM requests WHERE machine = 'host-48213'"), 0);
        // refused
        assert!(rename_machine(&mut c, "server", "laptop").unwrap_err().to_string().contains("already called"));
        assert!(rename_machine(&mut c, "server", "  ").is_err());
        assert!(rename_machine(&mut c, "server", &"x".repeat(41)).is_err());
        assert!(rename_machine(&mut c, "server", "two\nlines").is_err());
        assert!(rename_machine(&mut c, "nobody", "x").unwrap_err().to_string().contains("no paired machine"));
        // the same name again changes nothing
        assert_eq!(rename_machine(&mut c, "server", "server").unwrap(), "server");
    }

    /// Every machine behind is asked, one too old to understand is told how instead, one already
    /// there is left alone (or, named, says so).
    #[test]
    fn asking_machines_to_update() {
        let c = rusqlite::Connection::open_in_memory().unwrap();
        c.execute_batch(db::SCHEMA).unwrap();
        db::migrate(&c).unwrap();
        c.execute("INSERT INTO machines(machine_id, name, key_hex, version) VALUES
                   ('m1', 'box', 'k', '0.10.12'), ('m2', 'old', 'k', '0.10.9'), ('m3', 'done', 'k', '0.10.13'), ('m4', 'never', 'k', NULL)", []).unwrap();
        c.execute("INSERT INTO machines(machine_id, name, key_hex, version, os) VALUES ('m5', 'win', 'k', '0.10.12', 'windows')", []).unwrap();
        let out = ask_update_to(&c, None, "0.10.13", 500).unwrap();
        let got: Vec<(&str, bool)> = out.iter().map(|(n, r)| (n.as_str(), r.is_ok())).collect();
        assert_eq!(got, [("box", true), ("never", false), ("old", false), ("win", false)]);
        assert!(out[3].1.as_ref().unwrap_err().contains("Windows"));
        assert!(out[2].1.as_ref().unwrap_err().contains("run `quotavore update` there"));
        let asked: (String, i64) = c.query_row("SELECT update_to, update_at FROM machines WHERE name = 'box'", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!(asked, ("0.10.13".into(), 500));
        let none: i64 = c.query_row("SELECT COUNT(*) FROM machines WHERE update_to IS NOT NULL", [], |r| r.get(0)).unwrap();
        assert_eq!(none, 1, "only the one that can is asked");
        assert!(ask_update_to(&c, Some("done"), "0.10.13", 600).unwrap()[0].1.as_ref().unwrap_err().contains("already runs"));
        assert!(ask_update_to(&c, Some("nobody"), "0.10.13", 600).is_err());
    }
}
