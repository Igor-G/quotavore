//! `quotavore clean`: the disk space Claude Code's leftovers take here, and moving them to a trash
//! for a week (`quotavore_core::storage` has the rules).

use anyhow::{bail, Result};
use std::io::{BufRead, IsTerminal, Write};

use quotavore_core::storage::{self, Kind, KINDS, LEFTOVERS, TRASH, TRASH_DAYS};
use quotavore_core::transcript::printable_line;
use quotavore_core::{db, paths};

pub fn size(b: u64) -> String {
    let b = b as f64;
    if b >= 1e9 {
        format!("{:.1} GB", b / 1e9)
    } else if b >= 1e6 {
        format!("{:.0} MB", b / 1e6)
    } else if b >= 1e3 {
        format!("{:.0} KB", b / 1e3)
    } else {
        format!("{b:.0} B")
    }
}

fn home(p: &str) -> String {
    match std::env::var("HOME").ok().or_else(|| std::env::var("USERPROFILE").ok()).filter(|h| !h.is_empty()) {
        Some(h) if p.starts_with(&h) => format!("~{}", &p[h.len()..]),
        _ => p.to_owned(),
    }
}

fn ask(q: &str) -> Result<bool> {
    if !std::io::stdin().is_terminal() {
        bail!("{q} Run it again with --yes to go ahead.");
    }
    print!("{q} [y/N] ");
    std::io::stdout().flush()?;
    let mut a = String::new();
    std::io::stdin().lock().read_line(&mut a)?;
    Ok(matches!(a.trim(), "y" | "Y" | "yes" | "Yes"))
}

fn kinds_from(args: &[String]) -> Result<Vec<Kind>> {
    let mut out = Vec::new();
    for a in args {
        match a.as_str() {
            "leftovers" | "all-leftovers" => out.extend(LEFTOVERS),
            k => match Kind::parse(k) {
                Some(k) => out.push(k),
                None => bail!("no kind called {k}; one of: {}, or leftovers", KINDS.map(|k| k.id()).join(", ")),
            },
        }
    }
    out.dedup();
    Ok(out)
}

pub fn run(args: &[String], days: Option<i64>, yes: bool, undo: Option<&str>, empty: bool, all: bool, json: bool) -> Result<()> {
    let now = chrono::Utc::now().timestamp();
    if let Some(id) = undo {
        let r = storage::undo(Some(id).filter(|i| !i.is_empty()))?;
        if json {
            println!("{}", serde_json::to_string_pretty(&r)?);
            return Ok(());
        }
        println!("put back {} item{} from {}", r.restored, if r.restored == 1 { "" } else { "s" }, r.id);
        for k in &r.kept {
            println!("  left in the trash (something new is in its place): {}", printable_line(&home(k)));
        }
        return Ok(());
    }
    if empty {
        let freed = storage::empty(None, now);
        println!("emptied the trash: {} freed", size(freed));
        return Ok(());
    }
    // what Quotavore has read: a transcript it hasn't finished stays
    let conn = db::open_ro(&paths::db_path()).ok();
    if matches!(args.first().map(String::as_str), Some("session" | "sessions")) {
        return if args.len() == 1 {
            let r = storage::scan(conn.as_ref(), None, now);
            if json {
                println!("{}", serde_json::to_string_pretty(&r.sessions)?);
                return Ok(());
            }
            sessions(&r, if all { usize::MAX } else { 15 }, now);
            println!("Clean one that's ended: quotavore clean session <id>   (it can't be resumed after)");
            Ok(())
        } else {
            clean_sessions(conn.as_ref(), &args[1..], yes, json, now)
        };
    }
    let kinds = kinds_from(args)?;
    if kinds.is_empty() {
        let r = storage::scan(conn.as_ref(), days, now);
        if json {
            println!("{}", serde_json::to_string_pretty(&r)?);
            return Ok(());
        }
        return show(&r, all);
    }
    let r = storage::scan(conn.as_ref(), days, now);
    let picked: Vec<&storage::Group> = r.groups.iter().filter(|g| kinds.iter().any(|k| k.id() == g.kind)).collect();
    let items: usize = picked.iter().map(|g| g.items.len()).sum();
    if items == 0 {
        println!("nothing to clean in {}", picked.iter().map(|g| g.kind).collect::<Vec<_>>().join(", "));
        return Ok(());
    }
    let bytes: u64 = picked.iter().map(|g| g.bytes).sum();
    if !yes && !json {
        for g in &picked {
            if !g.items.is_empty() {
                println!("  {:<17} {:>8}  {} item{}", g.kind, size(g.bytes), g.items.len(), if g.items.len() == 1 { "" } else { "s" });
            }
        }
        if kinds.contains(&Kind::Old) {
            println!("Old sessions can't be resumed once they're gone (Quotavore keeps their usage).");
        }
        if !ask(&format!("Move these to the trash (about {})? They stay there {TRASH_DAYS} days; `quotavore clean --undo` puts them back.", size(bytes)))? {
            println!("nothing moved");
            return Ok(());
        }
    }
    let c = storage::clean(conn.as_ref(), &kinds, days, now)?;
    if json {
        println!("{}", serde_json::to_string_pretty(&c)?);
        return Ok(());
    }
    println!("moved {} item{} ({}) to the trash{}", c.moved, if c.moved == 1 { "" } else { "s" }, size(c.bytes),
             c.id.as_ref().map(|i| format!(" as {i}")).unwrap_or_default());
    println!("The space is freed in {TRASH_DAYS} days, or now with `quotavore clean --empty`. Undo: quotavore clean --undo");
    if c.held > 0 {
        println!("{} left alone: Quotavore hasn't finished reading {} yet (is the agent running?)", c.held, if c.held == 1 { "it" } else { "them" });
    }
    for f in &c.failed {
        println!("  couldn't move {}", printable_line(&home(f)));
    }
    Ok(())
}

fn sessions(r: &storage::Report, n: usize, now: i64) {
    let total: u64 = r.sessions.iter().map(|x| x.total).sum();
    println!("Biggest sessions (of {} in all here):", size(total));
    for x in r.sessions.iter().take(n) {
        let name = [x.project.as_deref(), x.title.as_deref()].into_iter().flatten().collect::<Vec<_>>().join(" · ");
        let state = match x.hold {
            Some("running") => "running".to_owned(),
            _ => format!("used {}", ago(now - x.used)),
        };
        println!("  {:>8}  {}  {:<14} {}", size(x.total), &x.id[..8], state, printable_line(&name));
        let parts: Vec<String> = [("transcript", x.transcript), ("subagents", x.subagents), ("tool outputs", x.outputs), ("checkpoints", x.checkpoints)]
            .iter().filter(|p| p.1 >= 1 << 20).map(|(k, b)| format!("{k} {}", size(*b))).collect();
        if !parts.is_empty() {
            println!("            {}", parts.join(" · "));
        }
    }
}

fn ago(secs: i64) -> String {
    match secs.max(0) {
        s if s < 3600 => format!("{}m ago", s / 60),
        s if s < 86400 => format!("{}h ago", s / 3600),
        s => format!("{}d ago", s / 86400),
    }
}

fn clean_sessions(conn: Option<&rusqlite::Connection>, ids: &[String], yes: bool, json: bool, now: i64) -> Result<()> {
    if !yes && !json {
        let r = storage::scan(conn, None, now);
        let mut bytes = 0;
        for want in ids {
            if let Some(x) = r.sessions.iter().find(|x| want.len() >= 8 && x.id.starts_with(&want.to_ascii_lowercase())) {
                println!("  {:>8}  {}  {}", size(x.total), &x.id[..8], printable_line(&x.project.clone().unwrap_or_default()));
                bytes += x.total;
            }
        }
        println!("These sessions can't be resumed once they're gone (Quotavore keeps their usage).");
        if !ask(&format!("Move them to the trash (about {})? They stay there {TRASH_DAYS} days; `quotavore clean --undo` puts them back.", size(bytes)))? {
            println!("nothing moved");
            return Ok(());
        }
    }
    let c = storage::clean_sessions(conn, ids, now)?;
    if json {
        println!("{}", serde_json::to_string_pretty(&c)?);
        return Ok(());
    }
    if c.moved > 0 {
        println!("moved {} ({}) to the trash as {}", if c.moved == 1 { "1 item".to_owned() } else { format!("{} items", c.moved) }, size(c.bytes), c.id.as_deref().unwrap_or(""));
        println!("The space is freed in {TRASH_DAYS} days, or now with `quotavore clean --empty`. Undo: quotavore clean --undo");
    } else {
        println!("nothing moved");
    }
    for f in &c.failed {
        println!("  left alone: {}", printable_line(&home(f)));
    }
    Ok(())
}

fn show(r: &storage::Report, all: bool) -> Result<()> {
    println!("Claude Code's data here: {} in {}", size(r.claude_bytes), home(&r.claude_dir));
    println!("Quotavore's own data:    {}", size(r.quotavore_bytes));
    println!("Left over and can go:    {}", size(r.cleanable_bytes));
    if !r.finished.is_empty() {
        println!(
            "Finished sessions:       {} in {} big session{} not used for {}+ days (`quotavore clean session <id>`)",
            size(r.finished_bytes), r.finished.len(), if r.finished.len() == 1 { "" } else { "s" }, storage::FINISHED_DAYS
        );
        for x in r.finished.iter().filter_map(|id| r.sessions.iter().find(|x| &x.id == id)).take(3) {
            let name = [x.project.as_deref(), x.title.as_deref()].into_iter().flatten().collect::<Vec<_>>().join(" · ");
            println!("    {:>8}  {}  used {:<8} {}", size(x.total), &x.id[..8], ago(r.at - x.used), printable_line(&name));
        }
    }
    if let (Some(free), Some(total)) = (r.disk_free, r.disk_total) {
        let low = free < 20_000_000_000 || (total > 0 && free * 10 < total);
        println!("Free on this disk:       {} of {}{}", size(free), size(total), if low { "  (nearly full)" } else { "" });
    }
    println!();
    for g in &r.groups {
        println!("{:<17} {:>8}  {} item{}, unchanged {}+ days", g.kind, size(g.bytes), g.items.len(), if g.items.len() == 1 { "" } else { "s" }, g.days);
        println!("  {}", g.label);
        let n = if all { g.items.len() } else { 3.min(g.items.len()) };
        for i in &g.items[..n] {
            let what = match (&i.project, &i.session) {
                (Some(p), Some(s)) => format!("{p} · {}", &s[..8.min(s.len())]),
                (Some(p), None) => p.clone(),
                (None, Some(s)) => s[..8.min(s.len())].to_owned(),
                (None, None) => i.paths.first().and_then(|p| p.file_name()).map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
            };
            println!("    {:>8}  {:>3} days  {}", size(i.bytes), i.age_days, printable_line(&what));
        }
        if g.items.len() > n {
            println!("    … {} more (--all lists them)", g.items.len() - n);
        }
    }
    println!();
    if !r.sessions.is_empty() {
        sessions(r, 5, r.at);
        println!("    (quotavore clean sessions lists more)");
        println!();
    }
    match r.cleanup_period_days {
        Some(d) => println!("Claude Code deletes transcripts after {d} days here (cleanupPeriodDays in settings.json)."),
        None => println!("Claude Code deletes transcripts after its default of 30 days (cleanupPeriodDays in settings.json)."),
    }
    if r.held > 0 {
        println!("{} left alone: Quotavore hasn't finished reading {} yet.", r.held, if r.held == 1 { "it" } else { "them" });
    }
    for t in r.trash.iter().take(3) {
        println!("In the trash: {} ({}, {} item{}) · `quotavore clean --undo {}` puts it back", t.id, size(t.bytes), t.items, if t.items == 1 { "" } else { "s" }, t.id);
    }
    if r.cleanable_bytes > 0 {
        println!("Clean: quotavore clean leftovers   (everything above but old-sessions)");
        println!("       quotavore clean <kind>      (one kind; --days N for older ones only)");
        println!("Cleaned items go to {} for {TRASH_DAYS} days first.", home(&format!("{}/{TRASH}", r.claude_dir)));
    }
    Ok(())
}
