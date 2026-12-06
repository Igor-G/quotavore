//! Incremental ingestion: every file's byte offset is remembered, so after the
//! first backfill only newly appended bytes are ever read. A trailing partial
//! line (still being written) is left for the next pass.

use anyhow::Result;
use rusqlite::Connection;
use serde_json::Value;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use crate::db;
use crate::meter::MeterSample;
use crate::paths;
use crate::transcript::{classify, Line};

#[derive(Default, Debug, Clone, Copy)]
pub struct Stats {
    pub files_seen: usize,
    pub files_read: usize,
    pub bytes: u64,
    pub requests: usize,
    pub meter_samples: usize,
}

impl std::ops::AddAssign for Stats {
    fn add_assign(&mut self, o: Self) {
        self.files_seen += o.files_seen;
        self.files_read += o.files_read;
        self.bytes += o.bytes;
        self.requests += o.requests;
        self.meter_samples += o.meter_samples;
    }
}

pub struct Ingestor {
    pub conn: Connection,
    pub machine: String,
    prompts: bool,
}

/// `<project>/<session>/subagents/agent-<id>.jsonl` -> (session, agent id)
fn subagent_ids(path: &Path) -> Option<(String, String)> {
    let dir = path.parent()?;
    if dir.file_name()? != "subagents" {
        return None;
    }
    let session = dir.parent()?.file_name()?.to_string_lossy().into_owned();
    let stem = path.file_stem()?.to_string_lossy();
    Some((session, stem.strip_prefix("agent-").unwrap_or(&stem).to_owned()))
}

fn walk_jsonl(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let Ok(ft) = e.file_type() else { continue };
        let p = e.path();
        if ft.is_dir() {
            walk_jsonl(&p, out);
        } else if ft.is_file() && p.extension().is_some_and(|x| x == "jsonl") {
            out.push(p);
        }
    }
}

impl Ingestor {
    pub fn open(machine: &str) -> Result<Self> {
        // `"collect_prompts": false` in config.json keeps prompt text out of the database
        let prompts = crate::prefs::bool("collect_prompts");
        Ok(Self { conn: db::open(&paths::db_path())?, machine: machine.to_owned(), prompts })
    }

    fn record_agent_meta(&self, jsonl: &Path, session: &str, agent: &str) {
        let meta = jsonl.with_extension("meta.json");
        let mut bytes = Vec::new();
        // never through a link, and not more than a meta file could be
        let read = paths::open_no_link(&meta).and_then(|f| std::io::Read::read_to_end(&mut std::io::Read::take(f, 1 << 20), &mut bytes));
        if read.is_err() {
            return;
        }
        let Ok(v) = serde_json::from_slice::<Value>(&bytes) else { return };
        let g = |k: &str| v.get(k).and_then(Value::as_str);
        // what it was asked to do (not the prompt itself, which isn't kept)
        let kind = (g("agentType") != Some("fork"))
            .then(|| crate::taskmodel::first_prompt(jsonl))
            .flatten()
            .and_then(|p| crate::taskmodel::classify(g("description").unwrap_or(""), &p))
            .map(|k| k.as_str());
        let _ = db::upsert_agent(
            &self.conn, session, agent, g("agentType"), g("description"),
            v.get("spawnDepth").and_then(Value::as_i64), g("requestShape"), g("pickedEffortModel"), kind,
        );
    }

    /// Read new bytes of one transcript. Returns stats for this file.
    pub fn ingest_transcript(&mut self, path: &Path) -> Result<Stats> {
        let mut st = Stats { files_seen: 1, ..Default::default() };
        let key = path.to_string_lossy().into_owned();
        // never through a symlink: a container that shares its transcripts could point one anywhere
        let len = match fs::symlink_metadata(path) {
            Ok(m) if m.is_file() => m.len(),
            _ => return Ok(st),
        };
        let (mut offset, origin, mut turn) = db::file_state(&self.conn, &key)?;
        let mut origin = origin.unwrap_or_else(|| "human".into());
        if len < offset {
            offset = 0; // rewritten or truncated: start over (upserts make this safe)
            origin = "human".into();
            turn = None;
        }
        if len == offset {
            return Ok(st);
        }

        let sub = subagent_ids(path);
        if let Some((s, a)) = &sub {
            self.record_agent_meta(path, s, a);
            origin = "subagent".into();
        }

        // and checked again on the file actually opened, so it can't be swapped for a link in between
        let Ok(mut f) = paths::open_no_link(path) else { return Ok(st) };
        f.seek(SeekFrom::Start(offset))?;
        let mut rd = BufReader::with_capacity(1 << 20, f);
        let tx = self.conn.transaction()?;
        let mut buf = Vec::with_capacity(64 * 1024);
        let mut consumed = offset;
        // skip repeats within this read (last-prompt is rewritten after every turn)
        let mut seen_meta: std::collections::HashMap<&'static str, String> = std::collections::HashMap::new();
        loop {
            buf.clear();
            let n = rd.read_until(b'\n', &mut buf)?;
            if n == 0 || buf.last() != Some(&b'\n') {
                break; // EOF or a line still being written
            }
            consumed += n as u64;
            match classify(&buf) {
                Line::Request(r) => {
                    db::upsert_request(&tx, &r, &self.machine, &origin, turn.as_deref())?;
                    if let (Some(b), None) = (&r.git_branch, &sub) {
                        if seen_meta.get("branch") != Some(b) {
                            db::insert_session_meta(&tx, &r.session_id, "branch", b, &self.machine)?;
                            seen_meta.insert("branch", b.clone());
                        }
                    }
                    for t in &r.tool_uses {
                        db::insert_tool_call(&tx, t, &r, &self.machine, turn.as_deref(), &origin)?;
                    }
                    st.requests += 1;
                }
                Line::Turn(t) if sub.is_none() => {
                    db::insert_turn(&tx, &t, &self.machine)?;
                    if t.compact {
                        continue; // a boundary inside the current turn, not a new turn
                    }
                    origin = t.origin;
                    if t.prompt_id.is_some() {
                        turn = t.prompt_id;
                    }
                }
                Line::ToolResult { session_id, ts, bytes, sidechain, outputs } => {
                    db::insert_tool_result(&tx, &session_id, &ts, bytes, sidechain)?;
                    for o in &outputs {
                        db::insert_tool_output(&tx, o, &session_id, &ts, sidechain)?;
                    }
                }
                Line::LimitHit(h) => db::insert_limit_hit(&tx, &h)?,
                Line::Context(items) => {
                    for i in &items {
                        db::insert_context_item(&tx, i, &self.machine)?;
                    }
                }
                Line::Meta { session_id, kind, value } if sub.is_none() && (kind != "prompt" || self.prompts) => {
                    if seen_meta.get(kind) != Some(&value) {
                        db::insert_session_meta(&tx, &session_id, kind, &value, &self.machine)?;
                        seen_meta.insert(kind, value);
                    }
                }
                _ => {}
            }
        }
        db::set_file_state(&tx, &key, consumed, Some(&origin), turn.as_deref())?;
        tx.commit()?;
        st.files_read = 1;
        st.bytes = consumed - offset;
        Ok(st)
    }

    /// Pull new status-line samples from the spool into SQLite.
    pub fn ingest_spool(&mut self) -> Result<Stats> {
        let mut st = Stats::default();
        let path = paths::meter_spool();
        let key = path.to_string_lossy().into_owned();
        let Ok(meta) = fs::metadata(&path) else { return Ok(st) };
        let (mut offset, _, _) = db::file_state(&self.conn, &key)?;
        if meta.len() < offset {
            offset = 0;
        }
        if meta.len() == offset {
            return Ok(st);
        }
        let mut f = File::open(&path)?;
        f.seek(SeekFrom::Start(offset))?;
        let mut rd = BufReader::new(f);
        let tx = self.conn.transaction()?;
        let mut buf = Vec::new();
        let mut consumed = offset;
        loop {
            buf.clear();
            let n = rd.read_until(b'\n', &mut buf)?;
            if n == 0 || buf.last() != Some(&b'\n') {
                break;
            }
            consumed += n as u64;
            if let Ok(m) = serde_json::from_slice::<MeterSample>(&buf) {
                db::insert_meter(&tx, &m)?;
                st.meter_samples += 1;
            }
        }
        db::set_file_state(&tx, &key, consumed, None, None)?;
        tx.commit()?;
        Ok(st)
    }

    /// Snapshot `~/.claude/sessions/<pid>.json`: which Claude Code processes run now.
    pub fn snapshot_live(&mut self) -> Result<usize> {
        let tx = self.conn.transaction()?;
        tx.execute("DELETE FROM live WHERE machine = ?1", [&self.machine])?;
        let mut n = 0;
        if let Ok(rd) = fs::read_dir(paths::live_sessions_dir()) {
            for e in rd.flatten() {
                let p = e.path();
                if p.extension().is_none_or(|x| x != "json") {
                    continue;
                }
                let Ok(b) = fs::read(&p) else { continue };
                let Ok(v) = serde_json::from_slice::<Value>(&b) else { continue };
                let g = |k: &str| v.get(k).and_then(Value::as_str).map(str::to_owned);
                let Some(pid) = v.get("pid").and_then(Value::as_i64) else { continue };
                tx.execute(
                    "INSERT OR REPLACE INTO live VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
                    rusqlite::params![
                        self.machine, pid, g("sessionId"), g("cwd"), g("kind"), g("entrypoint"), g("status"),
                        v.get("updatedAt").and_then(Value::as_i64), g("name"), g("version")
                    ],
                )?;
                n += 1;
            }
        }
        tx.commit()?;
        Ok(n)
    }

    /// Full sweep: every transcript (cheap when nothing changed: one stat per file),
    /// the meter spool, and the live-session registry.
    pub fn sweep(&mut self) -> Result<Stats> {
        let mut files = Vec::new();
        for root in paths::transcript_roots() {
            walk_jsonl(&root, &mut files);
        }
        let mut st = Stats::default();
        for f in &files {
            match self.ingest_transcript(f) {
                Ok(s) => st += s,
                Err(e) => eprintln!("tokenhog: skipped {}: {e}", f.display()),
            }
        }
        st += self.ingest_spool()?;
        let _ = self.snapshot_live();
        Ok(st)
    }
}
