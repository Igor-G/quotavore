//! The weekly summary: a few lines on the plan week that just reset. What share of the
//! limit was used, who used it, what came from outside Claude Code, what the fixes in
//! place gave back, and the biggest saving still open. Sent once as a notification when
//! a week resets (`guard::tick`), and printed by `quotavore week`.

use rusqlite::Connection;
use serde::Serialize;

use crate::{actions, calib, dash};

#[derive(Serialize, Debug, Clone)]
pub struct Week {
    pub start: i64,
    pub end: i64,
    pub pct: Option<f64>,
    pub usd: f64,
    pub lines: Vec<String>,
}

fn money(x: f64) -> String {
    if x < 100.0 {
        return format!("${x:.2}");
    }
    let digits = format!("{:.0}", x);
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    format!("${out}")
}

/// The `back`-th plan week that already reset (1 = the one just before this one).
pub fn week(conn: &Connection, back: usize, now: i64) -> Option<Week> {
    let past = calib::history(conn, "week", now, back.max(1));
    let w = past.get(back.max(1) - 1)?;
    let u = dash::window_usage(conn, "week", w.end(), now).ok()?;
    let mut lines = Vec::new();
    lines.push(match u.pct {
        Some(p) if w.end() != w.resets_at || w.changed_at().is_some() => {
            let day = |t: i64| chrono::DateTime::from_timestamp(t, 0).unwrap_or_default().with_timezone(&chrono::Local).format("%a %-d %b, %H:%M").to_string();
            format!("{}% of your weekly limit from {} to {}, as the limits restarted inside this week ({} at list price).",
                    p.round(), day(w.start()), day(w.end()), money(u.tracked_usd))
        }
        Some(p) => format!("{}% of your weekly limit ({} at list price).", p.round(), money(u.tracked_usd)),
        None => format!("{} at list price (no limit reading for that week).", money(u.tracked_usd)),
    });
    let top: Vec<String> = u.rows.iter().take(3).filter(|r| r.share >= 0.05).map(|r| match r.pts {
        Some(p) => format!("{} {:.0}%", r.label, p),
        None => format!("{} {:.0}% of spend", r.label, r.share * 100.0),
    }).collect();
    if !top.is_empty() {
        lines.push(format!("Most of it: {}.", top.join(", ")));
    }
    if let Some(o) = u.untracked_pct.filter(|o| *o >= 3.0) {
        lines.push(format!("≈{o:.0}% came from outside Claude Code (claude.ai chat, the apps, machines not paired)."));
    }
    // what the fixes in place gave back over that week, as measured
    let pt = calib::week_usd_per_pct(conn, now);
    let back_pct: f64 = actions::load_journal()
        .iter()
        .filter(|a| a.undone_at.is_none())
        .filter_map(|a| match actions::outcome(conn, a, pt) {
            Ok(actions::Outcome::Measured { saving_pct_week: Some(p), confident: true, .. }) if p > 0.0 => Some(p),
            _ => None,
        })
        .sum();
    if back_pct >= 0.5 {
        lines.push(format!("Your fixes gave back ≈{back_pct:.1}% of the week."));
    }
    // the biggest saving still open, from the list the user last saw
    if let Some(f) = crate::tips::open_findings().into_iter().filter(|f| f.saving_usd_week.is_some()).max_by(|a, b| {
        a.saving_usd_week.unwrap_or(0.0).total_cmp(&b.saving_usd_week.unwrap_or(0.0))
    }) {
        let s = f.saving_usd_week.unwrap_or(0.0);
        let pct = pt.map(|p| format!(", up to {:.0}% of a week", s / p)).unwrap_or_default();
        lines.push(format!("Biggest saving left: {} (≈{}/wk{pct}).", f.title.split(':').next().unwrap_or(&f.title), money(s)));
    }
    Some(Week { start: w.start(), end: w.end(), pct: u.pct, usd: u.tracked_usd, lines })
}

/// Called by the agent: once per week, right after it resets, the summary as a notification.
pub fn notify_new_week(conn: &Connection, now: i64) {
    if !crate::prefs::bool("guard.week_summary") {
        return;
    }
    // only in the day after the reset, and once: looked at first, since working the summary out
    // reads weeks of requests and this runs every minute
    let Some(last) = calib::history(conn, "week", now, 1).into_iter().next() else { return };
    // a reset (or a new plan) in the middle of a week starts it again: no week is over yet
    if last.end() != last.resets_at {
        return;
    }
    let end = last.end();
    let id = format!("week-summary:{end}");
    if now - end > 86_400 || crate::guard::was_sent(&id) {
        return;
    }
    let Some(w) = week(conn, 1, now) else { return };
    if !crate::guard::mark_sent(&id) {
        return;
    }
    let title = match w.pct {
        // the part since the limits changed inside it
        Some(p) if last.changed_at().is_some() => format!("Since your limits restarted: {}% used", p.round()),
        Some(p) => format!("Last week: {}% of your limit", p.round()),
        None => "Last week in Claude Code".to_owned(),
    };
    crate::guard::notify(&title, &w.lines[1..].join(" "));
}
