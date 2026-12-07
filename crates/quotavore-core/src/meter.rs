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

#[derive(Serialize, Deserialize, Debug, Default, Clone, Copy, PartialEq)]
pub struct Window {
    pub pct: f64,
    pub resets_at: i64,
    pub seen_ms: i64,
    /// last set by another machine's reading (see `merge_remote`)
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub remote: bool,
}

#[derive(Serialize, Deserialize, Debug, Default, Clone, PartialEq)]
pub struct Current {
    pub five: Option<Window>,
    pub week: Option<Window>,
}

/// Same window if the reset times agree within a minute (tolerates jitter).
pub const SAME_WINDOW_S: i64 = 60;
/// A reading from this machine this recent outranks another machine's idea of the window.
pub const LOCAL_FRESH_S: i64 = 30 * 60;

fn merge_window(cur: &mut Option<Window>, pct: Option<f64>, reset: Option<i64>, now_s: i64, now_ms: i64, remote: bool) {
    if cur.is_some_and(|w| w.resets_at <= now_s) {
        *cur = None; // window expired
    }
    let (Some(pct), Some(reset)) = (pct, reset) else { return };
    if reset <= now_s {
        return;
    }
    let fresh_local = |w: &Window| !w.remote && now_s.saturating_mul(1000).saturating_sub(w.seen_ms) < LOCAL_FRESH_S * 1000;
    match cur {
        None => *cur = Some(Window { pct, resets_at: reset, seen_ms: now_ms, remote }),
        Some(w) if reset.abs_diff(w.resets_at) <= SAME_WINDOW_S as u64 => {
            if pct > w.pct {
                w.pct = pct;
            }
            // when this machine last read the window is its own to say: another machine's reading
            // never makes it look older (that would let the next reading replace the window)
            if !remote || w.remote {
                w.seen_ms = w.seen_ms.max(now_ms);
            }
            if !remote {
                w.remote = false;
            }
        }
        // another machine disagrees about which window it is: this machine's own fresh reading
        // stands (a paired machine can't move the reset time everyone sees)
        Some(w) if remote && fresh_local(w) => {}
        // this machine's reading replaces another machine's window, whichever resets later
        Some(w) if !remote && w.remote => *w = Window { pct, resets_at: reset, seen_ms: now_ms, remote },
        Some(w) if reset > w.resets_at => *w = Window { pct, resets_at: reset, seen_ms: now_ms, remote },
        Some(_) => {} // a stale session still reporting an older window
    }
}

impl Current {
    pub fn merge(&mut self, m: &MeterSample, now_s: i64) {
        self.merge_from(m, now_s, false);
    }

    /// A reading another machine sent: it can raise the current window, or start one, but not
    /// replace the window this machine read itself in the last half hour.
    pub fn merge_remote(&mut self, m: &MeterSample, now_s: i64) {
        self.merge_from(m, now_s, true);
    }

    fn merge_from(&mut self, m: &MeterSample, now_s: i64, remote: bool) {
        let now_ms = now_s.saturating_mul(1000);
        // another machine's reading from the future (past a little clock skew) is refused, and one
        // older than a window's length says nothing about that window
        if remote && m.ts_ms > now_ms.saturating_add(300_000) {
            return;
        }
        // a reading's time is the sender's claim: never later than now
        let ts = m.ts_ms.min(now_ms);
        let fits = |len_s: i64| !remote || ts >= now_ms.saturating_sub(len_s * 1000);
        let (five, week) = (fits(5 * 3600), fits(7 * 86_400));
        merge_window(&mut self.five, m.five_pct.filter(|_| five), m.five_reset, now_s, ts, remote);
        merge_window(&mut self.week, m.week_pct.filter(|_| week), m.week_reset, now_s, ts, remote);
    }

    /// Overlay the merged truth onto a sample for display.
    pub fn apply(&self, m: &mut MeterSample) {
        if let Some(w) = self.five {
            m.five_pct = Some(w.pct);
            m.five_reset = Some(w.resets_at);
        }
        if let Some(w) = self.week {
            m.week_pct = Some(w.pct);
            m.week_reset = Some(w.resets_at);
        }
    }

    pub fn load(path: &std::path::Path) -> Self {
        std::fs::read(path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
    }

    /// Read-merge-write. Concurrent writers can at worst drop one update, and
    /// MAX semantics make the next run converge again.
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
            let tmp = path.with_extension(format!("tmp{}", std::process::id()));
            if let Ok(b) = serde_json::to_vec(&cur) {
                if std::fs::write(&tmp, b).is_ok() {
                    let _ = std::fs::rename(&tmp, path);
                }
            }
        }
        cur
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

/// One status line: `5h 42% ↻1h12m │ wk 18% ↻3d │ $3.20 │ ctx 61% │ cache cold`.
pub fn render(m: &MeterSample, now_s: i64, color: bool) -> String {
    let mut parts: Vec<String> = Vec::new();
    match m.five_pct {
        Some(p) => {
            let (a, z) = colour(p, color);
            parts.push(format!("5h {a}{}{z}{}", fmt_pct(p), countdown(m.five_reset, now_s)));
        }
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
        let line = render(&m, 1_000_000, false);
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
        assert_eq!(render(&m, 0, false), "5h –");
    }
}
