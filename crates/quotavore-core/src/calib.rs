//! What one point (1%) of a plan window is worth at list price.
//!
//! The status line meter is account-wide; our tracked spend is only what this
//! hub can see (no claude.ai chat, no unpaired machines). So `tracked $ / meter %`
//! is a LOWER bound on $ per point, and `$ saved / that` an UPPER bound on points saved.
//!
//! `rate()` learns the real price of a point from history: across past 5h windows,
//! tracked $ ÷ meter % clusters around the true value, and windows with chat on
//! claude.ai (or an unpaired machine) fall below it, so the median is robust while
//! most windows are mostly Claude Code. Week points are priced through the ratio of
//! week to 5h movement, which both meters see in full (no tracking bias at all).
//! With a price per point, whatever the meter shows beyond tracked spend is use
//! from outside: claude.ai chat, the desktop and mobile apps, unpaired machines.

use chrono::{SecondsFormat, TimeZone, Utc};
use rusqlite::Connection;

#[derive(Debug, Clone, Copy)]
pub struct Window {
    pub name: &'static str,
    pub resets_at: i64,
    pub len_s: i64,
    /// highest reading seen for this window (stale sessions report lower)
    pub pct: f64,
    pub min_pct: f64,
    pub samples: i64,
    /// tracked list-price spend since the window opened
    pub tracked_usd: f64,
    /// that spend in meter points, priced per kind of work (`price`); None until priced
    pub tracked_pts: Option<f64>,
    /// when it opened, or when the plan's limits last changed inside it (`limits`): the
    /// meter counts from then
    pub start_at: i64,
    /// when it closes: its reset, or for the part of a window before a limit change, the change
    pub end_at: i64,
}

impl Window {
    fn new(name: &'static str, resets_at: i64, len_s: i64, pct: f64, min_pct: f64, samples: i64) -> Self {
        Window { name, resets_at, len_s, pct, min_pct, samples, tracked_usd: 0.0, tracked_pts: None, start_at: resets_at - len_s, end_at: resets_at }
    }
    pub fn start(&self) -> i64 {
        self.start_at
    }
    pub fn end(&self) -> i64 {
        self.end_at
    }
    /// When the plan's limits changed inside it, if they did: it counts from then.
    pub fn changed_at(&self) -> Option<i64> {
        (self.start_at != self.resets_at - self.len_s).then_some(self.start_at)
    }
    /// Lower bound on $ per 1% (None until the meter shows at least 1%).
    pub fn usd_per_pct(&self) -> Option<f64> {
        (self.pct >= 1.0 && self.tracked_usd > 0.0).then(|| self.tracked_usd / self.pct)
    }
}

pub fn iso(epoch_s: i64) -> String {
    Utc.timestamp_opt(epoch_s, 0).single().unwrap_or_default().to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// The current 5h and weekly windows, if any status line has reported them.
pub fn windows(conn: &Connection, now_s: i64) -> Vec<Window> {
    let mut out = Vec::new();
    for (name, pct_col, reset_col, len_s) in
        [("5h", "five_pct", "five_reset", 5 * 3600), ("week", "week_pct", "week_reset", 7 * 86400)]
    {
        let sql = format!(
            "SELECT {reset_col}, MAX({pct_col}), MIN({pct_col}), COUNT(*) FROM meter
             WHERE {pct_col} IS NOT NULL AND {reset_col} > ?1 AND {reset_col} <= ?2
             GROUP BY {reset_col} ORDER BY {reset_col} DESC LIMIT 1"
        );
        // a window can't reset further ahead than its own length (older rows may predate the
        // import checks)
        let row = |r: &rusqlite::Row| Ok((r.get::<_, i64>(0)?, r.get::<_, f64>(1)?, r.get::<_, f64>(2)?, r.get::<_, i64>(3)?));
        // this machine's own recent reading says which window it is: another machine's readings
        // can add to that window, but not replace it with one of their own
        let local: Option<i64> = conn
            .query_row(
                &format!("SELECT {reset_col} FROM meter WHERE machine = ?1 AND {pct_col} IS NOT NULL AND {reset_col} > ?2
                          AND {reset_col} <= ?3 AND ts_ms >= ?4 ORDER BY ts_ms DESC LIMIT 1"),
                rusqlite::params![crate::config::machine_name(), now_s, now_s + len_s + 300, (now_s - crate::meter::LOCAL_FRESH_S) * 1000],
                |r| r.get(0),
            )
            .ok();
        let found = match local {
            Some(reset) => conn.query_row(
                &format!("SELECT {reset_col}, MAX({pct_col}), MIN({pct_col}), COUNT(*) FROM meter
                          WHERE {pct_col} IS NOT NULL AND {reset_col} = ?1 GROUP BY {reset_col}"),
                [reset],
                row,
            ),
            None => conn.query_row(&sql, [now_s, now_s + len_s + 300], row),
        };
        let Ok((resets_at, pct, min_pct, samples)) = found else {
            continue;
        };
        let mut w = Window::new(name, resets_at, len_s, pct, min_pct, samples);
        // the plan's limits changed inside it: it counts from then, and may have gone away
        // (no 5-hour limit on the new plan)
        if let Some(e) = crate::limits::epochs(conn, name, resets_at).pop() {
            let Some(pct) = e.pct else { continue };
            w.pct = pct;
            w.start_at = e.at().max(w.start_at);
        }
        w.tracked_usd = conn
            .query_row("SELECT COALESCE(SUM(cost),0) FROM requests WHERE ts >= ?1", [iso(w.start())], |r| r.get(0))
            .unwrap_or(0.0);
        out.push(w);
    }
    out
}

/// How the meter itself moved: what the window read when it opened (0, or where the plan's new
/// limits put it), and points per second since a reading at least `lookback` ago. With no such
/// reading, since it opened.
pub fn moved(conn: &Connection, w: &Window, now_s: i64, lookback: i64) -> (f64, f64) {
    let (pct, reset) = if w.name == "5h" { ("five_pct", "five_reset") } else { ("week_pct", "week_reset") };
    let slack = crate::meter::SAME_WINDOW_S;
    // readings above the window's own are from before its limits changed
    let one = |order: &str, until: i64| -> Option<(f64, i64)> {
        conn.prepare_cached(&format!(
            "SELECT {pct}, ts_ms / 1000 FROM meter WHERE {reset} BETWEEN ?1 AND ?2 AND {pct} <= ?3
             AND ts_ms >= ?4 AND ts_ms <= ?5 ORDER BY {order} LIMIT 1"))
            .and_then(|mut q| q.query_row(rusqlite::params![w.resets_at - slack, w.resets_at + slack, w.pct, w.start() * 1000, until * 1000],
                                          |r| Ok((r.get(0)?, r.get(1)?))))
            .ok()
    };
    let base = w.changed_at().and_then(|_| one("ts_ms", now_s)).map_or(0.0, |r| r.0);
    // idle sessions repeat old numbers: the highest reading by then is the account's
    let (was, at) = one(&format!("{pct} DESC, ts_ms DESC"), now_s - lookback).unwrap_or((base, w.start()));
    (base, (w.pct - was).max(0.0) / (now_s - at).max(lookback).max(1) as f64)
}

/// Windows that have already reset, newest first. 5h windows come from meter readings
/// only (a window opens with the first message after a reset, so it can't be guessed);
/// weekly resets keep a fixed schedule, so weeks before the first reading are inferred
/// back to the first tracked request, with `samples == 0` (no meter reading). A window the
/// plan's limits changed in comes as one part per change (each with its own `end`), the
/// newest first: the parts of the current window that ended at a change too. A part after
/// which the window went away isn't there.
pub fn history(conn: &Connection, name: &str, now_s: i64, limit: usize) -> Vec<Window> {
    let (name, pct_col, reset_col, len_s) = match name {
        "5h" => ("5h", "five_pct", "five_reset", 5 * 3600),
        "week" => ("week", "week_pct", "week_reset", 7 * 86400),
        _ => return Vec::new(),
    };
    // the current window too (the first rows): its part before a limit change has ended
    let sql = format!(
        "SELECT {reset_col}, MAX({pct_col}), MIN({pct_col}), COUNT(*) FROM meter
         WHERE {pct_col} IS NOT NULL
         GROUP BY {reset_col} ORDER BY {reset_col} DESC LIMIT ?1"
    );
    let read: Vec<Window> = conn
        .prepare(&sql)
        .and_then(|mut q| {
            q.query_map([limit as i64 + 4], |r| Ok(Window::new(name, r.get(0)?, len_s, r.get(1)?, r.get(2)?, r.get(3)?)))?
                .collect()
        })
        .unwrap_or_default();
    let mut out = Vec::new();
    let mut split: Option<i64> = None;
    let changes = crate::limits::all(conn, name);
    for w in read {
        let current = w.resets_at > now_s;
        let epochs = crate::limits::in_window(&changes, w.resets_at);
        if epochs.is_empty() {
            if !current {
                out.push(w);
            }
            continue;
        }
        // the same window under a reset a few seconds off: its parts are in already
        if split.is_some_and(|r| r.abs_diff(w.resets_at) <= crate::meter::SAME_WINDOW_S as u64) {
            continue;
        }
        split = Some(w.resets_at);
        let mut parts = Vec::new();
        let mut start = w.start_at;
        for e in &epochs {
            let at = e.at().clamp(start, w.resets_at);
            parts.push(Window { pct: e.before, start_at: start, end_at: at, ..w });
            start = at;
        }
        if let Some(pct) = epochs.last().and_then(|e| e.pct).filter(|_| !current) {
            parts.push(Window { pct, start_at: start, ..w });
        }
        out.extend(parts.into_iter().filter(|p| p.end_at <= now_s).rev());
    }
    out.truncate(limit);
    if name == "week" {
        let first_req: Option<i64> = conn
            .query_row("SELECT MIN(ts) FROM requests", [], |r| r.get::<_, Option<String>>(0))
            .ok()
            .flatten()
            .and_then(|t| chrono::DateTime::parse_from_rfc3339(&t).ok())
            .map(|t| t.timestamp());
        let earliest = out.last().map(|w| w.resets_at).or_else(|| windows(conn, now_s).iter().find(|w| w.name == "week").map(|w| w.resets_at));
        if let (Some(first), Some(mut reset)) = (first_req, earliest) {
            while out.len() < limit && reset - len_s > first {
                reset -= len_s;
                out.push(Window::new(name, reset, len_s, 0.0, 0.0, 0));
            }
        }
    }
    for w in &mut out {
        w.tracked_usd = tracked_between(conn, w.start(), w.end());
    }
    out
}

/// What a point costs at list price, learned from past windows. Without an offer: during a "2x"
/// a point is worth that many times more (`offers::times_at`).
#[derive(Debug, Clone, PartialEq)]
pub struct Rate {
    /// $ per 5h point, all work mixed (the median over past windows)
    pub five: f64,
    pub week: Option<f64>,
    /// 5h windows it was learned from
    pub windows: usize,
    /// $ per 5h point for each kind of work seen in the last 3 weeks
    pub segs: Vec<Seg>,
}

/// One kind of work: a model family, typed into (interactive) or run by a script
/// (headless: `claude -p`, the SDK). The plan meter doesn't charge them alike per
/// list-price dollar (headless reportedly ~1.8x per token), so each gets its own price
/// once the data shows it.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct Seg {
    pub family: &'static str,
    pub headless: bool,
    /// $ per 5h point: learned, else the shared price
    pub usd_per_pct: f64,
    pub learned: bool,
    /// stretches of the meter where this work was at least 80% of the spend
    pub stretches: usize,
    /// share of tracked spend in the last 3 weeks
    pub share: f64,
}

impl Seg {
    pub fn label(&self) -> String {
        let f = self.family;
        let name = format!("{}{}", f[..1].to_ascii_uppercase(), &f[1..]);
        format!("{name}, {}", if self.headless { "headless (-p, SDK)" } else { "interactive" })
    }
}

pub fn is_headless(entrypoint: Option<&str>) -> bool {
    entrypoint.is_some_and(|e| e.to_ascii_lowercase().starts_with("sdk"))
}

impl Rate {
    /// $ per point of `window` ("5h" or "week") for one kind of work.
    pub fn usd_per_pct(&self, window: &str, family: &str, headless: bool) -> Option<f64> {
        let five = self.segs.iter().find(|s| s.family == family && s.headless == headless).map_or(self.five, |s| s.usd_per_pct);
        if window == "5h" { Some(five) } else { self.week.map(|w| five * w / self.five) }
    }

    /// Meter points that tracked spend in [from, to) is worth, priced kind by kind;
    /// `session` narrows it to one session.
    pub fn points(&self, conn: &Connection, window: &str, from: i64, to: i64, session: Option<&str>) -> Option<f64> {
        let sql = format!("SELECT model, entrypoint, {} FROM requests WHERE ts >= ?1 AND ts < ?2
                           AND (?3 IS NULL OR session_id = ?3) GROUP BY 1, 2", crate::offers::counted_cost(conn));
        let mut q = conn.prepare_cached(&sql).ok()?;
        let rows = q.query_map(rusqlite::params![iso(from), iso(to), session], |r| {
            Ok((r.get::<_, Option<String>>(0)?, r.get::<_, Option<String>>(1)?, r.get::<_, f64>(2)?))
        }).ok()?;
        let mut pts = 0.0;
        for (model, ep, usd) in rows.flatten() {
            let fam = crate::pricing::family(model.as_deref().unwrap_or(""));
            pts += usd / self.usd_per_pct(window, fam, is_headless(ep.as_deref()))?;
        }
        Some(pts)
    }
}

/// Prices a window's tracked spend in points, kind by kind (no-op without a learned rate,
/// or for a past week with no meter reading).
pub fn price(conn: &Connection, rate: Option<&Rate>, w: &mut Window, now_s: i64) {
    if let Some(r) = rate.filter(|_| w.samples > 0) {
        w.tracked_pts = r.points(conn, w.name, w.start(), w.end().min(now_s + 60), None);
    }
}

/// A stretch counts for a kind of work when that work is at least this share of its spend.
const PURE: f64 = 0.8;
/// Meter points a stretch must span: the meter reads whole points, so shorter ones are noise.
const STRETCH_PTS: f64 = 5.0;
/// Stretches before a kind of work gets its own price.
const MIN_STRETCHES: usize = 3;

/// Learns $ per 5h point for each kind of work from past windows. Each window's readings
/// are cut into stretches of 5+ points; a stretch where one kind of work was 80%+ of the
/// spend says what a point of that work costs. The median of 3+ such stretches, pulled
/// toward the shared price by two stretches' worth (so a few odd ones can't swing it),
/// is its price.
fn segments(conn: &Connection, now_s: i64, shared: f64, changed: i64) -> Vec<Seg> {
    let since = (now_s - 21 * 86400).max(changed);
    let mut spend: std::collections::BTreeMap<(&'static str, bool), f64> = Default::default();
    if let Ok(mut q) = conn.prepare("SELECT model, entrypoint, SUM(cost) FROM requests WHERE ts >= ?1 GROUP BY 1, 2") {
        for (m, e, usd) in q.query_map([iso(since)], |r| Ok((r.get::<_, Option<String>>(0)?, r.get::<_, Option<String>>(1)?, r.get::<_, f64>(2)?)))
            .into_iter().flatten().flatten()
        {
            *spend.entry((crate::pricing::family(m.as_deref().unwrap_or("")), is_headless(e.as_deref()))).or_default() += usd;
        }
    }
    let total: f64 = spend.values().sum();
    if total <= 0.0 {
        return Vec::new();
    }
    // stretches: (from, to, points) from the running maximum of each window's readings
    let mut stretches = Vec::new();
    if let Ok(mut q) = conn.prepare(
        "SELECT five_reset, ts_ms, five_pct FROM meter WHERE five_pct IS NOT NULL AND five_reset > ?1 AND five_reset - 18000 >= ?2
         ORDER BY five_reset, ts_ms")
    {
        let rows: Vec<(i64, i64, f64)> = q.query_map([since, changed], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).into_iter().flatten().flatten().collect();
        let mut cur: Option<(i64, i64, f64, f64)> = None; // (reset, start s, start pct, max pct)
        for (reset, ts_ms, pct) in rows {
            let t = ts_ms / 1000;
            match cur {
                Some((r, t0, p0, mx)) if r == reset => {
                    let mx = mx.max(pct);
                    if mx - p0 >= STRETCH_PTS {
                        stretches.push((t0, t, mx - p0));
                        cur = Some((r, t, mx, mx));
                    } else {
                        cur = Some((r, t0, p0, mx));
                    }
                }
                _ => cur = Some((reset, t, pct, pct)),
            }
        }
    }
    let mut ratios: std::collections::BTreeMap<(&'static str, bool), Vec<f64>> = Default::default();
    if let Ok(mut q) = conn.prepare(&format!("SELECT model, entrypoint, {} FROM requests WHERE ts >= ?1 AND ts < ?2 GROUP BY 1, 2", crate::offers::counted_cost(conn))) {
        for (from, to, pts) in stretches {
            let mut by: std::collections::BTreeMap<(&'static str, bool), f64> = Default::default();
            for (m, e, usd) in q.query_map([iso(from), iso(to)], |r| Ok((r.get::<_, Option<String>>(0)?, r.get::<_, Option<String>>(1)?, r.get::<_, f64>(2)?)))
                .into_iter().flatten().flatten()
            {
                *by.entry((crate::pricing::family(m.as_deref().unwrap_or("")), is_headless(e.as_deref()))).or_default() += usd;
            }
            let sum: f64 = by.values().sum();
            if let Some((k, usd)) = by.into_iter().max_by(|a, b| a.1.total_cmp(&b.1)) {
                if sum > 0.0 && usd / sum >= PURE {
                    ratios.entry(k).or_default().push(sum / pts);
                }
            }
        }
    }
    let mut out: Vec<Seg> = spend
        .into_iter()
        .map(|((family, headless), usd)| {
            let r = ratios.remove(&(family, headless)).unwrap_or_default();
            let n = r.len();
            let learned = n >= MIN_STRETCHES;
            let usd_per_pct = match median(r) {
                Some(m) if learned => (n as f64 * m + 2.0 * shared) / (n as f64 + 2.0),
                _ => shared,
            };
            Seg { family, headless, usd_per_pct, learned, stretches: n, share: usd / total }
        })
        .collect();
    out.sort_by(|a, b| b.share.total_cmp(&a.share));
    out
}

fn median(mut v: Vec<f64>) -> Option<f64> {
    if v.is_empty() {
        return None;
    }
    v.sort_by(f64::total_cmp);
    let m = v.len() / 2;
    Some(if v.len() % 2 == 1 { v[m] } else { (v[m - 1] + v[m]) / 2.0 })
}

fn tracked_between(conn: &Connection, from: i64, to: i64) -> f64 {
    conn.query_row("SELECT COALESCE(SUM(cost),0) FROM requests WHERE ts >= ?1 AND ts < ?2", [iso(from), iso(to)], |r| r.get(0))
        .unwrap_or(0.0)
}

/// `learn`, at most every 10 minutes: it goes through three weeks of requests and readings. A
/// change of the plan's limits is learned from at once.
pub fn rate(conn: &Connection, now_s: i64) -> Option<Rate> {
    static KEPT: crate::keep::Keep<Rate> = crate::keep::Keep::new();
    let changed = crate::limits::last_change(conn).unwrap_or(0);
    KEPT.get(conn, &format!("{changed} {}", crate::offers::counted_cost(conn)), now_s, 600, || learn(conn, now_s))
}

/// None until at least 3 windows of the last 3 weeks reached 5%. Only windows that opened after
/// the plan's limits last changed count: what a point was worth before says nothing now.
fn learn(conn: &Connection, now_s: i64) -> Option<Rate> {
    const FIVE: i64 = 5 * 3600;
    let changed = crate::limits::last_change(conn).unwrap_or(0);
    let mut q = conn
        .prepare("SELECT five_reset, MAX(five_pct) FROM meter WHERE five_pct IS NOT NULL AND five_reset > ?1 AND five_reset - 18000 >= ?2
                  GROUP BY five_reset")
        .ok()?;
    let wins: Vec<(i64, f64)> = q.query_map([now_s - 21 * 86400, changed], |r| Ok((r.get(0)?, r.get(1)?))).ok()?.flatten().collect();
    // during a "2x" offer a point takes twice the spend: learned as if there were none
    let counted = format!("SELECT COALESCE({}, 0) FROM requests WHERE ts >= ?1 AND ts < ?2", crate::offers::counted_cost(conn));
    let ratios: Vec<f64> = wins
        .iter()
        .filter(|(_, pct)| *pct >= 5.0)
        .filter_map(|&(reset, pct)| {
            let usd: f64 = conn.query_row(&counted, [iso(reset - FIVE), iso(reset.min(now_s + 60))], |r| r.get(0)).unwrap_or(0.0);
            (usd > 0.0).then(|| usd / pct)
        })
        .collect();
    if ratios.len() < 3 {
        return None;
    }
    let n = ratios.len();
    let five = median(ratios)?;
    // week points per 5h point, from how far each meter moved within the same windows
    let (mut d5, mut dw) = (0.0, 0.0);
    let mut q = conn
        .prepare(
            "SELECT MAX(five_pct) - MIN(five_pct), MAX(week_pct) - MIN(week_pct) FROM meter
             WHERE five_pct IS NOT NULL AND week_pct IS NOT NULL AND five_reset > ?1 AND five_reset - 18000 >= ?2
             GROUP BY five_reset, week_reset",
        )
        .ok()?;
    for (a, b) in q.query_map([now_s - 21 * 86400, changed], |r| Ok((r.get::<_, f64>(0)?, r.get::<_, f64>(1)?))).ok()?.flatten() {
        if a >= 3.0 {
            d5 += a;
            dw += b;
        }
    }
    let week = (d5 >= 30.0 && dw >= 3.0).then(|| five * d5 / dw);
    Some(Rate { five, week, windows: n, segs: segments(conn, now_s, five, changed) })
}

/// The price of a point to use for a window, and how much of its meter isn't tracked.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Cal {
    pub usd_per_pct: Option<f64>,
    /// true when learned from history; false = this window's lower bound
    pub calibrated: bool,
    pub untracked_pct: Option<f64>,
}

impl Window {
    pub fn cal(&self, rate: Option<&Rate>) -> Cal {
        let lower = self.usd_per_pct();
        // what this window proves, allowing for the meter showing whole points (2% can be 2.9%)
        let proven = (self.pct >= 1.0 && self.tracked_usd > 0.0).then(|| self.tracked_usd / (self.pct + 1.0));
        let learned = rate.and_then(|r| if self.name == "5h" { Some(r.five) } else { r.week });
        if self.samples == 0 {
            // an inferred past week with no reading: today's price of a point needn't hold
            // then (limits and plans change; one such week priced out at 127%), so no points
            return Cal { usd_per_pct: None, calibrated: false, untracked_pct: None };
        }
        match learned {
            // never cheaper than this window proves (tracked alone already reached pct)
            Some(k) => {
                // priced kind by kind when `price` ran: this window's own mix of work
                let k = match self.tracked_pts {
                    Some(p) if p > 0.0 => self.tracked_usd / p,
                    _ => k,
                };
                let per = proven.map_or(k, |l| l.max(k));
                let untracked = (self.pct - self.tracked_usd / per).clamp(0.0, self.pct);
                Cal { usd_per_pct: Some(per), calibrated: true, untracked_pct: Some(untracked) }
            }
            None => Cal { usd_per_pct: lower, calibrated: false, untracked_pct: None },
        }
    }
}

/// $ per weekly point for the current week (learned when possible).
pub fn week_usd_per_pct(conn: &Connection, now_s: i64) -> Option<f64> {
    let r = rate(conn, now_s);
    let mut w = windows(conn, now_s).into_iter().find(|w| w.name == "week")?;
    price(conn, r.as_ref(), &mut w, now_s);
    w.cal(r.as_ref()).usd_per_pct
}

#[cfg(test)]
mod tests {
    use super::*;

    fn w(name: &'static str, pct: f64, usd: f64) -> Window {
        Window { tracked_usd: usd, ..Window::new(name, 0, 1, pct, 0.0, 1) }
    }

    #[test]
    fn untracked_use_is_what_tracked_spend_cannot_explain() {
        let r = Rate { five: 2.0, week: Some(16.0), windows: 5, segs: vec![] };
        // $20 tracked explains 10 of 30 points: 20 came from elsewhere
        let c = w("5h", 30.0, 20.0).cal(Some(&r));
        assert_eq!((c.usd_per_pct, c.untracked_pct), (Some(2.0), Some(20.0)));
        // tracked alone already exceeds the meter: the price is at least $/(pct + 1) here (the
        // meter reads whole points), nothing untracked
        let c = w("5h", 10.0, 30.0).cal(Some(&r));
        assert_eq!((c.usd_per_pct, c.untracked_pct), (Some(30.0 / 11.0), Some(0.0)));
        // no history: lower bound, untracked unknown
        let c = w("week", 10.0, 30.0).cal(None);
        assert_eq!((c.usd_per_pct, c.calibrated, c.untracked_pct), (Some(3.0), false, None));
        assert_eq!(median(vec![3.0, 1.0, 2.0, 10.0]), Some(2.5));
    }

    #[test]
    fn past_windows_include_inferred_weeks_back_to_the_first_request() {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(crate::db::SCHEMA).unwrap();
        crate::db::migrate(&c).unwrap();
        const D: i64 = 86400;
        let now = 100 * D;
        // read during the week that reset at day 98, and the current one (resets day 105)
        for (ts, five, five_reset, week, week_reset) in [(97 * D, 40.0, 97 * D + 3600, 90.0, 98 * D), (99 * D, 5.0, now + 3600, 2.0, 105 * D)] {
            c.execute("INSERT INTO meter (ts_ms, machine, five_pct, five_reset, week_pct, week_reset) VALUES (?1, 'm', ?2, ?3, ?4, ?5)",
                      rusqlite::params![ts * 1000, five, five_reset, week, week_reset]).unwrap();
        }
        for (id, day, cost) in [("a", 80, 1.0), ("b", 92, 2.0), ("c", 97, 4.0)] {
            c.execute("INSERT INTO requests (req_id, msg_id, machine, session_id, ts, cost) VALUES (?1, ?1, 'm', 's', ?2, ?3)",
                      rusqlite::params![id, iso(day * D), cost]).unwrap();
        }
        let weeks = history(&c, "week", now, 10);
        let got: Vec<(i64, i64, f64)> = weeks.iter().map(|w| (w.resets_at / D, w.samples, w.tracked_usd)).collect();
        // day 98 was read; 91 and 84 are inferred (first request on day 80); 77 would start before it
        assert_eq!(got, vec![(98, 1, 6.0), (91, 0, 0.0), (84, 0, 1.0)]);
        assert_eq!(weeks[1].cal(None).untracked_pct, None);
        // 5h windows only where the meter saw them; the current one is not history
        let five: Vec<i64> = history(&c, "5h", now, 10).iter().map(|w| w.resets_at).collect();
        assert_eq!(five, vec![97 * D + 3600]);
    }

    /// Four windows: an hour and a half of terminal work at $2 a point, then headless
    /// runs at $1.10 a point (the plan charges them ~1.8x per dollar).
    fn mixed_history() -> (Connection, i64) {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(crate::db::SCHEMA).unwrap();
        crate::db::migrate(&c).unwrap();
        let now = 100 * 86400;
        let mut id = 0;
        for w in 0..4 {
            let reset = now - (10 - w) * 86400;
            let start = reset - 5 * 3600;
            for j in 0..=24i64 {
                c.execute("INSERT INTO meter (ts_ms, machine, five_pct, five_reset) VALUES (?1, 'm', ?2, ?3)",
                          rusqlite::params![(start + j * 600) * 1000, j as f64, reset]).unwrap();
                if j == 24 { break; }
                let (cost, ep, sid) = if j < 12 { (2.0, "cli", "typed") } else { (1.1, "sdk-cli", "script") };
                id += 1;
                c.execute("INSERT INTO requests (req_id, msg_id, machine, session_id, ts, model, entrypoint, cost)
                           VALUES (?1, ?1, 'm', ?2, ?3, 'claude-opus-5-5', ?4, ?5)",
                          rusqlite::params![format!("r{id}"), sid, iso(start + j * 600 + 300), ep, cost]).unwrap();
            }
        }
        (c, now)
    }

    #[test]
    fn headless_work_gets_its_own_price_once_the_meter_shows_it() {
        let (c, now) = mixed_history();
        let r = rate(&c, now).expect("4 windows reached 24%");
        assert!((r.five - 37.2 / 24.0).abs() < 1e-9, "shared price is the windows' median: {}", r.five);
        let seg = |h: bool| r.segs.iter().find(|s| s.headless == h).unwrap().clone();
        let (typed, script) = (seg(false), seg(true));
        assert!(typed.learned && script.learned, "{typed:?} {script:?}");
        // learned, but pulled toward the shared price by two stretches' worth
        assert!(typed.usd_per_pct > 1.8 && typed.usd_per_pct < 2.0, "{}", typed.usd_per_pct);
        // 4 pure headless stretches (one a window): (4 × 1.10 + 2 × 1.55) / 6 = 1.25
        assert!((script.usd_per_pct - 1.25).abs() < 1e-9 && script.stretches == 4, "{script:?}");
        assert!(typed.usd_per_pct / script.usd_per_pct > 1.5, "headless moves the meter ~1.5x faster per dollar");
        assert_eq!(script.label(), "Opus, headless (-p, SDK)");
        // a window's points: each session at its own price, summing near the meter's 24
        let (from, to) = (now - 10 * 86400 - 5 * 3600, now - 10 * 86400);
        let typed_pts = r.points(&c, "5h", from, to, Some("typed")).unwrap();
        let script_pts = r.points(&c, "5h", from, to, Some("script")).unwrap();
        assert!((typed_pts - 24.0 / typed.usd_per_pct).abs() < 1e-9);
        // the meter gave each half 12 points; one shared price would split it 15.5 / 8.5
        let (flat_typed, flat_script) = (24.0 / r.five, 13.2 / r.five);
        assert!((typed_pts - 12.0).abs() < (flat_typed - 12.0).abs(), "{typed_pts}");
        assert!((script_pts - 12.0).abs() < (flat_script - 12.0).abs(), "{script_pts}");
        let all = r.points(&c, "5h", from, to, None).unwrap();
        assert!((all - 24.0).abs() < 2.0, "{all}");
    }

    /// Dec 12 again: the week started over at the change and the 5-hour window went away. The
    /// current week counts from the change (its reading, its spend), and its part before is
    /// history already.
    #[test]
    fn a_window_counts_from_a_limit_change() {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(crate::db::SCHEMA).unwrap();
        crate::db::migrate(&c).unwrap();
        let t0 = 1_797_100_000;
        let (five, week) = (t0 + 3 * 3600, t0 + 4 * 86_400);
        let read = |t: i64, five_pct: Option<f64>, week_pct: f64, cost: f64| {
            c.execute("INSERT INTO meter (ts_ms, machine, session_id, five_pct, five_reset, week_pct, week_reset, session_cost)
                       VALUES (?1, 'm', 'busy', ?2, ?3, ?4, ?5, ?6)",
                      rusqlite::params![t * 1000, five_pct, five_pct.map(|_| five), week_pct, week, cost]).unwrap();
        };
        let spend = |id: &str, t: i64, cost: f64| {
            c.execute("INSERT INTO requests (req_id, msg_id, machine, session_id, ts, cost) VALUES (?1, ?1, 'm', 'busy', ?2, ?3)",
                      rusqlite::params![id, iso(t), cost]).unwrap();
        };
        read(t0, Some(98.0), 93.0, 950.0);
        read(t0 + 900, Some(99.0), 94.0, 953.0);
        spend("before", t0 + 500, 40.0);
        let at = t0 + 1005;
        read(at, None, 0.0, 954.0);
        read(at + 3000, None, 3.0, 990.0);
        spend("after", at + 2000, 36.0);
        crate::limits::refresh(&c).unwrap();

        let now = at + 3600;
        let ws = windows(&c, now);
        assert_eq!(ws.iter().map(|w| w.name).collect::<Vec<_>>(), vec!["week"], "no 5-hour window on the new plan");
        let w = &ws[0];
        assert_eq!((w.pct, w.start(), w.end(), w.changed_at()), (3.0, at, week, Some(at)));
        assert_eq!(w.tracked_usd, 36.0, "spend since the change");
        let h = history(&c, "week", now, 10);
        assert_eq!(h.len(), 1);
        assert_eq!((h[0].pct, h[0].start(), h[0].end(), h[0].tracked_usd, h[0].changed_at()), (94.0, week - 7 * 86_400, at, 40.0, None));
        // the 5-hour window too, once its reset passed: nothing of it after the change
        let h = history(&c, "5h", five + 60, 10);
        assert_eq!(h.iter().map(|w| (w.pct, w.start(), w.end())).collect::<Vec<_>>(), vec![(99.0, five - 5 * 3600, at)]);
        // and once the week reset, both its parts
        let h = history(&c, "week", week + 60, 10);
        let parts: Vec<_> = h.iter().map(|w| (w.pct, w.start(), w.end(), w.changed_at())).collect();
        assert_eq!(parts[..2], [(3.0, at, week, Some(at)), (94.0, week - 7 * 86_400, at, None)]);
    }

    /// What a point was worth before the plan's limits changed says nothing now.
    #[test]
    fn the_price_of_a_point_is_learned_again_after_a_limit_change() {
        let (c, now) = mixed_history();
        let change = |days_ago: i64| {
            c.execute("DELETE FROM limit_changes", []).unwrap();
            c.execute("INSERT INTO limit_changes (kind, resets_at, at_ms, before_pct, pct) VALUES ('week', ?1, ?2, 80, 2)",
                      rusqlite::params![now + 86_400, (now - days_ago * 86_400) * 1000]).unwrap();
        };
        change(11);
        assert!(rate(&c, now).is_some(), "the windows came after it");
        change(6);
        assert!(rate(&c, now).is_none(), "no window since");
    }

    #[test]
    fn too_few_stretches_keep_the_shared_price() {
        let (c, now) = mixed_history();
        // one headless window only: its stretches can't make a price
        c.execute("DELETE FROM requests WHERE entrypoint = 'sdk-cli' AND ts < ?1", [iso(now - 7 * 86400 - 6 * 3600)]).unwrap();
        c.execute("DELETE FROM meter WHERE five_reset < ?1 AND five_pct > 12", [now - 7 * 86400 - 3600]).unwrap();
        let r = rate(&c, now).unwrap();
        let script = r.segs.iter().find(|s| s.headless).unwrap();
        assert!(!script.learned && script.stretches < MIN_STRETCHES, "{script:?}");
        assert_eq!(script.usd_per_pct, r.five);
    }
}
