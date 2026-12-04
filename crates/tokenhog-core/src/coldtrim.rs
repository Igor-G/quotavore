//! Trim the context when the cache has gone cold.
//!
//! After a break longer than the cache lifetime, the next message re-writes the whole
//! conversation to the cache anyway. Compacting at that moment costs only the summary, and
//! every later message re-reads the summary instead of the whole conversation.
//!
//! Two layers:
//! - **Claude Code's own idle compaction** (`idleCompaction`, v2.1.290+). It compacts a long
//!   conversation about an hour after the last request, on the one-hour cache, from
//!   `CLAUDE_CODE_IDLE_COMPACT_MIN_TOKENS` (default 200,000, floor 100,000). Lowering that
//!   threshold to `coldtrim.min_tokens` is a settings change.
//! - **The gate, for what idle compaction doesn't cover** (the five-minute cache, below its
//!   floor, sessions resumed later): a UserPromptSubmit hook. Hooks can't run /compact, so the
//!   hook stops the first message after the cache expired and says what sending it costs. The
//!   user then runs /compact (or /rewind › Summarize up to here). Sending the same message again
//!   goes through. `coldtrim.mode` = gate | remind (a notice, nothing stopped) | off.

use std::io::Write as _;
use std::path::Path;

use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::calib::iso;
use crate::prefs::Prefs;
use crate::pricing::{self, price_for};

/// A message sent to a session whose cache had expired, with a big context.
#[derive(Debug, Clone)]
pub struct Resume {
    pub session: String,
    pub ts: String,
    pub model: String,
    /// context before the break (tokens)
    pub ctx: f64,
    pub ttl_1h: bool,
    pub idle_s: i64,
    /// later requests in the session until the next compaction
    pub later: usize,
    /// already trimmed: a compaction came between, or the resume wrote far less than the context
    pub compacted: bool,
}

/// Cold resumes of main conversations with at least `min_ctx` tokens, in [from, to).
pub fn resumes(conn: &Connection, from: &str, to: &str, min_ctx: f64) -> anyhow::Result<Vec<Resume>> {
    let mut q = conn.prepare(
        "SELECT session_id, ts, model, input + cache_read + cw5m + cw1h, cw5m + cw1h, cw1h FROM requests
         WHERE sidechain = 0 AND ts >= ?1 AND ts < ?2 ORDER BY session_id, ts")?;
    let rows: Vec<(String, String, String, f64, f64, f64)> = q
        .query_map([from, to], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get::<_, i64>(3)? as f64, r.get::<_, i64>(4)? as f64, r.get::<_, i64>(5)? as f64)))?
        .collect::<Result<_, _>>()?;
    let mut comp: std::collections::HashMap<String, Vec<String>> = Default::default();
    let mut q2 = conn.prepare("SELECT session_id, ts FROM turns WHERE compact = 1 AND ts >= ?1 AND ts < ?2")?;
    for r in q2.query_map([from, to], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?.flatten() {
        comp.entry(r.0).or_default().push(r.1);
    }
    let secs = |t: &str| chrono::DateTime::parse_from_rfc3339(t).map(|d| d.timestamp()).unwrap_or(0);
    let mut out = Vec::new();
    let mut i = 0;
    while i < rows.len() {
        let mut j = i;
        while j < rows.len() && rows[j].0 == rows[i].0 {
            j += 1;
        }
        let s = &rows[i..j];
        let comps = comp.get(&s[0].0).map(Vec::as_slice).unwrap_or(&[]);
        for k in 1..s.len() {
            let (prev, cur) = (&s[k - 1], &s[k]);
            let ttl_1h = prev.5 > 0.0;
            let idle = secs(&cur.1) - secs(&prev.1);
            if prev.3 < min_ctx || idle <= if ttl_1h { 3600 } else { 300 } {
                continue;
            }
            let between = comps.iter().any(|c| c.as_str() > prev.1.as_str() && c.as_str() <= cur.1.as_str());
            let next_comp = comps.iter().find(|c| c.as_str() > cur.1.as_str()).map(String::as_str).unwrap_or("~");
            let later = s[k + 1..].iter().take_while(|r| r.1.as_str() < next_comp).count();
            out.push(Resume {
                session: cur.0.clone(), ts: cur.1.clone(), model: cur.2.clone(), ctx: prev.3, ttl_1h, idle_s: idle, later,
                compacted: between || cur.4 < 0.5 * prev.3,
            });
        }
        i = j;
    }
    Ok(out)
}

/// What compacting at that moment would have saved: the smaller context re-read by each later
/// request (up to `coldtrim.horizon_requests`), less the summary (written as output, then to the cache).
pub fn saving(r: &Resume, p: &Prefs) -> f64 {
    let pr = price_for(&r.model);
    let summary = p.num("coldtrim.summary_tokens");
    let w = if r.ttl_1h { pricing::CACHE_WRITE_1H } else { pricing::CACHE_WRITE_5M };
    let later = (r.later as f64).min(p.num("coldtrim.horizon_requests"));
    let reads = (r.ctx - summary).max(0.0) * pr.cache_read * later / 1e6;
    reads - summary * (pr.output + pr.input * w) / 1e6
}

/// What Claude Code's idle compaction covers: the one-hour cache, from its threshold.
pub fn idle_covers(r: &Resume, threshold: f64) -> bool {
    r.ttl_1h && r.ctx >= threshold
}

// ---- the hook ---------------------------------------------------------------------------

/// The session's state when a prompt is submitted: cold, and how big.
#[derive(Debug, Clone, PartialEq)]
pub struct Cold {
    pub ctx: f64,
    pub ttl_1h: bool,
    pub idle_s: i64,
    pub model: String,
}

pub fn cold(conn: &Connection, sid: &str, now: i64) -> Option<Cold> {
    let (ts, model, ctx, h1): (String, String, i64, i64) = conn
        .query_row(
            "SELECT ts, model, input + cache_read + cw5m + cw1h, cw1h FROM requests
             WHERE session_id = ?1 AND sidechain = 0 ORDER BY ts DESC LIMIT 1",
            [sid],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .ok()?;
    let last = chrono::DateTime::parse_from_rfc3339(&ts).ok()?.timestamp();
    // a compaction since the last request (idle compaction, /compact): nothing left to trim
    let compacted: bool = conn
        .query_row("SELECT 1 FROM turns WHERE session_id = ?1 AND compact = 1 AND ts >= ?2", [sid, &iso(last - 120)], |_| Ok(()))
        .is_ok();
    let ttl_1h = h1 > 0;
    let idle = now - last;
    (!compacted && idle > if ttl_1h { 3600 } else { 300 }).then_some(Cold { ctx: ctx as f64, ttl_1h, idle_s: idle, model })
}

fn money(x: f64) -> String {
    if x >= 10.0 { format!("${x:.0}") } else { format!("${x:.2}") }
}

fn ago(s: i64) -> String {
    if s >= 2 * 86_400 { format!("{} days", s / 86_400) } else if s >= 86_400 { "a day".into() } else if s >= 3600 { format!("{}h", s / 3600) } else { format!("{} min", s / 60) }
}

/// What to say about a cold session: (one line for the notice, the full reason for the gate).
/// `hint`: what to tell /compact to drop (long, short), from the stale outputs (`trim::plan`).
pub fn message(c: &Cold, p: &Prefs, pct_per_usd: Option<f64>, hint: Option<(&str, &str)>) -> (String, String) {
    let pr = price_for(&c.model);
    let w = if c.ttl_1h { pricing::CACHE_WRITE_1H } else { pricing::CACHE_WRITE_5M };
    let rewrite = c.ctx * pr.input * w / 1e6;
    let summary = p.num("coldtrim.summary_tokens");
    let per_msg = (c.ctx - summary).max(0.0) * pr.cache_read / 1e6;
    // with the cache gone, /compact reads the conversation once as uncached input
    let compact = c.ctx * pr.input / 1e6 + summary * pr.output / 1e6;
    let plan = pct_per_usd.map(|r| format!(", ≈{:.1}% of your 5-hour limit", rewrite * r)).unwrap_or_default();
    let k = (c.ctx / 1000.0).round();
    let first = match hint {
        Some((_, short)) => format!("`/compact {short}` first"),
        None => "/compact first".into(),
    };
    let short = format!("Cache expired {} ago: this message re-writes {k}k tokens ({}{plan}). {first} (≈{}) and every later message re-reads ≈{}k instead.",
                        ago(c.idle_s), money(rewrite), money(compact), (summary / 1000.0).round());
    let how = match hint {
        Some((long, _)) => format!("`/compact {long}`"),
        None => "/compact (add what to keep, e.g. `/compact keep the API decisions`)".into(),
    };
    let long = format!(
        "The cache for this conversation expired {} ago, so this message would re-write all {k}k tokens of it ({}{plan}), and every \
         later message would re-read them (≈{} each).\n\n\
         Trim it first: {how} re-reads the conversation once (≈{}) \
         and leaves a ≈{}k summary, or /rewind and pick a message › \"Summarize up to here\" to keep the recent turns word for word. \
         For a new topic, /clear costs nothing.\n\n\
         To continue without trimming, send the same message again within {} minutes.",
        ago(c.idle_s), money(rewrite), money(per_msg), money(compact), (summary / 1000.0).round(), p.num("coldtrim.resend_minutes"));
    (short, long)
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Event {
    pub ts: String,
    pub session_id: String,
    /// gated | passed | reminded | forked
    pub action: String,
    pub ctx: f64,
    pub rewrite_usd: f64,
}

fn log(home: &Path, e: &Event) {
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(home.join("coldtrim.jsonl")) {
        let _ = writeln!(f, "{}", serde_json::to_string(e).unwrap_or_default());
    }
}

/// UserPromptSubmit: the hook JSON in, a block, a notice or nothing out. Never fails the prompt.
pub fn hook(input: &str, p: &Prefs, conn: Option<&Connection>, home: &Path, now: i64) -> Option<String> {
    let mode = p.choice("coldtrim.mode");
    if mode == "off" {
        return None;
    }
    let v: Value = serde_json::from_str(input).ok()?;
    let sid = v.get("session_id").and_then(Value::as_str)?;
    let c = cold(conn?, sid, now)?;
    if c.ctx < p.num("coldtrim.min_tokens") {
        return None;
    }
    // what's stale, and whether compacting pays over the requests this session will likely make
    let plan = conn.and_then(|conn| crate::trim::plan(conn, sid, false, now, p));
    let more = plan.as_ref().and_then(|pl| pl.forecast.more_requests);
    if more.is_some_and(|m| !crate::trim::cold_compact_pays(c.ctx, &c.model, c.ttl_1h, m.min(p.num("coldtrim.horizon_requests")), p)) {
        return None;
    }
    let hint = plan.as_ref().and_then(|pl| Some((pl.hint.as_deref()?, pl.hint_short.as_deref()?)));
    let pct = crate::guard::point_price().filter(|x| *x > 0.0).map(|x| 1.0 / x);
    let (short, mut long) = message(&c, p, pct, hint);
    // a copy without the stale outputs keeps everything else word for word
    let offer = plan.as_ref().and_then(crate::trim::offer_in);
    let pr = price_for(&c.model);
    let rewrite = c.ctx * pr.input * if c.ttl_1h { pricing::CACHE_WRITE_1H } else { pricing::CACHE_WRITE_5M } / 1e6;
    let ev = |action: &str| Event { ts: iso(now), session_id: sid.to_owned(), action: action.into(), ctx: c.ctx, rewrite_usd: rewrite };
    if mode == "remind" {
        log(home, &ev("reminded"));
        return Some(json!({ "systemMessage": short }).to_string());
    }
    // gate: once per cold spell; the same session sending again within the window passes
    let dir = home.join("coldgate");
    let _ = std::fs::create_dir_all(&dir);
    let safe: String = sid.chars().filter(|ch| ch.is_ascii_alphanumeric() || *ch == '-').take(80).collect();
    let mark = dir.join(safe);
    let window = (p.num("coldtrim.resend_minutes") * 60.0) as i64;
    let recent = std::fs::read_to_string(&mark).ok().and_then(|s| s.trim().parse::<i64>().ok()).is_some_and(|t| now - t <= window);
    if recent {
        let _ = std::fs::remove_file(&mark);
        log(home, &ev("passed"));
        return None;
    }
    let _ = std::fs::write(&mark, now.to_string());
    log(home, &ev("gated"));
    if let (Some(o), Some(pl)) = (offer.as_ref(), plan.as_ref()) {
        // made now, so switching is the only step left; the message goes to the clipboard
        let made = p.bool("coldtrim.fork").then(|| crate::smarttrim::fork(sid, &crate::trim::fork_drop(pl)).ok()).flatten();
        let prompt = v.get("prompt").and_then(Value::as_str).unwrap_or("");
        long = match made {
            Some(f) => {
                log(home, &ev("forked"));
                let clip = if !prompt.is_empty() && to_clipboard(prompt) { " (your message is on the clipboard)" } else { "" };
                format!("Tokenhog made a trimmed copy of this conversation: “{}”, the same conversation word for word without {} old \
                         tool outputs (≈{:.0}k tokens fewer, no summary). To switch: /resume, pick “{}” and send your message there{clip}. \
                         This conversation is unchanged.\n\n{long}", f.title, f.dropped, f.tokens / 1000.0, f.title)
            }
            None => format!("{long}\n\nOr keep the conversation word for word without {} old tool outputs (≈{:.0}k tokens fewer, \
                             no summary): click ✂ Trim and reopen on this session in the Tokenhog app, or run `! tokenhog trim --fork`, \
                             then /resume and pick the ✂ copy.", o.outputs, o.tokens / 1000.0),
        };
    }
    Some(json!({ "decision": "block", "reason": long }).to_string())
}

/// Put text on the clipboard (macOS); false where that isn't possible.
fn to_clipboard(text: &str) -> bool {
    if cfg!(test) || !cfg!(target_os = "macos") {
        return false;
    }
    use std::io::Write;
    let Ok(mut c) = std::process::Command::new("pbcopy").stdin(std::process::Stdio::piped()).spawn() else { return false };
    let ok = c.stdin.take().is_some_and(|mut s| s.write_all(text.as_bytes()).is_ok());
    c.wait().is_ok_and(|s| s.success()) && ok
}

/// Load new lines of coldtrim.jsonl into `hook_events`.
pub fn ingest_log(conn: &Connection) -> anyhow::Result<usize> {
    let p = crate::paths::tokenhog_home().join("coldtrim.jsonl");
    let Ok(bytes) = std::fs::read(&p) else { return Ok(0) };
    let key = p.display().to_string();
    let offset: i64 = conn.query_row("SELECT offset FROM files WHERE path = ?1", [&key], |r| r.get(0)).unwrap_or(0);
    let start = if (offset as usize) <= bytes.len() { offset as usize } else { 0 };
    let chunk = &bytes[start..];
    let Some(end) = chunk.iter().rposition(|b| *b == b'\n') else { return Ok(0) };
    let mut n = 0;
    for line in chunk[..end].split(|b| *b == b'\n') {
        let Ok(e) = serde_json::from_slice::<Event>(line) else { continue };
        n += conn.execute(
            "INSERT OR IGNORE INTO hook_events (ts, session_id, kind, action, value) VALUES (?1, ?2, 'coldtrim', ?3, ?4)",
            rusqlite::params![e.ts, e.session_id, e.action, e.ctx],
        )?;
    }
    conn.execute(
        "INSERT INTO files (path, offset, updated_at) VALUES (?1, ?2, ?3) ON CONFLICT(path) DO UPDATE SET offset = excluded.offset, updated_at = excluded.updated_at",
        rusqlite::params![key, (start + end + 1) as i64, crate::actions::now_iso()],
    )?;
    Ok(n)
}

pub fn is_ours(cmd: &str) -> bool {
    cmd.contains(" coldcache") && cmd.split(['/', '\\', ' ', '\'', '"']).any(|w| matches!(w, "tokenhog" | "tokenhog.exe"))
}

/// `"<tokenhog>" coldcache`, like the filter hook's command.
pub fn command() -> Option<String> {
    crate::filter::command().map(|c| c.replacen(" filter", " coldcache", 1))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db() -> Connection {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(crate::db::SCHEMA).unwrap();
        crate::db::migrate(&c).unwrap();
        c
    }

    fn req(c: &Connection, id: &str, ts: &str, ctx: i64, write: i64) {
        c.execute(
            "INSERT INTO requests (req_id, msg_id, machine, session_id, ts, model, sidechain, input, cache_read, cw5m, cw1h, cost)
             VALUES (?1, ?1, 'm', 's', ?2, 'claude-opus-5-5', 0, 0, ?3, 0, ?4, 1.0)",
            rusqlite::params![id, ts, ctx - write, write],
        ).unwrap();
    }

    #[test]
    fn cold_resumes_and_their_saving() {
        let c = db();
        req(&c, "a", "2026-11-01T10:00:00.000Z", 300_000, 1000);
        req(&c, "b", "2026-11-01T12:00:00.000Z", 301_000, 300_000); // 2h later: cold, re-written
        for i in 0..60 {
            req(&c, &format!("c{i}"), &format!("2026-11-01T12:{:02}:30.000Z", i.min(59)), 302_000, 1000);
        }
        let r = resumes(&c, "2026-11-01", "2026-11-02", 100_000.0).unwrap();
        assert_eq!(r.len(), 1);
        assert!(r[0].ttl_1h && !r[0].compacted && r[0].later == 60);
        let p = Prefs::default();
        // 280k fewer tokens re-read by 50 requests, less a 20k summary written as output, then to the 1h cache
        let pr = price_for("claude-opus-5-5");
        let want = 280_000.0 * pr.cache_read * 50.0 / 1e6 - 20_000.0 * (pr.output + pr.input * pricing::CACHE_WRITE_1H) / 1e6;
        assert!((saving(&r[0], &p) - want).abs() < 1e-9, "{}", saving(&r[0], &p));
        assert!(idle_covers(&r[0], 200_000.0) && !idle_covers(&r[0], 400_000.0));
    }

    #[test]
    fn the_gate_stops_once_then_lets_the_same_message_through() {
        let c = db();
        req(&c, "a", "2026-11-01T10:00:00.000Z", 300_000, 1000);
        let now = chrono::DateTime::parse_from_rfc3339("2026-11-01T12:00:00Z").unwrap().timestamp();
        let home = std::env::temp_dir().join(format!("tokenhog-test-cold-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        let p = Prefs::default();
        let input = json!({"session_id": "s", "prompt": "go on", "hook_event_name": "UserPromptSubmit"}).to_string();
        let first: Value = serde_json::from_str(&hook(&input, &p, Some(&c), &home, now).expect("gated")).unwrap();
        assert_eq!(first["decision"], "block");
        assert!(first["reason"].as_str().unwrap().contains("/compact"));
        assert!(hook(&input, &p, Some(&c), &home, now + 30).is_none(), "sent again: goes through");
        // warm (10 min later on the 1h cache), small, or after a compaction: nothing
        assert!(hook(&input, &p, Some(&c), &home, now - 6600).is_none());
        let small = Prefs::from_value(json!({"coldtrim.min_tokens": 400000}));
        assert!(hook(&input, &small, Some(&c), &home, now + 9000).is_none());
        c.execute("INSERT INTO turns (session_id, prompt_id, ts, compact) VALUES ('s', 'p', '2026-11-01T11:00:00.000Z', 1)", []).unwrap();
        assert!(hook(&input, &p, Some(&c), &home, now + 9000).is_none(), "already compacted");
        let remind = Prefs::from_value(json!({"coldtrim.mode": "remind"}));
        c.execute("DELETE FROM turns", []).unwrap();
        let r: Value = serde_json::from_str(&hook(&input, &remind, Some(&c), &home, now + 9000).unwrap()).unwrap();
        assert!(r["systemMessage"].as_str().unwrap().starts_with("Cache expired"));
        let log = std::fs::read_to_string(home.join("coldtrim.jsonl")).unwrap();
        assert_eq!(log.lines().count(), 3, "gated, passed, reminded");
        let _ = std::fs::remove_dir_all(&home);
    }
}
