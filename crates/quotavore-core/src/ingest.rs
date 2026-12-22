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

/// A spool read to its end is moved aside once it is this big (`ingest_spool`).
pub const SPOOL_ROTATE: u64 = 1 << 20;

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

/// Longest line read. A transcript line is a request or a tool result: far below this. A longer
/// one (a multi-gigabyte line with no newline, say) is passed over without being held in memory.
const MAX_LINE: usize = 16 << 20;

#[derive(Debug, PartialEq)]
enum Next {
    /// end of the file, or a line still being written
    End,
    /// a whole line (in the buffer), this many bytes with its newline
    Line(usize),
    /// a line over the limit: this many bytes passed over (to its newline, or to the end of the
    /// file if it has none yet; then the next read starts mid-line and skips the rest)
    Skipped(usize),
}

/// The next whole line into `buf`, reading at most `max` bytes of it.
fn next_line(rd: &mut impl BufRead, buf: &mut Vec<u8>, max: usize) -> std::io::Result<Next> {
    buf.clear();
    let n = std::io::Read::take(&mut *rd, max as u64).read_until(b'\n', buf)?;
    if buf.last() == Some(&b'\n') {
        return Ok(Next::Line(n));
    }
    if n < max {
        return Ok(Next::End);
    }
    buf.clear();
    buf.shrink_to(64 * 1024);
    Ok(Next::Skipped(n + skip_line(rd)?))
}

/// Pass over the rest of a line, newline included, without keeping it. Returns the bytes passed.
fn skip_line(rd: &mut impl BufRead) -> std::io::Result<usize> {
    let mut skipped = 0;
    loop {
        let avail = rd.fill_buf()?;
        if avail.is_empty() {
            return Ok(skipped);
        }
        if let Some(i) = memchr::memchr(b'\n', avail) {
            rd.consume(i + 1);
            return Ok(skipped + i + 1);
        }
        let l = avail.len();
        rd.consume(l);
        skipped += l;
    }
}

/// Where reading resumes is normally a line start. After an over-long line with no newline yet,
/// it is in the middle of one: pass over the rest of it rather than read a fragment as a line.
fn resume(f: &mut File, offset: u64) -> std::io::Result<bool> {
    if offset == 0 {
        return Ok(false);
    }
    f.seek(SeekFrom::Start(offset - 1))?;
    let mut b = [0u8; 1];
    std::io::Read::read_exact(f, &mut b)?;
    Ok(b[0] != b'\n')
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
        let mid_line = resume(&mut f, offset)?;
        f.seek(SeekFrom::Start(offset))?;
        let mut rd = BufReader::with_capacity(256 << 10, f);
        let tx = self.conn.transaction()?;
        let mut buf = Vec::with_capacity(64 * 1024);
        let mut consumed = offset;
        if mid_line {
            consumed += skip_line(&mut rd)? as u64;
        }
        // skip repeats within this read (last-prompt is rewritten after every turn)
        let mut seen_meta: std::collections::HashMap<&'static str, String> = std::collections::HashMap::new();
        loop {
            let n = match next_line(&mut rd, &mut buf, MAX_LINE)? {
                Next::End => break, // EOF or a line still being written
                Next::Skipped(n) => {
                    consumed += n as u64;
                    continue;
                }
                Next::Line(n) => n,
            };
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
                Line::ToolResult { session_id, ts, sidechain, outputs, .. } => {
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

    /// Pull new status-line samples from the spool into SQLite. A spool read to its end that has
    /// grown past `SPOOL_ROTATE` is moved aside, so the status line starts a new one; the old one is
    /// read once more and deleted when nothing has written to it for a minute (a status line that
    /// opened it just before the move still writes there).
    pub fn ingest_spool(&mut self) -> Result<Stats> {
        let st = self.ingest_spool_at(&paths::meter_spool(), &paths::meter_spool_old(), SPOOL_ROTATE)?;
        // a reading well below the window may say the plan's limits changed
        if st.meter_samples > 0 {
            if let Err(e) = crate::limits::refresh(&self.conn) {
                eprintln!("quotavore agent: limit changes: {e:#}");
            }
        }
        Ok(st)
    }

    fn ingest_spool_at(&mut self, path: &Path, old: &Path, rotate: u64) -> Result<Stats> {
        let (path, old) = (path.to_path_buf(), old.to_path_buf());
        let mut st = self.ingest_meter_file(&old)?;
        let quiet = |p: &Path| fs::symlink_metadata(p).ok().and_then(|m| m.modified().ok())
            .is_some_and(|t| t.elapsed().unwrap_or_default() >= std::time::Duration::from_secs(60));
        if quiet(&old) && fs::remove_file(&old).is_ok() {
            self.conn.execute("DELETE FROM files WHERE path = ?1", [old.to_string_lossy()])?;
        }
        st += self.ingest_meter_file(&path)?;
        let key = path.to_string_lossy().into_owned();
        let len = fs::symlink_metadata(&path).map(|m| m.len()).unwrap_or(0);
        if len >= rotate && fs::symlink_metadata(&old).is_err() && db::file_state(&self.conn, &key)?.0 == len {
            // offsets first: a crash before the move only means reading the spool again, and a
            // sample read twice is ignored (meter_unique)
            let tx = self.conn.transaction()?;
            db::set_file_state(&tx, &old.to_string_lossy(), len, None, None)?;
            db::set_file_state(&tx, &key, 0, None, None)?;
            tx.commit()?;
            if fs::rename(&path, &old).is_err() {
                db::set_file_state(&self.conn, &key, len, None, None)?;
                self.conn.execute("DELETE FROM files WHERE path = ?1", [old.to_string_lossy()])?;
            }
        }
        Ok(st)
    }

    fn ingest_meter_file(&mut self, path: &Path) -> Result<Stats> {
        let mut st = Stats::default();
        let key = path.to_string_lossy().into_owned();
        let Ok(meta) = fs::metadata(path) else { return Ok(st) };
        let (mut offset, _, _) = db::file_state(&self.conn, &key)?;
        if meta.len() < offset {
            offset = 0;
        }
        if meta.len() == offset {
            return Ok(st);
        }
        let mut f = File::open(path)?;
        let mid_line = resume(&mut f, offset)?;
        f.seek(SeekFrom::Start(offset))?;
        let mut rd = BufReader::new(f);
        let tx = self.conn.transaction()?;
        let mut buf = Vec::new();
        let mut consumed = offset;
        if mid_line {
            consumed += skip_line(&mut rd)? as u64;
        }
        loop {
            let n = match next_line(&mut rd, &mut buf, MAX_LINE)? {
                Next::End => break,
                Next::Skipped(n) => {
                    consumed += n as u64;
                    continue;
                }
                Next::Line(n) => n,
            };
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
                Err(e) => eprintln!("quotavore: skipped {}: {e}", f.display()),
            }
        }
        st += self.ingest_spool()?;
        let _ = self.snapshot_live();
        Ok(st)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn a_read_spool_is_moved_aside_and_late_lines_in_it_still_count() {
        let dir = std::env::temp_dir().join(format!("quotavore-spool-{}", crate::wire::hex(&crate::wire::random_bytes::<6>())));
        fs::create_dir_all(&dir).unwrap();
        let (spool, old) = (dir.join("meter.ndjson"), dir.join("meter.ndjson.1"));
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(db::SCHEMA).unwrap();
        db::migrate(&conn).unwrap();
        let mut ing = Ingestor { conn, machine: "m".into(), prompts: false };
        let line = |ts: i64| format!("{}\n", serde_json::json!({ "ts_ms": ts, "machine": "m", "five_pct": 1.0 }));
        let add = |p: &Path, ts: i64| fs::OpenOptions::new().create(true).append(true).open(p).unwrap().write_all(line(ts).as_bytes()).unwrap();
        let count = |ing: &Ingestor| ing.conn.query_row("SELECT COUNT(*) FROM meter", [], |r| r.get::<_, i64>(0)).unwrap();
        for ts in 1..=20 {
            add(&spool, ts);
        }
        ing.ingest_spool_at(&spool, &old, 100).unwrap();
        assert_eq!(count(&ing), 20);
        assert!(!spool.exists() && old.exists(), "read to the end and big: moved aside");
        // a status line that opened the spool just before the move writes there; a new one starts afresh
        add(&old, 21);
        add(&spool, 22);
        ing.ingest_spool_at(&spool, &old, 100).unwrap();
        assert_eq!(count(&ing), 22);
        assert!(old.exists(), "written to within the minute: kept");
        // a minute of quiet: gone, and nothing is read twice
        let t = std::time::SystemTime::now() - std::time::Duration::from_secs(120);
        fs::File::options().write(true).open(&old).unwrap().set_modified(t).unwrap();
        ing.ingest_spool_at(&spool, &old, 100).unwrap();
        assert!(!old.exists());
        add(&spool, 23);
        ing.ingest_spool_at(&spool, &old, 1 << 20).unwrap();
        assert_eq!(count(&ing), 23);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_over_long_line_is_passed_over_without_being_kept() {
        let data = b"{\"a\":1}\nxxxxxxxxxxxxxxxxxxxx\n{\"b\":2}\nyyyyyyyyyyyyyyyyyyyyyyyy";
        let mut rd = std::io::BufReader::with_capacity(4, &data[..]);
        let mut buf = Vec::new();
        assert_eq!(next_line(&mut rd, &mut buf, 10).unwrap(), Next::Line(8));
        assert_eq!(buf, b"{\"a\":1}\n");
        // 21 bytes with its newline: over the limit of 10, passed over, not kept
        assert_eq!(next_line(&mut rd, &mut buf, 10).unwrap(), Next::Skipped(21));
        assert!(buf.is_empty());
        assert_eq!(next_line(&mut rd, &mut buf, 10).unwrap(), Next::Line(8));
        // an over-long line with no newline yet: passed over to the end
        assert_eq!(next_line(&mut rd, &mut buf, 10).unwrap(), Next::Skipped(24));
        assert_eq!(next_line(&mut rd, &mut buf, 10).unwrap(), Next::End);
        // a short line still being written waits
        let mut rd = std::io::BufReader::new(&b"{\"c\""[..]);
        assert_eq!(next_line(&mut rd, &mut buf, 10).unwrap(), Next::End);
    }

    #[test]
    fn a_transcript_line_over_the_limit_is_skipped_and_the_offset_moves_on() {
        let dir = std::env::temp_dir().join(format!("th-longline-{}", crate::wire::hex(&crate::wire::random_bytes::<6>())));
        std::fs::create_dir_all(&dir).unwrap();
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(db::SCHEMA).unwrap();
        db::migrate(&conn).unwrap();
        let mut ing = Ingestor { conn, machine: "m".into(), prompts: false };
        let path = dir.join("s.jsonl");
        let meta = r#"{"type":"custom-title","customTitle":"after the long line","sessionId":"s1"}"#;
        // a line just over the limit, with no newline yet
        let mut f = std::fs::File::create(&path).unwrap();
        f.write_all(br#"{"type":"user","sessionId":"s1","message":{"content":""#).unwrap();
        f.write_all(&vec![b'x'; MAX_LINE]).unwrap();
        f.flush().unwrap();
        let len = std::fs::metadata(&path).unwrap().len();
        let st = ing.ingest_transcript(&path).unwrap();
        assert_eq!(st.bytes, len, "the offset moved past it");
        assert_eq!(db::file_state(&ing.conn, &path.to_string_lossy()).unwrap().0, len);
        // the rest of that line arrives, then a normal one: the fragment is passed over, the next line is read
        f.write_all(b"\"}}\n").unwrap();
        f.write_all(meta.as_bytes()).unwrap();
        f.write_all(b"\n").unwrap();
        f.flush().unwrap();
        let st = ing.ingest_transcript(&path).unwrap();
        assert_eq!(st.bytes, 4 + meta.len() as u64 + 1);
        let title: String = ing.conn.query_row("SELECT value FROM session_meta WHERE session_id = 's1' AND kind = 'title'", [], |r| r.get(0)).unwrap();
        assert_eq!(title, "after the long line");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
