//! Disk space: what Claude Code keeps, which of it is left over, and Quotavore's own upkeep.
//!
//! Claude Code keeps each session's transcript, the tool outputs it saved beside it, copies of
//! files from before each edit (for /rewind), shell snapshots and pasted text. Quotavore's history
//! doesn't need any of it once a transcript is read: what it learned stays in its database. So
//! what sessions that ended long ago left behind can go, under these rules:
//! - nothing of a running session (`~/.claude/sessions`), nothing touched in the last days;
//! - only the folders named here: never skills, memory, settings, plugins, agents, commands,
//!   the prompt history or the login;
//! - a transcript Quotavore hasn't finished reading stays;
//! - nothing moves until the user picks a kind. It goes to a trash folder beside it (same disk,
//!   so a move, not a copy), `quotavore clean --undo` puts it back, and the trash empties itself
//!   after `TRASH_DAYS`.
//!
//! Quotavore's own upkeep (`tidy`, once a day, no question asked as it touches nothing of the
//! user's): thin out old meter readings, compact the database, keep only the newest backups of
//! settings files Quotavore changed, and empty old trash.

use anyhow::{bail, Context, Result};
use rusqlite::Connection;
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};

use crate::paths;

const DAY: i64 = 86_400;
/// Cleaned items stay in the trash this long.
pub const TRASH_DAYS: i64 = 7;
/// The trash, inside Claude Code's folder so that cleaning is a move on the same disk.
pub const TRASH: &str = ".quotavore-trash";
/// Folders and files in Claude Code's folder that are never cleaned, whatever a scan finds.
const NEVER: &[&str] = &[
    "skills", "memory", "settings.json", "settings.local.json", "plugins", "agents", "commands", "rules",
    "CLAUDE.md", "history.jsonl", "sessions", ".credentials.json", "teams", "output-styles", "hooks",
];

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Kind {
    Gone,
    Outputs,
    Checkpoints,
    Snapshots,
    Pastes,
    Old,
}

pub const KINDS: [Kind; 6] = [Kind::Gone, Kind::Outputs, Kind::Checkpoints, Kind::Snapshots, Kind::Pastes, Kind::Old];
/// What `clean leftovers` takes: everything but whole sessions.
pub const LEFTOVERS: [Kind; 5] = [Kind::Gone, Kind::Outputs, Kind::Checkpoints, Kind::Snapshots, Kind::Pastes];

impl Kind {
    pub fn id(self) -> &'static str {
        match self {
            Kind::Gone => "gone-folders",
            Kind::Outputs => "tool-outputs",
            Kind::Checkpoints => "checkpoints",
            Kind::Snapshots => "shell-snapshots",
            Kind::Pastes => "pasted-text",
            Kind::Old => "old-sessions",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Kind::Gone => "Sessions of removed folders",
            Kind::Outputs => "Saved tool outputs",
            Kind::Checkpoints => "Edit checkpoints",
            Kind::Snapshots => "Shell snapshots",
            Kind::Pastes => "Pasted text",
            Kind::Old => "Old sessions",
        }
    }

    pub fn help(self) -> &'static str {
        match self {
            Kind::Gone => "Sessions of folders that no longer exist, such as temporary folders and removed worktrees. They can't be resumed there anyway.",
            Kind::Outputs => "Large tool results Claude Code saved beside a session. Only needed to resume that session.",
            Kind::Checkpoints => "Copies of files from before Claude edited them, for /rewind in that session.",
            Kind::Snapshots => "Your shell's setup, saved when a session starts. Left behind when a session doesn't exit cleanly.",
            Kind::Pastes => "Long text pasted into prompts. Only used to bring back an old prompt with the up arrow.",
            Kind::Old => "Whole sessions not used for a while. Quotavore keeps their usage, but they can't be resumed any more.",
        }
    }

    /// How long ago something must have last changed before it counts.
    pub fn days(self) -> i64 {
        match self {
            Kind::Gone | Kind::Snapshots => 7,
            Kind::Outputs | Kind::Checkpoints => 14,
            Kind::Pastes | Kind::Old => 30,
        }
    }

    pub fn parse(s: &str) -> Option<Kind> {
        KINDS.into_iter().find(|k| k.id() == s || k.id().trim_end_matches('s') == s)
    }
}

#[derive(Serialize, Clone, Debug)]
pub struct Item {
    pub paths: Vec<PathBuf>,
    pub bytes: u64,
    pub age_days: i64,
    /// the folder the sessions ran in
    pub project: Option<String>,
    pub session: Option<String>,
}

/// One session's disk use, for the list of the biggest.
#[derive(Serialize, Clone, Debug)]
pub struct SessionSize {
    pub id: String,
    /// the folder it ran in
    pub project: Option<String>,
    pub title: Option<String>,
    /// last change to any of its files
    pub used: i64,
    pub running: bool,
    pub transcript: u64,
    pub subagents: u64,
    /// saved tool outputs and anything else in its folder
    pub outputs: u64,
    pub checkpoints: u64,
    pub total: u64,
    /// why it can't be cleaned now: running | just-used | unread (None: it can)
    pub hold: Option<&'static str>,
    #[serde(skip)]
    paths: Vec<PathBuf>,
}

/// A session changed this recently may be starting up or resuming: left alone.
pub const SESSION_QUIET_SECS: i64 = 10 * 60;
/// A session not used for this many days, not running and fully read, is finished: it can go
/// whole (its usage stays in Quotavore). Only the big ones count, as they're worth the bother.
pub const FINISHED_DAYS: i64 = 3;
pub const FINISHED_MIN_BYTES: u64 = 100 << 20;
/// How many of the biggest sessions a report lists.
pub const SESSIONS_LISTED: usize = 30;
/// How many of them go into the summary other machines see.
pub const SESSIONS_SHARED: usize = 15;

#[derive(Serialize, Debug)]
pub struct Group {
    pub kind: &'static str,
    pub label: &'static str,
    pub help: &'static str,
    pub days: i64,
    pub bytes: u64,
    pub items: Vec<Item>,
}

#[derive(Serialize, Debug)]
pub struct Trashed {
    pub id: String,
    pub at: i64,
    pub kinds: Vec<String>,
    pub items: usize,
    pub bytes: u64,
}

#[derive(Serialize, Debug)]
pub struct Report {
    pub at: i64,
    pub claude_dir: String,
    /// all of Claude Code's folder, the trash left out
    pub claude_bytes: u64,
    pub quotavore_bytes: u64,
    /// every group together, each file counted once
    pub cleanable_bytes: u64,
    /// big finished sessions (`FINISHED_DAYS`), biggest first, and their size together
    pub finished: Vec<String>,
    pub finished_bytes: u64,
    /// the groups and the finished sessions together, each file once: all that could go
    pub reclaimable_bytes: u64,
    /// free and total space on the disk Claude Code's folder is on (None: couldn't tell)
    pub disk_free: Option<u64>,
    pub disk_total: Option<u64>,
    pub groups: Vec<Group>,
    /// left alone: Quotavore hasn't finished reading a transcript in them yet
    pub held: usize,
    /// Claude Code's own age for deleting transcripts (`cleanupPeriodDays`; None: its default)
    pub cleanup_period_days: Option<i64>,
    pub trash: Vec<Trashed>,
    /// the biggest sessions first; whole sessions, running ones too
    pub sessions: Vec<SessionSize>,
}

/// What a scan works from; `scan` fills it for this machine, tests give their own.
pub struct Scan<'a> {
    pub dir: &'a Path,
    pub home: &'a Path,
    pub temps: Vec<PathBuf>,
    /// sessions running now
    pub live: HashSet<String>,
    /// when the earliest running session started (ms): shell snapshots from then on may be in use
    pub live_since_ms: Option<i64>,
    pub now: i64,
    /// minimum age for every kind instead of each kind's own
    pub days: Option<i64>,
    /// has Quotavore read this transcript up to this length?
    pub read: &'a dyn Fn(&Path, u64) -> bool,
}

fn mtime(m: &fs::Metadata) -> i64 {
    m.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs() as i64)
}

/// Size and newest change of everything under `p`, links not followed.
fn measure(p: &Path) -> (u64, i64) {
    let Ok(m) = fs::symlink_metadata(p) else { return (0, 0) };
    // files only: a folder's own size differs between file systems (4 KiB on ext4)
    let (mut bytes, mut newest) = (if m.is_dir() { 0 } else { m.len() }, mtime(&m));
    if m.is_dir() {
        let mut stack = vec![p.to_path_buf()];
        while let Some(d) = stack.pop() {
            for e in fs::read_dir(&d).into_iter().flatten().flatten() {
                let Ok(m) = e.metadata() else { continue };
                newest = newest.max(mtime(&m));
                if m.is_dir() {
                    stack.push(e.path());
                } else {
                    bytes += m.len();
                }
            }
        }
    }
    (bytes, newest)
}

fn real_dir(p: &Path) -> bool {
    fs::symlink_metadata(p).is_ok_and(|m| m.is_dir())
}

fn children(p: &Path) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = fs::read_dir(p).into_iter().flatten().flatten().map(|e| e.path()).collect();
    v.sort();
    v
}

fn name(p: &Path) -> &str {
    p.file_name().and_then(|n| n.to_str()).unwrap_or("")
}

fn looks_like_session(s: &str) -> bool {
    s.len() == 36 && s.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
}

/// Claude Code's name for the folder in `projects/` that keeps `cwd`'s sessions.
fn project_name(cwd: &str) -> String {
    cwd.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect()
}

/// The folders one transcript says it ran in, as far as deciding needs: the first, and the one its
/// project is named after (a session can move to another folder). Err: it's too long to tell.
fn cwds_of(t: &Path, project: &str) -> std::result::Result<Vec<String>, ()> {
    const LOOK: u64 = 256 * 1024;
    let mut buf = Vec::new();
    paths::open_no_link(t).map_err(|_| ())?.take(LOOK).read_to_end(&mut buf).map_err(|_| ())?;
    let mut out: Vec<String> = Vec::new();
    for line in buf.split(|&b| b == b'\n') {
        let Ok(v) = serde_json::from_slice::<Value>(line) else { continue };
        let Some(c) = v.get("cwd").and_then(Value::as_str).filter(|c| !c.is_empty()) else { continue };
        let named = project_name(c) == project;
        if (out.is_empty() || named) && !out.iter().any(|x| x == c) {
            out.push(c.to_owned());
        }
        if named {
            break;
        }
    }
    if out.is_empty() && buf.len() as u64 == LOOK { Err(()) } else { Ok(out) }
}

/// The folder a project's sessions ran in: the one it's named after if a transcript says, else the
/// first one found.
fn project_cwd(transcripts: &[PathBuf], project: &str) -> Option<String> {
    let mut first = None;
    for t in transcripts.iter().take(3) {
        for c in cwds_of(t, project).unwrap_or_default() {
            if project_name(&c) == project {
                return Some(c);
            }
            first.get_or_insert(c);
        }
    }
    first
}

/// No transcript of the project ran in a folder that `missing` doesn't say is gone. One that can't
/// be read, or is too long to tell, means no.
fn all_gone(transcripts: &[PathBuf], project: &str, missing: &dyn Fn(&str) -> bool) -> bool {
    transcripts.iter().all(|t| cwds_of(t, project).is_ok_and(|c| c.iter().all(|c| missing(c))))
}

/// Every transcript under `p` (a session's subagents too), with its length.
fn transcripts_in(p: &Path) -> Vec<(PathBuf, u64)> {
    let Ok(m) = fs::symlink_metadata(p) else { return Vec::new() };
    if m.is_file() {
        return if p.extension().is_some_and(|x| x == "jsonl") { vec![(p.to_path_buf(), m.len())] } else { Vec::new() };
    }
    if !m.is_dir() {
        return Vec::new();
    }
    let mut out = Vec::new();
    for c in children(p) {
        out.extend(transcripts_in(&c));
    }
    out
}

#[derive(Default)]
struct Session {
    jsonl: Option<PathBuf>,
    dir: Option<PathBuf>,
    bytes: u64,
    newest: i64,
}

pub fn scan_with(s: &Scan) -> Report {
    let min = |k: Kind| s.days.map_or(k.days(), |d| d.max(1));
    let age = |t: i64| (s.now - t).max(0) / DAY;
    let mut groups: HashMap<Kind, Vec<Item>> = HashMap::new();
    let mut held = 0;
    let fully_read = |paths: &[PathBuf]| paths.iter().flat_map(|p| transcripts_in(p)).all(|(t, len)| (s.read)(&t, len));
    let mut sessions: HashMap<String, (i64, Option<String>)> = HashMap::new();
    let mut listed: Vec<SessionSize> = Vec::new();

    for proj in children(&s.dir.join("projects")).into_iter().filter(|p| real_dir(p)) {
        let mut by: HashMap<String, Session> = HashMap::new();
        let mut rest = Vec::new();
        for e in children(&proj) {
            let n = name(&e).to_owned();
            if n == "memory" {
                continue;
            }
            let (bytes, newest) = measure(&e);
            let sid = n.strip_suffix(".jsonl").unwrap_or(&n);
            let file = fs::symlink_metadata(&e).is_ok_and(|m| m.is_file());
            if looks_like_session(sid) && (file || real_dir(&e)) {
                let ss = by.entry(sid.to_owned()).or_default();
                if file {
                    ss.jsonl = Some(e.clone());
                } else {
                    ss.dir = Some(e.clone());
                }
                ss.bytes += bytes;
                ss.newest = ss.newest.max(newest);
            } else {
                rest.push((e, bytes, newest));
            }
        }
        let mut jsonls: Vec<PathBuf> = by.values().filter_map(|x| x.jsonl.clone()).collect();
        jsonls.sort();
        let cwd = project_cwd(&jsonls, name(&proj));
        let folder = cwd.as_deref().map(|c| Path::new(c).file_name().and_then(|n| n.to_str()).unwrap_or(c).to_owned());
        for (sid, x) in &by {
            sessions.insert(sid.clone(), (x.newest, folder.clone()));
            let transcript = x.jsonl.as_ref().map_or(0, |j| measure(j).0);
            let subagents = x.dir.as_ref().map_or(0, |d| measure(&d.join("subagents")).0);
            let fh = s.dir.join("file-history").join(sid);
            let (checkpoints, fh_newest) = if real_dir(&fh) { measure(&fh) } else { (0, 0) };
            let used = x.newest.max(fh_newest);
            let mut paths: Vec<PathBuf> = x.jsonl.iter().chain(x.dir.iter()).cloned().collect();
            if checkpoints > 0 || real_dir(&fh) {
                paths.push(fh);
            }
            let running = s.live.contains(sid);
            let hold = if running {
                Some("running")
            } else if s.now - used < SESSION_QUIET_SECS {
                Some("just-used")
            } else if !fully_read(&paths) {
                Some("unread")
            } else {
                None
            };
            listed.push(SessionSize {
                id: sid.clone(), project: folder.clone(), title: None, used, running,
                transcript, subagents, outputs: x.bytes.saturating_sub(transcript + subagents), checkpoints,
                total: x.bytes + checkpoints, hold, paths,
            });
        }
        let live_here = by.keys().any(|k| s.live.contains(k));
        let missing = |c: &str| {
            let p = Path::new(c);
            p.is_absolute()
                && !p.exists()
                && (p.starts_with(s.home) || s.temps.iter().any(|t| p.starts_with(t)))
                && s.home.exists()
        };
        // every transcript has to agree: one session started in a temporary folder says nothing
        // about a project that is still there
        let gone = cwd.as_deref().is_some_and(missing) && all_gone(&jsonls, name(&proj), &missing);
        if gone && !live_here {
            let newest = by.values().map(|x| x.newest).chain(rest.iter().map(|r| r.2)).max().unwrap_or(0);
            if age(newest) >= min(Kind::Gone) {
                // memory stays: the project's folder too, if memory is in it
                let keep_memory = children(&proj.join("memory")).iter().any(|_| true);
                let paths: Vec<PathBuf> = if keep_memory {
                    by.values().flat_map(|x| x.jsonl.iter().chain(x.dir.iter()).cloned()).chain(rest.iter().map(|r| r.0.clone())).collect()
                } else {
                    vec![proj.clone()]
                };
                if fully_read(&paths) {
                    let bytes = by.values().map(|x| x.bytes).sum::<u64>() + rest.iter().map(|r| r.1).sum::<u64>();
                    groups.entry(Kind::Gone).or_default().push(Item { paths, bytes, age_days: age(newest), project: folder.clone(), session: None });
                } else {
                    held += 1;
                }
                continue;
            }
        }
        for (sid, x) in &by {
            if s.live.contains(sid) {
                continue;
            }
            let a = age(x.newest);
            if let Some(dir) = x.dir.as_ref().map(|d| d.join("tool-results")).filter(|d| real_dir(d)) {
                if a >= min(Kind::Outputs) {
                    let (bytes, _) = measure(&dir);
                    if bytes > 0 {
                        groups.entry(Kind::Outputs).or_default().push(Item { paths: vec![dir], bytes, age_days: a, project: folder.clone(), session: Some(sid.clone()) });
                    }
                }
            }
            if x.jsonl.is_some() && a >= min(Kind::Old) {
                let mut paths: Vec<PathBuf> = x.jsonl.iter().chain(x.dir.iter()).cloned().collect();
                let fh = s.dir.join("file-history").join(sid);
                let mut bytes = x.bytes;
                if real_dir(&fh) {
                    bytes += measure(&fh).0;
                    paths.push(fh);
                }
                if fully_read(&paths) {
                    groups.entry(Kind::Old).or_default().push(Item { paths, bytes, age_days: a, project: folder.clone(), session: Some(sid.clone()) });
                } else {
                    held += 1;
                }
            }
        }
    }

    for d in children(&s.dir.join("file-history")).into_iter().filter(|d| real_dir(d)) {
        let sid = name(&d).to_owned();
        // only a session's own folder: anything else here isn't Claude Code's to explain
        if !looks_like_session(&sid) || s.live.contains(&sid) {
            continue;
        }
        let (bytes, newest) = measure(&d);
        // a session's checkpoints count from when the session was last used
        let (last, folder) = sessions.get(&sid).cloned().unwrap_or((newest, None));
        let a = age(last.max(newest));
        if a >= min(Kind::Checkpoints) && bytes > 0 {
            groups.entry(Kind::Checkpoints).or_default().push(Item { paths: vec![d], bytes, age_days: a, project: folder, session: Some(sid) });
        }
    }

    for f in children(&s.dir.join("shell-snapshots")) {
        let Ok(m) = fs::symlink_metadata(&f) else { continue };
        if !m.is_file() {
            continue;
        }
        // snapshot-<shell>-<ms>-<random>.sh: made when a session starts
        let made_ms = name(&f).split('-').nth(2).and_then(|t| t.parse::<i64>().ok()).unwrap_or(0);
        let newest = mtime(&m).max(made_ms / 1000);
        let maybe_in_use = s.live_since_ms.is_some_and(|since| newest * 1000 >= since - 60_000);
        if !maybe_in_use && age(newest) >= min(Kind::Snapshots) {
            groups.entry(Kind::Snapshots).or_default().push(Item { paths: vec![f], bytes: m.len(), age_days: age(newest), project: None, session: None });
        }
    }

    for f in children(&s.dir.join("paste-cache")) {
        let Ok(m) = fs::symlink_metadata(&f) else { continue };
        if m.is_file() && age(mtime(&m)) >= min(Kind::Pastes) {
            groups.entry(Kind::Pastes).or_default().push(Item { paths: vec![f], bytes: m.len(), age_days: age(mtime(&m)), project: None, session: None });
        }
    }

    // each file once: a session's tool outputs are also in the session
    let in_groups: Vec<(PathBuf, u64)> = groups.values().flatten().flat_map(|i| {
        let one = i.paths.len() == 1;
        i.paths.iter().map(move |p| (p.clone(), if one { i.bytes } else { measure(p).0 }))
    }).collect();
    let cleanable = once(in_groups.clone());
    let mut finished: Vec<&SessionSize> = listed.iter()
        .filter(|x| x.hold.is_none() && !x.running && age(x.used) >= FINISHED_DAYS && x.total >= FINISHED_MIN_BYTES)
        .collect();
    finished.sort_by(|a, b| b.total.cmp(&a.total).then(a.id.cmp(&b.id)));
    let finished_bytes = finished.iter().map(|x| x.total).sum();
    let reclaimable = once(in_groups.into_iter().chain(finished.iter().flat_map(|x| x.paths.iter().map(|p| (p.clone(), measure(p).0)))).collect());
    let finished: Vec<String> = finished.iter().map(|x| x.id.clone()).collect();
    let disk = fs4::statvfs(s.dir).ok();

    let trash = s.dir.join(TRASH);
    let claude_bytes = children(s.dir).iter().filter(|p| *p != &trash).map(|p| measure(p).0).sum();
    let cleanup = crate::config::read_json(&s.dir.join("settings.json")).ok().and_then(|m| m.get("cleanupPeriodDays").and_then(Value::as_i64));
    Report {
        at: s.now,
        claude_dir: s.dir.display().to_string(),
        claude_bytes,
        quotavore_bytes: measure(&paths::quotavore_home()).0,
        cleanable_bytes: cleanable,
        finished,
        finished_bytes,
        reclaimable_bytes: reclaimable,
        disk_free: disk.as_ref().map(|d| d.available_space()),
        disk_total: disk.as_ref().map(|d| d.total_space()),
        groups: KINDS.iter().map(|&k| {
            let mut items = groups.remove(&k).unwrap_or_default();
            items.sort_by(|a, b| b.bytes.cmp(&a.bytes));
            Group { kind: k.id(), label: k.label(), help: k.help(), days: min(k), bytes: items.iter().map(|i| i.bytes).sum(), items }
        }).collect(),
        held,
        cleanup_period_days: cleanup,
        trash: list_trash(s.dir),
        sessions: {
            listed.sort_by(|a, b| b.total.cmp(&a.total).then(a.id.cmp(&b.id)));
            listed
        },
    }
}

/// The size of these paths together, each file once: a path inside another counts with it.
fn once(mut all: Vec<(PathBuf, u64)>) -> u64 {
    all.sort();
    all.dedup_by(|a, b| a.0 == b.0);
    let mut total = 0;
    let mut kept: Vec<&Path> = Vec::new();
    for (p, b) in &all {
        if kept.iter().any(|k| p.starts_with(k)) {
            continue;
        }
        kept.push(p);
        total += b;
    }
    total
}

/// Sessions running now, and when the earliest of them started (ms).
fn live_sessions(dir: &Path) -> (HashSet<String>, Option<i64>) {
    let mut ids = HashSet::new();
    let mut since: Option<i64> = None;
    for f in children(&dir.join("sessions")) {
        if f.extension().is_none_or(|x| x != "json") {
            continue;
        }
        let Ok(b) = paths::read_regular(&f, 1 << 20) else { continue };
        let Ok(v) = serde_json::from_slice::<Value>(&b) else { continue };
        if let Some(id) = v.get("sessionId").and_then(Value::as_str) {
            ids.insert(id.to_owned());
        }
        if let Some(t) = v.get("startedAt").and_then(Value::as_i64) {
            since = Some(since.map_or(t, |s| s.min(t)));
        }
    }
    (ids, since)
}

fn temp_roots() -> Vec<PathBuf> {
    let mut v = vec![std::env::temp_dir(), PathBuf::from("/tmp"), PathBuf::from("/private/tmp"), PathBuf::from("/var/folders"), PathBuf::from("/private/var/folders")];
    v.dedup();
    v
}

/// How far Quotavore has read each transcript.
fn read_offsets(conn: Option<&Connection>) -> HashMap<String, u64> {
    let Some(c) = conn else { return HashMap::new() };
    let Ok(mut q) = c.prepare("SELECT path, offset FROM files") else { return HashMap::new() };
    q.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? as u64)))
        .map(|rows| rows.flatten().collect())
        .unwrap_or_default()
}

/// This machine: Claude Code's folder, its running sessions, what Quotavore has read.
pub fn scan(conn: Option<&Connection>, days: Option<i64>, now: i64) -> Report {
    let dir = paths::claude_dir();
    let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("/nonexistent"));
    let (live, live_since_ms) = live_sessions(&dir);
    let offsets = read_offsets(conn);
    let read = |p: &Path, len: u64| offsets.get(&*p.to_string_lossy()).is_some_and(|&o| o >= len);
    let mut r = scan_with(&Scan { dir: &dir, home: &home, temps: temp_roots(), live, live_since_ms, now, days, read: &read });
    r.sessions.truncate(SESSIONS_LISTED);
    if let Some(c) = conn {
        for x in &mut r.sessions {
            x.title = crate::dash::session_name(c, &x.id);
        }
    }
    r
}

// ---- cleaning, undo, the trash --------------------------------------------------------------

#[derive(Serialize, Debug)]
pub struct Cleaned {
    pub id: Option<String>,
    pub moved: usize,
    pub bytes: u64,
    pub held: usize,
    pub failed: Vec<String>,
}

/// Inside Claude Code's folder, below one of the folders a scan looks in, nothing on the never list.
fn allowed(dir: &Path, p: &Path) -> bool {
    let Ok(rel) = p.strip_prefix(dir) else { return false };
    let parts: Vec<&str> = rel.components().map(|c| match c {
        Component::Normal(s) => s.to_str().unwrap_or("\0"),
        _ => "\0",
    }).collect();
    parts.len() >= 2
        && !parts.contains(&"\0")
        && ["projects", "file-history", "shell-snapshots", "paste-cache"].contains(&parts[0])
        && !parts.iter().any(|x| NEVER.contains(x))
}

fn stamp(now: i64) -> String {
    chrono::DateTime::from_timestamp(now, 0).map_or_else(|| now.to_string(), |t| t.format("%Y%m%d-%H%M%S").to_string())
}

/// Move what the chosen kinds hold now (scanned again: never from an old list) to the trash.
pub fn clean_in(s: &Scan, kinds: &[Kind]) -> Result<Cleaned> {
    let r = scan_with(s);
    let ids: Vec<&str> = kinds.iter().map(|k| k.id()).collect();
    let paths: Vec<PathBuf> = r.groups.iter().filter(|g| ids.contains(&g.kind)).flat_map(|g| g.items.iter().flat_map(|i| i.paths.clone())).collect();
    to_trash(s, paths, &ids, r.held, Vec::new())
}

/// Move whole sessions, picked by id (or the first 8+ characters of one), to the trash. Each is
/// looked up in a new scan: one that's running, just used or not read to the end stays.
pub fn clean_sessions_in(s: &Scan, ids: &[String]) -> Result<Cleaned> {
    let r = scan_with(s);
    let mut paths = Vec::new();
    let mut failed = Vec::new();
    for want in ids {
        let want = want.trim().to_ascii_lowercase();
        if want.len() < 8 {
            bail!("{want}: give at least the first 8 characters of a session");
        }
        let hits: Vec<&SessionSize> = r.sessions.iter().filter(|x| x.id.starts_with(&want)).collect();
        match hits.as_slice() {
            [] => failed.push(format!("{want}: no such session here")),
            [x] => match x.hold {
                None => paths.extend(x.paths.iter().cloned()),
                Some(h) => failed.push(format!("{}: {}", x.id, hold_text(h))),
            },
            _ => failed.push(format!("{want}: more than one session starts with that")),
        }
    }
    to_trash(s, paths, &["sessions"], 0, failed)
}

/// What a session's hold means, for a person.
pub fn hold_text(h: &str) -> &'static str {
    match h {
        "running" => "running now: end it first",
        "just-used" => "used in the last 10 minutes",
        "unread" => "Quotavore hasn't finished reading it yet",
        _ => "left alone",
    }
}

fn to_trash(s: &Scan, mut paths: Vec<PathBuf>, ids: &[&str], held: usize, failed: Vec<String>) -> Result<Cleaned> {
    paths.sort();
    paths.dedup();
    let mut picked: Vec<PathBuf> = Vec::new();
    for p in paths {
        if !picked.iter().any(|k| p.starts_with(k)) {
            picked.push(p);
        }
    }
    let mut out = Cleaned { id: None, moved: 0, bytes: 0, held, failed };
    if picked.is_empty() {
        return Ok(out);
    }
    let trash = s.dir.join(TRASH);
    let mut id = format!("c{}", stamp(s.now));
    let mut n = 1;
    while trash.join(&id).exists() {
        n += 1;
        id = format!("c{}-{n}", stamp(s.now));
    }
    let box_ = trash.join(&id);
    fs::create_dir_all(box_.join("files")).with_context(|| format!("can't make {}", box_.display()))?;
    crate::config::private(&trash, 0o700);
    fs::write(box_.join("meta.json"), serde_json::to_vec(&json!({ "at": s.now, "kinds": ids }))?)?;
    let mut log = fs::OpenOptions::new().create(true).append(true).open(box_.join("moved.ndjson"))?;
    for (i, p) in picked.iter().enumerate() {
        if !allowed(s.dir, p) {
            out.failed.push(format!("{}: not something Quotavore cleans", p.display()));
            continue;
        }
        let bytes = measure(p).0;
        let to = box_.join("files").join(i.to_string());
        match fs::rename(p, &to) {
            Ok(()) => {
                writeln!(log, "{}", json!({ "from": p, "to": i.to_string(), "bytes": bytes }))?;
                out.moved += 1;
                out.bytes += bytes;
            }
            Err(e) => out.failed.push(format!("{}: {e}", p.display())),
        }
    }
    log.sync_all()?;
    if out.moved == 0 {
        let _ = fs::remove_dir_all(&box_);
    } else {
        out.id = Some(id);
    }
    Ok(out)
}

pub fn clean(conn: Option<&Connection>, kinds: &[Kind], days: Option<i64>, now: i64) -> Result<Cleaned> {
    with_scan(conn, days, now, |s| clean_in(s, kinds))
}

pub fn clean_sessions(conn: Option<&Connection>, ids: &[String], now: i64) -> Result<Cleaned> {
    with_scan(conn, None, now, |s| clean_sessions_in(s, ids))
}

fn with_scan<T>(conn: Option<&Connection>, days: Option<i64>, now: i64, f: impl FnOnce(&Scan) -> T) -> T {
    let dir = paths::claude_dir();
    let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("/nonexistent"));
    let (live, live_since_ms) = live_sessions(&dir);
    let offsets = read_offsets(conn);
    let read = |p: &Path, len: u64| offsets.get(&*p.to_string_lossy()).is_some_and(|&o| o >= len);
    f(&Scan { dir: &dir, home: &home, temps: temp_roots(), live, live_since_ms, now, days, read: &read })
}

fn moved(box_: &Path) -> Vec<(PathBuf, String, u64)> {
    let Ok(text) = fs::read_to_string(box_.join("moved.ndjson")) else { return Vec::new() };
    text.lines().filter_map(|l| serde_json::from_str::<Value>(l).ok()).filter_map(|v| {
        let from = PathBuf::from(v.get("from")?.as_str()?);
        let to = v.get("to")?.as_str()?.to_owned();
        to.bytes().all(|b| b.is_ascii_digit()).then_some((from, to, v.get("bytes").and_then(Value::as_u64).unwrap_or(0)))
    }).collect()
}

pub fn list_trash(dir: &Path) -> Vec<Trashed> {
    let mut v: Vec<Trashed> = children(&dir.join(TRASH)).into_iter().filter(|b| real_dir(b)).filter_map(|b| {
        let meta: Value = serde_json::from_slice(&fs::read(b.join("meta.json")).ok()?).ok()?;
        // what an undo put back is no longer in it
        let m: Vec<_> = moved(&b).into_iter().filter(|x| fs::symlink_metadata(b.join("files").join(&x.1)).is_ok()).collect();
        Some(Trashed {
            id: name(&b).to_owned(),
            at: meta.get("at").and_then(Value::as_i64).unwrap_or(0),
            kinds: meta.get("kinds").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect()).unwrap_or_default(),
            items: m.len(),
            bytes: m.iter().map(|x| x.2).sum(),
        })
    }).collect();
    v.sort_by(|a, b| b.at.cmp(&a.at).then(b.id.cmp(&a.id)));
    v
}

#[derive(Serialize, Debug)]
pub struct Restored {
    pub id: String,
    pub restored: usize,
    /// something new is in its place now: left in the trash
    pub kept: Vec<String>,
}

/// Put a clean back (default: the latest). Nothing is put over something that is there now.
pub fn undo_in(dir: &Path, id: Option<&str>) -> Result<Restored> {
    let list = list_trash(dir);
    let Some(t) = (match id {
        Some(i) => list.iter().find(|t| t.id == i),
        None => list.first(),
    }) else {
        bail!("{}", if id.is_some() { "no such clean in the trash (it may have been emptied)" } else { "nothing in the trash to put back" })
    };
    let box_ = dir.join(TRASH).join(&t.id);
    let mut out = Restored { id: t.id.clone(), restored: 0, kept: Vec::new() };
    for (from, to, _) in moved(&box_) {
        let src = box_.join("files").join(&to);
        if fs::symlink_metadata(&src).is_err() {
            continue;
        }
        if !allowed(dir, &from) || fs::symlink_metadata(&from).is_ok() {
            out.kept.push(from.display().to_string());
            continue;
        }
        if let Some(parent) = from.parent() {
            fs::create_dir_all(parent)?;
        }
        match fs::rename(&src, &from) {
            Ok(()) => out.restored += 1,
            Err(e) => out.kept.push(format!("{}: {e}", from.display())),
        }
    }
    if out.kept.is_empty() {
        fs::remove_dir_all(&box_)?;
    }
    Ok(out)
}

pub fn undo(id: Option<&str>) -> Result<Restored> {
    undo_in(&paths::claude_dir(), id)
}

/// Delete cleans older than `days` for good (None: all of them). Returns the bytes freed.
pub fn empty_in(dir: &Path, days: Option<i64>, now: i64) -> u64 {
    let mut freed = 0;
    for t in list_trash(dir) {
        if days.is_none_or(|d| now - t.at >= d * DAY) && fs::remove_dir_all(dir.join(TRASH).join(&t.id)).is_ok() {
            freed += t.bytes;
        }
    }
    freed
}

pub fn empty(days: Option<i64>, now: i64) -> u64 {
    empty_in(&paths::claude_dir(), days, now)
}

// ---- Quotavore's own upkeep --------------------------------------------------------------------

/// Meter readings older than this keep one a minute per window (and each window's first).
const THIN_AFTER_DAYS: i64 = 14;
/// Claude Code's raw status line fields are kept this long (nothing reads them; they help debugging).
const RAW_DAYS: i64 = 2;
/// Backups of a settings file Quotavore changed: the newest this many stay, and any younger than BACKUP_DAYS.
const BACKUPS_KEPT: usize = 3;
const BACKUP_DAYS: i64 = 30;

#[derive(Serialize, Debug, Default)]
pub struct Tidied {
    pub raw_cleared: usize,
    pub meter_thinned: usize,
    /// old requests folded into one row per session, agent, model and day
    pub requests_folded: usize,
    /// old tool calls (and their outputs and filter records) dropped
    pub tool_rows_dropped: usize,
    pub vacuumed_bytes: u64,
    pub backups_removed: usize,
    pub trash_freed: u64,
}

fn db_bytes(conn: &Connection) -> (u64, u64) {
    let q = |s: &str| conn.query_row(s, [], |r| r.get::<_, i64>(0)).unwrap_or(0).max(0) as u64;
    let page = q("PRAGMA page_size");
    (q("PRAGMA page_count") * page, q("PRAGMA freelist_count") * page)
}

/// A request is folded only once it has been in this database this long. A machine whose receipt
/// was lost sends the batch again, and the relay keeps a batch 7 days (the hub refuses one sealed
/// more than 8 days ago): a copy that arrives meets the same rows, not yet folded, and replaces
/// them instead of being counted again.
const SETTLE_DAYS: i64 = 8;

/// What makes two old requests the same row once their day is folded (`fold_requests`).
const FOLD_KEY: [&str; 15] = ["machine", "session_id", "agent_id", "substr(ts, 1, 10)", "project", "model", "entrypoint",
    "effort", "sidechain", "turn_origin", "fast", "skill", "mcp_server", "mcp_tool", "cc_version"];

/// Requests older than `before` become one row per session, agent, model and day (and the other
/// columns a reader groups by): tokens and cost summed, so every total stays exact; what goes is
/// each request on its own (its turn, its tools, its size). The folded row keeps the group's
/// lowest rowid, so a machine that ships never sends it again; a group already folded folds in
/// what arrives later.
fn fold_requests(conn: &Connection, before: &str, upto: i64) -> Result<usize> {
    let key = format!("'day|' || {}", FOLD_KEY.map(|c| format!("ifnull({c}, '')")).join(" || '|' || "));
    let group = FOLD_KEY.join(", ");
    let tx = conn.unchecked_transaction()?;
    tx.execute_batch("DROP TABLE IF EXISTS temp.fold; DROP TABLE IF EXISTS temp.fold_rows;")?;
    tx.execute(&format!(
        "CREATE TEMP TABLE fold AS SELECT {key} AS k, MIN(rowid) AS rid, MIN(ts) AS ts, COUNT(*) AS n,
             machine, session_id, agent_id, project, model, entrypoint, effort, sidechain, turn_origin, fast,
             skill, mcp_server, mcp_tool, cc_version,
             SUM(input) AS input, SUM(cache_read) AS cache_read, SUM(cw5m) AS cw5m, SUM(cw1h) AS cw1h,
             SUM(output) AS output, SUM(thinking) AS thinking, SUM(web_search) AS web_search,
             SUM(web_fetch) AS web_fetch, SUM(cost) AS cost
         FROM requests WHERE ts < ?1 AND rowid <= ?2 GROUP BY {group} HAVING COUNT(*) > 1"),
        rusqlite::params![before, upto],
    )?;
    tx.execute(&format!(
        "CREATE TEMP TABLE fold_rows AS SELECT rowid AS r FROM requests WHERE ts < ?1 AND rowid <= ?2 AND {key} IN (SELECT k FROM fold)"),
        rusqlite::params![before, upto],
    )?;
    let gone = tx.execute("DELETE FROM requests WHERE rowid IN (SELECT r FROM fold_rows)", [])?;
    let made = tx.execute(
        "INSERT INTO requests (rowid, req_id, msg_id, machine, session_id, agent_id, ts, project, model, entrypoint,
             effort, sidechain, turn_origin, input, cache_read, cw5m, cw1h, output, thinking, web_search, web_fetch,
             fast, skill, mcp_server, mcp_tool, tools, cc_version, cost, turn_id)
         SELECT rid, 'day', k, machine, session_id, agent_id, ts, project, model, entrypoint, effort, sidechain,
             turn_origin, input, cache_read, cw5m, cw1h, output, thinking, web_search, web_fetch, fast, skill,
             mcp_server, mcp_tool, NULL, cc_version, cost, NULL FROM fold",
        [],
    )?;
    tx.execute_batch("DROP TABLE temp.fold; DROP TABLE temp.fold_rows;")?;
    tx.commit()?;
    Ok(gone - made)
}

/// Fewer old meter readings, the raw fields of old ones dropped, requests and tool calls older
/// than `detail_days` reduced to daily totals, the database compacted when a good part of it is
/// free. `ships`: this machine sends its rows to a main machine, so only what has reached it
/// (each table's ship watermark) is changed. `settled`: requests at or below this rowid have been
/// here at least `SETTLE_DAYS` (`hourly` keeps the marks), the only ones folded.
pub fn tidy_db(conn: &Connection, now: i64, ships: bool, detail_days: i64, settled: i64) -> Result<Tidied> {
    let mut t = Tidied::default();
    let mark = |tbl: &str| if ships { crate::db::ship_watermark(conn, tbl).unwrap_or(0) } else { i64::MAX };
    // the newest row of a table always stays: SQLite numbers the next row from it, and a table
    // emptied while a machine was idle would start again at 1, below what this machine has marked
    // as sent, so its new rows would never go out
    let below_last = |tbl: &str, upto: i64| upto.min(conn.query_row(&format!("SELECT ifnull(MAX(rowid), 0) - 1 FROM {tbl}"), [], |r| r.get(0)).unwrap_or(0));
    let upto = mark("meter");
    t.raw_cleared = conn.execute(
        "UPDATE meter SET raw_rate_limits = NULL, raw_prompt_cache = NULL
         WHERE ts_ms < ?1 AND rowid <= ?2 AND (raw_rate_limits IS NOT NULL OR raw_prompt_cache IS NOT NULL)",
        rusqlite::params![(now - RAW_DAYS * DAY) * 1000, upto],
    )?;
    // within a window the meter only climbs, so the last reading of each minute keeps its shape;
    // the first of each window keeps where it started (calib reads MIN and MAX per window). Where
    // the plan's limits changed inside a window is kept apart (limit_changes), found long before
    // readings are this old.
    t.meter_thinned = conn.execute(
        "DELETE FROM meter WHERE ts_ms < ?1 AND rowid <= ?2 AND rowid NOT IN (
             SELECT MAX(rowid) FROM meter WHERE ts_ms < ?1 GROUP BY machine, five_reset, week_reset, ts_ms / 60000
             UNION ALL
             SELECT MIN(rowid) FROM meter WHERE ts_ms < ?1 GROUP BY machine, five_reset, week_reset)",
        rusqlite::params![(now - THIN_AFTER_DAYS * DAY) * 1000, upto],
    )?;
    if detail_days > 0 {
        let before = chrono::DateTime::from_timestamp(now - detail_days * DAY, 0)
            .unwrap_or_default()
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        t.requests_folded = fold_requests(conn, &before, below_last("requests", mark("requests").min(settled)))?;
        for tbl in ["tool_outputs", "filter_events", "tool_calls"] {
            t.tool_rows_dropped += conn.execute(&format!("DELETE FROM {tbl} WHERE ts < ?1 AND rowid <= ?2"), rusqlite::params![before, below_last(tbl, mark(tbl))])?;
        }
    }
    // rows made smaller leave part-filled pages rather than free ones: compact after a big
    // clean-up too, not only when whole pages are free
    let (total, free) = db_bytes(conn);
    if t.raw_cleared + t.meter_thinned + t.requests_folded + t.tool_rows_dropped >= 5_000 || (free >= 8 << 20 && free * 10 >= total) {
        conn.execute_batch("VACUUM;")?;
        t.vacuumed_bytes = total.saturating_sub(db_bytes(conn).0);
    }
    // and the write-ahead log back to nothing (a busy reader just leaves it for tomorrow)
    let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
    Ok(t)
}

/// Backups Quotavore made of a file before changing it (`<file>.quotavore-backup-<when>`, and the
/// `tokenhog-backup` and `wmta-backup` ones of its earlier names): the newest few stay, and any from the last month.
pub fn prune_backups_in(dir: &Path, now: i64) -> usize {
    let mut by: HashMap<String, Vec<(String, PathBuf, i64)>> = HashMap::new();
    for p in children(dir) {
        let n = name(&p).to_owned();
        let Some((base, _)) = [".quotavore-backup-", ".tokenhog-backup-", ".wmta-backup-"].iter().find_map(|m| n.split_once(m)) else { continue };
        let Ok(m) = fs::symlink_metadata(&p) else { continue };
        if m.is_file() {
            by.entry(base.to_owned()).or_default().push((n.clone(), p, mtime(&m)));
        }
    }
    let mut removed = 0;
    for (_, mut v) in by {
        v.sort_by(|a, b| b.2.cmp(&a.2).then(b.0.cmp(&a.0)));
        for (_, p, t) in v.into_iter().skip(BACKUPS_KEPT) {
            if now - t >= BACKUP_DAYS * DAY && fs::remove_file(&p).is_ok() {
                removed += 1;
            }
        }
    }
    removed
}

/// What the Machines page shows for this machine, from the agent's last scan (`storage.json`).
pub fn summary() -> Option<Value> {
    let v: Value = serde_json::from_slice(&paths::read_regular(&paths::quotavore_home().join("storage.json"), 1 << 16).ok()?).ok()?;
    let at = v.get("at")?.as_i64()?;
    (chrono::Utc::now().timestamp() - at < 2 * DAY).then_some(v)
}

/// The numbers another machine may send about its disk use: plain counts, nothing else.
pub fn plausible_summary(v: &Value) -> Option<Value> {
    let n = |k: &str| v.get(k).and_then(Value::as_u64).filter(|&x| x < 1 << 50);
    let sessions: Vec<Value> = v.get("sessions").and_then(Value::as_array).into_iter().flatten().take(SESSIONS_SHARED).filter_map(|x| {
        let m = |k: &str| x.get(k).and_then(Value::as_u64).filter(|&b| b < 1 << 50);
        let id = x.get("id").and_then(Value::as_str).filter(|i| looks_like_session(i))?;
        Some(json!({
            "id": id, "total": m("total")?, "transcript": m("transcript")?, "subagents": m("subagents")?,
            "outputs": m("outputs")?, "checkpoints": m("checkpoints")?,
            "used": x.get("used").and_then(Value::as_i64).filter(|&t| t > 0)?,
            "running": x.get("running").and_then(Value::as_bool).unwrap_or(false),
        }))
    }).collect();
    Some(json!({
        "claude": n("claude")?, "cleanable": n("cleanable")?, "quotavore": n("quotavore")?,
        "at": v.get("at").and_then(Value::as_i64).filter(|&t| t > 0)?,
        // from 0.10.2 on; null from older machines
        "reclaimable": n("reclaimable"), "free": n("free"), "disk": n("disk"),
        "sessions": sessions,
    }))
}

/// Keep `r` as this machine's summary (`storage.json`), for the Machines page, the main screen's
/// disk notice and the main machine. The agent does once an hour, the app after each look or clean.
pub fn save_summary(r: &Report) {
    // sizes and ids only: which session is which, the main machine knows already
    let biggest: Vec<Value> = r.sessions.iter().take(SESSIONS_SHARED).map(|x| json!({
        "id": x.id, "total": x.total, "transcript": x.transcript, "subagents": x.subagents,
        "outputs": x.outputs, "checkpoints": x.checkpoints, "used": x.used, "running": x.running,
    })).collect();
    let sum = json!({
        "at": r.at, "claude": r.claude_bytes, "cleanable": r.cleanable_bytes, "quotavore": r.quotavore_bytes,
        "reclaimable": r.reclaimable_bytes, "free": r.disk_free, "disk": r.disk_total, "sessions": biggest,
    });
    let _ = crate::config::write_atomic(&paths::quotavore_home().join("storage.json"), sum.to_string().as_bytes(), Some(0o600));
}

/// The agent, once an hour: the summary (`save_summary`); once a day, the upkeep.
pub fn hourly(conn: &Connection, now: i64, ships: bool) {
    let home = paths::quotavore_home();
    save_summary(&scan(Some(conn), None, now));
    let state = home.join("tidy.json");
    let saved = paths::read_regular(&state, 1 << 16).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()).unwrap_or(Value::Null);
    let last = saved.get("at").and_then(Value::as_i64).unwrap_or(0);
    // a day apart, or at once when a good part of the database is free (after an update that
    // dropped data, say)
    let (total, free) = db_bytes(conn);
    if now - last < DAY && !(free >= 8 << 20 && free * 10 >= total) {
        return;
    }
    let detail_days = crate::prefs::Prefs::load().num("history.detail_days") as i64;
    // how far the requests reached at each upkeep: what was here SETTLE_DAYS ago may be folded
    let mut marks: Vec<(i64, i64)> = saved.get("marks").and_then(Value::as_array).into_iter().flatten()
        .filter_map(|m| Some((m.get(0)?.as_i64()?, m.get(1)?.as_i64()?))).collect();
    let settled = marks.iter().filter(|(at, _)| now - at >= SETTLE_DAYS * DAY).map(|m| m.1).max().unwrap_or(0);
    let top: i64 = conn.query_row("SELECT COALESCE(MAX(rowid), 0) FROM requests", [], |r| r.get(0)).unwrap_or(0);
    marks.push((now, top));
    // the newest mark past the wait is all that's needed of the older ones
    let keep_from = marks.iter().rposition(|(at, _)| now - at >= SETTLE_DAYS * DAY).unwrap_or(0);
    marks.drain(..keep_from);
    let mut t = match tidy_db(conn, now, ships, detail_days, settled) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("quotavore agent: database upkeep: {e:#}");
            Tidied::default()
        }
    };
    t.backups_removed = prune_backups_in(&paths::claude_dir(), now);
    t.trash_freed = empty(Some(TRASH_DAYS), now);
    if t.meter_thinned + t.requests_folded + t.tool_rows_dropped + t.backups_removed > 0 || t.vacuumed_bytes + t.trash_freed > 0 {
        eprintln!(
            "quotavore agent: upkeep: {} old meter readings thinned out, {} old requests folded into daily totals, {} old tool calls dropped, database {} MB smaller, {} old settings backups removed, {} MB of old trash emptied",
            t.meter_thinned, t.requests_folded, t.tool_rows_dropped, t.vacuumed_bytes >> 20, t.backups_removed, t.trash_freed >> 20
        );
    }
    let _ = crate::config::write_atomic(&state, json!({ "at": now, "last": t, "marks": marks }).to_string().as_bytes(), Some(0o600));
}

#[cfg(test)]
mod tests {
    use super::*;

    struct T {
        root: PathBuf,
    }
    impl Drop for T {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }
    fn tmp(tag: &str) -> T {
        let root = std::env::temp_dir().join(format!("quotavore-storage-{tag}-{}", crate::wire::hex(&crate::wire::random_bytes::<6>())));
        fs::create_dir_all(&root).unwrap();
        T { root }
    }
    const NOW: i64 = 2_000_000_000;
    fn put(p: &Path, text: &str, days_ago: i64) {
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, text).unwrap();
        let t = std::time::UNIX_EPOCH + std::time::Duration::from_secs((NOW - days_ago * DAY) as u64);
        fs::File::options().write(true).open(p).unwrap().set_modified(t).unwrap();
    }
    fn session(dir: &Path, proj: &str, cwd: &Path, sid: &str, days_ago: i64) {
        let p = dir.join("projects").join(proj);
        put(&p.join(format!("{sid}.jsonl")), &format!("{}\n", json!({ "cwd": cwd, "sessionId": sid })), days_ago);
        put(&p.join(sid).join("tool-results").join("t1.txt"), &"x".repeat(1000), days_ago);
        put(&p.join(sid).join("subagents").join("agent-a.jsonl"), "{}\n", days_ago);
        put(&dir.join("file-history").join(sid).join("f@v1"), &"y".repeat(500), days_ago);
    }
    const S1: &str = "11111111-1111-1111-1111-111111111111";
    const S2: &str = "22222222-2222-2222-2222-222222222222";
    const S3: &str = "33333333-3333-3333-3333-333333333333";
    const S4: &str = "44444444-4444-4444-4444-444444444444";

    fn scan_of<'a>(t: &'a T, dir: &'a Path, live: &[&str], read: &'a dyn Fn(&Path, u64) -> bool) -> Scan<'a> {
        Scan { dir, home: &t.root, temps: vec![t.root.join("tmp")], live: live.iter().map(|s| s.to_string()).collect(), live_since_ms: None, now: NOW, days: None, read }
    }
    fn group<'a>(r: &'a Report, k: Kind) -> &'a Group {
        r.groups.iter().find(|g| g.kind == k.id()).unwrap()
    }

    #[test]
    fn every_session_is_sized_and_an_ended_one_can_go_whatever_its_age() {
        let t = tmp("sessions");
        let dir = t.root.join(".claude");
        let work = t.root.join("work");
        fs::create_dir_all(&work).unwrap();
        session(&dir, "-work", &work, S1, 1); // ended yesterday
        session(&dir, "-work", &work, S2, 0); // ended a moment ago
        session(&dir, "-work", &work, S3, 1); // running
        session(&dir, "-work", &work, S4, 1); // not read to the end
        put(&dir.join("projects/-work").join(S1).join("subagents/agent-b.jsonl"), &"s".repeat(3000), 1);
        let s4 = dir.join("projects/-work").join(format!("{S4}.jsonl"));
        let read = |p: &Path, _: u64| p != s4;
        let r = scan_with(&scan_of(&t, &dir, &[S3], &read));
        assert_eq!(r.sessions.len(), 4);
        let x = &r.sessions[0];
        assert_eq!(x.id, S1, "the biggest first");
        assert_eq!((x.subagents, x.outputs, x.checkpoints), (3003, 1000, 500));
        assert_eq!(x.total, x.transcript + x.subagents + x.outputs + x.checkpoints);
        assert_eq!(x.project.as_deref(), Some("work"));
        let hold = |id: &str| r.sessions.iter().find(|x| x.id == id).unwrap().hold;
        assert_eq!((hold(S1), hold(S2), hold(S3), hold(S4)), (None, Some("just-used"), Some("running"), Some("unread")));
        // none of these is a leftover yet
        assert!(r.groups.iter().all(|g| g.items.is_empty()));

        let ids: Vec<String> = [&S1[..8], S2, S3, S4, "99999999"].iter().map(|s| s.to_string()).collect();
        let c = clean_sessions_in(&scan_of(&t, &dir, &[S3], &read), &ids).unwrap();
        assert_eq!(c.moved, 3, "its transcript, its folder and its checkpoints");
        assert_eq!(c.failed.len(), 4, "{:?}", c.failed);
        assert!(!dir.join("projects/-work").join(format!("{S1}.jsonl")).exists() && !dir.join("file-history").join(S1).exists());
        for id in [S2, S3, S4] {
            assert!(dir.join("projects/-work").join(format!("{id}.jsonl")).exists() && dir.join("file-history").join(id).exists());
        }
        assert!(clean_sessions_in(&scan_of(&t, &dir, &[], &read), &["1111".into()]).is_err(), "too short to be sure");
        let back = undo_in(&dir, c.id.as_deref()).unwrap();
        assert_eq!(back.restored, 3);
        assert!(dir.join("projects/-work").join(S1).join("subagents/agent-b.jsonl").exists());
    }

    #[test]
    fn big_sessions_unused_for_days_are_finished_and_count_once_with_their_leftovers() {
        let t = tmp("finished");
        let dir = t.root.join(".claude");
        let work = t.root.join("work");
        fs::create_dir_all(&work).unwrap();
        // a long transcript, without writing it: a sparse file is as long as it says
        let grow = |sid: &str, days_ago: i64| {
            let p = dir.join("projects/-work").join(format!("{sid}.jsonl"));
            let f = fs::File::options().write(true).open(&p).unwrap();
            f.set_len(FINISHED_MIN_BYTES + 1).unwrap();
            f.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs((NOW - days_ago * DAY) as u64)).unwrap();
        };
        session(&dir, "-work", &work, S1, 20); // big, unused for 20 days: its outputs and checkpoints are leftovers too
        grow(S1, 20);
        session(&dir, "-work", &work, S2, 1); // big, but used yesterday
        grow(S2, 1);
        session(&dir, "-work", &work, S3, 5); // big and quiet, but running
        grow(S3, 5);
        session(&dir, "-work", &work, S4, 16); // quiet for long enough to leave leftovers, but small
        let read = |_: &Path, _: u64| true;
        let r = scan_with(&scan_of(&t, &dir, &[S3], &read));
        assert_eq!(r.finished, [S1]);
        let s1 = r.sessions.iter().find(|x| x.id == S1).unwrap();
        assert_eq!(r.finished_bytes, s1.total);
        assert_eq!(group(&r, Kind::Outputs).items.len(), 2, "S1's and S4's tool outputs");
        // S1's leftovers are inside S1: counted once; S4's are on their own
        let s4_left = group(&r, Kind::Outputs).bytes + group(&r, Kind::Checkpoints).bytes - 1000 - 500;
        assert_eq!(r.reclaimable_bytes, s1.total + s4_left);
        assert!(r.reclaimable_bytes < r.cleanable_bytes + r.finished_bytes);
        assert!(r.disk_free.is_some_and(|f| f > 0) && r.disk_total >= r.disk_free);
    }

    #[test]
    fn another_machine_sends_sizes_and_ids_only() {
        let v = json!({ "claude": 5, "cleanable": 1, "quotavore": 2, "at": 9, "path": "/home/x",
            "sessions": [
                { "id": S1, "total": 10, "transcript": 4, "subagents": 3, "outputs": 2, "checkpoints": 1, "used": 8, "running": true, "project": "/home/x/secret" },
                { "id": "../../etc", "total": 1, "transcript": 1, "subagents": 0, "outputs": 0, "checkpoints": 0, "used": 8 },
                { "id": S2, "total": -1, "transcript": 1, "subagents": 0, "outputs": 0, "checkpoints": 0, "used": 8 },
            ] });
        let p = plausible_summary(&v).unwrap();
        assert!(p.get("path").is_none());
        assert!(p["free"].is_null() && p["reclaimable"].is_null(), "from a machine before 0.10.2");
        let list = p["sessions"].as_array().unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0]["id"], S1);
        assert!(list[0].get("project").is_none());
        assert!(plausible_summary(&json!({ "claude": 5, "cleanable": 1, "quotavore": 2, "at": 9 })).is_some(), "older machines send no list");
    }

    #[test]
    fn leftovers_of_ended_sessions_count_and_running_or_recent_ones_dont() {
        let t = tmp("scan");
        let dir = t.root.join(".claude");
        let work = t.root.join("work");
        fs::create_dir_all(&work).unwrap();
        session(&dir, "-work", &work, S1, 40); // old: everything counts
        session(&dir, "-work", &work, S2, 3); // recent: nothing
        session(&dir, "-work", &work, S3, 40); // old but running
        put(&dir.join("projects/-work/memory/MEMORY.md"), "keep", 90);
        put(&dir.join("skills/big/data.bin"), &"z".repeat(5000), 90);
        put(&dir.join("paste-cache/a.txt"), "pasted", 45);
        put(&dir.join("shell-snapshots/snapshot-zsh-1000-abc.sh"), "export X=1", 20);
        let yes = |_: &Path, _: u64| true;
        let r = scan_with(&scan_of(&t, &dir, &[S3], &yes));
        let sessions = |k| group(&r, k).items.iter().filter_map(|i| i.session.clone()).collect::<Vec<_>>();
        assert_eq!(sessions(Kind::Outputs), vec![S1.to_string()]);
        assert_eq!(sessions(Kind::Checkpoints), vec![S1.to_string()]);
        assert_eq!(sessions(Kind::Old), vec![S1.to_string()]);
        assert_eq!(group(&r, Kind::Pastes).items.len(), 1);
        assert_eq!(group(&r, Kind::Snapshots).items.len(), 1);
        assert!(group(&r, Kind::Gone).items.is_empty(), "the folder is still there");
        // the old session holds its own tool outputs: counted once
        let old = &group(&r, Kind::Old).items[0];
        assert_eq!(r.cleanable_bytes, old.bytes + 6 + 10);
        // never anything of skills or memory
        for g in &r.groups {
            for i in &g.items {
                for p in &i.paths {
                    assert!(!p.starts_with(dir.join("skills")) && !p.to_string_lossy().contains("memory"), "{}", p.display());
                }
            }
        }
        // a younger cut-off for every kind
        let mut s = scan_of(&t, &dir, &[S3], &yes);
        s.days = Some(2);
        assert_eq!(scan_with(&s).groups.iter().find(|g| g.kind == "old-sessions").unwrap().items.len(), 2);
    }

    #[test]
    fn a_project_still_there_stays_whatever_one_of_its_sessions_says() {
        let t = tmp("mixed");
        let dir = t.root.join(".claude");
        let work = t.root.join("work");
        fs::create_dir_all(&work).unwrap();
        let gone = t.root.join("tmp/x");
        let yes = |_: &Path, _: u64| true;
        let nothing = |dir: &Path| {
            let r = scan_with(&scan_of(&t, dir, &[], &yes));
            assert!(group(&r, Kind::Gone).items.is_empty(), "{:?}", group(&r, Kind::Gone).items);
        };
        // one session ran in a folder that is gone, the others in the project
        session(&dir, "-work", &gone, S1, 10);
        session(&dir, "-work", &work, S2, 10);
        session(&dir, "-work", &work, S3, 10);
        for _ in 0..8 {
            nothing(&dir);
        }
        // the only session started elsewhere and moved into the folder the project is named after
        let dir = t.root.join("two");
        let named = project_name(&work.display().to_string());
        session(&dir, &named, &gone, S1, 10);
        let p = dir.join("projects").join(&named).join(format!("{S1}.jsonl"));
        let text = fs::read_to_string(&p).unwrap() + &json!({ "cwd": work }).to_string() + "\n";
        put(&p, &text, 10);
        nothing(&dir);
        // one too long to tell
        let dir = t.root.join("three");
        session(&dir, "-tmp-x", &gone, S1, 10);
        session(&dir, "-tmp-x", &gone, S2, 10);
        put(&dir.join("projects/-tmp-x").join(format!("{S2}.jsonl")), &"x".repeat(300 * 1024), 10);
        nothing(&dir);
    }

    #[test]
    fn a_project_whose_folder_is_gone_goes_whole_but_its_memory_stays() {
        let t = tmp("gone");
        let dir = t.root.join(".claude");
        session(&dir, "-tmp-x", &t.root.join("tmp/x"), S1, 10);
        put(&dir.join("projects/-tmp-x/memory/MEMORY.md"), "keep", 10);
        session(&dir, "-elsewhere", Path::new("/workspaces/app"), S2, 10); // a container's path: not ours to judge
        session(&dir, "-tmp-y", &t.root.join("tmp/y"), S4, 10);
        let yes = |_: &Path, _: u64| true;
        let r = scan_with(&scan_of(&t, &dir, &[], &yes));
        let gone = &group(&r, Kind::Gone).items;
        assert_eq!(gone.len(), 2);
        let x = gone.iter().find(|i| i.project.as_deref() == Some("x")).unwrap();
        assert!(x.paths.iter().all(|p| !p.ends_with("memory")) && x.paths.len() == 2, "{:?}", x.paths);
        let y = gone.iter().find(|i| i.project.as_deref() == Some("y")).unwrap();
        assert_eq!(y.paths, vec![dir.join("projects/-tmp-y")]);
        // a transcript Quotavore hasn't read stays
        let no = |p: &Path, _: u64| !p.to_string_lossy().contains("-tmp-y");
        let r = scan_with(&scan_of(&t, &dir, &[], &no));
        assert_eq!(group(&r, Kind::Gone).items.len(), 1);
        assert_eq!(r.held, 1);
    }

    #[test]
    fn clean_moves_to_the_trash_undo_puts_it_back_and_the_trash_empties() {
        let t = tmp("clean");
        let dir = t.root.join(".claude");
        let work = t.root.join("work");
        fs::create_dir_all(&work).unwrap();
        session(&dir, "-work", &work, S1, 40);
        put(&dir.join("paste-cache/a.txt"), "pasted", 45);
        let yes = |_: &Path, _: u64| true;
        let c = clean_in(&scan_of(&t, &dir, &[], &yes), &LEFTOVERS).unwrap();
        assert_eq!((c.moved, c.failed.len()), (3, 0), "{c:?}");
        assert!(!dir.join("projects/-work").join(S1).join("tool-results").exists());
        assert!(dir.join("projects/-work").join(format!("{S1}.jsonl")).exists(), "the session itself stays");
        assert!(!dir.join("file-history").join(S1).exists());
        let trash = list_trash(&dir);
        assert_eq!(trash.len(), 1);
        assert_eq!(trash[0].items, 3);
        // the report leaves the trash out
        let r = scan_with(&scan_of(&t, &dir, &[], &yes));
        assert!(group(&r, Kind::Outputs).items.is_empty());

        // something new where a cleaned folder was: kept in the trash, the rest comes back
        put(&dir.join("paste-cache/a.txt"), "new", 0);
        let u = undo_in(&dir, None).unwrap();
        assert_eq!((u.restored, u.kept.len()), (2, 1));
        assert!(dir.join("projects/-work").join(S1).join("tool-results/t1.txt").exists());
        assert_eq!(fs::read_to_string(dir.join("paste-cache/a.txt")).unwrap(), "new");
        assert_eq!(list_trash(&dir).len(), 1);

        // the week is up
        assert_eq!(empty_in(&dir, Some(TRASH_DAYS), NOW + 3 * DAY), 0);
        assert!(empty_in(&dir, Some(TRASH_DAYS), NOW + 8 * DAY) > 0);
        assert!(list_trash(&dir).is_empty());
    }

    #[test]
    fn only_the_folders_a_scan_looks_in_can_be_moved_or_put_back() {
        let dir = Path::new("/h/.claude");
        assert!(allowed(dir, &dir.join("projects/-x/abc/tool-results")));
        assert!(allowed(dir, &dir.join("paste-cache/a.txt")));
        assert!(!allowed(dir, &dir.join("projects")));
        assert!(!allowed(dir, &dir.join("projects/-x/memory")));
        assert!(!allowed(dir, &dir.join("skills/x")));
        assert!(!allowed(dir, &dir.join("settings.json")));
        assert!(!allowed(dir, &dir.join("projects/../skills/x")));
        assert!(!allowed(dir, Path::new("/etc/passwd")));
        // a planted trash list can't put anything outside
        let t = tmp("planted");
        let d = t.root.join(".claude");
        let b = d.join(TRASH).join("c1");
        put(&b.join("files/0"), "evil", 0);
        fs::write(b.join("meta.json"), r#"{"at":1,"kinds":[]}"#).unwrap();
        fs::write(b.join("moved.ndjson"), format!("{}\n", json!({ "from": t.root.join("outside.txt"), "to": "0" }))).unwrap();
        let u = undo_in(&d, None).unwrap();
        assert_eq!(u.restored, 0);
        assert!(!t.root.join("outside.txt").exists());
    }

    #[test]
    fn only_old_backups_beyond_the_newest_three_go() {
        let t = tmp("backups");
        for (i, days) in [1, 40, 50, 60, 70].iter().enumerate() {
            put(&t.root.join(format!("settings.json.quotavore-backup-2026110{i}-000000")), "{}", *days);
        }
        put(&t.root.join("settings.json.wmta-backup-20261001-000000"), "{}", 80);
        put(&t.root.join("other.json.quotavore-backup-20261001-000000"), "{}", 80);
        put(&t.root.join("settings.json"), "{}", 80);
        assert_eq!(prune_backups_in(&t.root, NOW), 3);
        let left: Vec<String> = children(&t.root).iter().map(|p| name(p).to_owned()).collect();
        assert_eq!(left.len(), 5, "{left:?}");
        assert!(left.contains(&"settings.json".to_owned()) && left.contains(&"other.json.quotavore-backup-20261001-000000".to_owned()));
    }

    #[test]
    fn old_meter_readings_thin_out_but_each_windows_climb_stays() {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(crate::db::SCHEMA).unwrap();
        crate::db::migrate(&c).unwrap();
        let old = (NOW - 20 * DAY) * 1000;
        // 600 readings over 10 minutes in one window, climbing from 10 to 40
        for i in 0..600i64 {
            c.execute("INSERT INTO meter (ts_ms, machine, session_id, five_pct, five_reset, week_pct, week_reset, raw_rate_limits)
                       VALUES (?1, 'm', 's', ?2, 100, 5, 200, '{}')", rusqlite::params![old + i * 1000, 10.0 + i as f64 * 0.05]).unwrap();
        }
        c.execute("INSERT INTO meter (ts_ms, machine, session_id, five_pct, five_reset, raw_rate_limits) VALUES (?1, 'm', 's', 50, 300, '{}')",
                  [NOW * 1000]).unwrap();
        let t = tidy_db(&c, NOW, false, 90, i64::MAX).unwrap();
        // the 10 minutes fall in 11 clock minutes: the last of each stays, and the window's first
        assert_eq!(t.meter_thinned, 600 - 11 - 1);
        let (lo, hi): (f64, f64) = c.query_row("SELECT MIN(five_pct), MAX(five_pct) FROM meter WHERE five_reset = 100", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!((lo, (hi * 100.0).round() / 100.0), (10.0, 39.95));
        let raw: i64 = c.query_row("SELECT COUNT(*) FROM meter WHERE raw_rate_limits IS NOT NULL", [], |r| r.get(0)).unwrap();
        assert_eq!(raw, 1, "only today's reading keeps its raw fields");
        // what hasn't reached the main machine stays as it is
        let c2 = Connection::open_in_memory().unwrap();
        c2.execute_batch(crate::db::SCHEMA).unwrap();
        crate::db::migrate(&c2).unwrap();
        for i in 0..100i64 {
            c2.execute("INSERT INTO meter (ts_ms, machine, five_pct, five_reset, week_reset) VALUES (?1, 'm', 1, 1, 1)", [old + i * 100]).unwrap();
        }
        crate::db::set_ship_watermark(&c2, "meter", 50).unwrap();
        assert_eq!(tidy_db(&c2, NOW, true, 90, i64::MAX).unwrap().meter_thinned, 49);
    }

    #[test]
    fn old_days_fold_into_totals_that_still_add_up() {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(crate::db::SCHEMA).unwrap();
        crate::db::migrate(&c).unwrap();
        let at = |days: i64, min: i64| chrono::DateTime::from_timestamp(NOW - days * DAY + min * 60, 0).unwrap()
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let req = |id: &str, ts: &str, sid: &str, model: &str| {
            c.execute("INSERT INTO requests (req_id, msg_id, machine, session_id, ts, project, model, sidechain, input, cache_read, cw5m, cw1h, output, cost, turn_id, tools)
                       VALUES (?1, 'm', 'mac', ?2, ?3, 'p', ?4, 0, 10, 100, 5, 0, 7, 0.5, 't', 'Read')", rusqlite::params![id, sid, ts, model]).unwrap();
            c.execute("INSERT INTO tool_calls (tool_use_id, session_id, req_id, ts, tool) VALUES (?1, ?2, ?1, ?3, 'Read')", rusqlite::params![id, sid, ts]).unwrap();
            c.execute("INSERT INTO tool_outputs (tool_use_id, session_id, ts, bytes) VALUES (?1, ?2, ?3, 9)", rusqlite::params![id, sid, ts]).unwrap();
        };
        // 100 days ago: three requests in one session on one model, one on another, one in another session
        for i in 0..3 {
            req(&format!("a{i}"), &at(100, i), "s1", "opus");
        }
        req("b", &at(100, 5), "s1", "haiku");
        req("c", &at(100, 6), "s2", "opus");
        // last week: left as it is
        req("d", &at(7, 0), "s1", "opus");
        req("e", &at(7, 1), "s1", "opus");
        let sums = |c: &Connection| c.query_row("SELECT SUM(input), SUM(cache_read), SUM(output), ROUND(SUM(cost), 2), COUNT(DISTINCT session_id) FROM requests",
            [], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?, r.get::<_, f64>(3)?, r.get::<_, i64>(4)?))).unwrap();
        let before = sums(&c);
        let t = tidy_db(&c, NOW, false, 90, i64::MAX).unwrap();
        assert_eq!((t.requests_folded, t.tool_rows_dropped), (2, 10), "a0..a2 became one row; 5 old calls and their outputs went");
        assert_eq!(sums(&c), before, "every total is unchanged");
        let rows: i64 = c.query_row("SELECT COUNT(*) FROM requests", [], |r| r.get(0)).unwrap();
        assert_eq!(rows, 5);
        let (n, turn): (i64, Option<String>) = c.query_row("SELECT input, turn_id FROM requests WHERE req_id = 'day' AND model = 'opus' AND session_id = 's1'",
            [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!((n, turn), (30, None));
        // a late row for a folded day folds in; running again changes nothing else
        req("a9", &at(100, 9), "s1", "opus");
        req("f", &at(7, 2), "s1", "opus"); // (the newest row of all always stays as it is)
        tidy_db(&c, NOW, false, 90, i64::MAX).unwrap();
        assert_eq!(c.query_row("SELECT input FROM requests WHERE req_id = 'day' AND model = 'opus' AND session_id = 's1'", [], |r| r.get::<_, i64>(0)).unwrap(), 40);
        assert_eq!(tidy_db(&c, NOW, false, 90, i64::MAX).unwrap().requests_folded, 0);
        // a machine that ships: only what the main machine has is folded, and the folded row is
        // never above the watermark (so it isn't sent again)
        let c2 = Connection::open_in_memory().unwrap();
        c2.execute_batch(crate::db::SCHEMA).unwrap();
        crate::db::migrate(&c2).unwrap();
        for i in 0..4 {
            c2.execute("INSERT INTO requests (req_id, msg_id, session_id, ts, model, input, cost) VALUES (?1, 'm', 's', ?2, 'opus', 1, 1)",
                       rusqlite::params![format!("r{i}"), at(100, i)]).unwrap();
        }
        crate::db::set_ship_watermark(&c2, "requests", 2).unwrap();
        assert_eq!(tidy_db(&c2, NOW, true, 90, i64::MAX).unwrap().requests_folded, 1);
        let top: i64 = c2.query_row("SELECT MAX(rowid) FROM requests WHERE req_id = 'day'", [], |r| r.get(0)).unwrap();
        assert!(top <= 2);
        assert_eq!(c2.query_row("SELECT COUNT(*), SUM(input) FROM requests", [], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))).unwrap(), (3, 4));
        // 0 keeps everything
        assert_eq!(tidy_db(&c, NOW + 400 * DAY, false, 0, i64::MAX).unwrap().requests_folded, 0);
    }

    #[test]
    fn only_requests_here_for_a_while_are_folded() {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(crate::db::SCHEMA).unwrap();
        crate::db::migrate(&c).unwrap();
        let old = chrono::DateTime::from_timestamp(NOW - 100 * DAY, 0).unwrap().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        for i in 0..4 {
            c.execute("INSERT INTO requests (req_id, msg_id, session_id, ts, model, input, cost) VALUES (?1, 'm', 's', ?2, 'opus', 1, 1)",
                      rusqlite::params![format!("r{i}"), old]).unwrap();
        }
        // a backlog that arrived just now: nothing is folded yet, so a second copy of it would
        // replace these rows rather than add to a folded one
        assert_eq!(tidy_db(&c, NOW, false, 90, 0).unwrap().requests_folded, 0);
        // the first two have been here long enough
        assert_eq!(tidy_db(&c, NOW, false, 90, 2).unwrap().requests_folded, 1);
        assert_eq!(c.query_row("SELECT COUNT(*), SUM(input) FROM requests", [], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))).unwrap(), (3, 4));
    }

    #[test]
    fn a_transcript_read_again_doesnt_count_a_folded_day_twice() {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(crate::db::SCHEMA).unwrap();
        crate::db::migrate(&c).unwrap();
        let now = chrono::Utc::now().timestamp();
        let r = |id: &str, days: i64| crate::transcript::Request {
            req_id: id.into(), msg_id: "m".into(), session_id: "s".into(), model: "opus".into(), input: 10, cost: 1.0,
            ts: chrono::DateTime::from_timestamp(now - days * DAY, 0).unwrap().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            ..Default::default()
        };
        for id in ["a", "b"] {
            crate::db::upsert_request(&c, &r(id, 100), "mac", "", None).unwrap();
        }
        crate::db::upsert_request(&c, &r("x", 2), "mac", "", None).unwrap();
        assert_eq!(tidy_db(&c, now, false, 90, i64::MAX).unwrap().requests_folded, 1);
        crate::db::upsert_request(&c, &r("a", 100), "mac", "", None).unwrap();
        let (n, input): (i64, i64) = c.query_row("SELECT COUNT(*), SUM(input) FROM requests", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!((n, input), (2, 30), "the folded day still counts 20; today's request is added");
    }

    #[test]
    fn row_numbers_a_machine_marked_as_sent_are_never_used_again() {
        // everything old and sent: the newest row stays, so the next one is numbered above it
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(crate::db::SCHEMA).unwrap();
        crate::db::migrate(&c).unwrap();
        let old = chrono::DateTime::from_timestamp(NOW - 100 * DAY, 0).unwrap().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let add = |i: i64| {
            c.execute("INSERT INTO requests (req_id, msg_id, session_id, ts, model, input, cost) VALUES (?1, 'm', 's', ?2, 'opus', 1, 1)", rusqlite::params![format!("r{i}"), old]).unwrap();
            c.execute("INSERT INTO tool_calls (tool_use_id, session_id, req_id, ts, tool) VALUES (?1, 's', ?1, ?2, 'Read')", rusqlite::params![format!("r{i}"), old]).unwrap();
            c.execute("INSERT INTO tool_outputs (tool_use_id, session_id, ts, bytes) VALUES (?1, 's', ?2, 9)", rusqlite::params![format!("r{i}"), old]).unwrap();
        };
        (0..5).for_each(add);
        for t in ["requests", "tool_calls", "tool_outputs"] {
            crate::db::set_ship_watermark(&c, t, 5).unwrap();
        }
        tidy_db(&c, NOW, true, 90, i64::MAX).unwrap();
        add(9);
        for t in ["requests", "tool_calls", "tool_outputs"] {
            let top: i64 = c.query_row(&format!("SELECT MAX(rowid) FROM {t}"), [], |r| r.get(0)).unwrap();
            assert_eq!(top, 6, "{t}");
        }
        // and compacting the database keeps the numbers (SQLite gives a table without an index new ones)
        for t in crate::db::SHIP_TABLES {
            let n: i64 = c.query_row("SELECT COUNT(*) FROM pragma_index_list(?1)", [t], |r| r.get(0)).unwrap();
            assert!(n > 0, "{t} has no index: VACUUM would number its rows again");
        }
    }
}
