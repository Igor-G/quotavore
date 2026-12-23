//! Anthropic's temporary offers: more usage for a while ("2x"), a free limit reset.
//!
//! Claude Code keeps the notices it shows for them in its own settings file (`.claude.json`),
//! with their dates. They are read from there: no credentials, no request. The names and the
//! shape are Claude Code's own and change, so nothing here depends on a name: a notice counts
//! when its words and dates say what it is, and anything else is skipped.
//!
//! An offer is remembered after its notice is gone, because during a "2x" the same work moves
//! the meter half as far: what a point is worth (`calib`) is learned with that in mind.
//! Whether a reset was used isn't in the file: a fall of the weekly meter to almost nothing
//! inside its window says so (`limits`), or the user does.

use anyhow::Result;
use chrono::{DateTime, Datelike, NaiveDate, TimeZone, Utc, Weekday};
use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;
use serde_json::Value;

const DAY: i64 = 86400;
/// Notices older than this say nothing about now.
const STALE_MS: i64 = 7 * DAY * 1000;
/// Longer than this isn't a temporary offer.
const MAX_LEN: i64 = 60 * DAY;

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Offer {
    /// `boost:<from>` or `reset:<from>`
    pub id: String,
    /// boost | reset
    pub kind: String,
    pub from: i64,
    /// when it ends; for a reset, the last moment to use it
    pub until: i64,
    /// a boost: how many times further usage goes
    pub times: Option<f64>,
    /// a reset that clears the weekly limit too
    pub full: bool,
}

impl Offer {
    fn same(&self, o: &Offer) -> bool {
        self.kind == o.kind && self.from < o.until && o.from < self.until
    }
}

/// `Offer` with what to do about it now.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Hint {
    #[serde(flatten)]
    pub offer: Offer,
    pub title: String,
    pub advice: String,
    /// act on it now
    pub urgent: bool,
}

// ---- reading the notices ----------------------------------------------------------------

/// Where Claude Code keeps them: inside a configured config folder, else in the home folder.
fn settings_file() -> std::path::PathBuf {
    let inside = crate::paths::claude_dir().join(".claude.json");
    if std::env::var_os("CLAUDE_CONFIG_DIR").is_some_and(|v| !v.is_empty()) || inside.is_file() {
        return inside;
    }
    dirs::home_dir().unwrap_or_default().join(".claude.json")
}

/// The offers in Claude Code's settings (`v`), as of `now`.
pub fn parse(v: &Value, now: i64) -> Vec<Offer> {
    let at = ["cachedGrowthBookFeaturesAt", "cachedFeatureFlagsAt"].iter().filter_map(|k| v.get(k)?.as_i64()).max();
    if at.is_none_or(|at| now * 1000 - at > STALE_MS) {
        return Vec::new();
    }
    let mut out: Vec<Offer> = Vec::new();
    for key in ["cachedGrowthBookFeatures", "cachedFeatureFlags"] {
        out.extend(v.get(key).and_then(Value::as_object).into_iter().flat_map(|m| m.values()).flat_map(|n| from_notice(n, now)));
    }
    // several notices tell of the same offer: the one that starts first is it
    out.sort_by_key(|o| o.from);
    let mut one: Vec<Offer> = Vec::new();
    for o in out {
        if !one.iter().any(|x| x.same(&o)) {
            one.push(o);
        }
    }
    one
}

/// One notice: an object with a start, an end, and words that name the offer.
fn from_notice(v: &Value, now: i64) -> Vec<Offer> {
    let Some(o) = v.as_object() else { return Vec::new() };
    let time = |keys: &[&str]| {
        keys.iter().filter_map(|k| o.get(*k)?.as_str()).find_map(|s| DateTime::parse_from_rfc3339(s).ok()).map(|t| t.timestamp())
    };
    let (Some(from), Some(until)) = (time(&["from", "start"]), time(&["until", "to", "end"])) else { return Vec::new() };
    if !(1..=MAX_LEN).contains(&(until - from)) || from > now + MAX_LEN {
        return Vec::new();
    }
    let text = o.values().filter_map(Value::as_str).collect::<Vec<_>>().join("\n").to_lowercase();
    let mut out = Vec::new();
    if let Some(times) = times(&text) {
        out.push(Offer { id: format!("boost:{from}"), kind: "boost".into(), from, until, times: Some(times), full: false });
    }
    if let Some(by) = reset_by(&text, from).filter(|by| (from..=from + MAX_LEN).contains(by)) {
        let full = o.values().filter_map(Value::as_str).any(|s| s.starts_with("full-reset"));
        out.push(Offer { id: format!("reset:{from}"), kind: "reset".into(), from, until: by, times: None, full });
    }
    out
}

/// "2x usage", "1.5x usage" -> how many times.
fn times(text: &str) -> Option<f64> {
    text.match_indices("x usage").find_map(|(i, _)| {
        let head = &text[..i];
        let start = head.rfind(|c: char| !(c.is_ascii_digit() || c == '.')).map_or(0, |p| p + head[p..].chars().next().map_or(1, char::len_utf8));
        head[start..].parse::<f64>().ok().filter(|n| (1.05..=20.0).contains(n))
    })
}

/// "a limit reset to use by dec 24" -> the end of that day in California, where Anthropic's dates are.
fn reset_by(text: &str, from: i64) -> Option<i64> {
    const MONTHS: [&str; 12] = ["jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec"];
    let at = ["limit reset", "free reset"].iter().filter_map(|w| text.rfind(w)).max()?;
    let rest = &text[at..];
    let mut words = rest[rest.find("by ")? + 3..].split_whitespace();
    let month = words.next()?;
    let month = MONTHS.iter().position(|m| month.starts_with(m))? as u32 + 1;
    let day: u32 = words.next()?.chars().take_while(char::is_ascii_digit).collect::<String>().parse().ok()?;
    let start = Utc.timestamp_opt(from, 0).single()?;
    [start.year(), start.year() + 1].iter().find_map(|y| {
        let end = pacific_midnight(NaiveDate::from_ymd_opt(*y, month, day)?.succ_opt()?)? - 60; // 11:59 pm
        (end >= from).then_some(end)
    })
}

/// Midnight in California at the start of `d` (daylight time from the second Sunday of March to
/// the first of November).
fn pacific_midnight(d: NaiveDate) -> Option<i64> {
    let dst = d > NaiveDate::from_weekday_of_month_opt(d.year(), 3, Weekday::Sun, 2)?
        && d <= NaiveDate::from_weekday_of_month_opt(d.year(), 11, Weekday::Sun, 1)?;
    Some(d.and_hms_opt(if dst { 7 } else { 8 }, 0, 0)?.and_utc().timestamp())
}

// ---- remembering them -------------------------------------------------------------------

/// Read the notices again if Claude Code's settings changed, at most every 10 minutes, and keep
/// what they say. For the agent.
pub fn refresh(conn: &Connection, now: i64) -> Result<()> {
    static SEEN: std::sync::Mutex<(i64, Option<std::time::SystemTime>)> = std::sync::Mutex::new((0, None));
    let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    if (0..600).contains(&(now - seen.0)) {
        return Ok(());
    }
    seen.0 = now;
    let file = settings_file();
    let Ok(changed) = std::fs::metadata(&file).and_then(|m| m.modified()) else { return Ok(()) };
    if seen.1 == Some(changed) {
        return Ok(());
    }
    // half written: the next look gets it
    let Ok(v) = serde_json::from_slice::<Value>(&std::fs::read(&file)?) else { return Ok(()) };
    seen.1 = Some(changed);
    keep(conn, &parse(&v, now))
}

fn keep(conn: &Connection, offers: &[Offer]) -> Result<()> {
    for o in offers {
        // told of by another notice before, with another start: the same offer
        let known = stored(conn, &o.kind).into_iter().map(|(k, _)| k).find(|k| k.same(o));
        let id = known.map_or_else(|| o.id.clone(), |k| k.id);
        // only a change is written: the end can move ("we may end it early")
        conn.execute(
            "INSERT INTO offers (id, kind, from_s, until_s, times, full) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(id) DO UPDATE SET until_s = excluded.until_s, times = excluded.times, full = excluded.full
             WHERE until_s != excluded.until_s OR times IS NOT excluded.times OR full != excluded.full",
            params![id, o.kind, o.from, o.until, o.times, o.full],
        )?;
    }
    Ok(())
}

fn stored(conn: &Connection, kind: &str) -> Vec<(Offer, Option<i64>)> {
    conn.prepare_cached("SELECT id, kind, from_s, until_s, times, full, used_at FROM offers WHERE kind = ?1 ORDER BY until_s")
        .and_then(|mut q| {
            q.query_map([kind], |r| {
                Ok((Offer { id: r.get(0)?, kind: r.get(1)?, from: r.get(2)?, until: r.get(3)?, times: r.get(4)?, full: r.get(5)? }, r.get(6)?))
            })?
            .collect()
        })
        .unwrap_or_default()
}

/// The user says a reset is used (or not, after all).
pub fn set_used(conn: &Connection, id: &str, used: Option<i64>) -> Result<bool> {
    Ok(conn.execute("UPDATE offers SET used_at = ?2 WHERE id = ?1 AND kind = 'reset'", params![id, used])? > 0)
}

/// `set_used` for the reset that can be used now. False: there is none.
pub fn mark_current(conn: &Connection, used: bool, now: i64) -> Result<bool> {
    match stored(conn, "reset").into_iter().find(|(o, _)| (o.from..o.until).contains(&now)) {
        Some((o, _)) => set_used(conn, &o.id, used.then_some(now)),
        None => Ok(false),
    }
}

/// The weekly meter fell to almost nothing inside its window while the reset could be used.
fn seen_used(conn: &Connection, o: &Offer) -> bool {
    conn.query_row(
        "SELECT 1 FROM limit_changes WHERE kind = ?1 AND at_ms >= ?2 AND at_ms <= ?3 AND pct <= 3 LIMIT 1",
        params![if o.full { "week" } else { "5h" }, o.from * 1000, (o.until + 3600) * 1000],
        |_| Ok(()),
    )
    .optional()
    .is_ok_and(|r| r.is_some())
}

// ---- what a point is worth meanwhile ----------------------------------------------------

/// `SUM(cost)` as the plan's limits count it: spend during a "2x" counts half. For queries over
/// `requests`; the plain sum when there was no such offer.
pub fn counted_cost(conn: &Connection) -> String {
    let boosts = stored(conn, "boost");
    let whens: String = boosts
        .iter()
        .filter_map(|(o, _)| {
            Some(format!(" WHEN ts >= '{}' AND ts < '{}' THEN {:.4}", crate::calib::iso(o.from), crate::calib::iso(o.until), o.times?))
        })
        .collect();
    if whens.is_empty() { "SUM(cost)".into() } else { format!("SUM(cost / CASE{whens} ELSE 1.0 END)") }
}

/// How many times further usage goes at `t` (1 without an offer).
pub fn times_at(conn: &Connection, t: i64) -> f64 {
    stored(conn, "boost").iter().find(|(o, _)| (o.from..o.until).contains(&t)).and_then(|(o, _)| o.times).unwrap_or(1.0)
}

// ---- what to do about them --------------------------------------------------------------

/// The offers that hold now, each with what to do. `meters`: (name, % used, resets at).
pub fn hints(conn: &Connection, meters: &[(&str, f64, i64)], now: i64) -> Vec<Hint> {
    let mut out: Vec<Hint> = stored(conn, "reset")
        .into_iter()
        .filter(|(o, used)| (o.from..o.until).contains(&now) && used.is_none() && !seen_used(conn, o))
        .map(|(o, _)| reset_hint(o, meters, now))
        .collect();
    out.extend(stored(conn, "boost").into_iter().filter(|(o, _)| (o.from..o.until).contains(&now)).map(|(o, _)| boost_hint(o, now)));
    out
}

fn left(s: i64) -> String {
    match s {
        s if s >= 2 * DAY => format!("{} days", s / DAY),
        s if s >= 2 * 3600 => format!("{} hours", s / 3600),
        s => format!("{} minutes", (s / 60).max(1)),
    }
}

fn reset_hint(o: Offer, meters: &[(&str, f64, i64)], now: i64) -> Hint {
    let of = |n: &str| meters.iter().find(|m| m.0 == n);
    let (five, week) = (of("5h"), of("week"));
    let clears = if o.full { "It clears your 5-hour and weekly usage." } else { "It clears a limit you've reached." };
    let remaining = o.until - now;
    let week_high = o.full && week.is_some_and(|w| w.1 >= 80.0 && w.2 - now > DAY);
    let stopped = five.is_some_and(|f| f.1 >= 95.0);
    let (advice, urgent) = if remaining <= 12 * 3600 {
        (format!("Only {} left: use it before then, even if you haven't reached a limit. {clears}", left(remaining)), true)
    } else if week_high {
        (format!("A good moment: {}% of your weekly limit is used. {clears}", week.map_or(0.0, |w| w.1.round())), true)
    } else if let Some(f) = five.filter(|_| stopped) {
        // the 5-hour limit comes back by itself: only worth it when the wait is long
        if f.2 - now <= 3600 {
            (format!("Keep it for now: your 5-hour limit resets by itself in {}. {clears}", left(f.2 - now)), false)
        } else {
            (format!("Your 5-hour limit is nearly used up and resets by itself in {}. Use this if you can't wait. {clears}", left(f.2 - now)), false)
        }
    } else {
        (format!("Best kept until you reach a limit. {clears}"), false)
    };
    Hint { title: "Free limit reset".into(), advice, urgent, offer: o }
}

fn boost_hint(o: Offer, now: i64) -> Hint {
    let n = o.times.unwrap_or(1.0);
    let remaining = o.until - now;
    let advice = if remaining <= 2 * DAY {
        format!("Ends in {}: start big jobs before then.", left(remaining))
    } else {
        "The same work uses less of your limits: a good time for big jobs.".into()
    };
    Hint { title: format!("Up to {n}x usage"), advice, urgent: false, offer: o }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const FROM: i64 = 1_797_879_600; // 2026-12-21 19:00 UTC
    const BY: i64 = 1_798_185_540; // Dec 24, 11:59 pm in California

    fn settings(at: i64) -> Value {
        json!({ "cachedGrowthBookFeaturesAt": at * 1000, "cachedGrowthBookFeatures": {
            "some_switch": true,
            "snow": { "from": "2026-12-22T18:00:00Z", "to": "2026-12-30T17:00:00Z", "speed": 2 },
            "a_name": { "from": "2026-12-21T19:00:00Z", "to": "2027-01-04T00:00:00Z", "label": "2x", "grantId": "full-reset-2612",
                "notice": "**2x usage and a free reset**\nYou get up to 2x usage until Jan 3 at 4 pm PT, plus a limit reset to use by Dec 24 at `x`." },
            "a_letter": { "from": "2026-12-21T11:15:00-08:00", "until": "2027-01-03T16:00:00-08:00", "details": "up to 2x usage until\n4pm PT" }
        } })
    }

    fn db() -> Connection {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(crate::db::SCHEMA).unwrap();
        crate::db::migrate(&c).unwrap();
        c
    }

    #[test]
    fn an_offer_is_read_from_the_words_and_dates_of_a_notice() {
        let got = parse(&settings(FROM), FROM + DAY);
        assert_eq!(got.len(), 2, "{got:?}");
        let boost = got.iter().find(|o| o.kind == "boost").unwrap();
        assert_eq!((boost.times, boost.until), (Some(2.0), 1_799_020_800));
        let reset = got.iter().find(|o| o.kind == "reset").unwrap();
        assert_eq!((reset.until, reset.full), (BY, true));
        // notices from long ago, no time, no notices
        assert!(parse(&settings(FROM), FROM + 8 * DAY).is_empty());
        assert!(parse(&json!({ "cachedGrowthBookFeatures": {} }), FROM).is_empty());
        assert!(parse(&json!([]), FROM).is_empty());
    }

    #[test]
    fn words_that_are_not_an_offer_are_skipped() {
        assert_eq!(times("up to 1.5x usage"), Some(1.5));
        assert_eq!(times("é2x usage"), Some(2.0));
        assert_eq!((times("max usage"), times("0x usage"), times("900x usage"), times("x usage")), (None, None, None, None));
        assert_eq!(reset_by("when your limit reset comes", FROM), None);
        assert_eq!(reset_by("a limit reset to use by tomorrow", FROM), None);
        assert_eq!(reset_by("a limit reset to use by feb 31", FROM), None);
        // the next year, and daylight time
        assert_eq!(reset_by("a free reset to use by january 2", FROM), Some(1_798_963_140));
        assert_eq!(pacific_midnight(NaiveDate::from_ymd_opt(2026, 7, 1).unwrap()), Some(1_782_889_200));
    }

    #[test]
    fn a_reset_is_offered_until_it_is_used_or_over() {
        let c = db();
        keep(&c, &parse(&settings(FROM), FROM)).unwrap();
        keep(&c, &parse(&settings(FROM), FROM)).unwrap();
        let now = FROM + DAY;
        let kinds = |m: &[(&str, f64, i64)], now: i64| hints(&c, m, now).into_iter().map(|h| (h.offer.kind, h.urgent)).collect::<Vec<_>>();
        let both = |urgent: bool| vec![("reset".to_owned(), urgent), ("boost".to_owned(), false)];
        assert_eq!(kinds(&[], now), both(false));
        assert_eq!(kinds(&[("week", 85.0, now + 3 * DAY)], now), both(true));
        assert_eq!(kinds(&[("week", 85.0, now + 3600)], now), both(false), "the week resets by itself");
        assert_eq!(kinds(&[], BY - 3600), both(true));
        assert_eq!(kinds(&[], BY + 1), vec![("boost".to_owned(), false)]);
        assert!(hints(&c, &[("5h", 98.0, now + 1800)], now)[0].advice.starts_with("Keep it for now"));
        let id = format!("reset:{FROM}");
        assert!(set_used(&c, &id, Some(now)).unwrap() && kinds(&[], now).len() == 1);
        keep(&c, &parse(&settings(FROM), FROM)).unwrap();
        assert_eq!(kinds(&[], now).len(), 1, "reading the notice again doesn't bring it back");
        assert!(set_used(&c, &id, None).unwrap() && kinds(&[], now).len() == 2);
        assert!(!set_used(&c, &format!("boost:{FROM}"), Some(now)).unwrap());
        // another notice of the same offer, starting a little later
        let later = Offer { id: "reset:1".into(), kind: "reset".into(), from: FROM + 900, until: BY, times: None, full: true };
        keep(&c, &[later]).unwrap();
        assert_eq!(kinds(&[], now).len(), 2);
        // the meter says so
        c.execute("INSERT INTO limit_changes (kind, resets_at, at_ms, before_pct, pct) VALUES ('week', ?1, ?2, 60, 0)", [now + DAY, now * 1000]).unwrap();
        assert_eq!(kinds(&[], now).len(), 1);
    }

    #[test]
    fn spend_during_a_boost_counts_less() {
        let c = db();
        assert_eq!(counted_cost(&c), "SUM(cost)");
        keep(&c, &parse(&settings(FROM), FROM)).unwrap();
        for (id, ts) in [("a", FROM - 60), ("b", FROM + 60)] {
            c.execute("INSERT INTO requests (req_id, msg_id, machine, session_id, ts, cost) VALUES (?1, ?1, 'm', 's', ?2, 4)",
                      params![id, crate::calib::iso(ts)]).unwrap();
        }
        let sum: f64 = c.query_row(&format!("SELECT {} FROM requests", counted_cost(&c)), [], |r| r.get(0)).unwrap();
        assert_eq!(sum, 6.0);
        assert_eq!((times_at(&c, FROM - 1), times_at(&c, FROM)), (1.0, 2.0));
    }
}
