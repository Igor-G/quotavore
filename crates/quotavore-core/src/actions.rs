//! Applying recommendations: journaled, backed up, reversible, measured.
//!
//! Every applied change is journaled (file, JSON path, value before and after,
//! a baseline measurement) in `actions.json`, with a backup of the file it
//! touched. Undo restores the old value only if nobody changed it since;
//! [`outcome`] measures the same slice of spend after the change.
//!
//! Shared by the CLI and the menu bar app; functions report what they did as
//! human-readable lines in `log` instead of printing.

use std::collections::HashMap;
use anyhow::{bail, Context as _, Result};
use chrono::{Duration, SecondsFormat, Utc};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::path::{Path, PathBuf};

use crate::advise::{self, Change, Finding, Metric, Op, Target, Tier};
use crate::config::{backup, read_json, write_json_atomic};
use crate::{calib, config, db, paths};

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Applied {
    pub file: String,
    pub path: Vec<String>,
    pub op: Op,
    /// value at `path` before (None: the key didn't exist)
    pub before: Option<Value>,
    pub after: Value,
    pub backup: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Action {
    pub id: String,
    pub finding: String,
    pub title: String,
    pub applied_at: String,
    pub auto: bool,
    pub changes: Vec<Applied>,
    pub metric: Metric,
    /// share of spend in the metric's slice over the 7 days before applying
    pub baseline: Option<f64>,
    pub weekly_spend_at_apply: f64,
    pub estimated_saving_usd_week: Option<f64>,
    pub undone_at: Option<String>,
    /// why Quotavore undid it by itself (an automatic fix that measured no effect)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reverted: Option<String>,
}

pub fn now_iso() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn journal_path() -> PathBuf {
    paths::quotavore_home().join("actions.json")
}

fn advice_path() -> PathBuf {
    paths::quotavore_home().join("advice.json")
}

fn scope_path() -> PathBuf {
    paths::quotavore_home().join("advice-scope.json")
}

/// Tables whose rows say which machine they came from, and that recommendations read.
const PER_MACHINE: &[&str] = &["requests", "turns", "context_items", "session_meta", "tool_calls"];

/// Make this connection see one machine's rows only (temporary views named like the tables
/// hide them for this connection alone), or all rows again with `None`.
fn only_machine(conn: &Connection, machine: Option<&str>) -> Result<()> {
    for t in PER_MACHINE {
        conn.execute(&format!("DROP VIEW IF EXISTS temp.{t}"), [])?;
        if let Some(m) = machine {
            let quoted = m.replace('\'', "''");
            conn.execute(&format!("CREATE TEMP VIEW {t} AS SELECT * FROM main.{t} WHERE machine = '{quoted}'"), [])?;
        }
    }
    Ok(())
}

/// Which machines' own sessions show each recommendation. A fix changes files on the machine
/// where it is applied, so one that comes from another machine's sessions belongs there. With
/// one machine in the window, everything comes from it: on a hub that may be another machine
/// (the hub itself idle), whose project paths must not decide where this one writes. None only
/// when no request in the window names a machine.
#[cfg(test)]
fn scope(conn: &Connection, ctx: &advise::Context, w: &advise::Window, findings: &[Finding]) -> Result<Option<HashMap<String, Vec<String>>>> {
    Ok(scope_amounts(conn, ctx, w, findings)?.map(names_only))
}

/// [`scope`] with what each machine's own sessions spend on it, per week (the finding's
/// `impact_usd_week` on that machine's rows alone). A machine whose share is under the
/// finding's threshold isn't listed.
fn scope_amounts(conn: &Connection, ctx: &advise::Context, w: &advise::Window, findings: &[Finding]) -> Result<Option<ByMachine>> {
    let machines: Vec<String> = conn
        .prepare("SELECT DISTINCT machine FROM requests WHERE ts >= ?1 AND ts < ?2 AND machine IS NOT NULL ORDER BY 1")?
        .query_map([w.from, w.to], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    match machines.as_slice() {
        [] => return Ok(None),
        [one] => return Ok(Some(findings.iter().map(|f| (f.id.clone(), vec![(one.clone(), f.impact_usd_week)])).collect())),
        _ => {}
    }
    let mut on: ByMachine = findings.iter().map(|f| (f.id.clone(), Vec::new())).collect();
    for m in &machines {
        only_machine(conn, Some(m))?;
        let r = advise::run(conn, ctx, w);
        only_machine(conn, None)?;
        for f in r? {
            if let Some(v) = on.get_mut(&f.id) {
                v.push((m.clone(), f.impact_usd_week));
            }
        }
    }
    Ok(Some(on))
}

/// Per recommendation: the machines whose own sessions show it, with their weekly spend on it.
pub type ByMachine = HashMap<String, Vec<(String, f64)>>;

fn names_only(by: ByMachine) -> HashMap<String, Vec<String>> {
    by.into_iter().map(|(id, v)| (id, v.into_iter().map(|(m, _)| m).collect())).collect()
}

/// Where a recommendation has to be applied, if not on this machine: the machines whose
/// sessions show it. A fix to a project or a file is only for the machine it came from; a
/// change to the user's settings that only shows across machines together is fine anywhere.
pub fn elsewhere(f: &Finding, scope: Option<&HashMap<String, Vec<String>>>, me: &str) -> Option<Vec<String>> {
    let on = scope?.get(&f.id).cloned().unwrap_or_default();
    let local_only = f.changes.iter().any(|c| !matches!(c.target, advise::Target::User));
    if on.iter().any(|m| m == me) || (on.is_empty() && !local_only) {
        None
    } else {
        Some(on)
    }
}

/// Did this machine's own sessions run in `dir`?
pub fn ran_here(conn: &Connection, dir: &str, me: &str) -> Result<bool> {
    Ok(conn.prepare_cached("SELECT 1 FROM requests WHERE project = ?1 AND machine = ?2 LIMIT 1")?.exists([dir, me])?)
}

fn load_scope() -> Option<HashMap<String, Vec<String>>> {
    std::fs::read(scope_path()).ok().and_then(|b| serde_json::from_slice(&b).ok()).flatten()
}

pub fn load_journal() -> Vec<Action> {
    std::fs::read(journal_path()).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

fn save_journal(j: &[Action]) -> Result<()> {
    std::fs::create_dir_all(paths::quotavore_home())?;
    write_json_atomic(&journal_path(), &serde_json::to_value(j)?)
}

/// A project folder a change may write into (`<dir>/.claude/`). The folder comes from a
/// transcript's working directory, which another machine or a container could have written:
/// only an absolute path without `..`, and never the home folder or the filesystem root (their
/// `.claude` is Claude's own folder, not a project's).
pub fn project_dir_ok(dir: &str) -> Result<()> {
    let p = std::path::Path::new(dir);
    let fine = p.is_absolute()
        && p.parent().is_some()
        && !dir.split(['/', '\\']).any(|seg| seg == ".." || seg == ".")
        && !dirs::home_dir().is_some_and(|h| h == p || (p.exists() && h.canonicalize().ok() == p.canonicalize().ok()));
    anyhow::ensure!(fine, "{dir} isn't a project folder Quotavore will write into");
    Ok(())
}

/// The file a change writes, after checking a project folder (see `project_dir_ok`). A cloned
/// repository decides what its `.claude` is: a link to another folder (or a settings file that
/// is a link) would have the change land there, so both must be what they look like.
fn checked_file(t: &Target) -> Result<PathBuf> {
    let file = settings_file(t);
    if let Target::Project(dir) = t {
        project_dir_ok(dir)?;
        project_claude_ok(Path::new(dir), &file)?;
    }
    Ok(file)
}

/// `<project>/.claude` is a real folder right inside the project (or not there yet), and the
/// settings file in it isn't a link.
fn project_claude_ok(dir: &Path, file: &Path) -> Result<()> {
    let claude = dir.join(".claude");
    let link = |p: &Path| std::fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_symlink());
    if std::fs::symlink_metadata(&claude).is_ok() {
        let real = std::fs::canonicalize(&claude).ok();
        let want = std::fs::canonicalize(dir).ok().map(|d| d.join(".claude"));
        let parent = file.parent().and_then(|p| std::fs::canonicalize(p).ok());
        anyhow::ensure!(!link(&claude) && real.is_some() && real == want && parent == want,
                        "{} is a link to another folder; not writing there", claude.display());
    }
    anyhow::ensure!(!link(file), "{} is a link to another file; not writing through it", file.display());
    Ok(())
}

pub fn settings_file(t: &Target) -> PathBuf {
    match t {
        Target::User => paths::claude_settings(),
        Target::Project(dir) => PathBuf::from(dir).join(".claude").join("settings.local.json"),
        Target::File(f) => PathBuf::from(f),
    }
}

fn get<'a>(root: &'a Map<String, Value>, path: &[String]) -> Option<&'a Value> {
    let (first, rest) = path.split_first()?;
    rest.iter().try_fold(root.get(first)?, |v, k| v.get(k))
}

fn parent_mut<'a>(root: &'a mut Map<String, Value>, path: &[String]) -> Result<&'a mut Map<String, Value>> {
    let mut cur = root;
    for k in &path[..path.len() - 1] {
        let v = cur.entry(k.clone()).or_insert_with(|| Value::Object(Map::new()));
        cur = v.as_object_mut().with_context(|| format!("`{k}` in settings is not an object; not touching it"))?;
    }
    Ok(cur)
}

/// Apply one change to its settings file. Returns the journal entry (None if already in place).
pub fn apply_change(c: &Change, dry_run: bool, log: &mut Vec<String>) -> Result<Option<Applied>> {
    if let Op::Write { content, expect } = &c.op {
        return write_file(c, content, expect.as_deref(), dry_run, log);
    }
    let file = checked_file(&c.target)?;
    let mut root = read_json(&file)?;
    let before = get(&root, &c.path).cloned();
    let after = match &c.op {
        Op::Set(v) => {
            if before.as_ref() == Some(v) {
                return Ok(None);
            }
            v.clone()
        }
        Op::Write { .. } => unreachable!("handled above"),
        Op::Append(v) => {
            let mut arr = match &before {
                None => Vec::new(),
                Some(Value::Array(a)) => a.clone(),
                Some(_) => bail!("{} in {} is not a list; not touching it", c.path.join("."), file.display()),
            };
            if arr.contains(v) {
                return Ok(None);
            }
            arr.push(v.clone());
            Value::Array(arr)
        }
    };
    let shown = format!("{} → {}", c.path.join("."), after);
    if dry_run {
        log.push(format!("would set {shown} in {}", file.display()));
        return Ok(Some(Applied { file: file.display().to_string(), path: c.path.clone(), op: c.op.clone(), before, after, backup: None }));
    }
    let b = backup(&file)?;
    let last = c.path.last().cloned().unwrap_or_default();
    parent_mut(&mut root, &c.path)?.insert(last, after.clone());
    write_json_atomic(&file, &Value::Object(root))?;
    log.push(format!("set {shown} in {}{}", file.display(), b.as_ref().map(|b| format!(" (backup {b})")).unwrap_or_default()));
    Ok(Some(Applied { file: file.display().to_string(), path: c.path.clone(), op: c.op.clone(), before, after, backup: b }))
}

/// A whole file: written only if it still holds what the change was worked out from.
fn write_file(c: &Change, content: &str, expect: Option<&str>, dry_run: bool, log: &mut Vec<String>) -> Result<Option<Applied>> {
    let file = checked_file(&c.target)?;
    let cur = read_text(&file)?;
    if cur.as_deref() == Some(content) {
        return Ok(None);
    }
    if cur.as_deref() != expect {
        bail!("{} changed since this was suggested; run `quotavore advise` again", file.display());
    }
    let lines = content.lines().count();
    if dry_run {
        log.push(match &cur {
            None => format!("would create {} ({lines} lines)", file.display()),
            Some(_) => format!("would edit {} ({})", file.display(), diff_summary(cur.as_deref().unwrap_or(""), content)),
        });
    } else {
        crate::config::write_atomic(&file, content.as_bytes(), None)?;
        log.push(format!("{} {}", if cur.is_some() { "edited" } else { "created" }, file.display()));
    }
    Ok(Some(Applied {
        file: file.display().to_string(), path: vec![], op: c.op.clone(),
        before: cur.map(Value::String), after: Value::String(content.to_owned()), backup: None,
    }))
}

/// A whole file a change rewrites (an agent, a SKILL.md): None if missing. Never a FIFO or a
/// device, and not more than such a file could be.
fn read_text(file: &Path) -> Result<Option<String>> {
    match paths::read_regular(file, 4 << 20) {
        Ok(b) => Ok(Some(String::from_utf8(b).with_context(|| format!("{} isn't text; not touching it", file.display()))?)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("can't read {}; not touching it", file.display())),
    }
}

/// "adds `model: sonnet`": the lines a small edit adds.
fn diff_summary(old: &str, new: &str) -> String {
    let added: Vec<&str> = new.lines().filter(|l| !old.lines().any(|o| o == *l)).collect();
    match added.as_slice() {
        [] => "no visible change".into(),
        [a] => format!("adds `{}`", a.trim()),
        v => format!("adds {} lines", v.len()),
    }
}

/// Remove objects along `path` that are now empty (apply created them), deepest first.
fn prune_empty(root: &mut Map<String, Value>, path: &[String]) {
    for depth in (1..=path.len()).rev() {
        let (parents, key) = (&path[..depth - 1], &path[depth - 1]);
        let mut cur = &mut *root;
        for k in parents {
            match cur.get_mut(k).and_then(Value::as_object_mut) {
                Some(next) => cur = next,
                None => return,
            }
        }
        if cur.get(key).and_then(Value::as_object).is_some_and(|o| o.is_empty()) {
            cur.remove(key);
        } else {
            return;
        }
    }
}

pub fn undo_change(a: &Applied, force: bool, log: &mut Vec<String>) -> Result<bool> {
    let file = PathBuf::from(&a.file);
    if matches!(a.op, Op::Write { .. }) {
        let cur = read_text(&file)?;
        if cur.as_deref() != a.after.as_str() && !force {
            log.push(format!("{} was changed since; left alone. Force to restore anyway", a.file));
            return Ok(false);
        }
        // forced over someone's edits: they're kept in a backup next to it
        if cur.is_some() && cur.as_deref() != a.after.as_str() {
            if let Some(b) = backup(&file)? {
                log.push(format!("your edited version is kept in {b}"));
            }
        }
        match a.before.as_ref().and_then(Value::as_str) {
            Some(old) => {
                crate::config::write_atomic(&file, old.as_bytes(), None)?;
                log.push(format!("restored {}", a.file));
            }
            None => {
                let _ = std::fs::remove_file(&file);
                log.push(format!("removed {}", a.file));
            }
        }
        return Ok(true);
    }
    let mut root = read_json(&file)?;
    let cur = get(&root, &a.path).cloned();
    // Append: remove only our value, keep anything added since.
    let restored = match (&a.op, cur) {
        (Op::Append(v), Some(Value::Array(mut arr))) => {
            let n = arr.len();
            arr.retain(|x| x != v);
            if arr.len() == n {
                log.push(format!("{} no longer contains {v}; nothing to undo", a.path.join(".")));
                return Ok(false);
            }
            (!arr.is_empty() || a.before.is_some()).then_some(Value::Array(arr))
        }
        (_, cur) => {
            if cur.as_ref() != Some(&a.after) && !force {
                log.push(format!("{} was changed since (now {}); left alone. Force to restore anyway",
                                 a.path.join("."), cur.map_or("absent".into(), |v| v.to_string())));
                return Ok(false);
            }
            a.before.clone()
        }
    };
    backup(&file)?;
    let last = a.path.last().cloned().unwrap_or_default();
    let parent = parent_mut(&mut root, &a.path)?;
    match &restored {
        Some(v) => {
            parent.insert(last, v.clone());
        }
        None => {
            parent.remove(&last);
            prune_empty(&mut root, &a.path[..a.path.len() - 1]);
        }
    }
    write_json_atomic(&file, &Value::Object(root))?;
    log.push(format!("restored {} = {} in {}", a.path.join("."), restored.map_or("(removed)".into(), |v| v.to_string()), a.file));
    Ok(true)
}

pub struct Run {
    pub findings: Vec<Finding>,
    pub total: f64,
    pub usd_per_pt: Option<f64>,
    pub days: i64,
    /// On a hub: the machines whose own sessions show each recommendation (see [`elsewhere`]).
    pub scope: Option<HashMap<String, Vec<String>>>,
    /// The same with each machine's weekly spend on it, for "which machine is it worst on".
    pub by_machine: Option<ByMachine>,
}

pub fn compute_with(conn: &Connection, days: i64) -> Result<Run> {
    let now = Utc::now();
    let from = (now - Duration::days(days)).to_rfc3339_opts(SecondsFormat::Millis, true);
    let to = (now + Duration::minutes(1)).to_rfc3339_opts(SecondsFormat::Millis, true);
    let w = advise::Window { from: &from, to: &to, days: days as f64 };
    let ctx = advise::Context::load();
    let findings = advise::run(conn, &ctx, &w)?;
    let by_machine = scope_amounts(conn, &ctx, &w, &findings)?;
    let scope = by_machine.clone().map(names_only);
    let total: f64 = conn.query_row("SELECT COALESCE(SUM(cost),0) FROM requests WHERE ts >= ?1", [&from], |r| r.get(0))?;
    // the advice cache lets `apply 3` mean exactly what the user just saw
    let _ = std::fs::write(advice_path(), serde_json::to_vec_pretty(&findings)?);
    let _ = std::fs::write(scope_path(), serde_json::to_vec(&scope)?);
    Ok(Run { findings, total, usd_per_pt: calib::week_usd_per_pct(conn, now.timestamp()), days, scope, by_machine })
}

pub fn compute(days: i64) -> Result<Run> {
    compute_with(&db::open(&paths::db_path())?, days)
}

/// A recommendation by 1-based number or id, from the list the user last saw.
pub fn find(sel: &str, days: i64) -> Result<Finding> {
    let cached: Vec<Finding> = std::fs::read(advice_path()).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
    let list = if cached.is_empty() { compute(days)?.findings } else { cached };
    let f = match sel.parse::<usize>() {
        Ok(n) if n >= 1 => list.get(n - 1).cloned(),
        _ => list.iter().find(|f| f.id == sel).cloned(),
    };
    f.with_context(|| format!("no recommendation `{sel}`: run `quotavore advise` to see the current list"))
}

pub fn is_active(journal: &[Action], finding: &str) -> bool {
    journal.iter().any(|a| a.finding == finding && a.undone_at.is_none())
}

/// Apply a finding's changes and journal them. None: dry run, or already in place.
pub fn record(f: &Finding, auto: bool, dry_run: bool, log: &mut Vec<String>) -> Result<Option<Action>> {
    if f.changes.is_empty() {
        bail!("`{}` is advice: there is no setting to change (`quotavore track {}` measures it while you change the habit)", f.id, f.id);
    }
    let me = crate::config::machine_name();
    // routing is a setting, and settings follow the main machine: it's turned on from anywhere
    let routing = f.id == ROUTING;
    if let Some(on) = elsewhere(f, load_scope().as_ref(), &me).filter(|_| !routing) {
        match on.as_slice() {
            [] => bail!("`{}` comes from other machines' sessions: apply it on each of them", f.id),
            _ => bail!("`{}` comes from sessions on {}: apply it there (`quotavore apply {}` on that machine)", f.id, on.join(", "), f.id),
        }
    }
    // and whatever the saved scope says: a project folder is written into only if this
    // machine's own sessions ran in it (the path in another machine's rows is theirs)
    if f.changes.iter().any(|c| matches!(c.target, Target::Project(_))) {
        let conn = db::open(&paths::db_path())?;
        for c in &f.changes {
            if let Target::Project(dir) = &c.target {
                anyhow::ensure!(ran_here(&conn, dir, &me)?,
                    "`{}` is for {dir}, where no session on this machine ran: apply it on the machine it comes from", f.id);
            }
        }
    }
    let applied = apply_all(&f.changes, dry_run, log)?;
    if routing && crate::prefs::Prefs::load().choice("route.by_task") == "off" {
        if !dry_run {
            crate::prefs::set("route.by_task", Some(Value::String("on".into())))?;
        }
        log.push("route.by_task: on (every paired machine follows within minutes)".into());
    }
    if applied.is_empty() {
        log.push("already in place; nothing to do.".into());
        return Ok(None);
    }
    if dry_run {
        return Ok(None);
    }
    journal(f, auto, applied).map(Some)
}

/// Make every change, or none: when one fails, what's written already goes back (it would stay in
/// place with nothing to undo it by).
fn apply_all(changes: &[Change], dry_run: bool, log: &mut Vec<String>) -> Result<Vec<Applied>> {
    let mut applied: Vec<Applied> = Vec::new();
    for c in changes {
        match apply_change(c, dry_run, log) {
            Ok(a) => applied.extend(a),
            Err(e) => {
                if !dry_run {
                    for a in applied.iter().rev() {
                        if let Err(u) = undo_change(a, false, log) {
                            log.push(format!("couldn't restore {}: {u:#}", a.file));
                        }
                    }
                }
                return Err(e);
            }
        }
    }
    Ok(applied)
}

/// Start measuring a recommendation you act on yourself (a habit: there is nothing to
/// write). It is measured like an applied fix; `untrack` (undo) stops it.
pub fn track(f: &Finding) -> Result<Action> {
    if f.metric == Metric::None {
        bail!("`{}` has nothing to measure", f.id);
    }
    if is_active(&load_journal(), &f.id) {
        bail!("`{}` is already being tracked", f.id);
    }
    journal(f, false, vec![])
}

fn journal(f: &Finding, auto: bool, applied: Vec<Applied>) -> Result<Action> {
    let conn = db::open(&paths::db_path())?;
    let now = Utc::now();
    let from = (now - Duration::days(7)).to_rfc3339_opts(SecondsFormat::Millis, true);
    let to = now.to_rfc3339_opts(SecondsFormat::Millis, true);
    let baseline = advise::measure(&conn, &f.metric, &from, &to)?;
    let weekly: f64 = conn.query_row("SELECT COALESCE(SUM(cost),0) FROM requests WHERE ts >= ?1", [&from], |r| r.get(0))?;
    let mut j = load_journal();
    let mut id = format!("a{}", now.format("%Y%m%d%H%M%S"));
    while j.iter().any(|a| a.id == id) {
        id.push('b'); // two applies in the same second (the app's buttons can do that)
    }
    let a = Action {
        id,
        finding: f.id.clone(),
        title: f.title.clone(),
        applied_at: to,
        auto,
        changes: applied,
        metric: f.metric.clone(),
        baseline,
        weekly_spend_at_apply: weekly,
        estimated_saving_usd_week: f.saving_usd_week,
        undone_at: None,
        reverted: None,
    };
    j.push(a.clone());
    save_journal(&j)?;
    Ok(a)
}

/// Undo an action (default: the most recent active one) by action id or finding id.
/// Returns the action and whether every change was reverted.
pub fn undo(sel: Option<&str>, force: bool, log: &mut Vec<String>) -> Result<(Action, bool)> {
    let mut j = load_journal();
    let idx = match sel {
        None => j.iter().rposition(|a| a.undone_at.is_none()),
        Some(s) => j.iter().rposition(|a| a.undone_at.is_none() && (a.id == s || a.finding == s)),
    }
    .context("nothing to undo (see `quotavore applied`)")?;
    let mut all = true;
    for c in j[idx].changes.clone().iter().rev() {
        all &= undo_change(c, force, log)?;
    }
    if all {
        j[idx].undone_at = Some(now_iso());
        save_journal(&j)?;
        if j[idx].finding == ROUTING {
            crate::prefs::set("route.by_task", Some(Value::String("off".into())))?;
            log.push("route.by_task: off".into());
        }
    }
    Ok((j[idx].clone(), all))
}

/// Did it pay off? The same slice of spend before vs. after, per day (see `track`).
#[derive(Serialize, Clone, Debug)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Outcome {
    Measured {
        before: f64,
        after: f64,
        saving_usd_week: f64,
        /// a 90% range for the saving, from how much the days vary
        low_usd_week: f64,
        high_usd_week: f64,
        /// the same saving as a share of the weekly limit (None until a point's price is learned)
        saving_pct_week: Option<f64>,
        /// worked (≥ track.worked_share of the estimate) | partial | no effect | more rework
        verdict: String,
        /// false: fewer than track.min_days of data, too early to trust
        confident: bool,
        days: f64,
        /// quality numbers that rose past track.rework_pct ("Failed tool calls +35%")
        rework: Vec<String>,
    },
    /// less than a day since applying
    Measuring { before: f64 },
    Unmeasurable,
}

/// `usd_per_pt`: what a weekly-meter point costs (calib::week_usd_per_pct), to say the
/// saving in plan terms.
pub fn outcome(conn: &Connection, a: &Action, usd_per_pt: Option<f64>) -> Result<Outcome> {
    let p = crate::prefs::Prefs::load();
    let now = Utc::now().timestamp();
    let series = crate::track::series(conn, a, &p, now);
    let est = crate::track::estimate(&series, a, now);
    let guards = if est.is_some() { crate::track::guardrails(conn, a, &p, now) } else { vec![] };
    Ok(outcome_from(a, est, &guards, usd_per_pt, &p))
}

/// The verdict from an estimate and the side-effect checks (see `track::assess`).
pub fn outcome_from(a: &Action, est: Option<crate::track::Estimate>, guards: &[crate::track::Guard], usd_per_pt: Option<f64>,
                    p: &crate::prefs::Prefs) -> Outcome {
    match est {
        Some(e) if e.days_after >= 1.0 => {
            let rework: Vec<String> = guards.iter().filter(|g| g.worse).map(|g| format!("{} +{:.0}%", g.label, g.change * 100.0)).collect();
            let mut v = verdict(e.low, e.saving, e.high, a.estimated_saving_usd_week, p.num("track.worked_share") / 100.0).to_owned();
            if e.low > 0.0 && !rework.is_empty() {
                v = "cheaper, more rework".into();
            }
            let settled = e.days_after >= p.num("track.min_days") && v != "unclear";
            Outcome::Measured {
                before: e.before,
                after: e.after,
                saving_usd_week: e.saving,
                low_usd_week: e.low,
                high_usd_week: e.high,
                saving_pct_week: usd_per_pt.filter(|p| *p > 0.0).map(|p| e.saving / p),
                verdict: v,
                // settled: enough days, and the range says which side of zero it is on
                confident: settled,
                days: e.days_after,
                rework,
            }
        }
        _ => match a.baseline {
            Some(b) => Outcome::Measuring { before: b },
            None => Outcome::Unmeasurable,
        },
    }
}

/// From the saving's 90% range, measured against what was promised:
/// - worked / partial: the whole range is above zero (partial: under `worked` × the estimate);
/// - costs more: the whole range is below zero;
/// - no effect: even the top of the range is under a quarter of the estimate (or ≤ 0);
/// - unclear: the days vary too much to tell yet.
pub fn verdict(low: f64, saving: f64, high: f64, estimate: Option<f64>, worked: f64) -> &'static str {
    let est = estimate.filter(|e| *e > 0.0);
    if low > 0.0 {
        match est {
            Some(e) if saving < worked * e => "partial",
            _ => "worked",
        }
    } else if high < 0.0 {
        "costs more"
    } else if high <= est.map_or(0.0, |e| 0.25 * e) {
        "no effect"
    } else {
        "unclear"
    }
}

/// The recommendation that turns on subagent routing: besides its hook, it sets `route.by_task`.
const ROUTING: &str = "route:by-task";

pub fn auto_enabled() -> bool {
    crate::prefs::bool("auto_apply")
}

pub fn set_auto(on: bool) -> Result<()> {
    let mut cfg = config::load();
    cfg["auto_apply"] = Value::Bool(on);
    config::save(&cfg)
}

/// What a change must have to be applied without asking: settings to write, and a way to
/// tell afterwards whether it paid off (an automatic fix that can't be checked can't undo
/// itself either).
pub fn auto_eligible(f: &Finding) -> bool {
    f.tier == Tier::Auto && !f.changes.is_empty() && f.metric != advise::Metric::None
}

/// Undo automatic fixes that, after track.min_days, saved nothing: the saving is at most
/// zero and even the top of its range is under a quarter of the estimate. Returns the ids undone.
pub fn revert_failures(conn: &Connection, usd_per_pt: Option<f64>) -> Vec<String> {
    let mut undone = Vec::new();
    if !crate::prefs::bool("auto.revert_no_effect") {
        return undone;
    }
    for a in load_journal().into_iter().filter(|a| a.auto && a.undone_at.is_none()) {
        let Ok(Outcome::Measured { verdict, confident: true, saving_usd_week, high_usd_week, .. }) = outcome(conn, &a, usd_per_pt) else { continue };
        let _ = high_usd_week;
        if verdict != "no effect" && verdict != "costs more" {
            continue;
        }
        let mut log = Vec::new();
        if let Ok((_, true)) = undo(Some(&a.id), false, &mut log) {
            let mut j = load_journal();
            if let Some(x) = j.iter_mut().find(|x| x.id == a.id) {
                x.reverted = Some(format!("no effect (measured {:+.2} $/wk)", -saving_usd_week));
            }
            let _ = save_journal(&j);
            undone.push(a.id);
        }
    }
    undone
}

/// Agent hook: apply [auto] findings once each, when the user opted in, and take back
/// the ones that measured no effect.
pub fn auto_tick() {
    if !auto_enabled() {
        return;
    }
    if let Ok(conn) = db::open(&paths::db_path()) {
        let pt = calib::week_usd_per_pct(&conn, Utc::now().timestamp());
        for id in revert_failures(&conn, pt) {
            eprintln!("quotavore agent: undid {id}: it saved nothing after 3 days");
        }
    }
    let Ok(r) = compute(7) else { return };
    let journal = load_journal();
    let me = crate::config::machine_name();
    for f in r.findings.iter().filter(|f| auto_eligible(f) && elsewhere(f, r.scope.as_ref(), &me).is_none()) {
        if journal.iter().any(|a| a.finding == f.id) {
            continue; // applied before (even if undone: the user said no)
        }
        let mut log = Vec::new();
        match record(f, true, false, &mut log) {
            Ok(Some(a)) => eprintln!("quotavore agent: auto-applied {} ({})", f.id, a.id),
            Ok(None) => {}
            Err(e) => eprintln!("quotavore agent: auto-apply {}: {e:#}", f.id),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_hub_offers_each_machines_project_fix_only_on_that_machine() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(db::SCHEMA).unwrap();
        db::migrate(&conn).unwrap();
        // machine b spends on an MCP server in its project; machine a has unrelated sessions
        for i in 0..40 {
            let ts = (Utc::now() - Duration::hours(i)).to_rfc3339_opts(SecondsFormat::Millis, true);
            conn.execute("INSERT INTO requests (req_id, msg_id, machine, session_id, ts, project, model, sidechain, mcp_server, input, cache_read, cw5m, cw1h, output, cost)
                          VALUES (?1, ?1, 'b', 'sb', ?2, '/srv/proj', 'claude-opus-5-5', 0, 'docs', 10, 1000, 0, 0, 50, 5.0)",
                         rusqlite::params![format!("b{i}"), ts]).unwrap();
            conn.execute("INSERT INTO requests (req_id, msg_id, machine, session_id, ts, project, model, sidechain, input, cache_read, cw5m, cw1h, output, cost)
                          VALUES (?1, ?1, 'a', 'sa', ?2, '/home/a/other', 'claude-opus-5-5', 0, 10, 1000, 0, 0, 50, 0.01)",
                         rusqlite::params![format!("a{i}"), ts]).unwrap();
        }
        let now = Utc::now();
        let (from, to) = ((now - Duration::days(7)).to_rfc3339(), (now + Duration::minutes(1)).to_rfc3339());
        let w = advise::Window { from: &from, to: &to, days: 7.0 };
        let ctx = advise::Context::default();
        let findings = advise::run(&conn, &ctx, &w).unwrap();
        let f = findings.iter().find(|f| f.id == "mcp:docs@/srv/proj").expect("the project finding");
        let sc = scope(&conn, &ctx, &w, &findings).unwrap();
        assert_eq!(sc.as_ref().unwrap()[&f.id], ["b"]);
        // with what b spends on it: all of it, as only b's sessions show it
        let am = scope_amounts(&conn, &ctx, &w, &findings).unwrap().unwrap();
        assert_eq!(am[&f.id].len(), 1);
        assert!((am[&f.id][0].1 - f.impact_usd_week).abs() < 1e-9, "{:?} vs {}", am[&f.id], f.impact_usd_week);
        assert_eq!(elsewhere(f, sc.as_ref(), "a"), Some(vec!["b".to_owned()]));
        assert_eq!(elsewhere(f, sc.as_ref(), "b"), None);
        assert_eq!(elsewhere(f, None, "a"), None, "no machine named: apply here");
        assert!(ran_here(&conn, "/srv/proj", "b").unwrap() && !ran_here(&conn, "/srv/proj", "a").unwrap());
        // the connection sees every machine again afterwards
        let n: i64 = conn.query_row("SELECT COUNT(DISTINCT machine) FROM requests", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 2);

        // a hub whose own sessions are idle this week: everything comes from b, and its
        // project path is b's, not a place for the hub to write into
        conn.execute("DELETE FROM requests WHERE machine = 'a'", []).unwrap();
        let findings = advise::run(&conn, &ctx, &w).unwrap();
        let f = findings.iter().find(|f| f.id == "mcp:docs@/srv/proj").expect("the project finding");
        let sc = scope(&conn, &ctx, &w, &findings).unwrap();
        assert_eq!(sc.as_ref().unwrap()[&f.id], ["b"]);
        assert_eq!(elsewhere(f, sc.as_ref(), "a"), Some(vec!["b".to_owned()]), "not applicable on the hub");
        assert_eq!(elsewhere(f, sc.as_ref(), "b"), None, "applicable on b itself");
        // a change to the user's own settings is fine anywhere
        let user = Finding { changes: vec![Change { target: Target::User, path: vec!["x".into()], op: Op::Set(json!(1)) }], ..f.clone() };
        let named: HashMap<String, Vec<String>> = [(f.id.clone(), vec![])].into();
        assert_eq!(elsewhere(&user, Some(&named), "a"), None);
        assert_eq!(elsewhere(f, Some(&named), "a"), Some(vec![]));
    }

    #[test]
    fn append_then_undo_leaves_the_file_as_it_was() {
        let dir = std::env::temp_dir().join(format!("quotavore-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let f = dir.join(".claude").join("settings.local.json");
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        let original = json!({"permissions": {"deny": ["Bash(rm:*)"]}, "model": "opus"});
        std::fs::write(&f, serde_json::to_string_pretty(&original).unwrap()).unwrap();
        let log = &mut Vec::new();

        let c = Change {
            target: Target::Project(dir.display().to_string()),
            path: vec!["permissions".into(), "deny".into()],
            op: Op::Append(json!("mcp__x__*")),
        };
        let a = apply_change(&c, false, log).unwrap().expect("applied");
        assert_eq!(a.after, json!(["Bash(rm:*)", "mcp__x__*"]));
        assert!(apply_change(&c, false, log).unwrap().is_none(), "second apply is a no-op");

        // the user adds their own rule meanwhile: undo must keep it
        let mut cur: Value = serde_json::from_slice(&std::fs::read(&f).unwrap()).unwrap();
        cur["permissions"]["deny"].as_array_mut().unwrap().push(json!("Read(.env)"));
        std::fs::write(&f, cur.to_string()).unwrap();
        assert!(undo_change(&a, false, log).unwrap());
        let now: Value = serde_json::from_slice(&std::fs::read(&f).unwrap()).unwrap();
        assert_eq!(now["permissions"]["deny"], json!(["Bash(rm:*)", "Read(.env)"]));
        assert_eq!(now["model"], json!("opus"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn set_undo_refuses_when_changed_since() {
        let dir = std::env::temp_dir().join(format!("quotavore-test-set-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let log = &mut Vec::new();
        let c = Change { target: Target::Project(dir.display().to_string()), path: vec!["env".into(), "K".into()], op: Op::Set(json!("1")) };
        let a = apply_change(&c, false, log).unwrap().unwrap();
        assert_eq!(a.before, None);
        let f = dir.join(".claude").join("settings.local.json");
        std::fs::write(&f, r#"{"env":{"K":"2"}}"#).unwrap();
        assert!(!undo_change(&a, false, log).unwrap(), "user changed it: leave alone");
        assert!(undo_change(&a, true, log).unwrap(), "force restores (removes)");
        let now: Value = serde_json::from_slice(&std::fs::read(&f).unwrap()).unwrap();
        assert_eq!(now, json!({}), "the env object apply created is gone too");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_automatic_fix_that_saved_nothing_undoes_itself() {
        let home = std::env::temp_dir().join(format!("quotavore-test-revert-{}", std::process::id()));
        let project = home.join("proj");
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&project).unwrap();
        // SAFETY: this test is the only one that reads or writes QUOTAVORE_HOME
        unsafe { std::env::set_var("QUOTAVORE_HOME", &home) };

        // the fix: a cache setting in a project's settings, applied 5 days ago, automatically
        let log = &mut Vec::new();
        let c = Change { target: Target::Project(project.display().to_string()), path: vec!["promptCacheTtl".into()], op: Op::Set(json!("5m")) };
        let applied = apply_change(&c, false, log).unwrap().unwrap();
        let five_days_ago = (Utc::now() - Duration::days(5)).to_rfc3339_opts(SecondsFormat::Millis, true);
        let a = Action {
            id: "a1".into(), finding: "cache-ttl:main".into(), title: "t".into(), applied_at: five_days_ago, auto: true,
            changes: vec![applied], metric: advise::Metric::CacheWriteShare, baseline: Some(0.30), weekly_spend_at_apply: 100.0,
            estimated_saving_usd_week: Some(8.0), undone_at: None, reverted: None,
        };
        save_journal(&[a]).unwrap();

        // since then cache writes rose to half of spend: no effect
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(db::SCHEMA).unwrap();
        db::migrate(&conn).unwrap();
        let p = crate::pricing::price_for("claude-opus-5-5");
        let writes = p.input * 1_000_000.0 * crate::pricing::CACHE_WRITE_1H / 1e6;
        for i in 0..4 {
            let ts = (Utc::now() - Duration::days(i)).to_rfc3339_opts(SecondsFormat::Millis, true);
            conn.execute("INSERT INTO requests (req_id, msg_id, machine, session_id, ts, model, cw1h, cost) VALUES (?1, ?1, 'm', 's', ?2, 'claude-opus-5-5', 1000000, ?3)",
                         rusqlite::params![format!("r{i}"), ts, writes * 2.0]).unwrap();
        }
        match outcome(&conn, &load_journal()[0], Some(10.0)).unwrap() {
            Outcome::Measured { verdict, confident, saving_pct_week, .. } => {
                assert_eq!((verdict.as_str(), confident), ("costs more", true));
                assert!((saving_pct_week.unwrap() - (-2.0)).abs() < 1e-9, "-$20/wk at $10 a point: -2% of the week");
            }
            o => panic!("{o:?}"),
        }
        assert_eq!(revert_failures(&conn, Some(10.0)), vec!["a1".to_owned()]);
        let j = load_journal();
        assert!(j[0].undone_at.is_some() && j[0].reverted.as_deref().is_some_and(|r| r.starts_with("no effect")));
        let settings: Value = serde_json::from_slice(&std::fs::read(project.join(".claude/settings.local.json")).unwrap()).unwrap();
        assert_eq!(settings, json!({}), "the setting is gone again");
        assert!(revert_failures(&conn, Some(10.0)).is_empty(), "once");
        let _ = std::fs::remove_dir_all(&home);
    }

    /// A cloned repository's `.claude` that is a link to another folder (or a settings file that
    /// is a link) must not move the write there.
    #[cfg(unix)]
    #[test]
    fn a_linked_project_claude_folder_is_refused() {
        let base = std::env::temp_dir().join(format!("quotavore-test-link-{}", crate::wire::hex(&crate::wire::random_bytes::<6>())));
        let (project, elsewhere_dir) = (base.join("repo"), base.join("victim"));
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&elsewhere_dir).unwrap();
        std::os::unix::fs::symlink(&elsewhere_dir, project.join(".claude")).unwrap();
        let c = Change { target: Target::Project(project.display().to_string()), path: vec!["env".into(), "K".into()], op: Op::Set(json!("1")) };
        let err = apply_change(&c, false, &mut Vec::new()).unwrap_err();
        assert!(format!("{err:#}").contains("is a link to another folder"), "{err:#}");
        assert!(apply_change(&c, true, &mut Vec::new()).is_err(), "not even previewed");
        assert!(!elsewhere_dir.join("settings.local.json").exists());

        // a real .claude whose settings file links out
        std::fs::remove_file(project.join(".claude")).unwrap();
        std::fs::create_dir_all(project.join(".claude")).unwrap();
        std::fs::write(elsewhere_dir.join("x.json"), "{}").unwrap();
        std::os::unix::fs::symlink(elsewhere_dir.join("x.json"), project.join(".claude/settings.local.json")).unwrap();
        assert!(apply_change(&c, false, &mut Vec::new()).is_err());
        assert_eq!(std::fs::read_to_string(elsewhere_dir.join("x.json")).unwrap(), "{}");

        // the plain case still works
        std::fs::remove_file(project.join(".claude/settings.local.json")).unwrap();
        assert!(apply_change(&c, false, &mut Vec::new()).unwrap().is_some());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn writes_only_into_real_project_folders() {
        for bad in ["/", "relative/dir", "/a/../b", "/a/./b", ""] {
            assert!(project_dir_ok(bad).is_err(), "{bad}");
        }
        if let Some(h) = dirs::home_dir() {
            assert!(project_dir_ok(&h.display().to_string()).is_err());
        }
        // an absolute path on every OS (on Windows `/tmp` has no drive, so it isn't)
        let real = std::env::temp_dir().join("some-project");
        assert!(project_dir_ok(&real.display().to_string()).is_ok());
    }

    #[test]
    fn restoring_over_an_edited_file_keeps_the_edits_in_a_backup() {
        let dir = std::env::temp_dir().join(format!("quotavore-test-forced-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".claude")).unwrap();
        let log = &mut Vec::new();
        let c = Change { target: Target::File(dir.join(".claude/agents/r.md").display().to_string()), path: vec![], op: Op::Write { content: "ours".into(), expect: None } };
        if let Ok(Some(a)) = apply_change(&c, false, log) {
            std::fs::write(&a.file, "edited").unwrap();
            assert!(!undo_change(&a, false, log).unwrap());
            assert!(undo_change(&a, true, log).unwrap());
            let folder = Path::new(&a.file).parent().unwrap();
            let kept = std::fs::read_dir(folder).unwrap().flatten().find(|e| e.file_name().to_string_lossy().contains("quotavore-backup")).expect("a backup");
            assert_eq!(std::fs::read_to_string(kept.path()).unwrap(), "edited");
        } else {
            panic!("a file change wasn't applied: {log:?}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_fix_that_fails_half_way_puts_back_what_it_wrote() {
        let dir = std::env::temp_dir().join(format!("quotavore-test-half-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (good, bad) = (dir.join("good"), dir.join("bad"));
        for d in [&good, &bad] {
            std::fs::create_dir_all(d.join(".claude")).unwrap();
        }
        std::fs::write(good.join(".claude/settings.local.json"), r#"{"model":"opus"}"#).unwrap();
        std::fs::write(bad.join(".claude/settings.local.json"), "{ not json").unwrap();
        let set = |d: &Path| Change { target: Target::Project(d.display().to_string()), path: vec!["env".into(), "K".into()], op: Op::Set(json!("1")) };
        assert!(apply_all(&[set(&good), set(&bad)], false, &mut Vec::new()).is_err());
        let now: Value = serde_json::from_slice(&std::fs::read(good.join(".claude/settings.local.json")).unwrap()).unwrap();
        assert_eq!(now, json!({"model": "opus"}));
        assert_eq!(std::fs::read_to_string(bad.join(".claude/settings.local.json")).unwrap(), "{ not json");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
