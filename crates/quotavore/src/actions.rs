//! `quotavore advise | apply | undo | applied | auto`: terminal front-end over
//! `quotavore_core::actions` (the menu bar app uses the same functions).

use anyhow::Result;

use quotavore_core::actions::{self as core, Outcome};
use quotavore_core::advise::{Basis, Tier};
use quotavore_core::transcript::{printable, printable_line};
use quotavore_core::{db, paths};

fn money(x: f64) -> String {
    if x >= 100.0 { format!("${x:.0}") } else { format!("${x:.2}") }
}

fn pts(usd: f64, per: Option<f64>) -> String {
    per.map(|p| format!(" (≤{:.1} weekly pts)", usd / p)).unwrap_or_default()
}

/// What apply and undo did: file paths in it come from transcripts (a project's folder) or
/// another machine, so each line is printed plain.
fn print_log(log: &[String]) {
    for l in log_rows(log) {
        println!("{l}");
    }
}

fn log_rows(log: &[String]) -> Vec<String> {
    log.iter().map(|l| format!("    {}", printable_line(l))).collect()
}

pub fn advise(days: i64, json: bool) -> Result<()> {
    let r = core::compute(days)?;
    if json {
        println!("{}", serde_json::to_string_pretty(&r.findings)?);
        return Ok(());
    }
    let journal = core::load_journal();
    println!("QUOTAVORE ADVICE · last {} days · {} tracked at list price{}",
             r.days, money(r.total),
             r.usd_per_pt.map(|p| format!(" · 1 weekly point ≥ {}", money(p))).unwrap_or_default());
    if r.findings.is_empty() {
        println!("  nothing worth changing right now.");
    }
    let open = r.findings.iter().filter(|f| !core::is_active(&journal, &f.id));
    let together = quotavore_core::advise::combined_saving(open, r.total * 7.0 / r.days.max(1) as f64);
    if together > 0.0 {
        println!("together: up to ≈{}/wk{}, alternatives counted once", money(together), pts(together, r.usd_per_pt));
    }
    // more than one machine in the window: each finding says which it comes from
    let many = r.scope.as_ref().is_some_and(|s| s.values().flatten().collect::<std::collections::HashSet<_>>().len() > 1);
    for (i, f) in r.findings.iter().enumerate() {
        let tier = match f.tier { Tier::Auto => "auto", Tier::Review => "review", Tier::Advice => "advice" };
        let basis = match f.basis { Basis::Measured => "measured", Basis::Modelled => "estimated" };
        let saves = f.saving_usd_week.map(|s| format!("  saves ≈{}/wk{} ({basis})", money(s), pts(s, r.usd_per_pt))).unwrap_or_default();
        // titles and evidence quote transcripts (skill names, task descriptions): printable only
        println!("\n{:>2}. [{tier}] {}{saves}", i + 1, printable_line(&f.title));
        for e in &f.evidence {
            println!("      · {}", printable_line(e));
        }
        // with more than one machine: where it comes from, most first
        let mut on: Vec<(String, f64)> = r.by_machine.as_ref().and_then(|b| b.get(&f.id)).cloned().unwrap_or_default();
        if many && !on.is_empty() {
            on.sort_by(|a, b| b.1.total_cmp(&a.1));
            let list: Vec<String> = on.iter().map(|(m, u)| format!("{} ≈{}/wk", printable_line(m), money(*u))).collect();
            println!("      on: {}", list.join(", "));
        }
        println!("      fix: {}", printable(&f.fix));
        if !f.changes.is_empty() {
            if core::is_active(&journal, &f.id) {
                println!("      (applied earlier: see `quotavore applied`)");
            } else if let Some(on) = core::elsewhere(f, r.scope.as_ref(), &quotavore_core::config::machine_name()) {
                let on = if on.is_empty() { "each machine it comes from".to_owned() } else { printable_line(&on.join(", ")) };
                println!("      → apply on {on}: it changes files on the machine its sessions ran on");
            } else {
                println!("      → quotavore apply {}      (preview: --dry-run)", i + 1);
            }
        } else if f.metric != quotavore_core::advise::Metric::None && !core::is_active(&journal, &f.id) {
            println!("      → quotavore track {}      (measures it while you change the habit)", i + 1);
        }
    }
    println!("\nEstimates use list prices. Carry cost = a tool result re-read by every later request until a compaction.");
    Ok(())
}

pub fn apply(sel: &str, dry_run: bool, days: i64) -> Result<()> {
    let f = core::find(sel, days)?;
    println!("{} {}", if dry_run { "preview:" } else { "applying:" }, printable_line(&f.title));
    let mut log = Vec::new();
    let res = core::record(&f, false, dry_run, &mut log);
    print_log(&log);
    if let Some(a) = res? {
        println!("done ({}). New sessions pick it up; running ones on restart. Undo: quotavore undo {}", a.id, a.id);
    }
    Ok(())
}

pub fn undo(sel: Option<&str>, force: bool) -> Result<()> {
    let mut log = Vec::new();
    let res = core::undo(sel, force, &mut log);
    let (a, all) = match res {
        Ok(x) => x,
        Err(e) => {
            print_log(&log);
            return Err(e);
        }
    };
    println!("undoing {}: {}", printable_line(&a.id), printable_line(&a.title));
    print_log(&log);
    println!("{}", if all { "undone." } else { "partly undone; the action stays listed as applied (--force restores anyway)." });
    Ok(())
}

/// ▁▂▃▅▇ of the metric per day, with │ where the change was made.
fn spark(points: &[quotavore_core::track::Point]) -> String {
    const BARS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
    let vals: Vec<Option<f64>> = points.iter().map(|p| p.share.filter(|_| p.spend >= 0.5)).collect();
    let max = vals.iter().flatten().cloned().fold(0.0_f64, f64::max);
    let mut out = String::new();
    let mut was_after = false;
    for (p, v) in points.iter().zip(vals) {
        if p.after && !was_after {
            out.push('│');
            was_after = true;
        }
        out.push(match v {
            Some(x) if max > 0.0 => BARS[((x / max) * 7.0).round() as usize],
            _ => '·',
        });
    }
    out
}

pub fn applied() -> Result<()> {
    let j = core::load_journal();
    if j.is_empty() {
        println!("nothing applied yet. `quotavore advise` lists what can be.");
        return Ok(());
    }
    let conn = db::open(&paths::db_path())?;
    let now = chrono::Utc::now().timestamp();
    let pt = quotavore_core::calib::week_usd_per_pct(&conn, now);
    let prefs = quotavore_core::prefs::Prefs::load();
    for a in &j {
        let state = match (&a.undone_at, &a.reverted) {
            (Some(t), Some(why)) => format!("undone automatically {}: {why}", &t[..16]),
            (Some(t), None) => format!("{} {}", if a.changes.is_empty() { "stopped tracking" } else { "undone" }, &t[..16]),
            _ if a.changes.is_empty() => "tracking".into(),
            _ => "active".into(),
        };
        println!("{}  {}{}  [{state}]  {}", printable_line(&a.id), printable_line(&a.finding), if a.auto { " (auto)" } else { "" },
                 printable_line(&a.title));
        for c in &a.changes {
            if c.path.is_empty() {
                println!("      wrote {}", printable_line(&c.file));
            } else {
                println!("      {} = {}  in {}", printable_line(&c.path.join(".")), printable_line(&c.after.to_string()), printable_line(&c.file));
            }
        }
        let t = quotavore_core::track::assess(&conn, a, &prefs, now);
        if a.undone_at.is_none() && t.adoption.state != "habit" {
            let mark = match t.adoption.state { "in_effect" => "in effect", "not_working" => "NOT in effect", _ => "not visible yet" };
            println!("      {mark}{}", if t.adoption.detail.is_empty() { String::new() } else { format!(": {}", printable_line(&t.adoption.detail)) });
        }
        let what = quotavore_core::track::describe(&a.metric);
        if !t.series.is_empty() && !what.is_empty() {
            println!("      {what}, share of spend per day: {}", spark(&t.series));
        }
        match core::outcome_from(a, t.estimate.clone(), &t.guardrails, pt, &prefs) {
            Outcome::Measured { before, after, saving_usd_week, low_usd_week, high_usd_week, saving_pct_week, verdict, confident, days, rework } => {
                println!(
                    "      {verdict}{}: {:.1}% → {:.1}% of spend  ≈ {} {}/week (90% range {} to {}){} at the old volume{}",
                    if confident { String::new() } else if verdict == "unclear" { format!(" after {days:.1} days (the days vary too much to tell yet)") } else { format!(" (early: {days:.1} of {:.0} days)", prefs.num("track.min_days")) },
                    before * 100.0, after * 100.0, if saving_usd_week >= 0.0 { "saving" } else { "costing" },
                    money(saving_usd_week.abs()), money(low_usd_week), money(high_usd_week),
                    saving_pct_week.map(|p| format!(", {:.1}% of your weekly limit", p.abs())).unwrap_or_default(),
                    a.estimated_saving_usd_week.map(|e| format!(" (estimated {})", money(e))).unwrap_or_default());
                for g in t.guardrails.iter().filter(|g| g.change.abs() >= 0.1) {
                    println!("      {}{}: {:.2} → {:.2} ({:+.0}%)", if g.worse { "! " } else { "" }, printable_line(&g.label), g.before, g.after, g.change * 100.0);
                }
                if !rework.is_empty() {
                    println!("      it saves, but with more rework; check it is worth it");
                }
                if (verdict == "no effect" || verdict == "costs more") && confident && a.undone_at.is_none() {
                    println!("      it isn't paying off: quotavore undo {}", a.id);
                }
            }
            Outcome::Measuring { before } => println!("      before {:.1}% of spend; measuring after (needs a day of use)", before * 100.0),
            Outcome::Unmeasurable => println!("      no measurement for this kind of change"),
        }
    }
    Ok(())
}

/// Measure a recommendation you act on yourself (`quotavore undo <id>` stops it).
pub fn track(sel: &str, days: i64) -> Result<()> {
    let f = core::find(sel, days)?;
    let a = core::track(&f)?;
    println!("tracking {} ({}): {}", printable_line(&f.id), a.id, printable_line(&f.title));
    println!("  `quotavore applied` shows it day by day against the {:.0} days before.", quotavore_core::prefs::num("track.baseline_days"));
    Ok(())
}

/// Per-prompt and quality numbers, week by week.
pub fn trend(weeks: i64) -> Result<()> {
    let conn = db::open(&paths::db_path())?;
    let rows = quotavore_core::track::weekly_health(&conn, weeks, chrono::Utc::now().timestamp());
    let keys = [("usd_per_prompt", "$/prompt", 2usize), ("requests_per_prompt", "req/prompt", 1), ("runs_per_prompt", "agents/prompt", 2),
                ("usd_per_run", "$/agent run", 2), ("tool_error_rate", "failed tools", 0), ("retry_rate", "retries", 0)];
    print!("{:<10}{:>10}", "week of", "spend");
    for (_, label, _) in keys {
        print!("{label:>14}");
    }
    println!();
    for (week, vals, spend) in rows {
        print!("{week:<10}{:>10}", money(spend));
        for (k, _, dp) in keys {
            let cell = match vals.get(k).copied().flatten() {
                Some(v) if dp == 0 => format!("{:.1}%", v * 100.0),
                Some(v) => format!("{v:.dp$}"),
                None => "–".into(),
            };
            print!("{cell:>14}");
        }
        println!();
    }
    println!("\nper prompt you typed; retries = a shell command run again right after it failed. Fewer is better everywhere.");
    Ok(())
}

pub fn auto(on: Option<bool>) -> Result<()> {
    if let Some(on) = on {
        core::set_auto(on)?;
    }
    println!("auto-apply: {}", if core::auto_enabled() { "on" } else { "off" });
    println!("  applies only [auto] recommendations: they change cost and nothing else, and can be measured.");
    println!("  each is journaled (quotavore applied / undo); one that saves nothing within {:.0} days is undone by itself.",
             quotavore_core::prefs::num("track.min_days"));
    println!("  [review] ones always wait for `quotavore apply`.");
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn log_lines_from_other_machines_are_printed_plain() {
        let rows = super::log_rows(&["set env.K → 1 in /srv/a\u{1b}]0;x\u{7}b/.claude/settings.local.json\nmore".into()]);
        assert_eq!(rows, ["    set env.K → 1 in /srv/a]0;xb/.claude/settings.local.json more"]);
    }
}
