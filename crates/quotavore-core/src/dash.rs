//! One JSON snapshot of "what's happening now" for the menu bar app (and
//! `quotavore dash --json`): the plan meter with pace, live sessions, who used
//! the current windows, machines. Cheap (a few indexed queries); the slower
//! recommendations live in [`recs`].

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension};
use serde::Serialize;
use std::collections::{BTreeMap, HashMap};

use crate::actions::{self, Outcome};
use crate::advise::{Finding, Tier};
use crate::calib::{self, iso};
use crate::keep::Keep;

#[derive(Serialize, Debug)]
pub struct Meter {
    pub name: &'static str,
    pub pct: f64,
    pub resets_at: i64,
    pub starts_at: i64,
    /// lower bound on what 1% is worth at list price (None until ≥1%)
    pub usd_per_pct: Option<f64>,
    /// usd_per_pct learned from past windows (else this window's lower bound)
    pub calibrated: bool,
    pub tracked_usd: f64,
    /// meter points Claude Code here doesn't explain: claude.ai chat, desktop/mobile
    /// apps, unpaired machines (None until the price of a point is learned)
    pub untracked_pct: Option<f64>,
    /// where the meter lands at reset if the recent burn rate holds
    pub projected_pct: Option<f64>,
    /// when it would reach 100% at that rate (only if before the reset)
    pub limit_at: Option<i64>,
    /// when the plan's limits changed inside this window (an upgrade, a reset by Anthropic): it
    /// counts from then (`starts_at` is the same time)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub changed_at: Option<i64>,
}

#[derive(Serialize, Debug, Default, Clone)]
pub struct Origins {
    pub you: f64,
    pub subagents: f64,
    pub other_sessions: f64,
    pub background_tasks: f64,
    pub scheduled: f64,
    pub headless: f64,
}

impl Origins {
    fn add(&mut self, origin: &str, sidechain: bool, usd: f64) {
        let slot = if sidechain {
            &mut self.subagents
        } else {
            match origin {
                "peer" => &mut self.other_sessions,
                "task_notification" => &mut self.background_tasks,
                "scheduled" => &mut self.scheduled,
                "sdk" => &mut self.headless,
                "subagent" => &mut self.subagents,
                _ => &mut self.you,
            }
        };
        *slot += usd;
    }
}

#[derive(Serialize, Debug, Clone)]
pub struct SessionUse {
    pub session_id: String,
    pub label: String,
    pub info: Info,
    pub project: Option<String>,
    pub machine: String,
    pub usd: f64,
    /// upper bound on meter points this session used in the window
    pub pts: Option<f64>,
    pub share: f64,
    pub origins: Origins,
    pub last_ts: String,
    pub live: Option<String>,
    pub model: Option<String>,
}

#[derive(Serialize, Debug)]
pub struct Live {
    pub session_id: String,
    pub label: String,
    pub info: Info,
    /// the same tips its status line shows, best first
    pub tips: Vec<crate::tips::Tip>,
    pub project: Option<String>,
    pub machine: String,
    /// busy / idle / shell, from Claude Code's session registry; "active" when we only see traffic
    pub status: String,
    pub entrypoint: Option<String>,
    pub last_activity_s: Option<i64>,
    pub usd_5h: f64,
    pub pts_5h: Option<f64>,
    /// list-price $/hour over the last 15 minutes
    pub burn_usd_h: f64,
    pub model: Option<String>,
    /// a trimmed copy that can be made now (idle, cache expired, on this machine)
    pub fork: Option<crate::trim::ForkOffer>,
}

#[derive(Serialize, Debug)]
pub struct Machine {
    pub name: String,
    pub os: Option<String>,
    pub last_seen: Option<i64>,
    pub this: bool,
    /// its Quotavore
    pub version: Option<String>,
    /// its Claude Code plugin, and when that last said so (None: not seen, or from before 0.8)
    pub plugin: Option<String>,
    pub plugin_at: Option<i64>,
    /// a newer plugin Claude Code has installed there, which sessions run from their next start
    /// (None: nothing newer than `plugin`, or not known)
    pub plugin_next: Option<String>,
    /// the Claude Code version of its latest request
    pub claude_code: Option<String>,
    /// what's out of date there, one line each (`update::behind`)
    pub behind: Vec<String>,
    /// disk use when last measured: {claude, cleanable, quotavore, at} in bytes (`storage::summary`)
    pub storage: Option<serde_json::Value>,
    /// an update asked for here that it hasn't installed yet: {to, at, why?} (`connect::ask_update`)
    pub update: Option<serde_json::Value>,
    /// it installs an update asked for here (from `update::ASKS_FROM`; not on Windows yet)
    pub asks: bool,
}

/// Quotavore's version here, the newest release known, and whether machines update by themselves.
#[derive(Serialize, Debug)]
pub struct Updates {
    pub current: String,
    pub latest: Option<String>,
    pub auto: bool,
    pub check: bool,
    /// when this machine last asked GitHub (None on a paired machine: its main one tells it)
    pub checked_at: Option<i64>,
    /// this machine asks GitHub itself (it doesn't send to a main machine)
    pub asks: bool,
    /// the last update that didn't install: {version, error}
    pub failed: Option<serde_json::Value>,
}

#[derive(Serialize, Debug)]
pub struct Snapshot {
    pub now: i64,
    pub meter: Vec<Meter>,
    pub meter_age_s: Option<i64>,
    pub live: Vec<Live>,
    pub top: BTreeMap<&'static str, Vec<SessionUse>>,
    /// the limit guard's most urgent warning, if any
    pub alert: Option<crate::guard::Alert>,
    /// Anthropic's temporary offers that hold now, each with what to do about it
    pub offers: Vec<crate::offers::Hint>,
    /// what a point costs, per kind of work (None until 3 windows reached 5%)
    pub calibration: Option<Calibration>,
    /// windows that already reset, newest first (open one with `window_usage`)
    pub history: BTreeMap<&'static str, Vec<Period>>,
    /// the plan has no 5-hour limit (Ultra): the latest response a session showed had only the
    /// weekly one, so a missing 5-hour meter isn't waiting for a reading
    pub no_five: bool,
    pub today_usd: f64,
    pub week_usd: f64,
    pub machines: Vec<Machine>,
    pub updates: Updates,
    pub auto_apply: bool,
    pub hub_port: Option<u64>,
}

/// The folder that names the work: `.../weekly-report/data/runs/2026-11-28`
/// -> `weekly-report` (dates, numbers, ids and run/data/tmp folders say nothing).
fn short_project(p: &str) -> String {
    let generic = |seg: &str| {
        let s = seg.to_ascii_lowercase();
        s.is_empty()
            || s.chars().all(|c| c.is_ascii_digit() || "-_.:T".contains(c))
            || (s.len() >= 8 && s.chars().all(|c| c.is_ascii_hexdigit() || c == '-'))
            || matches!(s.as_str(), "data" | "runs" | "run" | "tmp" | "temp" | "out" | "output" | "outputs" | "work" | "workspace" | "scratch" | "scratchpad" | "src" | "build" | "dist")
    };
    let segs: Vec<&str> = p.trim_end_matches(['/', '\\']).split(['/', '\\']).collect();
    segs.iter().rev().take(5).find(|s| !generic(s)).or(segs.last()).map_or_else(|| p.to_owned(), |s| (*s).to_owned())
}

#[cfg(test)]
mod tests {
    use super::short_project;

    /// The meter `m` says for a week that resets in 3 days, with these readings (hours ago, %)
    /// and requests (hours ago, $).
    fn week(readings: &[(i64, f64)], spent: &[(i64, f64)], change: Option<(i64, f64)>) -> super::Meter {
        let c = rusqlite::Connection::open_in_memory().unwrap();
        c.execute_batch(crate::db::SCHEMA).unwrap();
        crate::db::migrate(&c).unwrap();
        let now = 1_797_500_000;
        let reset = now + 3 * 86_400;
        for (h, pct) in readings {
            c.execute("INSERT INTO meter (ts_ms, machine, session_id, week_pct, week_reset) VALUES (?1, 'elsewhere', 's', ?2, ?3)",
                      rusqlite::params![(now - h * 3600) * 1000, pct, reset]).unwrap();
        }
        for (i, (h, usd)) in spent.iter().enumerate() {
            c.execute("INSERT INTO requests (req_id, msg_id, session_id, ts, cost) VALUES (?1, ?1, 's', ?2, ?3)",
                      rusqlite::params![i.to_string(), crate::calib::iso(now - h * 3600), usd]).unwrap();
        }
        if let Some((h, pct)) = change {
            c.execute("INSERT INTO limit_changes (kind, resets_at, at_ms, before_pct, pct) VALUES ('week', ?1, ?2, 90, ?3)",
                      rusqlite::params![reset, (now - h * 3600) * 1000, pct]).unwrap();
        }
        let w = crate::calib::windows(&c, now).into_iter().find(|w| w.name == "week").unwrap();
        super::meter(&c, &w, None, now)
    }

    #[test]
    fn a_little_work_after_a_week_of_chat_is_no_rush() {
        // 70% of the week went on claude.ai; the meter hasn't moved since yesterday but for a point
        let m = week(&[(30, 69.0), (1, 70.0)], &[(1, 0.05)], None);
        assert_eq!(m.limit_at, None);
        assert!(m.projected_pct.is_some_and(|p| p < 100.0), "{:?}", m.projected_pct);
        // nothing read before today: the week's own average is all there is to go by
        let m = week(&[(1, 70.0)], &[(1, 0.05)], None);
        assert!(m.limit_at.is_none_or(|t| t > 1_797_500_000 + 40 * 3600), "{:?}", m.limit_at);
        // a real rush is still said
        let m = week(&[(30, 40.0), (12, 60.0), (1, 80.0)], &[(80, 40.0), (12, 20.0), (1, 20.0)], None);
        assert!(m.limit_at.is_some_and(|t| t < 1_797_500_000 + 20 * 3600), "{:?}", m.limit_at);
    }

    #[test]
    fn what_a_window_read_when_the_limits_changed_is_not_its_pace() {
        // the plan changed 6 hours ago and the week started again at 30%
        let m = week(&[(30, 90.0), (6, 30.0), (1, 31.0)], &[(30, 50.0), (1, 0.5)], Some((6, 31.0)));
        assert_eq!((m.pct, m.limit_at), (31.0, None));
    }

    #[test]
    fn labels_skip_generic_folders() {
        assert_eq!(short_project("/Users/x/.claude/skills/weekly-report/data/runs/2026-11-28"), "weekly-report");
        assert_eq!(short_project("/Users/x/IdeaProjects/where-my-tokens-at/"), "where-my-tokens-at");
        assert_eq!(short_project("/tmp/8cc9c5f8-3b80-440a"), "8cc9c5f8-3b80-440a"); // nothing better: keep the last
        assert_eq!(short_project("C:\\work\\bot\\runs\\42"), "bot");
    }
}

fn spend_between(conn: &Connection, from: i64, to: i64) -> f64 {
    conn.query_row("SELECT COALESCE(SUM(cost),0) FROM requests WHERE ts >= ?1 AND ts < ?2", [iso(from), iso(to)], |r| r.get(0))
        .unwrap_or(0.0)
}

/// What tells sessions apart and what one is doing.
#[derive(Serialize, Debug, Default, Clone)]
pub struct Info {
    /// terminal | ide | desktop | cloud | headless | scheduled | background
    pub kind: &'static str,
    /// set with /rename
    pub title: Option<String>,
    /// Claude Code's own summary of the session
    pub ai_title: Option<String>,
    /// latest prompt (as Claude Code stores it, shortened)
    pub prompt: Option<String>,
    /// when the latest prompt is a short nudge ("go", "continue"), the last real ask before it
    pub context: Option<String>,
    pub branch: Option<String>,
    pub started: Option<String>,
    /// prompts typed into it
    pub prompts: i64,
    /// latest tool calls of the main thread, newest first ("Edit app.js", "Bash cargo test")
    pub recent: Vec<String>,
    /// subagents that made requests in the last 5 minutes
    pub subagents: i64,
}

fn base(p: &str) -> &str {
    p.trim_end_matches(['/', '\\']).rsplit(['/', '\\']).next().unwrap_or(p)
}

thread_local! {
    static INFO: std::cell::RefCell<(i64, HashMap<String, Info>)> = Default::default();
}

/// Cached for the length of one snapshot (a session shows up in several lists).
fn info(conn: &Connection, sid: &str, now: i64, reg_kind: Option<&str>) -> Info {
    INFO.with(|c| {
        let mut c = c.borrow_mut();
        if c.0 != now {
            *c = (now, HashMap::new());
        }
        c.1.entry(sid.to_owned()).or_insert_with(|| info_uncached(conn, sid, now, reg_kind)).clone()
    })
}

/// What kind of session: where it runs and what drives it.
fn kind_of(entrypoint: Option<&str>, first_origin: Option<&str>, reg_kind: Option<&str>) -> &'static str {
    let ep = entrypoint.unwrap_or("").to_ascii_lowercase();
    if first_origin == Some("scheduled") {
        "scheduled"
    } else if ep.starts_with("sdk") || first_origin == Some("sdk") {
        "headless"
    } else if ep.contains("vscode") || ep.contains("jetbrains") || ep.contains("ide") || ep.contains("cursor") {
        "ide"
    } else if ep.contains("desktop") {
        "desktop"
    } else if ep.contains("remote") || ep.contains("web") || ep.contains("cloud") || ep.contains("mobile") {
        "cloud"
    } else if reg_kind.is_some_and(|k| k != "interactive") {
        "background"
    } else {
        "terminal"
    }
}

fn info_uncached(conn: &Connection, sid: &str, now: i64, reg_kind: Option<&str>) -> Info {
    let mut i = Info::default();
    let ep: Option<String> = conn
        .query_row("SELECT entrypoint FROM requests WHERE session_id = ?1 AND sidechain = 0 ORDER BY ts DESC LIMIT 1", [sid], |r| r.get(0))
        .ok()
        .flatten();
    let first: Option<String> = conn
        .query_row("SELECT origin FROM turns WHERE session_id = ?1 AND compact = 0 ORDER BY ts LIMIT 1", [sid], |r| r.get(0))
        .ok()
        .flatten();
    i.kind = kind_of(ep.as_deref(), first.as_deref(), reg_kind);
    if let Ok(mut q) = conn.prepare_cached(
        "SELECT kind, value FROM session_meta m WHERE session_id = ?1
           AND rowid = (SELECT MAX(rowid) FROM session_meta WHERE session_id = ?1 AND kind = m.kind)")
    {
        for (k, v) in q.query_map([sid], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))).into_iter().flatten().flatten() {
            match k.as_str() {
                "title" => i.title = Some(v),
                "ai_title" => i.ai_title = Some(v),
                "prompt" => i.prompt = Some(v),
                "branch" => i.branch = Some(v),
                _ => {}
            }
        }
    }
    if i.prompt.as_deref().is_some_and(|p| p.chars().count() < 25) {
        i.context = conn
            .prepare_cached("SELECT value FROM session_meta WHERE session_id = ?1 AND kind = 'prompt' ORDER BY rowid DESC LIMIT 20")
            .ok()
            .and_then(|mut q| {
                q.query_map([sid], |r| r.get::<_, String>(0)).ok()?.flatten().find(|p| p.chars().count() >= 25)
            });
    }
    i.started = conn.query_row("SELECT MIN(ts) FROM requests WHERE session_id = ?1", [sid], |r| r.get(0)).ok().flatten();
    i.prompts = conn
        .query_row("SELECT COUNT(*) FROM turns WHERE session_id = ?1 AND origin = 'human' AND is_meta = 0 AND compact = 0", [sid], |r| r.get(0))
        .unwrap_or(0);
    if let Ok(mut q) = conn.prepare_cached(
        "SELECT tool, target FROM tool_calls WHERE session_id = ?1 AND agent_id IS NULL ORDER BY ts DESC LIMIT 8")
    {
        for (tool, target) in q.query_map([sid], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))).into_iter().flatten().flatten() {
            let tool = tool.strip_prefix("mcp__").map_or(tool.clone(), |m| m.split("__").last().unwrap_or(m).to_owned());
            let s = match target {
                Some(t) if t.starts_with('$') || t.is_empty() => tool,
                Some(t) if t.contains('/') || t.contains('\\') => format!("{tool} {}", base(&t)),
                Some(t) => format!("{tool} {t}"),
                None => tool,
            };
            if i.recent.last() != Some(&s) && i.recent.len() < 5 {
                i.recent.push(s);
            }
        }
    }
    i.subagents = conn
        .query_row("SELECT COUNT(DISTINCT agent_id) FROM requests WHERE session_id = ?1 AND sidechain = 1 AND ts >= ?2",
                   rusqlite::params![sid, iso(now - 300)], |r| r.get(0))
        .unwrap_or(0);
    i
}

/// The name the app shows for a session, for text outside it (recommendation evidence):
/// /rename title, then Claude Code's session name, then its generated title.
pub fn session_name(conn: &Connection, sid: &str) -> Option<String> {
    let meta = |kind: &str| -> Option<String> {
        conn.query_row("SELECT value FROM session_meta WHERE session_id = ?1 AND kind = ?2 ORDER BY rowid DESC LIMIT 1",
                       [sid, kind], |r| r.get(0)).ok()
    };
    meta("title")
        .or_else(|| conn.query_row("SELECT name FROM live WHERE session_id = ?1 AND name IS NOT NULL LIMIT 1", [sid], |r| r.get(0)).ok())
        .or_else(|| meta("ai_title"))
}

/// /rename title, then Claude Code's session name, then its generated title, then the folder.
fn label_for(i: &Info, reg_name: Option<&str>, project: Option<&str>, sid: &str) -> String {
    i.title.clone()
        .or(reg_name.map(str::to_owned))
        .or_else(|| i.ai_title.clone())
        .or_else(|| project.map(short_project))
        .unwrap_or_else(|| sid[..sid.len().min(8)].to_owned())
}

fn meter(conn: &Connection, w: &calib::Window, rate: Option<&calib::Rate>, now: i64) -> Meter {
    // Pace: the share of this window's tracked spend that happened recently, scaled to meter
    // points, extrapolated to the reset. That takes use Quotavore can't see (claude.ai chat) to
    // be spread like the tracked kind; when it isn't, a little work after a week of chat looks
    // like a rush. So it never goes faster than the meter itself moved.
    let recent = if w.len_s <= 5 * 3600 { 1800 } else { 86400 };
    let lookback = recent.min(now - w.start()).max(1);
    let recent_usd = spend_between(conn, now - lookback, now + 60);
    let (mut projected, mut limit_at) = (None, None);
    let elapsed = now - w.start();
    // shorter than its length when the plan's limits changed inside it
    let len = w.resets_at - w.start();
    if w.tracked_usd > 0.0 && w.pct > 0.0 && elapsed >= 900 {
        let (base, moved) = calib::moved(conn, w, now, lookback);
        let recent_rate = (w.pct * (recent_usd / w.tracked_usd) / lookback as f64).min(moved); // pts per second
        let left = (w.resets_at - now).max(0) as f64;
        // Early on, a burst of 30 minutes said "on pace for 69%" at 7%. Wait for a fifth
        // of the window, and average the recent rate with the window's own so far.
        if elapsed * 5 >= len {
            let rate = (recent_rate + (w.pct - base).max(0.0) / elapsed as f64) / 2.0;
            projected = Some(w.pct + rate * left);
        }
        // a burst that would hit the limit is worth saying at once, past a few points
        if recent_rate > 0.0 && w.pct >= 10.0 && w.pct < 100.0 {
            let t = now + ((100.0 - w.pct) / recent_rate) as i64;
            limit_at = (t < w.resets_at).then_some(t);
        }
    }
    let cal = w.cal(rate);
    Meter {
        name: w.name,
        pct: w.pct,
        resets_at: w.resets_at,
        starts_at: w.start(),
        usd_per_pct: cal.usd_per_pct,
        calibrated: cal.calibrated,
        untracked_pct: cal.untracked_pct,
        tracked_usd: w.tracked_usd,
        projected_pct: projected,
        limit_at,
        changed_at: w.changed_at(),
    }
}

/// Claude Code's session names ("notes-app-9d") beat folder names when we have them.
struct Reg {
    status: String,
    kind: Option<String>,
    name: Option<String>,
    entrypoint: Option<String>,
    machine: String,
    cwd: Option<String>,
    updated_s: Option<i64>,
}

fn live_registry(conn: &Connection) -> Result<HashMap<String, Reg>> {
    let mut q = conn.prepare(
        "SELECT session_id, machine, COALESCE(status,'?'), name, entrypoint, cwd, updated_at, kind FROM live WHERE session_id IS NOT NULL")?;
    let rows = q.query_map([], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, Option<String>>(3)?,
            r.get::<_, Option<String>>(4)?, r.get::<_, Option<String>>(5)?, r.get::<_, Option<i64>>(6)?, r.get::<_, Option<String>>(7)?))
    })?;
    let mut m = HashMap::new();
    for r in rows.flatten() {
        let (sid, machine, status, name, entrypoint, cwd, updated_ms, kind) = r;
        m.insert(sid, Reg { status, kind, name, entrypoint, machine, cwd, updated_s: updated_ms.map(|ms| ms / 1000) });
    }
    Ok(m)
}

/// Turns a session's spend in a window into meter points: kind of work by kind of work
/// once the price of a point is learned (a `claude -p` dollar and a terminal dollar move
/// the meter differently), else at the window's flat lower-bound price.
struct Pricer<'a> {
    rate: Option<&'a calib::Rate>,
    window: &'static str,
    from: i64,
    to: i64,
    /// keeps the sessions' points summing to what the window's own price says
    scale: f64,
    flat: Option<f64>,
}

impl<'a> Pricer<'a> {
    fn new(rate: Option<&'a calib::Rate>, w: Option<&calib::Window>, from: i64, to: i64) -> Self {
        let none = Pricer { rate: None, window: "5h", from, to, scale: 1.0, flat: None };
        let Some(w) = w else { return none };
        let cal = w.cal(rate);
        match (rate, w.tracked_pts, cal.usd_per_pct) {
            (Some(r), Some(p), Some(per)) if cal.calibrated && p > 0.0 => {
                Pricer { rate: Some(r), window: w.name, from, to, scale: (w.tracked_usd / per) / p, flat: None }
            }
            _ => Pricer { flat: cal.usd_per_pct, window: w.name, ..none },
        }
    }

    fn pts(&self, conn: &Connection, sid: &str, usd: f64) -> Option<f64> {
        match self.rate {
            Some(r) => r.points(conn, self.window, self.from, self.to, Some(sid)).map(|p| p * self.scale),
            None => self.flat.map(|p| usd / p),
        }
    }
}

fn top(conn: &Connection, from: i64, to: i64, now: i64, pricer: &Pricer, reg: &HashMap<String, Reg>,
       limit: usize) -> Result<Vec<SessionUse>> {
    let total = spend_between(conn, from, to);
    let mut q = conn.prepare(
        "SELECT session_id, MAX(machine), SUM(cost), MAX(ts),
                (SELECT project FROM requests r2 WHERE r2.session_id = r.session_id ORDER BY ts LIMIT 1),
                (SELECT model FROM requests r3 WHERE r3.session_id = r.session_id AND r3.sidechain = 0 ORDER BY ts DESC LIMIT 1)
         FROM requests r WHERE ts >= ?1 AND ts < ?3 GROUP BY session_id ORDER BY 3 DESC LIMIT ?2")?;
    let rows: Vec<(String, String, f64, String, Option<String>, Option<String>)> = q
        .query_map(rusqlite::params![iso(from), limit as i64, iso(to)], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?))
        })?
        .collect::<Result<_, _>>()?;
    let mut oq = conn.prepare(
        "SELECT COALESCE(turn_origin,'human'), sidechain, SUM(cost) FROM requests
         WHERE session_id = ?1 AND ts >= ?2 AND ts < ?3 GROUP BY 1, 2")?;
    let mut out = Vec::new();
    for (sid, machine, usd, last_ts, project, model) in rows {
        let mut origins = Origins::default();
        for r in oq.query_map(rusqlite::params![sid, iso(from), iso(to)], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, f64>(2)?)))? {
            let (o, side, c) = r?;
            origins.add(&o, side == 1, c);
        }
        let live = reg.get(&sid);
        let info = info(conn, &sid, now, live.and_then(|l| l.kind.as_deref()));
        out.push(SessionUse {
            label: label_for(&info, live.and_then(|l| l.name.as_deref()), project.as_deref(), &sid),
            info,
            project,
            machine,
            usd,
            pts: pricer.pts(conn, &sid, usd),
            share: if total > 0.0 { usd / total } else { 0.0 },
            origins,
            last_ts,
            live: live.map(|l| l.status.clone()),
            model,
            session_id: sid,
        });
    }
    Ok(out)
}

/// Ids of recommendations that are suggested and not applied.
pub fn open_fix_ids() -> Vec<String> {
    crate::tips::open_findings().into_iter().map(|f| f.id).collect()
}

/// Just the meters (for the menu-bar app's guard check, without the session lists).
pub fn meters(conn: &Connection, rate: Option<&calib::Rate>, now: i64) -> Vec<Meter> {
    let mut windows = calib::windows(conn, now);
    for w in &mut windows {
        calib::price(conn, rate, w, now);
    }
    windows.iter().map(|w| meter(conn, w, rate, now)).collect()
}

pub fn snapshot(conn: &Connection, now: i64, this_machine: &str) -> Result<Snapshot> {
    let mut windows = calib::windows(conn, now);
    let rate = calib::rate(conn, now);
    for w in &mut windows {
        calib::price(conn, rate.as_ref(), w, now);
    }
    let meters: Vec<Meter> = windows.iter().map(|w| meter(conn, w, rate.as_ref(), now)).collect();
    let alert = if crate::guard::alerts_on() { crate::guard::assess(conn, &meters, &open_fix_ids(), now) } else { None };
    let readings: Vec<(&str, f64, i64)> = meters.iter().map(|m| (m.name, m.pct, m.resets_at)).collect();
    let offers = crate::offers::hints(conn, &readings, now);
    let meter_age_s = conn
        .query_row("SELECT MAX(ts_ms) FROM meter", [], |r| r.get::<_, Option<i64>>(0))
        .optional()?
        .flatten()
        .map(|ms| now - ms / 1000);
    let reg = live_registry(conn)?;

    let mut top_by = BTreeMap::new();
    let five = windows.iter().find(|w| w.name == "5h");
    let week = windows.iter().find(|w| w.name == "week");
    // without a meter sample, fall back to rolling windows so the lists still mean something
    let five_from = five.map_or(now - 5 * 3600, |w| w.start());
    let week_from = week.map_or(now - 7 * 86400, |w| w.start());
    let pricer5 = Pricer::new(rate.as_ref(), five, five_from, now + 60);
    top_by.insert("5h", top(conn, five_from, now + 60, now, &pricer5, &reg, 12)?);
    top_by.insert("week", top(conn, week_from, now + 60, now, &Pricer::new(rate.as_ref(), week, week_from, now + 60), &reg, 12)?);
    let mut history = BTreeMap::new();
    for name in ["5h", "week"] {
        static PAST: Keep<Vec<calib::Window>> = Keep::new();
        let past = PAST.get(conn, name, now, 60, || Some(calib::history(conn, name, now, if name == "5h" { 36 } else { 12 }))).unwrap_or_default();
        history.insert(name, past.iter().map(|w| Period {
            start: w.start(),
            end: w.end(),
            pct: (w.samples > 0).then_some(w.pct),
            usd: w.tracked_usd,
        }).collect());
    }

    // Live: registered processes plus anything with traffic in the last 15 minutes
    // (other machines don't ship their registry, only their requests).
    let mut q = conn.prepare(
        "SELECT MAX(ts), COALESCE(SUM(cost), 0), COALESCE(SUM(CASE WHEN ts >= ?3 THEN cost ELSE 0 END), 0),
                (SELECT model FROM requests r3 WHERE r3.session_id = ?1 AND r3.sidechain = 0 ORDER BY ts DESC LIMIT 1)
         FROM requests WHERE session_id = ?1 AND ts >= ?2")?;
    // where it runs and its last request: every row of the session, so only now and then
    let mut whole = conn.prepare("SELECT MAX(machine), MAX(ts), MIN(project) FROM requests WHERE session_id = ?1 GROUP BY session_id")?;
    type Whole = (String, String, Option<String>);
    static WHOLE: Keep<Whole> = Keep::new();
    static TIPS: Keep<Vec<crate::tips::Tip>> = Keep::new();
    let mut active: Vec<String> = conn
        .prepare("SELECT DISTINCT session_id FROM requests WHERE ts >= ?1")?
        .query_map([iso(now - 900)], |r| r.get::<_, String>(0))?
        .collect::<Result<_, _>>()?;
    for sid in reg.keys() {
        if !active.contains(sid) {
            active.push(sid.clone());
        }
    }
    let mut live = Vec::new();
    for sid in active {
        let of = WHOLE.get(conn, &sid, now, 60, || whole.query_row([&sid], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).ok());
        let row = match of {
            Some((machine, last, project)) => {
                let (newest, usd, burn, model): (Option<String>, f64, f64, Option<String>) = q
                    .query_row(rusqlite::params![sid, iso(five_from.min(now - 900)), iso(now - 900)], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?;
                Some((machine, newest.unwrap_or(last), usd, burn, project, model))
            }
            None => None,
        };
        let r = reg.get(&sid);
        let (machine, last, usd_5h, burn, project, model) = match row {
            Some((m, last, a, b, p, model)) => (m, Some(last), a, b * 4.0, p, model),
            None => (r.map(|x| x.machine.clone()).unwrap_or_default(), None, 0.0, 0.0, None, None),
        };
        let last_req = last.as_deref().and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok()).map(|t| t.timestamp());
        let last_activity_s = last_req.max(r.and_then(|x| x.updated_s)).map(|t| (now - t).max(0));
        let info = info(conn, &sid, now, r.and_then(|x| x.kind.as_deref()));
        let label = label_for(&info, r.and_then(|x| x.name.as_deref()), project.as_deref().or(r.and_then(|x| x.cwd.as_deref())), &sid);
        let tips = TIPS.get(conn, &sid, now, 20, || Some(crate::tips::for_session(Some(conn), &crate::tips::Live::from_db(conn, &sid, now), now)))
            .unwrap_or_default();
        let status = r.map_or("active".to_owned(), |x| x.status.clone());
        let fork = (machine == this_machine && status != "busy" && last_activity_s.is_some_and(|a| (60..2 * 86_400).contains(&a)))
            .then(|| crate::trim::fork_offer(conn, &sid, now, &crate::prefs::Prefs::load()))
            .flatten();
        live.push(Live {
            fork,
            label,
            info,
            tips,
            project: project.or_else(|| r.and_then(|x| x.cwd.clone())),
            machine,
            status,
            entrypoint: r.and_then(|x| x.entrypoint.clone()),
            last_activity_s,
            usd_5h,
            pts_5h: pricer5.pts(conn, &sid, usd_5h),
            burn_usd_h: burn,
            model,
            session_id: sid,
        });
    }
    // busy first, then most recent activity
    live.sort_by_key(|l| (l.status != "busy", l.last_activity_s.unwrap_or(i64::MAX)));

    let midnight = chrono::Local::now().date_naive().and_hms_opt(0, 0, 0)
        .and_then(|t| t.and_local_timezone(chrono::Local).single())
        .map_or(now - 86400, |t| t.timestamp());
    let here = crate::update::plugin();
    let mut machines = vec![Machine {
        name: this_machine.to_owned(), os: Some(std::env::consts::OS.into()), last_seen: Some(now), this: true,
        version: Some(crate::update::current().into()), plugin: here.as_ref().map(|p| p.0.clone()), plugin_at: here.map(|p| p.1),
        plugin_next: crate::update::plugin_installed(), claude_code: None, behind: Vec::new(), storage: crate::storage::summary(), update: None, asks: true,
    }];
    let mut mq = conn.prepare("SELECT name, os, last_seen, version, plugin_version, plugin_at, storage, update_to, update_at, update_error, plugin_installed FROM machines ORDER BY last_seen DESC")?;
    for r in mq.query_map([], |r| {
        let version: Option<String> = r.get(3)?;
        let (to, at, error): (Option<String>, Option<i64>, Option<String>) = (r.get(7)?, r.get(8)?, r.get(9)?);
        // asked for and not there yet; the reason it gave, if it was about this release
        let update = match (to, at) {
            (Some(to), Some(at)) if version.as_deref().is_none_or(|v| crate::update::newer(&to, v)) => {
                let why = error.and_then(|e| serde_json::from_str::<serde_json::Value>(&e).ok())
                    .filter(|e| e.get("to").and_then(serde_json::Value::as_str) == Some(to.as_str()))
                    .and_then(|e| e.get("why").cloned());
                Some(serde_json::json!({ "to": to, "at": at, "why": why }))
            }
            _ => None,
        };
        let os: Option<String> = r.get(1)?;
        let asks = os.as_deref() != Some("windows")
            && version.as_deref().is_some_and(|v| !crate::update::newer(crate::update::ASKS_FROM, v) && crate::update::parse(v).is_some());
        Ok(Machine {
            name: r.get(0)?, os, last_seen: r.get(2)?, this: false, version, plugin: r.get(4)?,
            plugin_at: r.get(5)?, plugin_next: r.get(10)?, claude_code: None, behind: Vec::new(),
            storage: r.get::<_, Option<String>>(6)?.and_then(|s| serde_json::from_str(&s).ok()), update, asks,
        })
    })? {
        machines.push(r?);
    }
    let latest = crate::update::latest();
    let mut cc = conn.prepare("SELECT cc_version FROM requests WHERE machine = ?1 AND cc_version IS NOT NULL ORDER BY ts DESC LIMIT 1")?;
    for m in &mut machines {
        m.claude_code = cc.query_row([&m.name], |r| r.get(0)).optional()?;
        // installed counts: what's left is a restart, not an update
        m.plugin_next = m.plugin_next.take().filter(|i| m.plugin.as_deref().is_none_or(|p| crate::update::newer(i, p)));
        let plugin = m.plugin_next.as_deref().or(m.plugin.as_deref());
        m.behind = crate::update::behind(m.version.as_deref(), plugin, latest.as_deref());
        // a machine sends only ids and sizes: the names are this database's
        if let Some(list) = m.storage.as_mut().and_then(|v| v.get_mut("sessions")).and_then(|v| v.as_array_mut()) {
            for x in list.iter_mut() {
                let Some(id) = x.get("id").and_then(serde_json::Value::as_str).map(str::to_owned) else { continue };
                let project: Option<String> = conn.query_row(
                    "SELECT project FROM requests WHERE session_id = ?1 AND project IS NOT NULL ORDER BY ts DESC LIMIT 1", [&id], |r| r.get(0)).optional()?;
                x["title"] = session_name(conn, &id).into();
                x["project"] = project.as_deref().map(short_project).into();
            }
        }
    }
    let cfg = crate::config::load();
    let p = crate::prefs::Prefs::from_value(cfg.clone());
    let ustate = crate::update::state();
    let asks = cfg.get("hub").is_none();
    let updates = Updates { current: crate::update::current().into(), latest, auto: p.bool("update.auto"), check: p.bool("update.check"),
                           checked_at: ustate.get("checked_at").and_then(serde_json::Value::as_i64).filter(|_| asks), asks,
                           failed: ustate.get("failed").cloned() };
    let hub_port = cfg.get("hub_server").and_then(|h| h.get("port")).and_then(serde_json::Value::as_u64);

    Ok(Snapshot {
        now,
        meter: meters,
        meter_age_s,
        live,
        top: top_by,
        alert,
        offers,
        calibration: rate.as_ref().map(|r| Calibration::at(r, crate::offers::times_at(conn, now))),
        history,
        no_five: crate::limits::no_five(conn),
        today_usd: spend_between(conn, midnight, now + 60),
        week_usd: spend_between(conn, now - 7 * 86400, now + 60),
        machines,
        updates,
        auto_apply: actions::auto_enabled(),
        hub_port,
    })
}

/// The learned price of a meter point, for the app and `quotavore calibration`.
#[derive(Serialize, Debug)]
pub struct Calibration {
    /// $ per 5h point, all work mixed
    pub five: f64,
    pub week: Option<f64>,
    pub windows: usize,
    pub segs: Vec<CalSeg>,
}

#[derive(Serialize, Debug)]
pub struct CalSeg {
    pub label: String,
    pub family: &'static str,
    pub headless: bool,
    pub usd_per_pct: f64,
    pub week_usd_per_pct: Option<f64>,
    pub learned: bool,
    pub stretches: usize,
    pub share: f64,
}

impl Calibration {
    /// `times`: how many times further usage goes now (an offer).
    pub fn at(r: &calib::Rate, times: f64) -> Self {
        Calibration {
            five: r.five * times,
            week: r.week.map(|w| w * times),
            windows: r.windows,
            segs: r.segs.iter().map(|s| CalSeg {
                label: s.label(),
                family: s.family,
                headless: s.headless,
                usd_per_pct: s.usd_per_pct * times,
                week_usd_per_pct: r.usd_per_pct("week", s.family, s.headless).map(|w| w * times),
                learned: s.learned,
                stretches: s.stretches,
                share: s.share,
            }).collect(),
        }
    }
}

/// A plan window that already reset (or the part of one before the plan's limits changed).
#[derive(Serialize, Debug, Clone)]
pub struct Period {
    pub start: i64,
    /// its reset, or the limit change that cut it short: what `window_usage` takes
    pub end: i64,
    /// highest meter reading; None for weeks from before the first reading
    pub pct: Option<f64>,
    /// tracked list-price spend inside it
    pub usd: f64,
}

/// "Who used it" for a window that already reset.
#[derive(Serialize, Debug)]
pub struct WindowUsage {
    pub name: &'static str,
    pub start: i64,
    pub end: i64,
    pub pct: Option<f64>,
    pub usd_per_pct: Option<f64>,
    pub calibrated: bool,
    pub untracked_pct: Option<f64>,
    pub tracked_usd: f64,
    pub rows: Vec<SessionUse>,
}

pub fn window_usage(conn: &Connection, name: &str, end: i64, now: i64) -> Result<WindowUsage> {
    let mut w = calib::history(conn, name, now, if name == "5h" { 400 } else { 60 })
        .into_iter()
        .find(|w| w.end() == end)
        .ok_or_else(|| anyhow::anyhow!("no {name} window ending at {end}"))?;
    let rate = calib::rate(conn, now);
    calib::price(conn, rate.as_ref(), &mut w, now);
    let cal = w.cal(rate.as_ref());
    let reg = live_registry(conn)?;
    Ok(WindowUsage {
        name: w.name,
        start: w.start(),
        end,
        pct: (w.samples > 0).then_some(w.pct),
        usd_per_pct: cal.usd_per_pct,
        calibrated: cal.calibrated,
        untracked_pct: cal.untracked_pct,
        tracked_usd: w.tracked_usd,
        rows: top(conn, w.start(), end, now, &Pricer::new(rate.as_ref(), Some(&w), w.start(), end), &reg, 20)?,
    })
}

// ---- recommendations view ------------------------------------------------------------

#[derive(Serialize, Debug)]
pub struct Rec {
    pub n: usize,
    #[serde(flatten)]
    pub finding: Finding,
    pub tier_label: &'static str,
    pub applied: Option<String>,
    /// upper bound on weekly points saved
    pub saving_pts: Option<f64>,
    /// human-readable "set X = Y in file" lines
    pub preview: Vec<String>,
    /// on a hub: the machines it has to be applied on, when that isn't this one
    pub elsewhere: Option<Vec<String>>,
    /// the machines whose own sessions show it, most first, with their weekly spend on it
    /// (empty when no request names a machine)
    pub by_machine: Vec<MachineShare>,
}

#[derive(Serialize, Debug)]
pub struct MachineShare {
    pub machine: String,
    pub usd_week: f64,
}

#[derive(Serialize, Debug)]
pub struct AppliedView {
    #[serde(flatten)]
    pub action: actions::Action,
    pub outcome: Outcome,
    /// the metric per day, whether the change shows in requests, and side effects
    pub tracking: crate::track::Tracking,
    /// what the metric measures, in words
    pub measures: String,
}

#[derive(Serialize, Debug)]
pub struct GivenBack {
    pub usd_week: f64,
    /// share of the weekly limit (None until a point's price is learned)
    pub pct_week: Option<f64>,
    pub fixes: usize,
}

#[derive(Serialize, Debug)]
pub struct Recs {
    pub days: i64,
    pub total_usd: f64,
    pub usd_per_pt: Option<f64>,
    pub recs: Vec<Rec>,
    pub applied: Vec<AppliedView>,
    /// the measured total of the fixes in place
    pub given_back: Option<GivenBack>,
    /// what the open fixes could save together (estimated, alternatives counted once)
    pub potential: Option<GivenBack>,
    /// what subagents did and cost in the same period
    pub subagents: Option<crate::subagents::Profile>,
    pub computed_at: i64,
}

pub fn recs(conn: &Connection, days: i64) -> Result<Recs> {
    let run = actions::compute_with(conn, days)?;
    let journal = actions::load_journal();
    let me = crate::config::machine_name();
    let recs: Vec<Rec> = run
        .findings
        .into_iter()
        .enumerate()
        .map(|(i, f)| {
            // a fix that belongs to another machine isn't previewed here: its paths are that
            // machine's, and nothing on this one should be read for it
            let elsewhere = actions::elsewhere(&f, run.scope.as_ref(), &me);
            let mut by_machine: Vec<MachineShare> = run.by_machine.as_ref().and_then(|b| b.get(&f.id)).into_iter().flatten()
                .map(|(m, u)| MachineShare { machine: m.clone(), usd_week: *u })
                .collect();
            by_machine.sort_by(|a, b| b.usd_week.total_cmp(&a.usd_week));
            let mut preview = Vec::new();
            for c in f.changes.iter().filter(|_| elsewhere.is_none()) {
                let _ = actions::apply_change(c, true, &mut preview);
            }
            Rec {
                n: i + 1,
                tier_label: match f.tier { Tier::Auto => "auto", Tier::Review => "review", Tier::Advice => "advice" },
                applied: journal.iter().rev().find(|a| a.finding == f.id && a.undone_at.is_none()).map(|a| a.id.clone()),
                saving_pts: f.saving_usd_week.zip(run.usd_per_pt).map(|(s, p)| s / p),
                preview,
                elsewhere,
                by_machine,
                finding: f,
            }
        })
        .collect();
    let prefs = crate::prefs::Prefs::load();
    let now_s = chrono::Utc::now().timestamp();
    let applied: Vec<AppliedView> = journal
        .into_iter()
        .rev()
        .map(|a| {
            let tracking = crate::track::assess(conn, &a, &prefs, now_s);
            let outcome = actions::outcome_from(&a, tracking.estimate.clone(), &tracking.guardrails, run.usd_per_pt, &prefs);
            AppliedView { measures: crate::track::describe(&a.metric), outcome, tracking, action: a }
        })
        .collect();
    // what the fixes still in place give back, as measured (positive results only count
    // once confident; a fix costing more shows on its own row)
    let measured: Vec<(f64, Option<f64>)> = applied
        .iter()
        .filter(|v| v.action.undone_at.is_none())
        .filter_map(|v| match &v.outcome {
            Outcome::Measured { saving_usd_week, saving_pct_week, confident: true, .. } => Some((*saving_usd_week, *saving_pct_week)),
            _ => None,
        })
        .collect();
    let given_back = (!measured.is_empty()).then(|| GivenBack {
        usd_week: measured.iter().map(|m| m.0).sum(),
        pct_week: measured.iter().map(|m| m.1).sum(),
        fixes: measured.len(),
    });
    // open fixes only: an applied one is already in given_back
    let open: Vec<&Finding> = recs.iter().filter(|r| r.applied.is_none()).map(|r| &r.finding).collect();
    let usd = crate::advise::combined_saving(open.iter().copied(), run.total * 7.0 / days.max(1) as f64);
    let potential = (usd > 0.0).then(|| GivenBack {
        usd_week: usd,
        pct_week: run.usd_per_pt.map(|p| usd / p),
        fixes: open.iter().filter(|f| f.saving_usd_week.is_some_and(|s| s > 0.0)).count(),
    });
    let now = chrono::Utc::now();
    let subagents = crate::subagents::profile(conn, &iso(now.timestamp() - days * 86400), &iso(now.timestamp() + 60)).ok().filter(|p| p.runs > 0);
    Ok(Recs { days, total_usd: run.total, usd_per_pt: run.usd_per_pt, recs, applied, given_back, potential, subagents, computed_at: now.timestamp() })
}
