//! The limit guard: says before a plan window runs out, and what is using it.
//!
//! `assess` turns the meters into at most one alert, the most urgent: a 5-hour window
//! that will run out within 45 minutes at the recent pace (Soon), one on pace to run out
//! before it resets (Pace), or any window at 90%+ (Near). It names the sessions burning it
//! now (the last 30 minutes for the 5-hour window, the last day for the week) and what
//! drives each (its subagents, messages from other sessions, background tasks, scheduled
//! runs, `claude -p`), and points at a fix when one fits. Alerts carry an id per window and
//! level, so each is delivered once (`mark_sent`).

use rusqlite::Connection;
use serde::Serialize;

use crate::calib::iso;
use crate::dash::Meter;

#[derive(Serialize, serde::Deserialize, Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    /// on pace to run out before the reset
    Pace,
    /// runs out within 45 minutes (5h) or 12 hours (week) at the recent pace
    Soon,
    /// 90% or more used
    Near,
}

#[derive(Serialize, Debug, Clone, PartialEq)]
pub struct Culprit {
    pub session_id: String,
    pub label: String,
    /// share of the recent spend
    pub share: f64,
    pub usd: f64,
    /// what drives it, when one thing is most of its spend ("its subagents")
    pub mostly: Option<&'static str>,
}

#[derive(Serialize, Debug, Clone, PartialEq)]
pub struct Alert {
    /// `<window>:<resets_at>:<level>`: one delivery per window and level (`<resets_at>+<changed_at>`
    /// once the plan's limits changed inside the window: the new limits get their own warnings)
    pub id: String,
    pub window: &'static str,
    pub level: Level,
    pub pct: f64,
    pub resets_at: i64,
    pub limit_at: Option<i64>,
    pub title: String,
    pub body: String,
    pub culprits: Vec<Culprit>,
    /// a recommendation id that addresses the top culprit (`quotavore apply <id>`)
    pub fix: Option<String>,
}

fn level(m: &Meter, now: i64) -> Option<Level> {
    let p = crate::prefs::Prefs::load();
    let five = m.name == "5h";
    let soon = if five { p.num("guard.soon_5h_min") as i64 * 60 } else { p.num("guard.soon_week_hours") as i64 * 3600 };
    let pace = if five { p.num("guard.pace_5h_pct") } else { p.num("guard.pace_week_pct") };
    if m.pct >= p.num("guard.near_pct") {
        Some(Level::Near)
    } else if m.limit_at.is_some_and(|t| t - now <= soon) && m.pct >= 25.0 {
        Some(Level::Soon)
    } else if (m.limit_at.is_some() || m.projected_pct.is_some_and(|p| p >= 100.0)) && m.pct >= pace {
        Some(Level::Pace)
    } else {
        None
    }
}

fn hhmm(t: i64, now: i64) -> String {
    let local = chrono::DateTime::from_timestamp(t, 0).map(|d| d.with_timezone(&chrono::Local));
    let Some(d) = local else { return String::new() };
    if (t - now).abs() < 20 * 3600 { d.format("%H:%M").to_string() } else { d.format("%a %H:%M").to_string() }
}

/// A session's name as the notification and status line show it: from a transcript (a title,
/// a prompt) or another machine, so one plain line without control characters.
fn label(conn: &Connection, sid: &str) -> String {
    let raw = raw_label(conn, sid);
    let one = crate::transcript::printable_line(&raw);
    let one = one.split_whitespace().collect::<Vec<_>>().join(" ");
    if one.chars().count() > 60 { one.chars().take(59).collect::<String>() + "…" } else { one }
}

fn raw_label(conn: &Connection, sid: &str) -> String {
    crate::dash::session_name(conn, sid)
        .or_else(|| {
            conn.query_row("SELECT project FROM requests WHERE session_id = ?1 AND project IS NOT NULL LIMIT 1", [sid], |r| r.get::<_, String>(0))
                .ok()
                .map(|p| p.trim_end_matches(['/', '\\']).rsplit(['/', '\\']).next().unwrap_or(&p).to_owned())
        })
        .unwrap_or_else(|| sid[..sid.len().min(8)].to_owned())
}

/// Sessions with at least a fifth of the spend in [from, to), biggest first (two at most).
pub fn culprits(conn: &Connection, from: i64, to: i64) -> Vec<Culprit> {
    let total: f64 = conn
        .query_row("SELECT COALESCE(SUM(cost), 0) FROM requests WHERE ts >= ?1 AND ts < ?2", [iso(from), iso(to)], |r| r.get(0))
        .unwrap_or(0.0);
    if total <= 0.0 {
        return Vec::new();
    }
    let sql = "SELECT session_id, SUM(cost),
                      SUM(CASE WHEN sidechain = 1 THEN cost ELSE 0 END),
                      SUM(CASE WHEN sidechain = 0 AND turn_origin = 'peer' THEN cost ELSE 0 END),
                      SUM(CASE WHEN sidechain = 0 AND turn_origin = 'task_notification' THEN cost ELSE 0 END),
                      SUM(CASE WHEN turn_origin = 'scheduled' THEN cost ELSE 0 END),
                      SUM(CASE WHEN entrypoint LIKE 'sdk%' THEN cost ELSE 0 END)
               FROM requests WHERE ts >= ?1 AND ts < ?2 GROUP BY session_id ORDER BY 2 DESC LIMIT 3";
    let Ok(mut q) = conn.prepare(sql) else { return Vec::new() };
    let rows: Vec<(String, f64, [f64; 5])> = q
        .query_map([iso(from), iso(to)], |r| Ok((r.get(0)?, r.get(1)?, [r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?])))
        .map(|it| it.flatten().collect())
        .unwrap_or_default();
    const WHAT: [&str; 5] = ["its subagents", "messages from other sessions", "background tasks finishing", "a scheduled task", "headless runs (claude -p)"];
    rows.into_iter()
        .filter(|(_, usd, _)| usd / total >= 0.2)
        .take(2)
        .map(|(sid, usd, parts)| {
            let mostly = parts.iter().zip(WHAT).filter(|(p, _)| **p / usd > 0.5).map(|(_, w)| w).next();
            Culprit { label: label(conn, &sid), share: usd / total, usd, mostly, session_id: sid }
        })
        .collect()
}

/// The fix that fits what drives the top culprit, if that recommendation is open.
fn fix_for(c: &Culprit, open: &[String]) -> Option<String> {
    let id = match c.mostly? {
        "its subagents" => "subagent-model",
        "messages from other sessions" => "unprompted:peer",
        "background tasks finishing" => "unprompted:task_notification",
        _ => return None,
    };
    open.iter().any(|o| o == id).then(|| id.to_owned())
}

/// The most urgent alert across the meters, if any. `open` lists the ids of
/// recommendations not yet applied.
pub fn assess(conn: &Connection, meters: &[Meter], open: &[String], now: i64) -> Option<Alert> {
    // most urgent level first; at the same level the week (it takes days to come back)
    let (lvl, m) = meters
        .iter()
        .filter_map(|m| level(m, now).map(|l| (l, m)))
        .max_by_key(|(l, m)| (*l, m.name == "week"))?;
    let five = m.name == "5h";
    let (wname, lookback, recent) = if five { ("5-hour", 1800, "the last 30 minutes") } else { ("weekly", 86400, "the last day") };
    let culprits = culprits(conn, now - lookback, now + 60);
    let title = match (lvl, m.limit_at) {
        (Level::Near, _) => format!("{}% of your {wname} limit used", m.pct.round()),
        (_, Some(t)) => format!("Your {wname} limit runs out ~{} at this pace", hhmm(t, now)),
        (_, None) => format!("On pace for {}% of your {wname} limit", m.projected_pct.unwrap_or(100.0).round()),
    };
    let mut body = format!("{}% used; it resets {}.", m.pct.round(), hhmm(m.resets_at, now));
    match culprits.first() {
        Some(c) => {
            body += &format!(" {} is {}% of {recent}", c.label, (c.share * 100.0).round());
            if let Some(w) = c.mostly {
                body += &format!(", mostly {w}");
            }
            body.push('.');
        }
        None => body += &format!(" Nothing tracked here ran in {recent}: it's likely claude.ai chat or another machine."),
    }
    let fix = culprits.first().and_then(|c| fix_for(c, open));
    let window = match m.changed_at {
        Some(t) => format!("{}+{t}", m.resets_at),
        None => m.resets_at.to_string(),
    };
    Some(Alert {
        id: format!("{}:{window}:{:?}", m.name, lvl),
        window: m.name,
        level: lvl,
        pct: m.pct,
        resets_at: m.resets_at,
        limit_at: m.limit_at,
        title,
        body,
        culprits,
        fix,
    })
}

/// Limit warnings on? (config `limit_alerts`, on unless turned off)
pub fn alerts_on() -> bool {
    crate::prefs::bool("limit_alerts")
}

fn alert_path() -> std::path::PathBuf {
    crate::paths::quotavore_home().join("alert.json")
}

/// The agent's minute: work out the most urgent alert, leave it where the status line and
/// the app can read it cheaply (`current`), and notify once per window and level.
pub fn tick(conn: &Connection, now: i64) -> Option<Alert> {
    let rate = crate::calib::rate(conn, now);
    let meters = if alerts_on() { crate::dash::meters(conn, rate.as_ref(), now) } else { Vec::new() };
    let alert = if alerts_on() { assess(conn, &meters, &crate::dash::open_fix_ids(), now) } else { None };
    // the 5h point's price rides along, so the status line can speak in plan % for free
    let five = rate.map(|r| r.five * crate::offers::times_at(conn, now));
    let _ = std::fs::write(alert_path(), serde_json::to_vec(&serde_json::json!({ "at": now, "alert": alert, "five_usd_per_pct": five })).unwrap_or_default());
    if let Some(a) = &alert {
        if mark_sent(&a.id) {
            notify(&a.title, &a.body);
        }
    }
    if alerts_on() {
        crate::summary::notify_new_week(conn, now);
        if crate::prefs::bool("guard.offers") {
            let readings: Vec<(&str, f64, i64)> = meters.iter().map(|m| (m.name, m.pct, m.resets_at)).collect();
            let hints = crate::offers::hints(conn, &readings, now);
            if let Some(n) = crate::offers::due(conn, &hints, now, &chrono::Local).filter(|n| crate::offers::mark_told(conn, n)) {
                notify(&n.title, &n.body);
            }
        }
    }
    alert
}

/// The alert the agent last worked out, if it is fresh (≤ 3 minutes old) and its window
/// hasn't reset since. Cheap: one small file, for the status line.
pub fn current(now: i64) -> Option<Alert> {
    let v: serde_json::Value = serde_json::from_slice(&std::fs::read(alert_path()).ok()?).ok()?;
    let at = v.get("at")?.as_i64()?;
    let a: AlertIn = serde_json::from_value(v.get("alert")?.clone()).ok()?;
    (now - at <= 180 && a.resets_at > now).then(|| a.into())
}

/// $ per 5h-meter point, as the agent last learned it (≤ 1 hour old). One small file read.
pub fn point_price() -> Option<f64> {
    let v: serde_json::Value = serde_json::from_slice(&std::fs::read(alert_path()).ok()?).ok()?;
    let at = v.get("at")?.as_i64()?;
    (chrono::Utc::now().timestamp() - at <= 3600).then(|| v.get("five_usd_per_pct")?.as_f64()).flatten().filter(|p| *p > 0.0)
}

/// `Alert` read back from the file (its `&'static str` fields can't be borrowed from it).
#[derive(serde::Deserialize)]
struct AlertIn {
    id: String,
    window: String,
    level: Level,
    pct: f64,
    resets_at: i64,
    limit_at: Option<i64>,
    title: String,
    body: String,
    fix: Option<String>,
}

impl From<AlertIn> for Alert {
    fn from(a: AlertIn) -> Self {
        Alert {
            id: a.id,
            window: if a.window == "week" { "week" } else { "5h" },
            level: a.level,
            pct: a.pct,
            resets_at: a.resets_at,
            limit_at: a.limit_at,
            title: a.title,
            body: a.body,
            culprits: Vec::new(),
            fix: a.fix,
        }
    }
}

/// A system notification, sent from a background thread (the agent's minute doesn't wait
/// for it). macOS: through the Quotavore app when it's installed, so it shows as Quotavore and
/// a click opens the app; otherwise osascript, which macOS shows as Script Editor. Linux:
/// notify-send when present. Elsewhere nothing (the app's banner and the status line still
/// show alerts). The handle says which way it went, for `quotavore alerts test`.
pub fn notify(title: &str, body: &str) -> std::thread::JoinHandle<Sent> {
    // session names in it come from transcripts or other machines: no control characters
    let (title, body) = (crate::transcript::printable_line(title), crate::transcript::printable_line(body));
    std::thread::spawn(move || send(&title, &body))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sent {
    App,
    /// the person turned Quotavore's notifications off in System Settings: not sent another way
    Off,
    Osascript,
    NotifySend,
    Nothing,
}

/// `quotavore-app --notify` exits with this when its notifications are turned off.
pub const NOTIFY_OFF: i32 = 3;

#[cfg(target_os = "macos")]
fn send(title: &str, body: &str) -> Sent {
    if let Some(app) = crate::paths::app_executable() {
        let done = std::process::Command::new(app).arg("--notify").arg(title).arg(body)
            .stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null())
            .spawn().ok().and_then(|c| wait_for(c, std::time::Duration::from_secs(45))).and_then(|s| s.code());
        match done {
            Some(0) => return Sent::App,
            Some(NOTIFY_OFF) => return Sent::Off,
            _ => {}
        }
    }
    let q = |s: &str| format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""));
    let script = format!("display notification {} with title \"Quotavore\" subtitle {}", q(body), q(title));
    match std::process::Command::new("osascript").arg("-e").arg(script).status() {
        Ok(s) if s.success() => Sent::Osascript,
        _ => Sent::Nothing,
    }
}

#[cfg(target_os = "macos")]
fn wait_for(mut child: std::process::Child, limit: std::time::Duration) -> Option<std::process::ExitStatus> {
    let start = std::time::Instant::now();
    loop {
        if let Ok(Some(s)) = child.try_wait() {
            return Some(s);
        }
        if start.elapsed() > limit {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

#[cfg(target_os = "linux")]
fn send(title: &str, body: &str) -> Sent {
    match std::process::Command::new("notify-send").arg("--app-name=Quotavore").arg(title).arg(body).status() {
        Ok(s) if s.success() => Sent::NotifySend,
        _ => Sent::Nothing,
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn send(_title: &str, _body: &str) -> Sent {
    Sent::Nothing
}

fn sent_ids() -> Vec<String> {
    std::fs::read(crate::paths::quotavore_home().join("guard.json")).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

/// Was `id` delivered already?
pub fn was_sent(id: &str) -> bool {
    sent_ids().iter().any(|s| s == id)
}

/// Records that `id` was delivered; false if it already had been (so: deliver only on true).
pub fn mark_sent(id: &str) -> bool {
    let path = crate::paths::quotavore_home().join("guard.json");
    let mut sent = sent_ids();
    if sent.iter().any(|s| s == id) {
        return false;
    }
    sent.push(id.to_owned());
    let keep = sent.len().saturating_sub(40);
    let _ = std::fs::write(&path, serde_json::to_vec(&sent[keep..]).unwrap_or_default());
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meter(name: &'static str, pct: f64, limit_at: Option<i64>, projected: Option<f64>) -> Meter {
        Meter {
            name, pct, resets_at: 10_000, starts_at: 0, usd_per_pct: Some(2.0), calibrated: true, tracked_usd: 0.0, changed_at: None,
            untracked_pct: None, projected_pct: projected, limit_at,
        }
    }

    fn db() -> Connection {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(crate::db::SCHEMA).unwrap();
        crate::db::migrate(&c).unwrap();
        c
    }

    fn req(c: &Connection, id: &str, sid: &str, t: i64, cost: f64, sidechain: i64) {
        c.execute("INSERT INTO requests (req_id, msg_id, machine, session_id, ts, cost, sidechain, turn_origin, project)
                   VALUES (?1, ?1, 'm', ?2, ?3, ?4, ?5, 'human', '/w/' || ?2)",
                  rusqlite::params![id, sid, iso(t), cost, sidechain]).unwrap();
    }

    #[test]
    fn levels_pick_the_most_urgent_window() {
        let now = 5_000;
        assert_eq!(level(&meter("5h", 30.0, Some(now + 1200), None), now), Some(Level::Soon));
        assert_eq!(level(&meter("5h", 45.0, Some(now + 4000), None), now), Some(Level::Pace));
        assert_eq!(level(&meter("5h", 20.0, Some(now + 4000), None), now), None, "too early to call");
        assert_eq!(level(&meter("5h", 92.0, None, None), now), Some(Level::Near));
        assert_eq!(level(&meter("week", 65.0, None, Some(118.0)), now), Some(Level::Pace));
        let c = db();
        let a = assess(&c, &[meter("5h", 45.0, Some(now + 4000), None), meter("week", 91.0, None, None)], &[], now).unwrap();
        assert_eq!((a.window, a.level), ("week", Level::Near));
        assert!(assess(&c, &[meter("5h", 10.0, None, Some(40.0))], &[], now).is_none());
    }

    /// The plan's limits changed inside the week: warnings about the new limits aren't taken for
    /// ones already sent about the old.
    #[test]
    fn a_limit_change_gets_its_own_warnings() {
        let c = db();
        let now = 5_000;
        let before = assess(&c, &[meter("week", 94.0, None, None)], &[], now).unwrap();
        let after = assess(&c, &[Meter { changed_at: Some(4_000), ..meter("week", 94.0, None, None) }], &[], now).unwrap();
        assert_eq!((before.id.as_str(), after.id.as_str()), ("week:10000:Near", "week:10000+4000:Near"));
    }

    #[test]
    fn names_the_session_burning_it_and_its_fix() {
        let c = db();
        let now = 1_000_000;
        for i in 0..8 {
            req(&c, &format!("a{i}"), "glot", now - 600 - i, 6.0, 1); // a subagent-heavy session
        }
        req(&c, "a-main", "glot", now - 500, 4.0, 0);
        req(&c, "b", "other", now - 400, 8.0, 0);
        req(&c, "old", "other", now - 7200, 100.0, 0); // outside the last 30 minutes
        let open = vec!["subagent-model".to_owned()];
        let a = assess(&c, &[meter("5h", 62.0, Some(now + 1500), None)], &open, now).unwrap();
        assert_eq!(a.level, Level::Soon);
        assert_eq!(a.culprits[0].label, "glot");
        assert_eq!(a.culprits[0].mostly, Some("its subagents"));
        assert_eq!(a.fix.as_deref(), Some("subagent-model"));
        assert!(a.body.contains("glot is 87% of the last 30 minutes, mostly its subagents"), "{}", a.body);
        assert!(a.title.starts_with("Your 5-hour limit runs out ~"), "{}", a.title);
        // nothing tracked burning: say where it likely comes from
        let quiet = assess(&db(), &[meter("5h", 95.0, None, None)], &[], now).unwrap();
        assert!(quiet.body.contains("claude.ai chat or another machine"), "{}", quiet.body);
    }

    #[test]
    fn session_names_in_a_warning_are_one_plain_line() {
        let c = db();
        let now = 1_000_000;
        req(&c, "a", "s1", now - 500, 8.0, 0);
        c.execute("INSERT INTO session_meta VALUES ('s1', 'title', ?1, 'other')", ["fix it\u{1b}]0;owned\u{7}\nnow\u{9b}31m"]).unwrap();
        let a = assess(&c, &[meter("5h", 95.0, None, None)], &[], now).unwrap();
        assert_eq!(a.culprits[0].label, "fix it]0;owned now31m");
        assert!(!a.body.chars().any(char::is_control), "{:?}", a.body);
    }
}
