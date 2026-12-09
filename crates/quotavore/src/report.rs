//! Terminal report over the local database. Temporary front-end until the
//! menu bar app exists; also how we validate what the agent collected.

use anyhow::Result;
use chrono::{Duration, SecondsFormat, TimeZone, Utc};
use rusqlite::Connection;

use quotavore_core::transcript::printable;
use quotavore_core::{db, paths};

fn money(x: f64) -> String {
    let x = if x.abs() < 0.005 { 0.0 } else { x }; // no "$-0.00"
    if x < 100.0 {
        return format!("${x:.2}");
    }
    let digits = format!("{:.0}", x);
    let mut out = String::new();
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    format!("${out}")
}

fn pct(part: f64, total: f64) -> String {
    if total <= 0.0 { "-".into() } else { format!("{:.1}%", 100.0 * part / total) }
}

fn when(epoch_s: i64) -> String {
    Utc.timestamp_opt(epoch_s, 0)
        .single()
        .map(|t| t.with_timezone(&chrono::Local).format("%a %H:%M").to_string())
        .unwrap_or_default()
}

pub fn report(days: i64) -> Result<()> {
    let conn: Connection = db::open(&paths::db_path())?;
    let since = (Utc::now() - Duration::days(days)).to_rfc3339_opts(SecondsFormat::Millis, true);
    let since_ms = (Utc::now() - Duration::days(days)).timestamp_millis();

    // ---- plan meter -------------------------------------------------------------
    // Each session's status line carries the limits from ITS OWN last API response,
    // so idle sessions report stale, lower values. Usage within a window never goes
    // down, so the true reading is the MAX across samples with the same reset time.
    println!("PLAN METER (from the status line; account-wide, includes claude.ai chat)");
    let iso = |epoch_s: i64| {
        Utc.timestamp_opt(epoch_s, 0).single().unwrap_or_default().to_rfc3339_opts(SecondsFormat::Millis, true)
    };
    let now_s = Utc::now().timestamp();
    let mut windows: Vec<(&str, i64, f64, i64)> = Vec::new(); // (name, reset, pct, length_s)
    for (name, pct_col, reset_col, len) in
        [("5h", "five_pct", "five_reset", 5 * 3600), ("week", "week_pct", "week_reset", 7 * 86400)]
    {
        let sql = format!(
            "SELECT {reset_col}, MAX({pct_col}), MIN({pct_col}), COUNT(*) FROM meter
             WHERE {pct_col} IS NOT NULL AND {reset_col} > ?1
             GROUP BY {reset_col} ORDER BY {reset_col} DESC LIMIT 1"
        );
        let row = conn.query_row(&sql, [now_s], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, f64>(1)?, r.get::<_, f64>(2)?, r.get::<_, i64>(3)?))
        });
        match row {
            Ok((reset, max, min, n)) => {
                let stale = if min < max { format!("  ({n} samples; idle sessions reported as low as {min:.0}%)") } else { String::new() };
                println!("  {name:<5}: {max:.0}%  resets {}{stale}", when(reset));
                windows.push((name, reset, max, len));
            }
            Err(_) => println!("  {name:<5}: -  (no live sample yet: send any message in Claude Code)"),
        }
    }

    // Calibration: laptop spend inside the window vs. the meter. Untracked use
    // (other machines, claude.ai chat) also moves the meter, so this is a LOWER
    // bound on what 1% is worth.
    let mut per_pct: Vec<(&str, i64, f64, f64)> = Vec::new(); // (name, window start, $ per 1%, pct)
    for (name, reset, pct, len) in &windows {
        let start = reset - len;
        let spent: f64 = conn.query_row(
            "SELECT COALESCE(SUM(cost),0) FROM requests WHERE ts >= ?1", [iso(start)], |r| r.get(0))?;
        if *pct >= 1.0 && spent > 0.0 {
            let v = spent / pct;
            println!("  {name:<5}: {} tracked here this window -> 1% >= ~{}, full window >= ~{} at list price",
                     money(spent), money(v), money(v * 100.0));
            per_pct.push((name, start, v, *pct));
        }
    }

    // Requirement 6 preview: each session's share of the current windows, in meter points.
    for (name, start, v, pct) in &per_pct {
        println!("  top contributors to the current {name} window ({pct:.0}% used):");
        let mut q = conn.prepare(
            "SELECT session_id, MAX(project), SUM(cost) FROM requests WHERE ts >= ?1
             GROUP BY session_id ORDER BY 3 DESC LIMIT 5")?;
        let home = dirs_home();
        for r in q.query_map([iso(*start)], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?, r.get::<_, f64>(2)?)))? {
            let (s, p, c) = r?;
            println!("      {:<8} {:>5.1} pts  {:>9}  {}", cell(&s, 8), c / v,
                     money(c), trunc(&p.unwrap_or_default().replacen(&home, "~", 1), 40));
        }
    }
    let _ = since_ms;

    // ---- spend ------------------------------------------------------------------
    let (reqs, total): (i64, f64) = conn.query_row(
        "SELECT COUNT(*), COALESCE(SUM(cost),0) FROM requests WHERE ts >= ?1", [&since], |r| Ok((r.get(0)?, r.get(1)?)))?;
    println!("\nLAST {days} DAYS: {reqs} API requests, {} at list price (proxy, not a bill)", money(total));
    if reqs == 0 {
        println!("  nothing recorded yet: Quotavore records Claude Code's activity on this machine while its");
        println!("  agent runs (`quotavore agent status` says whether it does; `quotavore agent install` starts it)");
        return Ok(());
    }

    println!("  who started the turn:");
    let mut q = conn.prepare(
        "SELECT CASE WHEN sidechain = 1 THEN 'subagent' ELSE COALESCE(turn_origin,'?') END o, SUM(cost)
         FROM requests WHERE ts >= ?1 GROUP BY o ORDER BY 2 DESC")?;
    for r in q.query_map([&since], |r| Ok((r.get::<_, String>(0)?, r.get::<_, f64>(1)?)))? {
        let (o, c) = r?;
        let o = cell(&o, 40);
        println!("    {o:<18} {:>10}  {:>6}", money(c), pct(c, total));
    }

    println!("  by model:");
    let mut q = conn.prepare("SELECT model, COUNT(*), SUM(cost) FROM requests WHERE ts >= ?1 GROUP BY model ORDER BY 3 DESC LIMIT 6")?;
    for r in q.query_map([&since], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, f64>(2)?)))? {
        let (m, n, c) = r?;
        let m = cell(&m, 40);
        println!("    {m:<22} {n:>7} reqs {:>10}  {:>6}", money(c), pct(c, total));
    }

    println!("  by surface:");
    let mut q = conn.prepare("SELECT entrypoint, machine, SUM(cost) FROM requests WHERE ts >= ?1 GROUP BY 1,2 ORDER BY 3 DESC")?;
    for r in q.query_map([&since], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, f64>(2)?)))? {
        let (e, m, c) = r?;
        let (e, m) = (cell(&e, 24), cell(&m, 40));
        println!("    {e:<12} on {m:<16} {:>10}  {:>6}", money(c), pct(c, total));
    }

    println!("  subagents by type:");
    let mut q = conn.prepare(
        "SELECT COALESCE(a.agent_type,'general-purpose'), COUNT(DISTINCT r.agent_id), SUM(r.cost)
         FROM requests r LEFT JOIN agents a ON a.session_id = r.session_id AND a.agent_id = r.agent_id
         WHERE r.sidechain = 1 AND r.ts >= ?1 GROUP BY 1 ORDER BY 3 DESC LIMIT 6")?;
    for r in q.query_map([&since], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, f64>(2)?)))? {
        let (t, n, c) = r?;
        let t = cell(&t, 40);
        println!("    {t:<22} {n:>4} agents {:>10}  {:>6}", money(c), pct(c, total));
    }

    println!("  top sessions:");
    let home = dirs_home();
    let mut q = conn.prepare(
        "SELECT session_id, MAX(project), COUNT(*), SUM(cost), SUM(sidechain), MAX(ts)
         FROM requests WHERE ts >= ?1 GROUP BY session_id ORDER BY 4 DESC LIMIT 10")?;
    for r in q.query_map([&since], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?, r.get::<_, i64>(2)?,
                                           r.get::<_, f64>(3)?, r.get::<_, i64>(4)?, r.get::<_, String>(5)?)))? {
        let (s, p, n, c, side, last) = r?;
        let p = p.unwrap_or_default().replacen(&home, "~", 1);
        println!("    {:<8} {:>10} {:>6}  {n:>6} reqs ({side} sub)  last {}  {}",
                 cell(&s, 8), money(c), pct(c, total), cell(&last, 16), trunc(&p, 44));
    }

    // ---- live & limits ------------------------------------------------------------
    println!("\nRUNNING NOW (Claude Code processes, all machines):");
    let mut q = conn.prepare(
        "SELECT machine, pid, COALESCE(status,'?'), COALESCE(name,''), COALESCE(entrypoint,'?')
         FROM live ORDER BY machine, updated_at DESC LIMIT 30")?;
    let mut any = false;
    for r in q.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, String>(2)?,
                                     r.get::<_, String>(3)?, r.get::<_, String>(4)?)))? {
        let (m, pid, st, name, ep) = r?;
        let (st, name, ep) = (cell(&st, 12), cell(&name, 60), cell(&ep, 24));
        println!("    {:<18} pid {pid:<6} {st:<5} {ep:<8} {name}", trunc(&m, 18));
        any = true;
    }
    if !any {
        println!("    (none)");
    }

    let mut q = conn.prepare("SELECT name, last_seen FROM machines ORDER BY last_seen DESC")?;
    let ms: Vec<(String, Option<i64>)> = q.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.filter_map(|r| r.ok()).collect();
    if !ms.is_empty() {
        println!("\nPAIRED MACHINES:");
        for (n, seen) in ms {
            let ago = seen.map_or("never".into(), |s| format!("{}s ago", Utc::now().timestamp() - s));
            println!("    {:<20} last seen {ago}", cell(&n, 40));
        }
    }

    let mut q = conn.prepare("SELECT substr(ts,1,10), kind, COUNT(*) FROM limit_hits WHERE ts >= ?1 GROUP BY 1,2 ORDER BY 1 DESC LIMIT 8")?;
    let rows: Vec<(String, String, i64)> = q
        .query_map([(Utc::now() - Duration::days(30)).to_rfc3339_opts(SecondsFormat::Millis, true)],
                   |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .filter_map(|r| r.ok())
        .collect();
    if !rows.is_empty() {
        println!("\nLIMIT HITS (last 30 days):");
        for (d, k, n) in rows {
            let (d, k) = (cell(&d, 10), cell(&k, 24));
            println!("    {d}  {k:<10} x{n}");
        }
    }
    Ok(())
}

fn dirs_home() -> String {
    std::env::var("HOME").or_else(|_| std::env::var("USERPROFILE")).unwrap_or_default()
}

/// Shortened with an ellipsis. Its text comes from transcripts and other machines, so no
/// control characters (they could rewrite the terminal) and on one line.
fn trunc(s: &str, n: usize) -> String {
    let s = printable(s).replace(['\n', '\t'], " ");
    if s.chars().count() <= n { s } else { format!("{}…", s.chars().take(n - 1).collect::<String>()) }
}

/// The first `n` characters (not bytes, which could split one), printable.
fn cell(s: &str, n: usize) -> String {
    printable(s).replace(['\n', '\t'], " ").chars().take(n).collect()
}

#[cfg(test)]
mod tests {
    #[test]
    fn cells_cut_characters_not_bytes_and_drop_escapes() {
        assert_eq!(super::cell("ééééééééé", 8), "éééééééé");
        assert_eq!(super::cell("ab\u{1b}[2Jc\nd", 8), "ab[2Jc d");
        assert_eq!(super::trunc("x\u{9b}yz", 3), "xyz");
        assert_eq!(super::trunc("abcdef", 4), "abc…");
    }
}
