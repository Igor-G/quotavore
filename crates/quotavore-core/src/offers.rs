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
use chrono::{DateTime, Datelike, NaiveDate, TimeZone, Timelike, Utc, Weekday};
use rusqlite::{params, Connection};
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
        let fresh = !stored(conn, &o.kind).iter().any(|(k, _)| k.id == id);
        // only a change is written: the end can move ("we may end it early")
        conn.execute(
            "INSERT INTO offers (id, kind, from_s, until_s, times, full) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(id) DO UPDATE SET until_s = excluded.until_s, times = excluded.times, full = excluded.full
             WHERE until_s != excluded.until_s OR times IS NOT excluded.times OR full != excluded.full",
            params![id, o.kind, o.from, o.until, o.times, o.full],
        )?;
        // told of only now, and used already
        if fresh && o.kind == "reset" {
            conn.execute(
                "UPDATE offers SET used_at = (SELECT MIN(at_ms) / 1000 FROM limit_changes WHERE kind = ?2 AND at_ms >= ?3 AND at_ms <= ?4 AND pct <= ?5)
                 WHERE id = ?1",
                params![id, if o.full { "week" } else { "5h" }, o.from * 1000, (o.until + 3600) * 1000, USED_PCT],
            )?;
        }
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

/// A window that falls to this or less was reset.
const USED_PCT: f64 = 3.0;

/// The meter of `kind` ("5h" or "week") fell to `pct` inside its window at `at`: a reset that could
/// be used then was. Noted for good, as the meter climbs again; the user can still take it back.
pub fn fell(conn: &Connection, kind: &str, at: i64, pct: f64) -> Result<()> {
    if pct <= USED_PCT {
        conn.execute(
            "UPDATE offers SET used_at = ?1 WHERE kind = 'reset' AND full = ?2 AND used_at IS NULL AND from_s <= ?1 AND until_s + 3600 >= ?1",
            params![at, kind == "week"],
        )?;
    }
    Ok(())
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
        .filter(|(o, used)| (o.from..o.until).contains(&now) && used.is_none())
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
    let (advice, urgent) = if remaining <= DAY {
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

// ---- telling the user -------------------------------------------------------------------

/// Nothing is sent from 22:00 to 8:00, unless the offer would be over by the morning.
const QUIET: (u32, u32) = (22, 8);

#[derive(Debug, Clone, PartialEq)]
pub struct Notice {
    pub title: String,
    pub body: String,
    /// what this tells, to remember once it is sent (`told`)
    ids: Vec<String>,
}

/// The notification worth sending now, if any; the most pressing one first. Once each: when an
/// offer appears, when a reset is worth using, in a reset's last day and as a last call, and
/// before extra usage ends. A later one makes the earlier ones it overtook pointless.
pub fn due<Tz: TimeZone>(conn: &Connection, hints: &[Hint], now: i64, tz: &Tz) -> Option<Notice>
where
    Tz::Offset: std::fmt::Display,
{
    let known = told(conn);
    let mut out: Vec<(usize, Notice)> = Vec::new();
    for h in hints {
        let o = &h.offer;
        let stages = stages(h, now, tz);
        // the end is part of it: an offer that runs longer is told of again before its new end
        let ids: Vec<String> = stages.iter().map(|s| if *s == "new" { format!("{}:new", o.id) } else { format!("{}:{s}:{}", o.id, o.until / DAY) }).collect();
        let (Some(stage), Some(id)) = (stages.last(), ids.last()) else { continue };
        if known.contains(id) || waits(o.until, now, tz) {
            continue;
        }
        let end = tz.timestamp_opt(o.until, 0).single()?.format("%a %-d %b, %H:%M");
        let title = match *stage {
            "new" => format!("New offer: {}", lower_first(&h.title)),
            "moment" => "Use your free limit reset?".to_owned(),
            "last" => format!("Last call: {}", lower_first(&h.title)),
            _ => format!("Ends soon: {}", lower_first(&h.title)),
        };
        let place = if o.kind == "reset" { " Use it in Claude under Settings › Usage." } else { "" };
        let rank = ["last", "day", "moment", "ending", "new"].iter().position(|s| s == stage).unwrap_or(9);
        out.push((rank, Notice { title, body: format!("Until {end}. {}{place}", h.advice), ids }));
    }
    out.sort_by_key(|(rank, _)| *rank);
    out.into_iter().next().map(|(_, n)| n)
}

/// Remember that it was sent. False if it was before (so: send only on true).
pub fn mark_told(conn: &Connection, n: &Notice) -> bool {
    let mut fresh = false;
    for id in &n.ids {
        fresh |= conn.execute("INSERT OR IGNORE INTO offers_told (id) VALUES (?1)", [id]).unwrap_or(0) > 0;
    }
    fresh
}

fn told(conn: &Connection) -> std::collections::HashSet<String> {
    conn.prepare_cached("SELECT id FROM offers_told")
        .and_then(|mut q| q.query_map([], |r| r.get(0))?.collect())
        .unwrap_or_default()
}

/// What could be said about an offer by now, the latest last.
fn stages<Tz: TimeZone>(h: &Hint, now: i64, tz: &Tz) -> Vec<&'static str> {
    let o = &h.offer;
    let remaining = o.until - now;
    let mut s = vec!["new"];
    if o.kind == "reset" {
        if h.urgent && remaining > DAY {
            s.push("moment");
        }
        if remaining <= DAY {
            s.push("day");
        }
        if now >= last_call(o.until, tz) {
            s.push("last");
        }
    } else if remaining <= (2 * DAY).min((o.until - o.from) / 4) {
        s.push("ending");
    }
    s
}

/// 3 hours before the end, or at 20:00 the evening before when that falls in the night.
fn last_call<Tz: TimeZone>(until: i64, tz: &Tz) -> i64 {
    let at = until - 3 * 3600;
    let Some(t) = tz.timestamp_opt(at, 0).single() else { return at };
    let day = match t.hour() {
        h if h < QUIET.1 => t.date_naive().pred_opt(),
        h if h >= QUIET.0 => Some(t.date_naive()),
        _ => return at,
    };
    day.and_then(|d| tz.from_local_datetime(&d.and_hms_opt(20, 0, 0)?).earliest()).map_or(at, |t| t.timestamp())
}

/// It's night, and the morning is early enough.
fn waits<Tz: TimeZone>(until: i64, now: i64, tz: &Tz) -> bool {
    let Some(t) = tz.timestamp_opt(now, 0).single() else { return false };
    let day = match t.hour() {
        h if h < QUIET.1 => Some(t.date_naive()),
        h if h >= QUIET.0 => t.date_naive().succ_opt(),
        _ => return false,
    };
    day.and_then(|d| tz.from_local_datetime(&d.and_hms_opt(QUIET.1, 0, 0)?).earliest())
        .is_some_and(|morning| until > morning.timestamp() + 3600)
}

fn lower_first(s: &str) -> String {
    let mut c = s.chars();
    c.next().map(|f| f.to_lowercase().chain(c).collect()).unwrap_or_default()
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
    }

    /// The meter shows it was used, and climbing again doesn't bring it back.
    #[test]
    fn a_reset_seen_on_the_meter_stays_used() {
        let left = |c: &Connection, now: i64| hints(c, &[], now).iter().any(|h| h.offer.kind == "reset");
        let read = |c: &Connection, t: i64, pct: f64, reset: i64, cost: f64| {
            c.execute("INSERT INTO meter (ts_ms, machine, session_id, week_pct, week_reset, session_cost) VALUES (?1, 'laptop', 's', ?2, ?3, ?4)",
                      params![t * 1000, pct, reset, cost]).unwrap();
            crate::limits::refresh(c).unwrap();
        };
        let t = FROM + DAY;
        let week = t + 3 * DAY;
        // the same week starting again, or a new one opening before the old one was over
        for after in [week, t + 1200 + 7 * DAY] {
            let c = db();
            keep(&c, &parse(&settings(FROM), FROM)).unwrap();
            read(&c, t, 60.0, week, 1.0);
            read(&c, t + 600, 61.0, week, 2.0);
            assert!(left(&c, t + 600));
            read(&c, t + 1200, 1.0, after, 3.0);
            assert!(!left(&c, t + 1200), "resets at {after}");
            read(&c, t + 9000, 12.0, after, 9.0);
            keep(&c, &parse(&settings(FROM), FROM)).unwrap();
            assert!(!left(&c, t + 9000), "it climbed again: still used");
            // the user knows better
            assert!(mark_current(&c, false, t + 9000).unwrap());
            read(&c, t + 9600, 13.0, after, 10.0);
            assert!(left(&c, t + 9600));
        }
        // used before the notice was read
        let c = db();
        read(&c, t, 60.0, week, 1.0);
        read(&c, t + 600, 61.0, week, 2.0);
        read(&c, t + 1200, 0.0, week, 3.0);
        keep(&c, &parse(&settings(FROM), FROM)).unwrap();
        assert!(!left(&c, t + 1200));
        // a week that ended by itself is no reset
        let c = db();
        keep(&c, &parse(&settings(FROM), FROM)).unwrap();
        read(&c, t, 60.0, t + 600, 1.0);
        read(&c, t + 1200, 1.0, t + 600 + 7 * DAY, 2.0);
        assert!(left(&c, t + 1200));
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

    /// Every minute from `from` to `to`: when each notification is sent (local time) and its title.
    fn sent(c: &Connection, meters: &[(&str, f64, i64)], from: i64, to: i64, tz: &chrono::FixedOffset) -> Vec<String> {
        (from..to).step_by(60).filter_map(|t| {
            let n = due(c, &hints(c, meters, t), t, tz)?;
            assert!(mark_told(c, &n) && !mark_told(c, &n));
            Some(format!("{} {}", tz.timestamp_opt(t, 0).unwrap().format("%d %H:%M"), n.title))
        }).collect()
    }

    #[test]
    fn offers_are_told_once_and_again_before_they_end() {
        let tz = chrono::FixedOffset::east_opt(3600).unwrap();
        let c = db();
        keep(&c, &parse(&settings(FROM), FROM)).unwrap();
        // the reset ends on the 25th at 8:59, the 2x on the 4th at 1:00: nothing in the night
        assert_eq!(sent(&c, &[], FROM, FROM + 20 * DAY, &tz), [
            "21 20:00 New offer: free limit reset", "21 20:01 New offer: up to 2x usage",
            "24 08:59 Ends soon: free limit reset", "24 20:00 Last call: free limit reset",
            "02 08:00 Ends soon: up to 2x usage",
        ]);

        // found late: only what matters now; a full week makes the reset worth using
        let c = db();
        keep(&c, &parse(&settings(FROM), FROM)).unwrap();
        let week = [("week", 85.0, FROM + 6 * DAY)];
        assert_eq!(sent(&c, &week, FROM + DAY, FROM + DAY + 7200, &tz), ["22 20:00 Use your free limit reset?", "22 20:01 New offer: up to 2x usage"]);

        // the computer was asleep all evening: said at night, since it's over by the morning
        let c = db();
        keep(&c, &parse(&settings(FROM), FROM)).unwrap();
        let night = BY - 6 * 3600;
        let n = due(&c, &hints(&c, &[], night), night, &tz).unwrap();
        assert_eq!(n.title, "Last call: free limit reset");
        assert!(n.body.starts_with("Until Fri 25 Dec, 08:59. Only 6 hours left"), "{}", n.body);
        assert!(mark_told(&c, &n) && due(&c, &hints(&c, &[], night), night, &tz).is_none(), "the 2x waits for the morning");

        // used: nothing more about it
        let c = db();
        keep(&c, &parse(&settings(FROM), FROM)).unwrap();
        mark_current(&c, true, FROM).unwrap();
        assert_eq!(sent(&c, &[], FROM, BY, &tz), ["21 20:00 New offer: up to 2x usage"]);
    }
}
