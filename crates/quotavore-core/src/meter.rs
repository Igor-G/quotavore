//! The status line feed: Claude Code pipes JSON to the status line command after
//! every assistant message. It carries the account-wide plan meter
//! (`rate_limits.five_hour/seven_day.used_percentage`), so it is the one local
//! source that also reflects claude.ai chat and other machines.
//!
//! Hot path: parse, append one line to the spool, render, exit. No database,
//! no network.

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Serialize, Deserialize, Debug, Default, Clone)]
pub struct MeterSample {
    pub ts_ms: i64,
    pub machine: String,
    pub session_id: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub five_pct: Option<f64>,
    pub five_reset: Option<i64>,
    pub week_pct: Option<f64>,
    pub week_reset: Option<i64>,
    pub spend_used: Option<f64>,
    pub spend_limit: Option<f64>,
    pub session_cost: Option<f64>,
    pub ctx_pct: Option<f64>,
    pub cache_warm: Option<bool>,
    pub cache_misses: Option<i64>,
    pub cc_version: Option<String>,
    /// Verbatim copies, so schema changes and value granularity can be studied later.
    pub raw_rate_limits: Option<Value>,
    pub raw_prompt_cache: Option<Value>,
}

fn at<'a>(v: &'a Value, path: &[&str]) -> Option<&'a Value> {
    let mut cur = v;
    for k in path {
        cur = cur.get(k)?;
    }
    if cur.is_null() { None } else { Some(cur) }
}

fn f(v: &Value, path: &[&str]) -> Option<f64> {
    at(v, path).and_then(Value::as_f64)
}

fn i(v: &Value, path: &[&str]) -> Option<i64> {
    at(v, path).and_then(|x| x.as_i64().or_else(|| x.as_f64().map(|f| f as i64)))
}

fn s(v: &Value, path: &[&str]) -> Option<String> {
    at(v, path).and_then(Value::as_str).map(str::to_owned)
}

pub fn sample_from(input: &Value, machine: &str, now_ms: i64) -> MeterSample {
    MeterSample {
        ts_ms: now_ms,
        machine: machine.to_owned(),
        session_id: s(input, &["session_id"]),
        model: s(input, &["model", "id"]),
        effort: s(input, &["effort", "level"]),
        five_pct: f(input, &["rate_limits", "five_hour", "used_percentage"]),
        five_reset: i(input, &["rate_limits", "five_hour", "resets_at"]),
        week_pct: f(input, &["rate_limits", "seven_day", "used_percentage"]),
        week_reset: i(input, &["rate_limits", "seven_day", "resets_at"]),
        spend_used: f(input, &["rate_limits", "spend_limit", "used_usd"]),
        spend_limit: f(input, &["rate_limits", "spend_limit", "limit_usd"]),
        session_cost: f(input, &["cost", "total_cost_usd"]),
        ctx_pct: f(input, &["context_window", "used_percentage"]),
        cache_warm: at(input, &["prompt_cache", "warm"]).and_then(Value::as_bool),
        cache_misses: i(input, &["prompt_cache", "misses"]),
        cc_version: s(input, &["version"]),
        raw_rate_limits: at(input, &["rate_limits"]).cloned(),
        raw_prompt_cache: at(input, &["prompt_cache"]).cloned(),
    }
}

// ---- the shared "current meter" ------------------------------------------------
//
// Every session sees only the limits from its own last API response, so idle
// sessions show stale numbers. Usage inside a window never decreases, so the
// freshest truth is the MAX reported for the same reset time. Each status line
// run merges its reading into one small file and displays the merged value.
//
// Unless the plan's limits change inside a window (an upgrade from Max to Ultra, a
// reset by Anthropic): the meter then starts again from wherever the new limits put
// it, under the same reset time, and the 5-hour window can go away. A session that
// just got a response shows the account as it was when that request went out (at
// most `ANSWER_MS` before), while an idle one shows the same numbers over and over,
// so a fresh reading well below where the window stood that long before means the
// limits changed. From then on only fresh readings count in that window.

#[derive(Serialize, Deserialize, Debug, Default, Clone, Copy, PartialEq)]
pub struct Window {
    pub pct: f64,
    pub resets_at: i64,
    pub seen_ms: i64,
    /// last set by another machine's reading (see `merge_remote`)
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub remote: bool,
    /// the newest fresh reading of it, from any machine (see `LATE_MS`)
    #[serde(default, skip_serializing_if = "is_zero")]
    pub fresh_ms: i64,
    /// when the plan's limits changed inside this window (0: they didn't)
    #[serde(default, skip_serializing_if = "is_zero")]
    pub since_ms: i64,
    /// what the window read just before that change
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before: Option<f64>,
    /// the window went away with that change (no 5-hour limit on the new plan): it shows
    /// nothing until a fresh reading has it again
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub gone: bool,
    /// what it read at two earlier moments (time, %), the newer one at least `ANSWER_MS` after the
    /// older: a reading only says the limits changed when it is below what the window read a
    /// response's time before it, which a late answer can't be
    #[serde(default, skip_serializing_if = "unwatched")]
    pub then: [(i64, f64); 2],
}

fn is_zero(v: &i64) -> bool {
    *v == 0
}

fn unwatched(v: &[(i64, f64); 2]) -> bool {
    v[1].0 == 0
}

/// What one session's status line showed last: a reading that differs from it comes from a
/// response the session just got.
#[derive(Serialize, Deserialize, Debug, Default, Clone, PartialEq)]
pub struct Mark {
    /// machine and session id
    pub key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub five: Option<(f64, i64)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub week: Option<(f64, i64)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost: Option<f64>,
    pub seen_ms: i64,
}

#[derive(Serialize, Deserialize, Debug, Default, Clone, PartialEq)]
pub struct Current {
    pub five: Option<Window>,
    pub week: Option<Window>,
    /// the plan has no 5-hour limit: the latest response a session showed had only the weekly one
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub no_five: bool,
    /// what each recent session showed last, most recently seen first
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sessions: Vec<Mark>,
}

/// The plan's limits changed inside a window (see `Current`).
#[derive(Debug, Clone, PartialEq)]
pub struct Change {
    /// "5h" or "week"
    pub kind: &'static str,
    pub resets_at: i64,
    /// the reading that showed it
    pub at_ms: i64,
    /// what the window read just before
    pub before: f64,
    /// what it reads now; None: it went away
    pub pct: Option<f64>,
}

/// Same window if the reset times agree within a minute (tolerates jitter).
pub const SAME_WINDOW_S: i64 = 60;
/// A reading from this machine this recent outranks another machine's idea of the window.
pub const LOCAL_FRESH_S: i64 = 30 * 60;
/// A fresh reading this many points below where the window stood a response's time before means
/// the limits changed. Sessions busy at the same moment differ by a point at most (the meter
/// reads whole points).
pub const CHANGE_PTS: f64 = 5.0;
/// The longest a response takes (Claude Code's request timeout). Its numbers are the account's
/// when the request went out, so they can be this old: on a busy 5-hour window a slow answer
/// trails the others by several points. For this long after a change, a reading near the old
/// number is an answer to a request from before it.
pub const ANSWER_MS: i64 = 10 * 60 * 1000;
/// A reading this much older than the window's newest fresh one arrived late (another machine's
/// batch): the window may have grown since, so it can't say the limits changed.
pub const LATE_MS: i64 = 2 * 60 * 1000;
/// Sessions remembered, and for how long (a week: the longest window).
const MARKS: usize = 64;
const MARK_MS: i64 = 7 * 86_400_000;

/// One reading as a window sees it.
struct Seen {
    ts: i64,
    remote: bool,
    /// the session got a response since it last showed (see `Current::merge_from`)
    fresh: bool,
}

fn merge_window(cur: &mut Option<Window>, pct: Option<f64>, reset: Option<i64>, now_s: i64, r: &Seen, blocked: bool) -> Option<(i64, f64)> {
    if cur.is_some_and(|w| w.resets_at <= now_s) {
        *cur = None; // window expired
    }
    let (Some(pct), Some(reset)) = (pct, reset) else { return None };
    if reset <= now_s {
        return None;
    }
    let (ts, remote, fresh) = (r.ts, r.remote, r.fresh);
    let fresh_local = |w: &Window| !w.remote && now_s.saturating_mul(1000).saturating_sub(w.seen_ms) < LOCAL_FRESH_S * 1000;
    let new = Window { pct, resets_at: reset, seen_ms: ts, remote, fresh_ms: if fresh { ts } else { 0 }, then: [(0, 0.0), (ts, pct)], ..Default::default() };
    let mut changed = None;
    match cur {
        // no 5-hour limit on this plan: an idle session's old 5-hour window doesn't bring one back
        None if blocked && !fresh => {}
        None => *cur = Some(new),
        Some(w) if reset.abs_diff(w.resets_at) <= SAME_WINDOW_S as u64 => {
            // a window kept by an older version: it read this when last seen
            if w.then[1].0 == 0 {
                w.then[1] = (w.seen_ms, w.pct);
            }
            // what it read a response's time before this reading (None: not watched that long)
            let floor = w.then.iter().rev().find(|c| c.0 > 0 && c.0 <= ts.saturating_sub(ANSWER_MS)).map(|c| c.1.min(w.pct));
            if ts >= w.then[1].0.saturating_add(ANSWER_MS) {
                w.then = [w.then[1], (ts, w.pct)];
            }
            // in the minutes after a change, a reading near the old number answers a request from before it
            let late = w.since_ms > 0
                && ts.saturating_sub(w.since_ms) < ANSWER_MS
                && w.before.is_some_and(|b| pct > b - CHANGE_PTS);
            if fresh && !w.gone && floor.is_some_and(|f| pct <= f - CHANGE_PTS) && ts.saturating_add(LATE_MS) >= w.fresh_ms {
                // the limits changed: the window starts again from this reading
                changed = Some((w.resets_at, w.pct));
                w.before = Some(w.pct);
                w.pct = pct;
                w.since_ms = ts;
                w.then = [(0, 0.0), (ts, pct)];
            } else if (w.since_ms > 0 && !fresh) || late {
                // since a change only fresh readings count: an idle session still shows the old numbers
            } else if w.gone {
                // it came back, past the answers from before: it never went (a response lacked it)
                w.pct = w.before.map_or(pct, |b| b.max(pct));
                (w.gone, w.since_ms, w.before) = (false, 0, None);
                w.then = [(0, 0.0), (ts, w.pct)];
            } else if pct > w.pct {
                w.pct = pct;
            }
            if fresh {
                w.fresh_ms = w.fresh_ms.max(ts);
            }
            // when this machine last read the window is its own to say: another machine's reading
            // never makes it look older (that would let the next reading replace the window)
            if !remote || w.remote {
                w.seen_ms = w.seen_ms.max(ts);
            }
            if !remote {
                w.remote = false;
            }
        }
        // another machine disagrees about which window it is: this machine's own fresh reading
        // stands (a paired machine can't move the reset time everyone sees)
        Some(w) if remote && fresh_local(w) => {}
        // this machine's reading replaces another machine's window, whichever resets later
        Some(w) if !remote && w.remote => *w = new,
        Some(w) if reset > w.resets_at => *w = new,
        Some(_) => {} // a stale session still reporting an older window
    }
    changed
}

impl Current {
    /// Merge this machine's reading; returns the limit changes it showed.
    pub fn merge(&mut self, m: &MeterSample, now_s: i64) -> Vec<Change> {
        self.merge_from(m, now_s, false)
    }

    /// A reading another machine sent: it can raise the current window, or start one, but not
    /// replace the window this machine read itself in the last half hour.
    pub fn merge_remote(&mut self, m: &MeterSample, now_s: i64) -> Vec<Change> {
        self.merge_from(m, now_s, true)
    }

    fn merge_from(&mut self, m: &MeterSample, now_s: i64, remote: bool) -> Vec<Change> {
        let now_ms = now_s.saturating_mul(1000);
        // another machine's reading from the future (past a little clock skew) is refused, and one
        // older than a window's length says nothing about that window
        if remote && m.ts_ms > now_ms.saturating_add(300_000) {
            return Vec::new();
        }
        // a reading's time is the sender's claim: never later than now
        let ts = m.ts_ms.min(now_ms);
        let fits = |len_s: i64| !remote || ts >= now_ms.saturating_sub(len_s * 1000);
        let (five_ok, week_ok) = (fits(5 * 3600), fits(7 * 86_400));
        let five = m.five_pct.zip(m.five_reset);
        let week = m.week_pct.zip(m.week_reset);

        // Fresh: the session got a response since it last showed, so its numbers are the account's
        // as of that request. Its cost moved (a response), or it shows a window it didn't, or other
        // numbers for one (a window it no longer shows proves nothing: Claude Code drops one whose
        // reset passed). A session seen for the first time isn't fresh yet (it may have been idle
        // for days: a plugin update makes old sessions start showing up), nor is one without an id.
        let key = m.session_id.as_deref().filter(|s| !s.is_empty()).map(|s| format!("{}/{s}", m.machine));
        let prev = key.as_ref().and_then(|k| self.sessions.iter().find(|s| &s.key == k));
        let responded = prev.is_some_and(|p| p.cost.is_some() && m.session_cost.is_some() && p.cost != m.session_cost);
        let moved = prev.is_some_and(|p| (five.is_some() && p.five != five) || (week.is_some() && p.week != week));
        let fresh = responded || moved;

        let mut out = Vec::new();
        // A response with the weekly window and no 5-hour one: the plan has no 5-hour limit (Ultra).
        // Every response on a plan with one carries it (a message starts the next window).
        if fresh && week.is_some() && week_ok && five.is_none() {
            if let Some(w) = self.five.as_mut().filter(|w| !w.gone && w.resets_at > now_s && ts.saturating_add(LATE_MS) >= w.fresh_ms) {
                out.push(Change { kind: "5h", resets_at: w.resets_at, at_ms: ts, before: w.pct, pct: None });
                *w = Window { gone: true, since_ms: ts, before: Some(w.pct), fresh_ms: ts, then: [(0, 0.0), (ts, w.pct)], ..*w };
            }
            self.no_five = true;
        }
        let seen = Seen { ts, remote, fresh };
        let five_pct = m.five_pct.filter(|_| five_ok);
        if let Some((resets_at, before)) = merge_window(&mut self.five, five_pct, m.five_reset, now_s, &seen, self.no_five) {
            out.push(Change { kind: "5h", resets_at, at_ms: ts, before, pct: five_pct });
        }
        // a fresh response with a 5-hour window that counted (not an answer from before the change)
        let same = |w: &Window, r: i64| r.abs_diff(w.resets_at) <= SAME_WINDOW_S as u64;
        if fresh && five_pct.is_some() && self.five.is_some_and(|w| !w.gone && m.five_reset.is_some_and(|r| same(&w, r))) {
            self.no_five = false;
        }
        let week_pct = m.week_pct.filter(|_| week_ok);
        if let Some((resets_at, before)) = merge_window(&mut self.week, week_pct, m.week_reset, now_s, &seen, false) {
            out.push(Change { kind: "week", resets_at, at_ms: ts, before, pct: week_pct });
        }

        if let Some(key) = key {
            let mark = Mark { key, five, week, cost: m.session_cost, seen_ms: ts };
            self.sessions.retain(|s| s.key != mark.key && s.seen_ms >= ts.saturating_sub(MARK_MS));
            self.sessions.insert(0, mark);
            self.sessions.sort_by_key(|s| std::cmp::Reverse(s.seen_ms));
            self.sessions.truncate(MARKS);
        }
        out
    }

    /// Take from `other` (the stored readings run through the same rules) each window that changed
    /// later there than here: a change from before this version, which kept no session marks, or
    /// one this copy missed. Neither copy ever undoes a change the other found later. Returns
    /// whether anything changed.
    pub fn adopt(&mut self, other: &Current, now_s: i64) -> bool {
        let mut any = false;
        for (mine, theirs) in [(&mut self.five, other.five), (&mut self.week, other.week)] {
            let Some(t) = theirs.filter(|t| t.since_ms > 0 && t.resets_at > now_s) else { continue };
            match mine {
                Some(m) if m.resets_at.abs_diff(t.resets_at) <= SAME_WINDOW_S as u64 => {
                    if m.since_ms < t.since_ms {
                        *m = Window { seen_ms: m.seen_ms.max(t.seen_ms), fresh_ms: m.fresh_ms.max(t.fresh_ms), remote: m.remote && t.remote, ..t };
                        any = true;
                    }
                }
                Some(_) => {} // another window here: the readings disagree about which, the newest decides
                None => {
                    *mine = Some(t);
                    any = true;
                }
            }
        }
        // no 5-hour limit on this plan, unless a 5-hour window here says otherwise
        if other.no_five && !self.no_five && self.five.is_none_or(|w| w.gone) {
            self.no_five = true;
            any = true;
        }
        any
    }

    /// Overlay the merged truth onto a sample for display. A window that went away (or a plan
    /// without a 5-hour limit) shows nothing, whatever an idle session last saw.
    pub fn apply(&self, m: &mut MeterSample) {
        match self.five {
            Some(w) if !w.gone => {
                m.five_pct = Some(w.pct);
                m.five_reset = Some(w.resets_at);
            }
            Some(_) => (m.five_pct, m.five_reset) = (None, None),
            None if self.no_five => (m.five_pct, m.five_reset) = (None, None),
            None => {}
        }
        match self.week {
            Some(w) if !w.gone => {
                m.week_pct = Some(w.pct);
                m.week_reset = Some(w.resets_at);
            }
            Some(_) => (m.week_pct, m.week_reset) = (None, None),
            None => {}
        }
    }

    pub fn load(path: &std::path::Path) -> Self {
        std::fs::read(path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
    }

    /// Read-merge-write. Concurrent writers can at worst drop one update, and
    /// MAX semantics make the next run converge again (a limit change lost that way is
    /// seen again by the next fresh reading).
    pub fn update_file(path: &std::path::Path, m: &MeterSample, now_s: i64) -> Self {
        Self::update_file_from(path, m, now_s, false)
    }

    /// `update_file` for a reading another machine sent (see `merge_remote`).
    pub fn update_file_remote(path: &std::path::Path, m: &MeterSample, now_s: i64) -> Self {
        Self::update_file_from(path, m, now_s, true)
    }

    fn update_file_from(path: &std::path::Path, m: &MeterSample, now_s: i64, remote: bool) -> Self {
        let before = Self::load(path);
        let mut cur = before.clone();
        cur.merge_from(m, now_s, remote);
        if cur != before {
            cur.save(path);
        }
        cur
    }

    /// Write it whole (to a temporary file first, so a reader never sees half of it).
    pub fn save(&self, path: &std::path::Path) {
        let tmp = path.with_extension(format!("tmp{}", std::process::id()));
        if let Ok(b) = serde_json::to_vec(self) {
            if std::fs::write(&tmp, b).is_ok() {
                let _ = std::fs::rename(&tmp, path);
            }
        }
    }
}

fn countdown(reset_epoch: Option<i64>, now_s: i64) -> String {
    let Some(r) = reset_epoch else { return String::new() };
    let d = r - now_s;
    if d <= 0 {
        return String::new();
    }
    let (h, m) = (d / 3600, (d % 3600) / 60);
    if h >= 48 {
        format!(" ↻{}d", h / 24)
    } else if h > 0 {
        format!(" ↻{h}h{m:02}m")
    } else {
        format!(" ↻{m}m")
    }
}

fn colour(pct: f64, color: bool) -> (&'static str, &'static str) {
    if !color {
        return ("", "");
    }
    let c = if pct >= 80.0 {
        "\x1b[31m"
    } else if pct >= 50.0 {
        "\x1b[33m"
    } else {
        "\x1b[32m"
    };
    (c, "\x1b[0m")
}

fn fmt_pct(p: f64) -> String {
    if (p - p.round()).abs() < 1e-9 { format!("{p:.0}%") } else { format!("{p:.1}%") }
}

/// One status line: `5h 42% ↻1h12m │ wk 18% ↻3d │ $3.20 │ ctx 61% │ cache cold`. On a plan
/// without a 5-hour limit (`no_five`, see `Current`) there is no "5h" part.
pub fn render(m: &MeterSample, now_s: i64, color: bool, no_five: bool) -> String {
    let mut parts: Vec<String> = Vec::new();
    match m.five_pct {
        Some(p) => {
            let (a, z) = colour(p, color);
            parts.push(format!("5h {a}{}{z}{}", fmt_pct(p), countdown(m.five_reset, now_s)));
        }
        None if no_five => {}
        None => parts.push("5h –".into()),
    }
    if let Some(p) = m.week_pct {
        let (a, z) = colour(p, color);
        parts.push(format!("wk {a}{}{z}{}", fmt_pct(p), countdown(m.week_reset, now_s)));
    }
    if let (Some(u), Some(l)) = (m.spend_used, m.spend_limit) {
        parts.push(format!("credits ${u:.2}/${l:.0}"));
    }
    if let Some(c) = m.session_cost {
        parts.push(format!("${c:.2}"));
    }
    if let Some(c) = m.ctx_pct {
        parts.push(format!("ctx {c:.0}%"));
    }
    if m.cache_warm == Some(false) {
        parts.push("cache cold".into());
    }
    parts.join(" │ ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn another_machine_cant_move_the_window_this_one_reads() {
        let now = 1_000_000;
        let at = |pct: f64, reset: i64| MeterSample { ts_ms: now * 1000, five_pct: Some(pct), five_reset: Some(reset), ..Default::default() };
        let mut c = Current::default();
        c.merge(&at(20.0, now + 3600), now);
        // a paired machine claims a later window at 100%: ignored while this reading is fresh
        c.merge_remote(&at(100.0, now + 5 * 3600), now);
        assert_eq!(c.five.map(|w| (w.pct, w.resets_at)), Some((20.0, now + 3600)));
        // in the same window it can raise the number (it may have used more)
        c.merge_remote(&at(35.0, now + 3600 + 30), now);
        assert_eq!(c.five.map(|w| w.pct), Some(35.0));
        // once this machine's reading is old, another machine's newer window is taken
        let later = now + LOCAL_FRESH_S + 1;
        c.merge_remote(&MeterSample { ts_ms: later * 1000, ..at(10.0, now + 5 * 3600) }, later);
        assert_eq!(c.five.map(|w| (w.resets_at, w.remote)), Some((now + 5 * 3600, true)));
        // and this machine's own next reading replaces it, even with an earlier reset
        c.merge(&MeterSample { ts_ms: later * 1000, ..at(40.0, now + 3600) }, later);
        assert_eq!(c.five.map(|w| (w.pct, w.resets_at, w.remote)), Some((40.0, now + 3600, false)));
    }

    /// Two readings in one batch: the first, in the same window but dated two hours back, used to
    /// make this machine's own reading look old; the second then replaced the window.
    #[test]
    fn another_machines_old_reading_cant_age_this_ones() {
        let now = 1_000_000;
        let at = |pct: f64, reset: i64, ts: i64| MeterSample { ts_ms: ts * 1000, five_pct: Some(pct), five_reset: Some(reset), ..Default::default() };
        let mut c = Current::default();
        c.merge(&at(20.0, now + 3600, now), now);
        c.merge_remote(&at(21.0, now + 3600, now - 2 * 3600), now);
        c.merge_remote(&at(100.0, now + 5 * 3600, now), now);
        let w = c.five.unwrap();
        assert_eq!((w.pct, w.resets_at, w.remote, w.seen_ms), (21.0, now + 3600, false, now * 1000));
        // a reading older than the window's length, or from the future, changes nothing
        c.merge_remote(&at(60.0, now + 3600, now - 5 * 3600 - 1), now);
        c.merge_remote(&at(70.0, now + 3600, now + 3600), now);
        assert_eq!(c.five.unwrap().pct, 21.0);
        // a window another machine started is kept fresh by its later readings, never made older
        let mut c = Current::default();
        c.merge_remote(&at(10.0, now + 3600, now), now);
        c.merge_remote(&at(11.0, now + 3600, now - 3600), now);
        assert_eq!(c.five.map(|w| (w.pct, w.seen_ms, w.remote)), Some((11.0, now * 1000, true)));
        // ends of the range don't overflow
        let mut c = Current::default();
        c.merge_remote(&MeterSample { ts_ms: i64::MIN, ..at(1.0, now + 60, now) }, now);
        c.merge_remote(&MeterSample { ts_ms: i64::MAX, ..at(1.0, now + 60, now) }, now);
        assert!(c.five.is_none());
    }

    #[test]
    fn extracts_documented_fields() {
        let v = json!({
            "session_id": "abc", "model": {"id": "claude-opus-5-5"}, "version": "2.1.332",
            "effort": {"level": "xhigh"},
            "cost": {"total_cost_usd": 3.2},
            "context_window": {"used_percentage": 61.0},
            "rate_limits": {
                "five_hour": {"used_percentage": 42, "resets_at": 1_000_000 + 4320},
                "seven_day": {"used_percentage": 18.5, "resets_at": 1_000_000 + 3 * 86400}
            },
            "prompt_cache": {"warm": false, "misses": 2}
        });
        let m = sample_from(&v, "laptop", 0);
        assert_eq!(m.five_pct, Some(42.0));
        assert_eq!(m.week_pct, Some(18.5));
        assert_eq!(m.effort.as_deref(), Some("xhigh"));
        let line = render(&m, 1_000_000, false, false);
        assert_eq!(line, "5h 42% ↻1h12m │ wk 18.5% ↻3d │ $3.20 │ ctx 61% │ cache cold");
    }

    fn sample(five: Option<(f64, i64)>, week: Option<(f64, i64)>) -> MeterSample {
        MeterSample {
            five_pct: five.map(|x| x.0),
            five_reset: five.map(|x| x.1),
            week_pct: week.map(|x| x.0),
            week_reset: week.map(|x| x.1),
            ..Default::default()
        }
    }

    #[test]
    fn stale_sessions_cannot_lower_the_meter() {
        let now = 1_000;
        let mut c = Current::default();
        c.merge(&sample(Some((5.0, 9_000)), Some((54.0, 500_000))), now); // fresh session
        c.merge(&sample(None, Some((15.0, 500_000))), now); // idle session, stale view
        c.merge(&sample(Some((4.0, 9_000)), None), now);
        assert_eq!(c.five.unwrap().pct, 5.0);
        assert_eq!(c.week.unwrap().pct, 54.0);
    }

    #[test]
    fn new_window_replaces_old_and_expiry_clears() {
        let mut c = Current::default();
        c.merge(&sample(Some((90.0, 2_000)), None), 1_000);
        c.merge(&sample(Some((3.0, 20_000)), None), 2_500); // old window expired, new one starts low
        assert_eq!(c.five.unwrap().pct, 3.0);
        c.merge(&sample(Some((90.0, 2_000)), None), 2_600); // stale report of the expired window
        assert_eq!(c.five.unwrap().pct, 3.0);
        c.merge(&sample(None, None), 30_000); // everything expired
        assert!(c.five.is_none());
    }

    #[test]
    fn missing_meter_degrades_gracefully() {
        let m = sample_from(&json!({}), "laptop", 0);
        assert_eq!(render(&m, 0, false, false), "5h –");
    }

    /// One session's reading at `t` (seconds), with its cost so far.
    fn said(t: i64, sid: &str, five: Option<(f64, i64)>, week: Option<(f64, i64)>, cost: f64) -> MeterSample {
        MeterSample { ts_ms: t * 1000, machine: "m".into(), session_id: Some(sid.into()), session_cost: Some(cost), ..sample(five, week) }
    }

    fn feed(c: &mut Current, m: MeterSample) -> Vec<Change> {
        let now = m.ts_ms / 1000;
        c.merge(&m, now)
    }

    /// Dec 12: a busy session at 94% of the week and 99% of the 5-hour window, idle ones showing
    /// 1% and 8% from days before. The plan went from Max to Ultra, and the busy session's next
    /// response said 0% of the week and had no 5-hour window at all.
    #[test]
    fn an_upgrade_starts_the_week_again_and_takes_the_5_hour_window_away() {
        let t0 = 1_797_100_000;
        let (five, week) = (t0 + 3 * 3600, t0 + 4 * 86_400);
        let mut c = Current::default();
        feed(&mut c, said(t0, "busy", Some((98.0, five)), Some((93.0, week)), 950.0));
        feed(&mut c, said(t0 + 10, "idle1", None, Some((1.0, week)), 56.01));
        feed(&mut c, said(t0 + 20, "idle2", None, Some((8.0, week)), 15.89));
        feed(&mut c, said(t0 + 900, "busy", Some((99.0, five)), Some((94.0, week)), 953.07));
        let t = t0 + 1005;
        assert_eq!(feed(&mut c, said(t, "busy", None, Some((0.0, week)), 953.65)), vec![
            Change { kind: "5h", resets_at: five, at_ms: t * 1000, before: 99.0, pct: None },
            Change { kind: "week", resets_at: week, at_ms: t * 1000, before: 94.0, pct: Some(0.0) },
        ]);
        assert!(c.no_five);
        // the idle sessions keep showing their old numbers, a session seen for the first time
        // shows the old 5-hour window: none of it counts any more
        feed(&mut c, said(t + 5, "idle1", None, Some((1.0, week)), 56.01));
        feed(&mut c, said(t + 15, "idle2", None, Some((8.0, week)), 15.89));
        feed(&mut c, said(t + 20, "older", Some((99.0, five)), Some((94.0, week)), 900.0));
        feed(&mut c, said(t + 30, "older", Some((99.0, five)), Some((94.0, week)), 900.0));
        let mut shown = said(t + 30, "busy", None, Some((0.0, week)), 953.65);
        c.apply(&mut shown);
        assert_eq!((shown.five_pct, shown.week_pct), (None, Some(0.0)));
        assert_eq!(render(&shown, t + 30, false, c.no_five), "wk 0% ↻3d │ $953.65");
        // a session that gets a response shows the account as it is now, and that counts
        assert!(feed(&mut c, said(t + 600, "idle2", None, Some((2.0, week)), 16.3)).is_empty());
        assert!(feed(&mut c, said(t + 700, "busy", None, Some((3.0, week)), 960.0)).is_empty());
        assert_eq!(c.week.map(|w| (w.pct, w.since_ms, w.before)), Some((3.0, t * 1000, Some(94.0))));
        // once the old 5-hour window resets, an idle session's copy of it doesn't bring one back
        feed(&mut c, said(five + 1, "older", Some((99.0, five)), Some((94.0, week)), 900.0));
        assert!(c.five.is_none() && c.no_five);
        // the next week is a new window
        let next = week + 7 * 86_400;
        assert!(feed(&mut c, said(week + 60, "busy", None, Some((1.0, next)), 961.0)).is_empty());
        assert_eq!(c.week.map(|w| (w.pct, w.resets_at, w.since_ms)), Some((1.0, next, 0)));
    }

    /// The status line's copy takes a change the stored readings found that it doesn't know, and
    /// nothing else: not a change older than one it found itself, not another window, not an
    /// expired one, and "no 5-hour limit" only while it has no 5-hour window of its own.
    #[test]
    fn the_status_line_takes_only_a_change_it_doesnt_know() {
        let t0 = 1_797_100_000;
        let (five, week) = (t0 + 3 * 3600, t0 + 4 * 86_400);
        let mut stored = Current::default();
        feed(&mut stored, said(t0, "busy", Some((99.0, five)), Some((94.0, week)), 950.0));
        feed(&mut stored, said(t0 + 900, "busy", Some((99.0, five)), Some((94.0, week)), 953.0));
        feed(&mut stored, said(t0 + 1005, "busy", None, Some((0.0, week)), 953.65));
        assert!(stored.no_five && stored.five.is_some_and(|w| w.gone));

        // a copy that missed it (an old meter file: 94% of the week, 99% of the 5-hour window)
        let mut file = Current::default();
        feed(&mut file, said(t0, "other", Some((99.0, five)), Some((94.0, week)), 1.0));
        assert!(file.adopt(&stored, t0 + 1100));
        assert_eq!(file.week.map(|w| (w.pct, w.since_ms)), Some((0.0, (t0 + 1005) * 1000)));
        assert!(file.five.is_some_and(|w| w.gone) && file.no_five);
        assert!(!file.adopt(&stored, t0 + 1160), "nothing new the second time");

        // a copy that found the change itself, later: it keeps its own
        let mut own = Current::default();
        feed(&mut own, said(t0 + 1100, "other", None, Some((1.0, week)), 2.0));
        feed(&mut own, said(t0 + 1200, "other", None, Some((1.0, week)), 3.0));
        let mut later = own.clone();
        later.week = later.week.map(|w| Window { since_ms: (t0 + 1200) * 1000, before: Some(94.0), ..w });
        let mine = later.week;
        later.adopt(&stored, t0 + 1300);
        assert_eq!(later.week, mine);

        // a 5-hour window of its own (a response had one) keeps "no 5-hour limit" away
        let next_five = five + 5 * 3600;
        let mut fives = Current::default();
        feed(&mut fives, said(t0 + 1100, "other", Some((3.0, next_five)), Some((1.0, week)), 2.0));
        fives.adopt(&stored, t0 + 1200);
        assert!(!fives.no_five && fives.five.is_some_and(|w| !w.gone && w.resets_at == next_five));

        // once the window has reset, there is nothing to take
        let mut gone = Current::default();
        assert!(!gone.adopt(&Current { five: None, no_five: false, ..stored.clone() }, week + 1));
        assert_eq!(gone.week, None);
    }

    /// A response's numbers are the account's when its request went out: on a busy 5-hour window
    /// a slow one trails by several points. It is no lower than what the window read a
    /// response's time before, so it isn't a change.
    #[test]
    fn a_slow_answer_isnt_a_change() {
        let t0 = 1_000_000;
        let five = t0 + 4 * 3600;
        let mut c = Current::default();
        feed(&mut c, said(t0, "b", Some((40.0, five)), None, 1.0));
        for i in 0..=20 {
            feed(&mut c, said(t0 + i * 60, "a", Some((40.0 + i as f64, five)), None, i as f64));
        }
        // b's request went out 8 minutes ago, at 52%; the window reads 60% when the answer comes
        assert!(feed(&mut c, said(t0 + 1205, "b", Some((52.0, five)), None, 2.0)).is_empty());
        assert_eq!(c.five.map(|w| (w.pct, w.since_ms)), Some((60.0, 0)));
    }

    /// The upgrade happened with no session open: the next session's first reading isn't proof
    /// (it may be an old session showing up), its first response is.
    #[test]
    fn a_new_session_shows_the_change_with_its_first_response() {
        let t0 = 1_000_000;
        let week = t0 + 4 * 86_400;
        let mut c = Current::default();
        feed(&mut c, said(t0, "old", None, Some((70.0, week)), 30.0));
        feed(&mut c, said(t0 + 60, "old", None, Some((71.0, week)), 31.0));
        assert!(feed(&mut c, said(t0 + 3600, "new", None, Some((5.0, week)), 0.0)).is_empty());
        assert_eq!(c.week.unwrap().pct, 71.0);
        assert_eq!(feed(&mut c, said(t0 + 3700, "new", None, Some((5.0, week)), 0.4)), vec![
            Change { kind: "week", resets_at: week, at_ms: (t0 + 3700) * 1000, before: 71.0, pct: Some(5.0) },
        ]);
        // a reading without a session id is never proof: it only raises the window, as before
        let mut c = Current::default();
        feed(&mut c, MeterSample { ts_ms: t0 * 1000, ..sample(None, Some((70.0, week))) });
        feed(&mut c, MeterSample { ts_ms: (t0 + 3600) * 1000, ..sample(None, Some((5.0, week))) });
        assert_eq!(c.week.map(|w| (w.pct, w.since_ms)), Some((70.0, 0)));
    }

    #[test]
    fn a_few_points_less_isnt_a_change() {
        let t0 = 1_000_000;
        let week = t0 + 4 * 86_400;
        let mut c = Current::default();
        feed(&mut c, said(t0, "a", None, Some((50.0, week)), 1.0));
        feed(&mut c, said(t0 + 900, "a", None, Some((51.0, week)), 2.0));
        feed(&mut c, said(t0 + 1000, "b", None, Some((40.0, week)), 1.0));
        assert!(feed(&mut c, said(t0 + 1900, "b", None, Some((46.0, week)), 1.5)).is_empty());
        assert_eq!(c.week.map(|w| (w.pct, w.since_ms)), Some((51.0, 0)));
    }

    /// Two sessions were busy when the limits changed: the other one's answer to a request from
    /// before shows the old number, and doesn't bring it back.
    #[test]
    fn answers_from_before_the_change_dont_bring_it_back() {
        let t0 = 1_000_000;
        let week = t0 + 4 * 86_400;
        let mut c = Current::default();
        feed(&mut c, said(t0, "a", None, Some((80.0, week)), 1.0));
        feed(&mut c, said(t0 + 30, "b", None, Some((80.0, week)), 1.0));
        feed(&mut c, said(t0 + 900, "a", None, Some((81.0, week)), 2.0));
        assert_eq!(feed(&mut c, said(t0 + 1000, "a", None, Some((0.0, week)), 3.0)).len(), 1);
        feed(&mut c, said(t0 + 1100, "b", None, Some((81.0, week)), 2.0));
        assert_eq!(c.week.unwrap().pct, 0.0);
        // past a response's time, what b shows is the account's
        feed(&mut c, said(t0 + 1000 + 600, "b", None, Some((1.0, week)), 2.5));
        assert_eq!(c.week.unwrap().pct, 1.0);
    }

    /// A response without the 5-hour window, on a plan that has one: when the window comes back,
    /// it never went.
    #[test]
    fn a_5_hour_window_that_comes_back_never_went() {
        let t0 = 1_000_000;
        let (five, week) = (t0 + 4 * 3600, t0 + 4 * 86_400);
        let mut c = Current::default();
        feed(&mut c, said(t0, "a", Some((50.0, five)), Some((20.0, week)), 1.0));
        feed(&mut c, said(t0 + 60, "a", Some((50.0, five)), Some((20.0, week)), 2.0));
        assert_eq!(feed(&mut c, said(t0 + 120, "a", None, Some((20.0, week)), 3.0)).len(), 1);
        assert!(c.no_five && c.five.unwrap().gone);
        // within a response's time it could still be an answer from before
        feed(&mut c, said(t0 + 180, "a", Some((51.0, five)), Some((20.0, week)), 4.0));
        assert!(c.no_five && c.five.unwrap().gone);
        feed(&mut c, said(t0 + 120 + 600, "a", Some((52.0, five)), Some((21.0, week)), 5.0));
        let w = c.five.unwrap();
        assert_eq!((w.pct, w.gone, w.since_ms, w.before, c.no_five), (52.0, false, 0, None, false));
    }

    /// Claude Code stops showing a window whose reset passed: an idle session losing its old
    /// 5-hour window hasn't had a response, and says nothing about the plan.
    #[test]
    fn an_idle_session_losing_its_old_5_hour_window_says_nothing() {
        let t0 = 1_000_000;
        let week = t0 + 4 * 86_400;
        let mut c = Current::default();
        feed(&mut c, said(t0, "idle", Some((30.0, t0 + 600)), Some((40.0, week)), 9.0));
        feed(&mut c, said(t0 + 700, "busy", Some((10.0, t0 + 700 + 5 * 3600)), Some((50.0, week)), 1.0));
        assert!(feed(&mut c, said(t0 + 800, "idle", None, Some((40.0, week)), 9.0)).is_empty());
        assert!(!c.no_five);
        assert_eq!(c.five.map(|w| (w.pct, w.gone)), Some((10.0, false)));
    }

    #[test]
    fn sessions_remembered_stay_few_and_recent() {
        let t0 = 1_000_000;
        let week = t0 + 30 * 86_400;
        let mut c = Current::default();
        for i in 0..100 {
            feed(&mut c, said(t0 + i, &format!("s{i}"), None, Some((10.0, week)), 1.0));
        }
        assert_eq!(c.sessions.len(), MARKS);
        assert_eq!(c.sessions[0].key, "m/s99");
        // a week later, the old ones are forgotten
        feed(&mut c, said(t0 + 8 * 86_400, "late", None, Some((10.0, week)), 1.0));
        assert_eq!(c.sessions.iter().map(|s| s.key.as_str()).collect::<Vec<_>>(), vec!["m/late"]);
    }

    /// The meter file as the version before kept it (this one is from the machine the upgrade
    /// happened on): it reads, and the busy session's next response shows the change.
    #[test]
    fn a_meter_file_from_before_still_reads() {
        let old = r#"{"five":null,"week":{"pct":94.0,"resets_at":1797476400,"seen_ms":1797157163000}}"#;
        let mut c: Current = serde_json::from_str(old).unwrap();
        assert_eq!(c.week.map(|w| (w.pct, w.since_ms, w.gone)), Some((94.0, 0, false)));
        let (t, week) = (1_797_157_163 + 900, 1_797_476_400);
        assert!(feed(&mut c, said(t, "busy", None, Some((21.0, week)), 500.0)).is_empty(), "first seen");
        assert_eq!(feed(&mut c, said(t + 30, "busy", None, Some((21.0, week)), 500.6)).len(), 1);
        assert_eq!(c.week.unwrap().pct, 21.0);
        // and what it keeps now reads back the same
        let back: Current = serde_json::from_str(&serde_json::to_string(&c).unwrap()).unwrap();
        assert_eq!(back, c);
    }
}
