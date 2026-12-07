//! Did a fix work? Measured over time, per day, with the three things a single
//! before/after number hides:
//!
//! - **adoption**: settings load when a session starts, so a fix does nothing in sessions
//!   already open. Each kind of change has a check that it shows in your requests (subagents
//!   now on Sonnet, no shell output over the cap, the filter trimming…), else "restart them";
//! - **noise**: the slice's share of spend per day, two weeks before and every day after,
//!   gives a range for the saving, not a point; a verdict waits for `track.min_days`;
//! - **side effects**: cheaper can mean more rework. Requests per prompt, failed tool calls,
//!   re-run commands and subagent runs per prompt are compared before and after.
//!
//! Days are local days. Closed days are cached in `daily` (recomputed if they were computed
//! before the data for them could have arrived); today and the day of the change are not.

use std::collections::HashMap;

use chrono::{Duration, Local, NaiveDate, TimeZone};
use rusqlite::{params, Connection};
use serde::Serialize;

use crate::actions::Action;
use crate::advise::{self, Op};
use crate::calib::iso;
use crate::pricing;
use crate::prefs::Prefs;

/// One slice of time on the chart: a local day, or part of one (the day of the change, today).
#[derive(Serialize, Debug, Clone)]
pub struct Point {
    /// YYYY-MM-DD
    pub day: String,
    pub from: i64,
    pub to: i64,
    /// after the change
    pub after: bool,
    /// the metric's share of that day's spend
    pub share: Option<f64>,
    pub spend: f64,
}

#[derive(Serialize, Debug, Clone, PartialEq)]
pub struct Estimate {
    pub before: f64,
    pub after: f64,
    /// $/week at the spend level when applied
    pub saving: f64,
    /// a 90% range around it
    pub low: f64,
    pub high: f64,
    pub days_before: usize,
    pub days_after: f64,
}

#[derive(Serialize, Debug, Clone, PartialEq, Default)]
pub struct Adoption {
    /// in_effect | waiting | not_working | habit
    pub state: &'static str,
    pub detail: String,
    /// share of the spend since the change that came from sessions started after it
    pub new_session_share: Option<f64>,
}

#[derive(Serialize, Debug, Clone, PartialEq)]
pub struct Guard {
    pub key: &'static str,
    pub label: &'static str,
    pub before: f64,
    pub after: f64,
    /// after / before - 1
    pub change: f64,
    /// rose more than `track.rework_pct` (only rework signals count)
    pub worse: bool,
}

#[derive(Serialize, Debug, Clone, Default)]
pub struct Tracking {
    pub series: Vec<Point>,
    pub estimate: Option<Estimate>,
    pub adoption: Adoption,
    pub guardrails: Vec<Guard>,
}

// ---- days --------------------------------------------------------------------------

fn local_midnight(d: NaiveDate) -> i64 {
    let naive = d.and_hms_opt(0, 0, 0).expect("midnight");
    Local.from_local_datetime(&naive).earliest().map(|t| t.timestamp()).unwrap_or_else(|| naive.and_utc().timestamp())
}

fn day_of(ts: i64) -> NaiveDate {
    Local.timestamp_opt(ts, 0).single().map(|t| t.date_naive()).unwrap_or_default()
}

/// [from, to) cut into local days, with a cut at `split` (the change).
pub fn periods(from: i64, to: i64, split: Option<i64>) -> Vec<(String, i64, i64, bool)> {
    let mut out = Vec::new();
    let mut d = day_of(from);
    loop {
        let start = local_midnight(d).max(from);
        let next = d.succ_opt().expect("date");
        let end = local_midnight(next).min(to);
        if start >= to {
            break;
        }
        match split.filter(|s| *s > start && *s < end) {
            Some(s) => {
                out.push((d.to_string(), start, s, false));
                out.push((d.to_string(), s, end, true));
            }
            None => out.push((d.to_string(), start, end, split.is_some_and(|s| start >= s))),
        }
        d = next;
    }
    out
}

/// A value for [from, to), cached in `daily` when the period is a whole day that closed
/// long enough ago for every machine to have reported it.
fn cached(conn: &Connection, day: &str, key: &str, from: i64, to: i64, now: i64, f: impl FnOnce() -> Option<f64>) -> Option<f64> {
    const SETTLED: i64 = 36 * 3600;
    let whole = to - from >= 23 * 3600 && local_midnight(day_of(from)) == from;
    if whole {
        let hit: Option<(Option<f64>, i64)> = conn
            .query_row("SELECT value, computed_at FROM daily WHERE day = ?1 AND key = ?2", [day, key], |r| Ok((r.get(0)?, r.get(1)?)))
            .ok();
        if let Some((v, at)) = hit {
            if at >= to + SETTLED {
                return v;
            }
        }
    }
    let v = f();
    if whole && now >= to + SETTLED {
        let _ = conn.execute(
            "INSERT INTO daily (day, key, value, computed_at) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(day, key) DO UPDATE SET value = excluded.value, computed_at = excluded.computed_at",
            params![day, key, v, now],
        );
    }
    v
}

// ---- health: per-prompt and quality numbers -------------------------------------------

/// Raw counts for a period; ratios are taken over sums, never averaged.
#[derive(Debug, Clone, Copy, Default)]
pub struct Health {
    pub spend: f64,
    pub prompts: f64,
    pub main_requests: f64,
    pub runs: f64,
    pub side_usd: f64,
    pub outputs: f64,
    pub errors: f64,
    pub bash: f64,
    /// shell commands run again right after the same command failed
    pub retries: f64,
}

const HEALTH_KEYS: [&str; 9] = ["spend", "prompts", "main_requests", "runs", "side_usd", "outputs", "errors", "bash", "retries"];

impl Health {
    fn get(&self, i: usize) -> f64 {
        [self.spend, self.prompts, self.main_requests, self.runs, self.side_usd, self.outputs, self.errors, self.bash, self.retries][i]
    }
    fn set(&mut self, i: usize, v: f64) {
        *[&mut self.spend, &mut self.prompts, &mut self.main_requests, &mut self.runs, &mut self.side_usd, &mut self.outputs,
          &mut self.errors, &mut self.bash, &mut self.retries][i] = v;
    }
    fn add(&mut self, o: &Health) {
        for i in 0..HEALTH_KEYS.len() {
            self.set(i, self.get(i) + o.get(i));
        }
    }
    fn compute(conn: &Connection, from: &str, to: &str) -> Health {
        let one = |sql: &str| -> (f64, f64) {
            conn.query_row(sql, [from, to], |r| Ok((r.get::<_, Option<f64>>(0)?.unwrap_or(0.0), r.get::<_, Option<f64>>(1)?.unwrap_or(0.0))))
                .unwrap_or_default()
        };
        let (spend, main_requests) = one("SELECT SUM(cost), SUM(sidechain = 0) FROM requests WHERE ts >= ?1 AND ts < ?2");
        let (side_usd, runs) = one(
            "SELECT SUM(cost), COUNT(DISTINCT session_id || '/' || agent_id) FROM requests WHERE sidechain = 1 AND ts >= ?1 AND ts < ?2");
        let (prompts, _) = one(
            "SELECT COUNT(*), 0 FROM turns WHERE origin = 'human' AND COALESCE(compact, 0) = 0 AND COALESCE(is_meta, 0) = 0 AND ts >= ?1 AND ts < ?2");
        let (outputs, errors) = one("SELECT COUNT(*), SUM(is_error) FROM tool_outputs WHERE ts >= ?1 AND ts < ?2");
        let (bash, retries) = one(
            "SELECT COUNT(*), SUM(target = prev AND prev_err = 1) FROM (
                SELECT c.target, LAG(c.target) OVER w AS prev, LAG(COALESCE(o.is_error, 0)) OVER w AS prev_err
                FROM tool_calls c LEFT JOIN tool_outputs o USING (tool_use_id)
                WHERE c.tool = 'Bash' AND c.ts >= ?1 AND c.ts < ?2
                WINDOW w AS (PARTITION BY c.session_id, COALESCE(c.agent_id, '') ORDER BY c.ts))");
        Health { spend, prompts, main_requests, runs, side_usd, outputs, errors, bash, retries }
    }
    /// For [from, to), from the per-day cache where it can.
    pub fn over(conn: &Connection, from: i64, to: i64, now: i64) -> Health {
        let mut sum = Health::default();
        for (day, a, b, _) in periods(from, to, None) {
            let mut h = Health::default();
            let mut fresh: Option<Health> = None;
            for (i, k) in HEALTH_KEYS.iter().enumerate() {
                let v = cached(conn, &day, &format!("h:{k}"), a, b, now, || {
                    let f = *fresh.get_or_insert_with(|| Health::compute(conn, &iso(a), &iso(b)));
                    Some(f.get(i))
                });
                h.set(i, v.unwrap_or(0.0));
            }
            sum.add(&h);
        }
        sum
    }
    fn ratio(a: f64, b: f64, min: f64) -> Option<f64> {
        (b >= min).then(|| a / b)
    }
    /// (key, label, value, is a rework signal)
    pub fn ratios(&self) -> Vec<(&'static str, &'static str, Option<f64>, bool)> {
        vec![
            ("usd_per_prompt", "Cost per prompt", Self::ratio(self.spend, self.prompts, 10.0), false),
            ("requests_per_prompt", "Requests per prompt", Self::ratio(self.main_requests, self.prompts, 10.0), true),
            ("runs_per_prompt", "Subagent runs per prompt", Self::ratio(self.runs, self.prompts, 10.0), true),
            ("usd_per_run", "Cost per subagent run", Self::ratio(self.side_usd, self.runs, 5.0), false),
            ("tool_error_rate", "Failed tool calls", Self::ratio(self.errors, self.outputs, 50.0), true),
            ("retry_rate", "Retries after a failure", Self::ratio(self.retries, self.bash, 30.0), true),
        ]
    }
}

// ---- the metric over time ---------------------------------------------------------------

pub fn series(conn: &Connection, a: &Action, p: &Prefs, now: i64) -> Vec<Point> {
    let Some(applied) = parse(&a.applied_at) else { return Vec::new() };
    let until = a.undone_at.as_deref().and_then(parse).unwrap_or(now).min(now);
    let start = local_midnight(day_of(applied) - Duration::days(p.num("track.baseline_days") as i64));
    let key = format!("m:{}", serde_json::to_string(&a.metric).unwrap_or_default());
    periods(start, until, Some(applied))
        .into_iter()
        .map(|(day, from, to, after)| {
            let spend = cached(conn, &day, "h:spend", from, to, now, || Some(Health::compute(conn, &iso(from), &iso(to)).spend)).unwrap_or(0.0);
            let share = if spend <= 0.0 {
                None
            } else {
                cached(conn, &day, &key, from, to, now, || advise::measure(conn, &a.metric, &iso(from), &iso(to)).ok().flatten())
            };
            Point { day, from, to, after, share, spend }
        })
        .collect()
}

fn parse(s: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(s).ok().map(|t| t.timestamp())
}

/// Spend-weighted mean and its standard error over periods with real spend.
fn mean_se(points: &[&Point]) -> Option<(f64, f64, usize)> {
    let v: Vec<(f64, f64)> = points.iter().filter(|p| p.spend >= 0.5).filter_map(|p| p.share.map(|s| (s, p.spend))).collect();
    let w: f64 = v.iter().map(|x| x.1).sum();
    if v.is_empty() || w <= 0.0 {
        return None;
    }
    let m = v.iter().map(|(s, x)| s * x).sum::<f64>() / w;
    let var = v.iter().map(|(s, x)| x * (s - m).powi(2)).sum::<f64>() / w;
    let n_eff = w * w / v.iter().map(|x| x.1 * x.1).sum::<f64>();
    Some((m, (var / n_eff.max(1.0)).sqrt(), v.len()))
}

pub fn estimate(series: &[Point], a: &Action, now: i64) -> Option<Estimate> {
    let applied = parse(&a.applied_at)?;
    let until = a.undone_at.as_deref().and_then(parse).unwrap_or(now).min(now);
    let before: Vec<&Point> = series.iter().filter(|p| !p.after).collect();
    let after: Vec<&Point> = series.iter().filter(|p| p.after).collect();
    // before the data reached back far enough: the baseline taken when it was applied
    let (b, se_b, nb) = mean_se(&before).or(a.baseline.map(|b| (b, 0.0, 0)))?;
    let (x, se_a, _) = mean_se(&after)?;
    let w = a.weekly_spend_at_apply;
    let saving = (b - x) * w;
    let half = 1.645 * (se_b.powi(2) + se_a.powi(2)).sqrt() * w;
    Some(Estimate { before: b, after: x, saving, low: saving - half, high: saving + half, days_before: nb, days_after: (until - applied) as f64 / 86_400.0 })
}

// ---- side effects ---------------------------------------------------------------------

pub fn guardrails(conn: &Connection, a: &Action, p: &Prefs, now: i64) -> Vec<Guard> {
    let Some(applied) = parse(&a.applied_at) else { return Vec::new() };
    let until = a.undone_at.as_deref().and_then(parse).unwrap_or(now).min(now);
    if until - applied < 86_400 {
        return Vec::new();
    }
    let span = (p.num("track.baseline_days") as i64 * 86_400).min(until - applied).max(7 * 86_400);
    let before = Health::over(conn, applied - span, applied, now).ratios();
    let after = Health::over(conn, applied, until, now).ratios();
    let limit = p.num("track.rework_pct") / 100.0;
    before
        .into_iter()
        .zip(after)
        .filter_map(|((key, label, b, rework), (_, _, x, _))| {
            let (b, x) = (b?, x?);
            if b <= 0.0 {
                return None;
            }
            let change = x / b - 1.0;
            Some(Guard { key, label, before: b, after: x, change, worse: rework && change > limit })
        })
        .collect()
}

// ---- adoption: is the change in effect? ---------------------------------------------------

/// Sessions opened since the change.
const NEW_SESSION: &str = "session_id IN (SELECT session_id FROM requests GROUP BY session_id HAVING MIN(ts) >= ?1)";
/// Any session. Claude Code re-reads settings.json in open sessions (seen on 2.1.335: a
/// session opened before CLAUDE_CODE_SUBAGENT_MODEL was set ran its next subagent on it), so
/// use since the change in any session shows a change working; a change only counts as not
/// working on sessions opened after it, since not every setting may apply mid-session.
const ANY_SESSION: &str = "session_id IS NOT NULL";

fn q2(conn: &Connection, sql: &str, since: &str, until: &str) -> (f64, f64) {
    conn.query_row(sql, [since, until], |r| Ok((r.get::<_, Option<f64>>(0)?.unwrap_or(0.0), r.get::<_, Option<f64>>(1)?.unwrap_or(0.0))))
        .unwrap_or_default()
}

fn pct(x: f64) -> String {
    format!("{:.0}%", x * 100.0)
}

/// One change: in effect, not yet observable, or not showing.
fn check(conn: &Connection, c: &crate::actions::Applied, since: &str, until: &str) -> Option<(&'static str, String)> {
    let any = check_in(conn, c, since, until, ANY_SESSION)?;
    if any.0 == "not_working" { check_in(conn, c, since, until, NEW_SESSION) } else { Some(any) }
}

#[allow(non_snake_case)]
fn check_in(conn: &Connection, c: &crate::actions::Applied, since: &str, until: &str, NEW: &str) -> Option<(&'static str, String)> {
    let path: Vec<&str> = c.path.iter().map(String::as_str).collect();
    let val = c.after.as_str().map(str::to_owned).unwrap_or_else(|| c.after.to_string());
    let num = c.after.as_f64().or_else(|| c.after.as_str().and_then(|s| s.parse().ok()));
    Some(match path.as_slice() {
        ["env", "CLAUDE_CODE_SUBAGENT_MODEL"] => {
            let sql = format!(
                "SELECT SUM(r.cost), SUM(CASE WHEN lower(r.model) LIKE '%{}%' THEN r.cost ELSE 0 END)
                 FROM requests r LEFT JOIN agents a ON a.session_id = r.session_id AND a.agent_id = r.agent_id
                 WHERE r.sidechain = 1 AND r.ts >= ?1 AND r.ts < ?2 AND COALESCE(a.agent_type, 'general-purpose') NOT IN ('fork', 'Explore', 'Plan')
                 AND r.{NEW}", pricing::family(&val));
            let (all, on) = q2(conn, &sql, since, until);
            if all < 0.05 {
                ("waiting", "no subagents since".into())
            } else if on / all >= 0.5 {
                ("in_effect", format!("{} of subagent spend since is on {val}", pct(on / all)))
            } else {
                ("not_working", format!("only {} of subagent spend since is on {val}: the setting isn't loaded, or agents with their own `model:` or Claude's choice per call override it", pct(on / all)))
            }
        }
        ["bashOutputMaxChars"] | ["env", "MAX_MCP_OUTPUT_TOKENS"] => {
            let (tool, cap) = if path[0] == "env" { ("c.tool LIKE 'mcp__%'", num? * 4.0 * 1.25) } else { ("c.tool = 'Bash'", num? * 1.1) };
            let sql = format!(
                "SELECT COUNT(*), SUM(o.bytes > {cap}) FROM tool_outputs o JOIN tool_calls c USING (tool_use_id)
                 WHERE {tool} AND COALESCE(o.is_error, 0) = 0 AND o.ts >= ?1 AND o.ts < ?2 AND o.{NEW}");
            let (n, over) = q2(conn, &sql, since, until);
            if n == 0.0 {
                ("waiting", "no output of that kind since".into())
            } else if over == 0.0 {
                ("in_effect", format!("none of {n:.0} outputs since went over the cap"))
            } else {
                ("not_working", format!("{over:.0} of {n:.0} outputs in new sessions went over the cap"))
            }
        }
        ["autoCompactWindow"] => {
            let cap = num?;
            let sql = format!("SELECT MAX(input + cache_read + cw5m + cw1h), COUNT(*) FROM requests WHERE sidechain = 0 AND ts >= ?1 AND ts < ?2 AND {NEW}");
            let (max, n) = q2(conn, &sql, since, until);
            if n == 0.0 || max < cap * 0.8 {
                ("waiting", "no conversation has grown that big since".into())
            } else if max <= cap * 1.1 {
                ("in_effect", format!("largest context since: {:.0}k", max / 1000.0))
            } else {
                ("not_working", format!("a conversation reached {:.0}k", max / 1000.0))
            }
        }
        ["promptCacheTtl"] | ["subagentPromptCacheTtl"] => {
            let side = (path[0] == "subagentPromptCacheTtl") as i64;
            let sql = format!("SELECT SUM(cw5m) + SUM(cw1h), SUM(cw1h) FROM requests WHERE sidechain = {side} AND ts >= ?1 AND ts < ?2 AND {NEW}");
            let (all, h1) = q2(conn, &sql, since, until);
            let want_1h = val.contains('h');
            if all == 0.0 {
                ("waiting", "no cache writes since".into())
            } else if (h1 / all >= 0.5) == want_1h {
                ("in_effect", format!("{} of new cache writes are 1-hour", pct(h1 / all)))
            } else {
                ("not_working", format!("{} of new cache writes are 1-hour", pct(h1 / all)))
            }
        }
        ["skillOverrides", _] => {
            let sql = format!("SELECT AVG(chars), COUNT(*) FROM context_items WHERE kind = 'skill_listing' AND ts >= ?1 AND ts < ?2 AND {NEW}");
            let (after, n) = q2(conn, &sql, since, until);
            let before: f64 = conn.query_row(
                "SELECT COALESCE(AVG(chars), 0) FROM context_items WHERE kind = 'skill_listing' AND ts < ?1 AND ts >= datetime(?1, '-7 days')",
                [since], |r| r.get(0)).unwrap_or(0.0);
            if n == 0.0 {
                ("waiting", "no Claude Code use since".into())
            } else if after < before * 0.99 {
                ("in_effect", format!("the skill listing is {:.0} characters shorter", before - after))
            } else {
                ("not_working", "the skill listing is no shorter".into())
            }
        }
        ["modelSettings", model, "effortLevel"] => {
            let sql = format!("SELECT COUNT(*), SUM(effort = '{}') FROM requests WHERE model = '{}' AND sidechain = 0 AND ts >= ?1 AND ts < ?2 AND {NEW}",
                              val.replace('\'', ""), model.replace('\'', ""));
            let (n, on) = q2(conn, &sql, since, until);
            if n == 0.0 {
                ("waiting", format!("no new session on {model} yet"))
            } else if on / n >= 0.5 {
                ("in_effect", format!("{} of new requests on {model} use {val} effort", pct(on / n)))
            } else {
                ("not_working", format!("only {} of new requests on {model} use {val} effort", pct(on / n)))
            }
        }
        ["permissions", "deny"] => {
            let server = val.strip_prefix("mcp__")?.trim_end_matches("__*").to_owned();
            let sql = format!("SELECT COUNT(*), SUM(mcp_server = '{}') FROM requests WHERE ts >= ?1 AND ts < ?2 AND {NEW}", server.replace('\'', ""));
            let (n, used) = q2(conn, &sql, since, until);
            if n == 0.0 {
                ("waiting", "no Claude Code use since".into())
            } else if used == 0.0 {
                ("in_effect", format!("{server} not used since"))
            } else {
                ("not_working", format!("{server} still used in new sessions"))
            }
        }
        ["env", "CLAUDE_CODE_IDLE_COMPACT_MIN_TOKENS"] => {
            let min = num?;
            let rs: Vec<_> = crate::coldtrim::resumes(conn, since, until, min).ok()?.into_iter().filter(|r| r.ttl_1h).collect();
            let done = rs.iter().filter(|r| r.compacted).count();
            if rs.is_empty() {
                ("waiting", "no idle return to a big conversation since".into())
            } else if done * 2 >= rs.len() {
                ("in_effect", format!("{done} of {} idle returns found the conversation already compacted", rs.len()))
            } else {
                ("not_working", format!("only {done} of {} idle returns were compacted (sessions resumed after closing aren't)", rs.len()))
            }
        }
        ["hooks", "UserPromptSubmit"] => {
            let (gated, passed) = q2(conn, "SELECT SUM(action = 'gated'), SUM(action = 'passed') FROM hook_events WHERE kind = 'coldtrim' AND ts >= ?1 AND ts < ?2", since, until);
            let trimmed = gated - passed;
            if gated == 0.0 {
                ("waiting", "no cold return to a big conversation since".into())
            } else {
                ("in_effect", format!("stopped {gated:.0} messages on an expired cache; {trimmed:.0} were trimmed first, {passed:.0} sent anyway"))
            }
        }
        ["hooks", "PreToolUse"] => {
            let mut q = conn.prepare(
                "SELECT action, COUNT(*) FROM hook_events WHERE kind = 'taskmodel' AND ts >= ?1 AND ts < ?2 GROUP BY 1").ok()?;
            let rows: Vec<(String, i64)> = q.query_map([since, until], |r| Ok((r.get(0)?, r.get(1)?))).ok()?.flatten().collect();
            let n = |pre: &str| rows.iter().filter(|(a, _)| a.starts_with(pre)).map(|r| r.1).sum::<i64>();
            let (set, total) = (n("set:"), rows.iter().map(|r| r.1).sum::<i64>());
            let down = n("set:gather:");
            if total == 0 {
                ("waiting", "no subagent started since".into())
            } else {
                ("in_effect", format!("{total} subagents since: {down} lookups moved to a cheaper model, {} kept on the main model, \
                                      {} already on the right one or left alone", set - down, total - set))
            }
        }
        ["hooks", "PostToolUse"] => {
            let (n, saved) = q2(conn, "SELECT COUNT(*), SUM(before - after) FROM filter_events WHERE ts >= ?1 AND ts < ?2", since, until);
            if n > 0.0 {
                ("in_effect", format!("trimmed {n:.0} outputs by {:.0} KB", saved / 1000.0))
            } else {
                let (big, _) = q2(conn, &format!(
                    "SELECT COUNT(*), 0 FROM tool_outputs o JOIN tool_calls c USING (tool_use_id) WHERE c.tool = 'Bash' AND o.trim > 300 AND o.ts >= ?1 AND o.ts < ?2 AND o.{NEW}"),
                    since, until);
                if big > 0.0 { ("not_working", format!("{big:.0} outputs in new sessions could have been trimmed and weren't")) }
                else { ("waiting", "nothing to trim since".into()) }
            }
        }
        [] if matches!(c.op, Op::Write { .. }) => {
            let file = std::path::Path::new(&c.file);
            if file.parent().and_then(|d| d.file_name()).is_some_and(|d| d == "agents") {
                let name = file.file_stem()?.to_string_lossy().into_owned();
                let (n, usd) = q2(conn, "SELECT COUNT(DISTINCT r.session_id || r.agent_id), SUM(r.cost) FROM requests r JOIN agents a ON a.session_id = r.session_id AND a.agent_id = r.agent_id
                                        WHERE a.agent_type = ?3 AND r.ts >= ?1 AND r.ts < ?2".replace("?3", &format!("'{}'", name.replace('\'', ""))).as_str(), since, until);
                if n > 0.0 { ("in_effect", format!("{name} ran {n:.0} times (${usd:.2})")) } else { ("waiting", format!("Claude hasn't picked {name} yet")) }
            } else {
                let skill = file.parent()?.file_name()?.to_string_lossy().into_owned();
                let model = c.after.as_str()?.lines().find_map(|l| l.strip_prefix("model:")).map(|m| m.trim().to_owned())?;
                let sql = format!("SELECT SUM(cost), SUM(CASE WHEN lower(model) LIKE '%{}%' THEN cost ELSE 0 END) FROM requests WHERE skill = '{}' AND ts >= ?1 AND ts < ?2",
                                  pricing::family(&model), skill.replace('\'', ""));
                let (all, on) = q2(conn, &sql, since, until);
                if all == 0.0 { ("waiting", format!("{skill} not used since")) }
                else if on / all >= 0.5 { ("in_effect", format!("{} of {skill}'s spend since is on {model}", pct(on / all))) }
                else { ("not_working", format!("{skill} still runs on another model")) }
            }
        }
        _ => return None,
    })
}

pub fn adoption(conn: &Connection, a: &Action, now: i64) -> Adoption {
    let since = a.applied_at.clone();
    let until = a.undone_at.clone().unwrap_or_else(|| iso(now + 60));
    let (all, fresh) = q2(conn, &format!("SELECT SUM(cost), SUM(CASE WHEN {NEW_SESSION} THEN cost ELSE 0 END) FROM requests WHERE ts >= ?1 AND ts < ?2"), &since, &until);
    let new_share = (all > 0.0).then(|| fresh / all);
    if a.changes.is_empty() {
        return Adoption { state: "habit", detail: "tracked while you change how you work".into(), new_session_share: new_share };
    }
    let mut checks: Vec<(&'static str, String)> = Vec::new();
    for c in &a.changes {
        if let Some(r) = check(conn, c, &since, &until) {
            if !checks.contains(&r) {
                checks.push(r);
            }
        }
    }
    let restart = new_share.filter(|s| *s < 0.5).map(|s| {
        format!("{} of the spend since is in sessions opened before the change; if it still doesn't show, restart them", pct(1.0 - s))
    });
    let state = if checks.iter().any(|c| c.0 == "not_working") {
        "not_working"
    } else if !checks.is_empty() && checks.iter().all(|c| c.0 == "in_effect") {
        "in_effect"
    } else if checks.is_empty() && new_share.is_some_and(|s| s >= 0.5) {
        "in_effect"
    } else {
        "waiting"
    };
    let mut detail: Vec<String> = checks.into_iter().map(|c| c.1).collect();
    if state != "in_effect" {
        detail.extend(restart);
    }
    Adoption { state, detail: detail.join("; "), new_session_share: new_share }
}

pub fn assess(conn: &Connection, a: &Action, p: &Prefs, now: i64) -> Tracking {
    let series = series(conn, a, p, now);
    Tracking {
        estimate: estimate(&series, a, now),
        adoption: adoption(conn, a, now),
        guardrails: guardrails(conn, a, p, now),
        series,
    }
}

/// What a metric measures, in words (shown above its chart).
pub fn describe(m: &advise::Metric) -> String {
    use advise::Metric::*;
    match m {
        TopTierSubagentShare => "subagent spend on the top model".into(),
        CarryShare { group } => match group.as_str() {
            "bash" => "re-reading shell output".into(),
            "read" => "re-reading file reads".into(),
            "web" => "re-reading web results".into(),
            "images" => "re-reading images".into(),
            g => format!("re-reading {} output", g.trim_start_matches("mcp:").trim_start_matches("tool:")),
        },
        OriginShare { origin } => format!("turns started by {}", origin.replace('_', " ")),
        McpShare { server, .. } => format!("{server} in that project"),
        BigContextShare => "re-reading context past 200k".into(),
        CacheWriteShare => "cache writes".into(),
        OutputShare { model } => format!("output on {model}"),
        ContextShare { source } => format!("re-reading {}", source.replace('_', " ")),
        TopTierShare { slice } => match slice.strip_prefix("skill:") {
            Some(s) => format!("{s} on the top model"),
            Option::None if slice == "headless" => "headless and scheduled runs on the top model".into(),
            Option::None => "read-only subagent work on the top model".into(),
        },
        ErrorCarryShare => "re-reading failed tool output".into(),
        SupersededShare => "re-reading replaced command output".into(),
        Part { part } => match part.as_str() {
            "big_turns" => "turns costing $15+".into(),
            "cold_resume" => "re-writing an expired cache".into(),
            "subagent_nested" => "subagents started by subagents".into(),
            "subagent_over_100k" => "subagent context past 100k".into(),
            "subagent_costly" => "subagent runs costing $10+".into(),
            p => p.replace('_', " "),
        },
        None => String::new(),
    }
}

/// The per-prompt and quality numbers, week by week (`quotavore trend`).
pub fn weekly_health(conn: &Connection, weeks: i64, now: i64) -> Vec<(String, HashMap<&'static str, Option<f64>>, f64)> {
    let today = local_midnight(day_of(now));
    (0..weeks)
        .rev()
        .map(|i| {
            let from = today - (i + 1) * 7 * 86_400 + 86_400;
            let to = (today - i * 7 * 86_400 + 86_400).min(now);
            let h = Health::over(conn, from, to, now);
            (day_of(from).format("%b %d").to_string(), h.ratios().into_iter().map(|(k, _, v, _)| (k, v)).collect(), h.spend)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn days_split_at_the_change() {
        let d = NaiveDate::from_ymd_opt(2026, 11, 2).unwrap();
        let start = local_midnight(d);
        let split = start + 2 * 86_400 + 3600 * 10;
        let p = periods(start, start + 4 * 86_400, Some(split));
        assert_eq!(p.len(), 5);
        assert_eq!(p.iter().filter(|x| x.3).count(), 2, "after: the rest of the change's day and the one after it");
        assert_eq!(p[2].2, split);
        assert_eq!(p[3].1, split);
    }

    #[test]
    fn a_noisy_week_gives_a_range() {
        let mk = |share: f64, after: bool| Point { day: String::new(), from: 0, to: 0, after, share: Some(share), spend: 10.0 };
        let mut s: Vec<Point> = [0.30, 0.34, 0.26, 0.30].iter().map(|x| mk(*x, false)).collect();
        s.extend([0.20, 0.24, 0.16, 0.20].iter().map(|x| mk(*x, true)));
        let a = Action {
            id: "a".into(), finding: "f".into(), title: String::new(), applied_at: "2026-11-01T00:00:00Z".into(), auto: false,
            changes: vec![], metric: advise::Metric::BigContextShare, baseline: Some(0.3), weekly_spend_at_apply: 100.0,
            estimated_saving_usd_week: Some(10.0), undone_at: None, reverted: None,
        };
        let e = estimate(&s, &a, parse("2026-11-05T00:00:00Z").unwrap()).unwrap();
        assert!((e.saving - 10.0).abs() < 1e-9);
        assert!(e.low > 0.0 && e.low < 10.0 && e.high > 10.0, "{e:?}");
        assert_eq!((e.days_before, e.days_after), (4, 4.0));
    }
}
