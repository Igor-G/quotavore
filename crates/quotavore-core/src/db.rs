use anyhow::Result;
use rusqlite::{params, Connection, OptionalExtension};
use std::path::Path;

use crate::meter::MeterSample;
use crate::transcript::{LimitHit, Request};

pub const SCHEMA: &str = r#"
PRAGMA journal_mode = WAL;
PRAGMA synchronous = NORMAL;

CREATE TABLE IF NOT EXISTS requests (
    req_id TEXT NOT NULL, msg_id TEXT NOT NULL,
    machine TEXT, session_id TEXT, agent_id TEXT, ts TEXT, project TEXT,
    model TEXT, entrypoint TEXT, effort TEXT, sidechain INTEGER, turn_origin TEXT,
    input INTEGER, cache_read INTEGER, cw5m INTEGER, cw1h INTEGER,
    output INTEGER, thinking INTEGER, web_search INTEGER, web_fetch INTEGER,
    fast INTEGER, skill TEXT, mcp_server TEXT, mcp_tool TEXT, tools TEXT,
    cc_version TEXT, cost REAL,
    PRIMARY KEY (req_id, msg_id)
);
CREATE INDEX IF NOT EXISTS requests_ts ON requests(ts);

CREATE TABLE IF NOT EXISTS files (
    path TEXT PRIMARY KEY, offset INTEGER NOT NULL, turn_origin TEXT, updated_at TEXT
);

CREATE TABLE IF NOT EXISTS agents (
    session_id TEXT, agent_id TEXT, agent_type TEXT, description TEXT,
    spawn_depth INTEGER, request_shape TEXT, model TEXT,
    PRIMARY KEY (session_id, agent_id)
);

CREATE TABLE IF NOT EXISTS meter (
    ts_ms INTEGER, machine TEXT, session_id TEXT, model TEXT, effort TEXT,
    five_pct REAL, five_reset INTEGER, week_pct REAL, week_reset INTEGER,
    spend_used REAL, spend_limit REAL, session_cost REAL, ctx_pct REAL,
    cache_warm INTEGER, cache_misses INTEGER, cc_version TEXT,
    raw_rate_limits TEXT, raw_prompt_cache TEXT
);
CREATE INDEX IF NOT EXISTS meter_ts ON meter(ts_ms);
-- the plan's limits changing inside a window (an upgrade, a reset by Anthropic): when, what the
-- window read before, and what it has read since (pct NULL: the window went away). Each machine
-- finds these in its own readings (limits.rs), so they aren't sent anywhere.
CREATE TABLE IF NOT EXISTS limit_changes (
    kind TEXT NOT NULL, resets_at INTEGER NOT NULL, at_ms INTEGER NOT NULL,
    machine TEXT, session_id TEXT, before_pct REAL NOT NULL, pct REAL,
    PRIMARY KEY (kind, resets_at, at_ms)
);
-- Anthropic's temporary offers (more usage for a while, a free limit reset), read from Claude Code's
-- notices (offers.rs) and kept after they end. Each machine reads its own.
CREATE TABLE IF NOT EXISTS offers (
    id TEXT PRIMARY KEY, kind TEXT NOT NULL, from_s INTEGER NOT NULL, until_s INTEGER NOT NULL,
    times REAL, full INTEGER NOT NULL DEFAULT 0, used_at INTEGER
);
-- which notifications about them were sent on this machine
CREATE TABLE IF NOT EXISTS offers_told (id TEXT PRIMARY KEY);
-- how far limits.rs has read the meter table, and what it remembers (one row)
CREATE TABLE IF NOT EXISTS limit_state (
    id INTEGER PRIMARY KEY CHECK (id = 1), rowid_seen INTEGER NOT NULL, clock_ms INTEGER NOT NULL, state TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS limit_hits (
    ts TEXT, session_id TEXT, kind TEXT, status TEXT, resets_at INTEGER, overage TEXT,
    PRIMARY KEY (ts, session_id)
);

-- no longer written (tool_outputs has the same sizes per call); kept so an older machine's
-- batches still import
CREATE TABLE IF NOT EXISTS tool_results (
    session_id TEXT, ts TEXT, bytes INTEGER, sidechain INTEGER,
    PRIMARY KEY (session_id, ts, bytes)
);

CREATE TABLE IF NOT EXISTS live (
    machine TEXT NOT NULL, pid INTEGER NOT NULL, session_id TEXT, cwd TEXT, kind TEXT,
    entrypoint TEXT, status TEXT, updated_at INTEGER, name TEXT, version TEXT,
    PRIMARY KEY (machine, pid)
);

-- hub side
CREATE TABLE IF NOT EXISTS machines (
    machine_id TEXT PRIMARY KEY, name TEXT UNIQUE, key_hex TEXT NOT NULL, os TEXT,
    version TEXT, paired_at INTEGER, last_seen INTEGER, last_ip TEXT
);
CREATE TABLE IF NOT EXISTS pairings (
    pairing_id TEXT PRIMARY KEY, key_hex TEXT NOT NULL, name TEXT,
    created_at INTEGER, expires_at INTEGER, used_at INTEGER
);

-- one row per tool call; insert-only so shipping by rowid never misses an update
CREATE TABLE IF NOT EXISTS tool_calls (
    tool_use_id TEXT PRIMARY KEY, machine TEXT, session_id TEXT, agent_id TEXT,
    req_id TEXT, turn_id TEXT, ts TEXT, tool TEXT, target TEXT, turn_origin TEXT
);
CREATE TABLE IF NOT EXISTS tool_outputs (
    tool_use_id TEXT PRIMARY KEY, session_id TEXT, ts TEXT, bytes INTEGER, images INTEGER,
    is_error INTEGER, sidechain INTEGER, trim INTEGER
);
-- what the output filter hook removed, per tool call (from filter.jsonl)
CREATE TABLE IF NOT EXISTS filter_events (
    tool_use_id TEXT PRIMARY KEY, session_id TEXT, ts TEXT, before INTEGER, after INTEGER, removed TEXT
);
CREATE INDEX IF NOT EXISTS filter_events_ts ON filter_events(ts);
-- what Quotavore's prompt hooks did (kind = coldtrim: gated | passed | reminded)
CREATE TABLE IF NOT EXISTS hook_events (
    ts TEXT NOT NULL, session_id TEXT NOT NULL, kind TEXT NOT NULL, action TEXT, value REAL,
    PRIMARY KEY (ts, session_id, kind)
);
-- per-day measurements behind fix tracking (local days; closed days are kept, recent ones recomputed)
CREATE TABLE IF NOT EXISTS daily (
    day TEXT NOT NULL, key TEXT NOT NULL, value REAL, computed_at INTEGER,
    PRIMARY KEY (day, key)
);
-- prompts that start a turn: typed, peer message, task notification, schedule, compaction
CREATE TABLE IF NOT EXISTS turns (
    session_id TEXT NOT NULL, prompt_id TEXT NOT NULL, machine TEXT, ts TEXT, origin TEXT,
    scheduled_task TEXT, is_meta INTEGER, compact INTEGER,
    PRIMARY KEY (session_id, prompt_id)
);

-- what identifies a session and what it is doing: kind = title | ai_title | prompt | branch.
-- Insert-only (REPLACE moves a repeated value to the end), latest = highest rowid.
CREATE TABLE IF NOT EXISTS context_items (
    session_id TEXT NOT NULL, ts TEXT NOT NULL, sidechain INTEGER, kind TEXT NOT NULL, name TEXT NOT NULL,
    chars INTEGER, machine TEXT, lines INTEGER,
    PRIMARY KEY (session_id, ts, kind, name)
);
CREATE INDEX IF NOT EXISTS context_items_ts ON context_items(ts);

CREATE TABLE IF NOT EXISTS session_meta (
    session_id TEXT NOT NULL, kind TEXT NOT NULL, value TEXT NOT NULL, machine TEXT,
    PRIMARY KEY (session_id, kind, value)
);

-- agent side: what has been shipped to the hub (rowid watermark per table)
CREATE TABLE IF NOT EXISTS ship_state (tbl TEXT PRIMARY KEY, last_rowid INTEGER NOT NULL);
-- batches sent through the relay that the hub hasn't confirmed yet: where each one left every
-- table's watermark. ship_state moves only when the hub's receipt arrives.
CREATE TABLE IF NOT EXISTS relay_out (batch INTEGER PRIMARY KEY, marks TEXT NOT NULL, sent_at INTEGER NOT NULL);
-- hub: machines that asked to join with the invite (enroll.rs). Each request's one-time key is
-- kept so a copy of a request can't add a second machine; the log shows who joined or was refused.
CREATE TABLE IF NOT EXISTS enroll_seen (machine_pub TEXT PRIMARY KEY, at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS enroll_log (at INTEGER NOT NULL, name TEXT, outcome TEXT NOT NULL, machine_id TEXT);
"#;

/// Schema changes for databases created by older versions, gated by user_version.
pub fn migrate(conn: &Connection) -> Result<()> {
    let v: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if v < 1 {
        conn.execute_batch(
            "DROP TABLE IF EXISTS live_sessions;
             DELETE FROM meter WHERE rowid NOT IN
                 (SELECT MIN(rowid) FROM meter GROUP BY ts_ms, machine, session_id);
             PRAGMA user_version = 1;",
        )?;
    }
    if v < 2 {
        // turn grouping + per-call tool data: re-read every transcript once (upserts make it safe)
        conn.execute_batch(
            "ALTER TABLE requests ADD COLUMN turn_id TEXT;
             ALTER TABLE files ADD COLUMN turn_id TEXT;
             UPDATE files SET offset = 0, turn_origin = NULL;
             PRAGMA user_version = 2;",
        )?;
    }
    if v < 3 {
        // tool_outputs gained `images` (v2 counted base64 bytes); rebuild it from the transcripts
        conn.execute_batch(
            "DROP TABLE IF EXISTS tool_outputs;
             CREATE TABLE tool_outputs (
                 tool_use_id TEXT PRIMARY KEY, session_id TEXT, ts TEXT, bytes INTEGER, images INTEGER,
                 is_error INTEGER, sidechain INTEGER);
             DELETE FROM ship_state WHERE tbl = 'tool_outputs';
             UPDATE files SET offset = 0, turn_origin = NULL, turn_id = NULL;
             PRAGMA user_version = 3;",
        )?;
    }
    if v < 4 {
        // session titles / last prompt / branch: re-read once to pick them up (upserts make it safe)
        conn.execute_batch("UPDATE files SET offset = 0, turn_origin = NULL, turn_id = NULL; PRAGMA user_version = 4;")?;
    }
    if v < 5 {
        // attached context (CLAUDE.md, skills, MCP instructions, hook output): re-read once
        conn.execute_batch("UPDATE files SET offset = 0, turn_origin = NULL, turn_id = NULL; PRAGMA user_version = 5;")?;
    }
    if v < 6 {
        // tool_outputs gained `trim` (what the output filter would remove): re-read once
        let has: bool = conn.prepare("SELECT 1 FROM pragma_table_info('tool_outputs') WHERE name = 'trim'")?.exists([])?;
        if !has {
            conn.execute_batch("ALTER TABLE tool_outputs ADD COLUMN trim INTEGER;")?;
        }
        conn.execute_batch("UPDATE files SET offset = 0, turn_origin = NULL, turn_id = NULL WHERE path NOT LIKE '%filter.jsonl'; PRAGMA user_version = 6;")?;
    }
    if v < 7 {
        // agents gained `task_kind` (gather / build / review, from the task they were given):
        // re-read subagent transcripts once
        let has: bool = conn.prepare("SELECT 1 FROM pragma_table_info('agents') WHERE name = 'task_kind'")?.exists([])?;
        if !has {
            conn.execute_batch("ALTER TABLE agents ADD COLUMN task_kind TEXT;")?;
        }
        conn.execute_batch("UPDATE files SET offset = 0, turn_origin = NULL, turn_id = NULL WHERE path LIKE '%/subagents/%'; PRAGMA user_version = 7;")?;
    }
    if v < 8 {
        // short pairing codes (code.rs): the code itself and wrong guesses against it
        let has: bool = conn.prepare("SELECT 1 FROM pragma_table_info('pairings') WHERE name = 'code'")?.exists([])?;
        if !has {
            conn.execute_batch("ALTER TABLE pairings ADD COLUMN code TEXT; ALTER TABLE pairings ADD COLUMN failures INTEGER NOT NULL DEFAULT 0;")?;
        }
        conn.execute_batch("PRAGMA user_version = 8;")?;
    }
    if v < 9 {
        // the relay: which box a machine is registered in, the last relayed batch imported from
        // it, and the nameplate of a code that works across the internet
        let has = |t: &str, c: &str| -> Result<bool> {
            Ok(conn.prepare(&format!("SELECT 1 FROM pragma_table_info('{t}') WHERE name = '{c}'"))?.exists([])?)
        };
        if !has("machines", "relay_box")? {
            conn.execute_batch("ALTER TABLE machines ADD COLUMN relay_box TEXT; ALTER TABLE machines ADD COLUMN relay_batch INTEGER NOT NULL DEFAULT 0;")?;
        }
        if !has("pairings", "nameplate")? {
            conn.execute_batch("ALTER TABLE pairings ADD COLUMN nameplate INTEGER;")?;
        }
        conn.execute_batch("PRAGMA user_version = 9;")?;
    }
    if v < 10 {
        // how far the hub has read a code's nameplate on the relay: a restart mustn't read (and
        // count) the same wrong guess twice
        let has: bool = conn.prepare("SELECT 1 FROM pragma_table_info('pairings') WHERE name = 'plate_seen'")?.exists([])?;
        if !has {
            conn.execute_batch("ALTER TABLE pairings ADD COLUMN plate_seen INTEGER NOT NULL DEFAULT 0;")?;
        }
        conn.execute_batch("PRAGMA user_version = 10;")?;
    }
    if v < 11 {
        // how far the hub has everything from a machine, per table (JSON): a relayed batch is
        // imported only if it starts within that, so a batch lost on the way is sent again
        // rather than skipped
        let has: bool = conn.prepare("SELECT 1 FROM pragma_table_info('machines') WHERE name = 'ship_marks'")?.exists([])?;
        if !has {
            conn.execute_batch("ALTER TABLE machines ADD COLUMN ship_marks TEXT;")?;
        }
        conn.execute_batch("PRAGMA user_version = 11;")?;
    }
    if v < 12 {
        // which version of the Claude Code plugin each machine runs, and when it last said so
        let has: bool = conn.prepare("SELECT 1 FROM pragma_table_info('machines') WHERE name = 'plugin_version'")?.exists([])?;
        if !has {
            conn.execute_batch("ALTER TABLE machines ADD COLUMN plugin_version TEXT; ALTER TABLE machines ADD COLUMN plugin_at INTEGER;")?;
        }
        conn.execute_batch("PRAGMA user_version = 12;")?;
    }
    if v < 13 {
        // each machine's disk use (sizes only), for the Machines page
        let has: bool = conn.prepare("SELECT 1 FROM pragma_table_info('machines') WHERE name = 'storage'")?.exists([])?;
        if !has {
            conn.execute_batch("ALTER TABLE machines ADD COLUMN storage TEXT;")?;
        }
        conn.execute_batch("PRAGMA user_version = 13;")?;
    }
    if v < 14 {
        // lighter on disk: two indexes the (session_id, ...) ones already cover, and the rows of
        // tool_results, which tool_outputs repeats. The daily tidy compacts the freed pages.
        conn.execute_batch(
            "DROP INDEX IF EXISTS requests_session;
             DROP INDEX IF EXISTS tool_calls_session;
             DELETE FROM tool_results;
             PRAGMA user_version = 14;",
        )?;
    }
    if v < 15 {
        // an update asked for on the main machine (`connect::ask_update`): the release, when, and
        // why the machine said it couldn't install it
        let has: bool = conn.prepare("SELECT 1 FROM pragma_table_info('machines') WHERE name = 'update_to'")?.exists([])?;
        if !has {
            conn.execute_batch("ALTER TABLE machines ADD COLUMN update_to TEXT; ALTER TABLE machines ADD COLUMN update_at INTEGER; ALTER TABLE machines ADD COLUMN update_error TEXT;")?;
        }
        conn.execute_batch("PRAGMA user_version = 15;")?;
    }
    if v < 16 {
        // the plugin Claude Code has installed there, which its sessions run from their next start
        let has: bool = conn.prepare("SELECT 1 FROM pragma_table_info('machines') WHERE name = 'plugin_installed'")?.exists([])?;
        if !has {
            conn.execute_batch("ALTER TABLE machines ADD COLUMN plugin_installed TEXT;")?;
        }
        conn.execute_batch("PRAGMA user_version = 16;")?;
    }
    if v < 17 {
        // prices corrected (models newer than the table, Haiku's price for long prompts), and what
        // older versions kept of commands and URLs beyond the program and the host taken out
        let tx = conn.unchecked_transaction()?;
        reprice(&tx)?;
        clean_targets(&tx)?;
        tx.execute_batch("DELETE FROM daily WHERE day >= date('now', '-30 days'); PRAGMA user_version = 17;")?;
        tx.commit()?;
    }
    if v < 18 {
        // responses without a request id were kept once per block, under each row's own uuid: one
        // row per message (the last, whose output count is complete). And prices of models from
        // other clouds, and of ones older or newer than the table.
        let tx = conn.unchecked_transaction()?;
        let n = tx.execute("UPDATE OR REPLACE requests SET req_id = msg_id WHERE msg_id <> '' AND req_id <> msg_id AND req_id LIKE '________-____-____-____-____________'", [])?;
        if reprice(&tx)? + n > 0 {
            tx.execute_batch("DELETE FROM daily WHERE day >= date('now', '-30 days');")?;
        }
        tx.execute_batch("PRAGMA user_version = 18;")?;
        tx.commit()?;
    }
    // an instruction file's line count, from the text the transcript carries (advise used to
    // open the file by the path in the row, which may come from a container or another
    // machine). Added outside the version ladder: older rows just have none.
    if !conn.prepare("SELECT 1 FROM pragma_table_info('context_items') WHERE name = 'lines'")?.exists([])? {
        conn.execute_batch("ALTER TABLE context_items ADD COLUMN lines INTEGER;")?;
    }
    conn.execute_batch("CREATE INDEX IF NOT EXISTS requests_turn ON requests(session_id, turn_id);")?;
    // per-session "what is it doing" lookups on the dashboard (every 5 s)
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS requests_session_ts ON requests(session_id, ts);
         CREATE INDEX IF NOT EXISTS tool_calls_session_ts ON tool_calls(session_id, ts);")?;
    // one subagent's requests and tool calls (the subagent rules look these up per run:
    // without them a refresh of the recommendations took seconds on long sessions)
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS requests_agent ON requests(session_id, agent_id, ts);
         CREATE INDEX IF NOT EXISTS tool_calls_agent ON tool_calls(session_id, agent_id);")?;
    // how many requests each session made: the forecast behind the status line's tips asks for
    // every session of the last month, on every refresh
    conn.execute_batch("CREATE INDEX IF NOT EXISTS requests_main ON requests(session_id, ts) WHERE sidechain = 0;")?;
    // each window's readings, without going through the whole table (every minute, and every 5 s
    // while the app is open)
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS meter_five ON meter(five_reset, five_pct);
         CREATE INDEX IF NOT EXISTS meter_week ON meter(week_reset, week_pct);")?;
    // retried batches must never double count meter samples
    conn.execute_batch("CREATE UNIQUE INDEX IF NOT EXISTS meter_unique ON meter(ts_ms, machine, session_id);")?;
    Ok(())
}

/// For hot paths that only read (the status line): never creates, migrates or waits long.
pub fn open_ro(path: &Path) -> Result<Connection> {
    let conn = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
    conn.busy_timeout(std::time::Duration::from_millis(200))?;
    Ok(conn)
}

pub fn open(path: &Path) -> Result<Connection> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
        // prompts and machine keys live here: only this user may look inside
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if let Ok(m) = std::fs::metadata(dir) {
                if m.permissions().mode() & 0o077 != 0 && dir == crate::paths::quotavore_home() {
                    let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
                }
            }
        }
    }
    let conn = Connection::open(path)?;
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    conn.execute_batch(SCHEMA)?;
    // the write-ahead log is reused but never shrinks by itself: past a checkpoint, cut it back
    conn.execute_batch("PRAGMA journal_size_limit = 4194304;")?;
    migrate(&conn)?;
    Ok(conn)
}

/// What the invite log shows: the machines that joined, always, and only the latest few refusals,
/// so a burst of strangers' requests can't push a real join out of sight.
pub const RECENT_JOINS: &str =
    "SELECT at, name, outcome FROM (SELECT at, name, outcome FROM enroll_log WHERE outcome = 'joined' ORDER BY at DESC LIMIT 12)
     UNION ALL
     SELECT at, name, outcome FROM (SELECT at, name, outcome FROM enroll_log WHERE outcome <> 'joined' ORDER BY at DESC LIMIT 4)
     ORDER BY at DESC";

// ---- generic sync: agent exports rows, hub imports them ---------------------

/// What a stored request costs at today's list prices. None for a day's requests folded into one
/// row when the price depends on each request's size (their sum can't be priced again), or a row
/// that doesn't say its model.
#[allow(clippy::too_many_arguments)]
fn price_row(req_id: &str, model: &str, input: i64, cache_read: i64, cw5m: i64, cw1h: i64, output: i64, fast: bool) -> Option<f64> {
    if model.is_empty() || (req_id == "day" && crate::pricing::by_size(model)) {
        return None;
    }
    let n = |x: i64| x.max(0) as u64;
    Some(crate::pricing::cost_usd(model, n(input), n(cache_read), n(cw5m), n(cw1h), n(output), fast))
}

/// Price every stored request again from its tokens.
fn reprice(conn: &Connection) -> Result<usize> {
    let mut q = conn.prepare(
        "SELECT rowid, ifnull(req_id, ''), ifnull(model, ''), ifnull(input, 0), ifnull(cache_read, 0), ifnull(cw5m, 0),
                ifnull(cw1h, 0), ifnull(output, 0), ifnull(fast, 0), ifnull(cost, 0.0) FROM requests")?;
    let mut rows = q.query([])?;
    let mut changed = Vec::new();
    while let Some(r) = rows.next()? {
        let Some(new) = price_row(&r.get::<_, String>(1)?, &r.get::<_, String>(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get::<_, i64>(8)? != 0) else { continue };
        let old: f64 = r.get(9)?;
        if (new - old).abs() > 1e-9 * old.abs().max(1.0) {
            changed.push((r.get::<_, i64>(0)?, new));
        }
    }
    let mut up = conn.prepare("UPDATE requests SET cost = ?2 WHERE rowid = ?1")?;
    for (id, cost) in &changed {
        up.execute(rusqlite::params![id, cost])?;
    }
    Ok(changed.len())
}

fn clean_targets(conn: &Connection) -> Result<()> {
    let found: Vec<(String, String)> = conn
        .prepare("SELECT DISTINCT tool, target FROM tool_calls WHERE tool IN ('Bash', 'Monitor', 'WebFetch') AND target IS NOT NULL")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<_, _>>()?;
    for (tool, old) in found {
        let new = crate::transcript::clean_target(&tool, &old);
        if new.as_deref() != Some(old.as_str()) {
            conn.execute("UPDATE tool_calls SET target = ?3 WHERE tool = ?1 AND target = ?2", rusqlite::params![tool, old, new])?;
        }
    }
    Ok(())
}

/// Tables an agent ships to the hub, in order.
pub const SHIP_TABLES: &[&str] =
    &["requests", "meter", "limit_hits", "tool_results", "agents", "tool_calls", "tool_outputs", "turns", "session_meta", "context_items"];

fn columns(conn: &Connection, table: &str) -> Result<Vec<String>> {
    let mut st = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let cols = st.query_map([], |r| r.get::<_, String>(1))?.collect::<Result<Vec<_>, _>>()?;
    Ok(cols)
}

fn to_json(v: rusqlite::types::ValueRef<'_>) -> serde_json::Value {
    use rusqlite::types::ValueRef::*;
    match v {
        Null => serde_json::Value::Null,
        Integer(i) => i.into(),
        Real(f) => f.into(),
        Text(t) => String::from_utf8_lossy(t).into_owned().into(),
        Blob(_) => serde_json::Value::Null,
    }
}

fn to_sql(v: &serde_json::Value) -> rusqlite::types::Value {
    use rusqlite::types::Value as S;
    match v {
        serde_json::Value::Null => S::Null,
        serde_json::Value::Bool(b) => S::Integer(*b as i64),
        serde_json::Value::Number(n) => n.as_i64().map(S::Integer).unwrap_or_else(|| S::Real(n.as_f64().unwrap_or(0.0))),
        serde_json::Value::String(s) => S::Text(s.clone()),
        other => S::Text(other.to_string()),
    }
}

/// Rows of `table` with rowid > `after`, oldest first. Returns (rows, highest rowid).
pub fn export_rows(conn: &Connection, table: &str, after: i64, limit: usize, where_sql: &str)
    -> Result<(Vec<serde_json::Map<String, serde_json::Value>>, i64)> {
    anyhow::ensure!(SHIP_TABLES.contains(&table) || table == "live", "not a shippable table: {table}");
    let cols = columns(conn, table)?;
    // the last prompt names a session on its own machine only: it never leaves it
    let private = if table == "session_meta" { "AND kind <> 'prompt'" } else { "" };
    let sql = format!(
        "SELECT rowid, {} FROM {table} WHERE rowid > ?1 {private} {where_sql} ORDER BY rowid LIMIT ?2",
        cols.join(", ")
    );
    let mut st = conn.prepare(&sql)?;
    let mut rows = st.query(params![after, limit as i64])?;
    let (mut out, mut max) = (Vec::new(), after);
    while let Some(r) = rows.next()? {
        max = max.max(r.get::<_, i64>(0)?);
        let mut m = serde_json::Map::new();
        for (i, c) in cols.iter().enumerate() {
            m.insert(c.clone(), to_json(r.get_ref(i + 1)?));
        }
        out.push(m);
    }
    Ok((out, max))
}

/// The longest text another machine may store in any column. Nothing Quotavore ships is near it;
/// it stops one machine from filling the hub's disk with a few rows.
const MAX_TEXT: usize = 16 * 1024;

fn capped(v: rusqlite::types::Value) -> rusqlite::types::Value {
    match v {
        rusqlite::types::Value::Text(t) if t.len() > MAX_TEXT => {
            let mut end = MAX_TEXT;
            while !t.is_char_boundary(end) {
                end -= 1;
            }
            rusqlite::types::Value::Text(t[..end].to_owned())
        }
        v => v,
    }
}

/// A meter reading from another machine, made safe to count: the hub takes its windows from the
/// newest reset any machine reported, so a reading from the future, a window resetting further
/// ahead than its own length, or a percentage outside 0..100 would take over every machine's
/// meter. Such a reading is dropped (None) or loses the implausible window.
pub fn plausible_meter(obj: &serde_json::Map<String, serde_json::Value>, now_s: i64) -> Option<serde_json::Map<String, serde_json::Value>> {
    let ts_s = obj.get("ts_ms").and_then(serde_json::Value::as_i64)? / 1000;
    if ts_s > now_s + 300 || ts_s <= 0 {
        return None;
    }
    let mut o = obj.clone();
    for (pct, reset, len) in [("five_pct", "five_reset", 5 * 3600), ("week_pct", "week_reset", 7 * 86_400)] {
        let p = o.get(pct).and_then(serde_json::Value::as_f64);
        let r = o.get(reset).and_then(serde_json::Value::as_i64);
        let ok = match (p, r) {
            (None, None) => true,
            (Some(p), Some(r)) => p.is_finite() && (0.0..=100.0).contains(&p) && r > ts_s - 300 && r <= ts_s + len + 300,
            _ => false,
        };
        if !ok {
            o.insert(pct.into(), serde_json::Value::Null);
            o.insert(reset.into(), serde_json::Value::Null);
        }
    }
    Some(o)
}

/// Import rows into `table`. Column names are validated against the real
/// schema (no SQL injection from a paired machine), and any `machine` column
/// is overwritten with the authenticated machine's name (no impersonation).
/// Rows that break a constraint are skipped; other errors fail the import.
pub fn import_rows(conn: &Connection, table: &str, rows: &[serde_json::Value], machine: &str) -> Result<usize> {
    anyhow::ensure!(SHIP_TABLES.contains(&table) || table == "live", "not an importable table: {table}");
    if table == "tool_results" {
        return Ok(0); // an older machine still sends these; nothing reads them any more
    }
    let valid = columns(conn, table)?;
    let verb = if table == "meter" { "INSERT OR IGNORE" } else { "INSERT OR REPLACE" };
    // A machine may replace its own rows only: never one another machine sent (or the hub's).
    // The row already stored under the same key says whose it is: its machine column, or else the
    // machine of its session (the stored session, not the one the incoming row claims).
    let keys: Vec<String> = conn.prepare(&format!("SELECT name FROM pragma_table_info('{table}') WHERE pk > 0 ORDER BY pk"))?
        .query_map([], |r| r.get(0))?.collect::<Result<_, _>>()?;
    let by_key = keys.iter().enumerate().map(|(i, k)| format!("t.{k} = ?{}", i + 1)).collect::<Vec<_>>().join(" AND ");
    let owner_sql = if verb == "INSERT OR IGNORE" || keys.is_empty() {
        None
    } else if valid.iter().any(|c| c == "machine") {
        Some((format!("SELECT t.machine FROM {table} t WHERE {by_key}"), keys.clone()))
    } else if valid.iter().any(|c| c == "session_id") {
        Some((format!("SELECT (SELECT r.machine FROM requests r WHERE r.session_id = t.session_id AND r.machine IS NOT NULL LIMIT 1) FROM {table} t WHERE {by_key}"), keys.clone()))
    } else {
        None
    };
    let mut n = 0;
    let now_s = chrono::Utc::now().timestamp();
    for row in rows {
        let Some(obj) = row.as_object() else { continue };
        let checked;
        // an older machine may still send its prompts: they aren't kept
        if table == "session_meta" && obj.get("kind").and_then(serde_json::Value::as_str) == Some("prompt") {
            continue;
        }
        // session IDs end up in file names and commands: only plain ones (see transcript.rs)
        let sid_ok = match obj.get("session_id") {
            None | Some(serde_json::Value::Null) => true,
            Some(serde_json::Value::String(id)) => id.is_empty() || crate::transcript::valid_session_id(id),
            Some(_) => false,
        };
        if !sid_ok {
            continue;
        }
        let obj = if table == "meter" {
            let Some(o) = plausible_meter(obj, now_s) else { continue };
            checked = o;
            &checked
        } else {
            obj
        };
        if let Some((sql, by)) = &owner_sql {
            let args: Vec<rusqlite::types::Value> = by.iter().map(|k| obj.get(k).map(to_sql).unwrap_or(rusqlite::types::Value::Null)).collect();
            let theirs: Option<Option<String>> = conn.prepare_cached(sql)?.query_row(rusqlite::params_from_iter(args), |r| r.get(0)).optional()?;
            if theirs.flatten().is_some_and(|m| m != machine) {
                continue;
            }
        }
        let mut cols: Vec<&str> = Vec::new();
        let mut vals: Vec<rusqlite::types::Value> = Vec::new();
        for c in &valid {
            if c == "machine" {
                cols.push(c);
                vals.push(rusqlite::types::Value::Text(machine.to_owned()));
            } else if let Some(v) = obj.get(c) {
                cols.push(c);
                vals.push(capped(to_sql(v)));
            }
        }
        if cols.is_empty() {
            continue;
        }
        // worked out here, not taken from the machine: it may run a version with older prices, or
        // one that still sent arguments of commands
        let at = |name: &str| cols.iter().position(|c| *c == name);
        let text = |name: &str| obj.get(name).and_then(serde_json::Value::as_str).unwrap_or("");
        if table == "requests" {
            let int = |name: &str| obj.get(name).and_then(serde_json::Value::as_i64).unwrap_or(0);
            if let (Some(i), Some(cost)) = (at("cost"), price_row(text("req_id"), text("model"), int("input"), int("cache_read"),
                                                                 int("cw5m"), int("cw1h"), int("output"), int("fast") != 0)) {
                vals[i] = rusqlite::types::Value::Real(cost);
            }
        } else if table == "tool_calls" {
            if let Some(i) = at("target").filter(|_| obj.get("target").is_some_and(serde_json::Value::is_string)) {
                vals[i] = crate::transcript::clean_target(text("tool"), text("target"))
                    .map_or(rusqlite::types::Value::Null, |t| capped(rusqlite::types::Value::Text(t)));
            }
        }
        let ph: Vec<String> = (1..=cols.len()).map(|i| format!("?{i}")).collect();
        let sql = format!("{verb} INTO {table} ({}) VALUES ({})", cols.join(", "), ph.join(", "));
        match conn.prepare_cached(&sql)?.execute(rusqlite::params_from_iter(vals)) {
            Ok(k) => n += k,
            // a row that breaks a constraint (a missing key, say) is skipped, not the whole batch:
            // one bad row must not keep the rest of the machine's batch, or other machines', out
            Err(rusqlite::Error::SqliteFailure(e, _)) if e.code == rusqlite::ErrorCode::ConstraintViolation => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(n)
}

pub fn ship_watermark(conn: &Connection, table: &str) -> Result<i64> {
    Ok(conn
        .query_row("SELECT last_rowid FROM ship_state WHERE tbl = ?1", [table], |r| r.get(0))
        .optional()?
        .unwrap_or(0))
}

pub fn set_ship_watermark(conn: &Connection, table: &str, rowid: i64) -> Result<()> {
    conn.execute(
        "INSERT INTO ship_state(tbl, last_rowid) VALUES (?1, ?2)
         ON CONFLICT(tbl) DO UPDATE SET last_rowid = excluded.last_rowid",
        params![table, rowid],
    )?;
    Ok(())
}

/// (offset, current turn origin, current turn id) where the last read stopped.
pub fn file_state(conn: &Connection, path: &str) -> Result<(u64, Option<String>, Option<String>)> {
    // asked for every transcript, every minute
    let row = conn
        .prepare_cached("SELECT offset, turn_origin, turn_id FROM files WHERE path = ?1")?
        .query_row([path], |r| {
            Ok((r.get::<_, i64>(0)? as u64, r.get::<_, Option<String>>(1)?, r.get::<_, Option<String>>(2)?))
        })
        .optional()?;
    Ok(row.unwrap_or((0, None, None)))
}

pub fn set_file_state(conn: &Connection, path: &str, offset: u64, origin: Option<&str>, turn: Option<&str>) -> Result<()> {
    conn.prepare_cached(
        "INSERT INTO files(path, offset, turn_origin, turn_id, updated_at) VALUES (?1, ?2, ?3, ?4, datetime('now'))
         ON CONFLICT(path) DO UPDATE SET offset = excluded.offset, turn_origin = excluded.turn_origin,
             turn_id = excluded.turn_id, updated_at = excluded.updated_at",
    )?
    .execute(params![path, offset as i64, origin, turn])?;
    Ok(())
}

pub fn insert_tool_call(conn: &Connection, t: &crate::transcript::ToolUse, r: &Request, machine: &str,
                        turn: Option<&str>, origin: &str) -> Result<()> {
    if t.id.is_empty() {
        return Ok(());
    }
    conn.prepare_cached("INSERT OR IGNORE INTO tool_calls VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)")?
        .execute(params![t.id, machine, r.session_id, r.agent_id, r.req_id, turn, r.ts, t.name, t.target, origin])?;
    Ok(())
}

pub fn insert_tool_output(conn: &Connection, o: &crate::transcript::ToolOutput, session: &str, ts: &str, side: bool) -> Result<()> {
    conn.prepare_cached(
        "INSERT INTO tool_outputs (tool_use_id, session_id, ts, bytes, images, is_error, sidechain, trim) VALUES (?1,?2,?3,?4,?5,?6,?7,?8)
         ON CONFLICT(tool_use_id) DO UPDATE SET trim = excluded.trim WHERE trim IS NULL")?
        .execute(params![o.id, session, ts, o.bytes as i64, o.images as i64, o.is_error as i64, side as i64, o.trim as i64])?;
    Ok(())
}

pub fn insert_turn(conn: &Connection, t: &crate::transcript::Turn, machine: &str) -> Result<()> {
    let Some(pid) = &t.prompt_id else { return Ok(()) };
    conn.prepare_cached("INSERT OR IGNORE INTO turns VALUES (?1,?2,?3,?4,?5,?6,?7,?8)")?
        .execute(params![t.session_id, pid, machine, t.ts, t.origin, t.scheduled_task, t.is_meta as i64, t.compact as i64])?;
    Ok(())
}

pub fn insert_context_item(conn: &Connection, i: &crate::transcript::ContextItem, machine: &str) -> Result<()> {
    conn.prepare_cached(
        "INSERT OR REPLACE INTO context_items (session_id, ts, sidechain, kind, name, chars, machine, lines) VALUES (?1,?2,?3,?4,?5,?6,?7,?8)")?
        .execute(params![i.session_id, i.ts, i.sidechain, i.kind, i.name, i.chars, machine, i.lines])?;
    Ok(())
}

pub fn insert_session_meta(conn: &Connection, session_id: &str, kind: &str, value: &str, machine: &str) -> Result<()> {
    conn.prepare_cached("INSERT OR REPLACE INTO session_meta VALUES (?1,?2,?3,?4)")?
        .execute(params![session_id, kind, value, machine])?;
    Ok(())
}

/// Upsert keeping the MAX of every counter: if a version ever streams partial
/// usage on early rows, the final (largest) values win and nothing double counts.
pub fn upsert_request(conn: &Connection, r: &Request, machine: &str, origin: &str, turn: Option<&str>) -> Result<()> {
    // a transcript read again from the start (after an upgrade, say): a day the upkeep has
    // already folded into totals (storage::fold_requests) has this request counted
    if r.ts.len() >= 10 && r.ts.as_str() < (chrono::Utc::now() - chrono::Duration::days(30)).to_rfc3339().as_str() {
        let day = &r.ts[..10];
        let folded = conn
            .prepare_cached("SELECT 1 FROM requests WHERE session_id = ?1 AND ts >= ?2 AND ts < ?2 || 'U' AND req_id = 'day' LIMIT 1")?
            .exists(params![r.session_id, day])?;
        if folded {
            return Ok(());
        }
    }
    conn.prepare_cached(
        "INSERT INTO requests (req_id, msg_id, machine, session_id, agent_id, ts, project, model, entrypoint,
             effort, sidechain, turn_origin, input, cache_read, cw5m, cw1h, output, thinking, web_search,
             web_fetch, fast, skill, mcp_server, mcp_tool, tools, cc_version, cost, turn_id)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?23,?24,?25,?26,?27,?28)
         ON CONFLICT(req_id, msg_id) DO UPDATE SET
            turn_id = COALESCE(turn_id, excluded.turn_id), turn_origin = excluded.turn_origin,
            input = max(input, excluded.input), cache_read = max(cache_read, excluded.cache_read),
            cw5m = max(cw5m, excluded.cw5m), cw1h = max(cw1h, excluded.cw1h),
            output = max(output, excluded.output), thinking = max(thinking, excluded.thinking),
            web_search = max(web_search, excluded.web_search), web_fetch = max(web_fetch, excluded.web_fetch),
            cost = max(cost, excluded.cost),
            tools = CASE WHEN excluded.tools <> '' AND instr(tools, excluded.tools) = 0
                         THEN trim(tools || ',' || excluded.tools, ',') ELSE tools END",
    )?
    .execute(params![
        r.req_id, r.msg_id, machine, r.session_id, r.agent_id, r.ts, r.project,
        r.model, r.entrypoint, r.effort, r.sidechain as i64, origin,
        r.input as i64, r.cache_read as i64, r.cw5m as i64, r.cw1h as i64,
        r.output as i64, r.thinking as i64, r.web_search as i64, r.web_fetch as i64,
        r.fast as i64, r.skill, r.mcp_server, r.mcp_tool, r.tools, r.cc_version, r.cost, turn
    ])?;
    Ok(())
}

pub fn insert_limit_hit(conn: &Connection, h: &LimitHit) -> Result<()> {
    conn.prepare_cached("INSERT OR IGNORE INTO limit_hits VALUES (?1,?2,?3,?4,?5,?6)")?
        .execute(params![h.ts, h.session_id, h.kind, h.status, h.resets_at, h.overage])?;
    Ok(())
}

pub fn insert_meter(conn: &Connection, m: &MeterSample) -> Result<()> {
    conn.prepare_cached("INSERT OR IGNORE INTO meter VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18)")?
        .execute(params![
            m.ts_ms, m.machine, m.session_id, m.model, m.effort,
            m.five_pct, m.five_reset, m.week_pct, m.week_reset,
            m.spend_used, m.spend_limit, m.session_cost, m.ctx_pct,
            m.cache_warm.map(|b| b as i64), m.cache_misses, m.cc_version,
            m.raw_rate_limits.as_ref().map(|v| v.to_string()),
            m.raw_prompt_cache.as_ref().map(|v| v.to_string()),
        ])?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub fn upsert_agent(
    conn: &Connection, session: &str, agent: &str, agent_type: Option<&str>, desc: Option<&str>,
    depth: Option<i64>, shape: Option<&str>, model: Option<&str>, task_kind: Option<&str>,
) -> Result<()> {
    conn.prepare_cached(
        "INSERT OR REPLACE INTO agents (session_id, agent_id, agent_type, description, spawn_depth, request_shape, model, task_kind)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8)")?
        .execute(params![session, agent, agent_type, desc, depth, shape, model, task_kind])?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn mem() -> Connection {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(SCHEMA).unwrap();
        migrate(&c).unwrap();
        c
    }

    #[test]
    fn an_older_database_drops_what_nothing_reads() {
        // as 0.10.2 left it: the two covered indexes, and tool_results rows
        let c = mem();
        c.execute_batch(
            "CREATE INDEX requests_session ON requests(session_id);
             CREATE INDEX tool_calls_session ON tool_calls(session_id);
             INSERT INTO tool_results VALUES ('s', '2026-12-01T00:00:00Z', 10, 0);
             PRAGMA user_version = 13;",
        )
        .unwrap();
        migrate(&c).unwrap();
        let n = |sql: &str| c.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap();
        assert_eq!(n("SELECT COUNT(*) FROM sqlite_schema WHERE name IN ('requests_session', 'tool_calls_session')"), 0);
        assert_eq!(n("SELECT COUNT(*) FROM tool_results"), 0);
        // and an older machine's batch still imports, without filling the table again
        let rows = vec![json!({"session_id": "s", "ts": "2026-12-01T00:00:00Z", "bytes": 10, "sidechain": 0})];
        assert_eq!(import_rows(&c, "tool_results", &rows, "m").unwrap(), 0);
        assert_eq!(n("SELECT COUNT(*) FROM tool_results"), 0);
    }

    #[test]
    fn export_import_roundtrip_with_watermark() {
        let a = mem();
        a.execute("INSERT INTO requests(req_id, msg_id, machine, session_id, cost) VALUES ('r1','m1','box','s',1.5),('r2','m2','box','s',2.0)", []).unwrap();
        let (rows, max) = export_rows(&a, "requests", 0, 100, "").unwrap();
        assert_eq!(rows.len(), 2);
        let (none, _) = export_rows(&a, "requests", max, 100, "").unwrap();
        assert!(none.is_empty(), "watermark must exclude shipped rows");

        let hub = mem();
        let vals: Vec<serde_json::Value> = rows.into_iter().map(serde_json::Value::Object).collect();
        assert_eq!(import_rows(&hub, "requests", &vals, "cloud-vm").unwrap(), 2);
        // re-import (lost ack, retry) must not duplicate
        import_rows(&hub, "requests", &vals, "cloud-vm").unwrap();
        let (n, total): (i64, f64) = hub.query_row("SELECT COUNT(*), SUM(cost) FROM requests", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!((n, total), (2, 3.5));
    }

    #[test]
    fn import_cannot_impersonate_or_inject() {
        let hub = mem();
        let evil = vec![json!({
            "req_id": "r", "msg_id": "m", "machine": "main-laptop", "cost": 1.0,
            "cost) VALUES (0); DROP TABLE requests; --": 1
        })];
        import_rows(&hub, "requests", &evil, "cloud-vm").unwrap();
        let m: String = hub.query_row("SELECT machine FROM requests", [], |r| r.get(0)).unwrap();
        assert_eq!(m, "cloud-vm", "machine must come from authentication, not the payload");
        assert!(import_rows(&hub, "machines", &evil, "x").is_err(), "only whitelisted tables");
    }

    #[test]
    fn a_machine_cannot_replace_another_machines_rows() {
        let hub = mem();
        hub.execute("INSERT INTO requests(req_id, msg_id, machine, session_id, cost) VALUES ('r','m','laptop','s1',2.0)", []).unwrap();
        hub.execute("INSERT INTO agents(session_id, agent_id) VALUES ('s1','a1')", []).unwrap();
        // same keys from another machine: left alone
        import_rows(&hub, "requests", &[json!({"req_id": "r", "msg_id": "m", "session_id": "s1", "cost": 0.0})], "intruder").unwrap();
        let (m, c): (String, f64) = hub.query_row("SELECT machine, cost FROM requests", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!((m.as_str(), c), ("laptop", 2.0));
        let n = import_rows(&hub, "agents", &[json!({"session_id": "s1", "agent_id": "a1", "agent_type": "x"})], "intruder").unwrap();
        assert_eq!(n, 0, "the session is laptop's");
        // the owner still updates its own, and anyone adds new ones
        import_rows(&hub, "requests", &[json!({"req_id": "r", "msg_id": "m", "session_id": "s1", "cost": 3.0})], "laptop").unwrap();
        assert_eq!(hub.query_row("SELECT cost FROM requests", [], |r| r.get::<_, f64>(0)).unwrap(), 3.0);
        assert_eq!(import_rows(&hub, "agents", &[json!({"session_id": "s1", "agent_id": "a1"})], "laptop").unwrap(), 1);
        assert_eq!(import_rows(&hub, "requests", &[json!({"req_id": "r2", "msg_id": "m", "session_id": "s2"})], "intruder").unwrap(), 1);
        // a row keyed by something else than its session: the stored row's session decides, not
        // the session the incoming row claims
        hub.execute("INSERT INTO tool_outputs(tool_use_id, session_id) VALUES ('t1','s1')", []).unwrap();
        assert_eq!(import_rows(&hub, "tool_outputs", &[json!({"tool_use_id": "t1", "session_id": "s2"})], "intruder").unwrap(), 0);
        assert_eq!(hub.query_row("SELECT session_id FROM tool_outputs WHERE tool_use_id = 't1'", [], |r| r.get::<_, String>(0)).unwrap(), "s1");
    }

    #[test]
    fn a_row_that_breaks_a_constraint_is_skipped_not_the_batch() {
        let hub = mem();
        // `live.pid` is NOT NULL: the empty row is skipped, the good one kept
        let n = import_rows(&hub, "live", &[json!({}), json!({"pid": 7, "session_id": "s"})], "laptop").unwrap();
        assert_eq!(n, 1);
        assert_eq!(hub.query_row("SELECT machine FROM live", [], |r| r.get::<_, String>(0)).unwrap(), "laptop");
    }

    #[test]
    fn meter_retries_do_not_double_count() {
        let hub = mem();
        let t = chrono::Utc::now().timestamp();
        let s = vec![json!({"ts_ms": t * 1000, "machine": "x", "session_id": "s", "week_pct": 54.0, "week_reset": t + 86_400})];
        import_rows(&hub, "meter", &s, "box").unwrap();
        import_rows(&hub, "meter", &s, "box").unwrap();
        let n: i64 = hub.query_row("SELECT COUNT(*) FROM meter", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 1);
    }

    #[test]
    fn implausible_meter_readings_cant_take_over_the_meter() {
        let hub = mem();
        let t = chrono::Utc::now().timestamp();
        let rows = vec![
            // a window resetting in a year, at 100%: would be "the newest window" for everyone
            json!({"ts_ms": t * 1000, "session_id": "a", "week_pct": 100.0, "week_reset": t + 365 * 86_400}),
            // from the future
            json!({"ts_ms": (t + 86_400) * 1000, "session_id": "b", "five_pct": 10.0, "five_reset": t + 3600}),
            // out of range
            json!({"ts_ms": t * 1000, "session_id": "c", "five_pct": 900.0, "five_reset": t + 3600}),
            // fine
            json!({"ts_ms": t * 1000, "session_id": "d", "week_pct": 20.0, "week_reset": t + 86_400}),
        ];
        assert_eq!(import_rows(&hub, "meter", &rows, "box").unwrap(), 3, "the reading from the future is dropped");
        let w = crate::calib::windows(&hub, t);
        assert_eq!(w.iter().map(|w| (w.name, w.pct)).collect::<Vec<_>>(), vec![("week", 20.0)]);
        // and a prompt row from an older machine isn't kept
        import_rows(&hub, "session_meta", &[json!({"session_id": "s", "kind": "prompt", "value": "secret"}), json!({"session_id": "s", "kind": "title", "value": "t"})], "box").unwrap();
        assert_eq!(hub.query_row("SELECT group_concat(kind) FROM session_meta", [], |r| r.get::<_, String>(0)).unwrap(), "title");
    }

    #[test]
    fn stored_costs_and_commands_are_put_right_once() {
        let c = mem();
        let row = |id: &str, model: &str, input: i64, cost: f64| {
            c.execute("INSERT INTO requests(req_id, msg_id, machine, session_id, ts, model, input, cost) VALUES (?1, ?1, 'm', 's', '2026-12-01T00:00:00Z', ?2, ?3, ?4)",
                      rusqlite::params![id, model, input, cost]).unwrap();
        };
        row("a", "claude-opus-5-6", 1_000_000, 0.01);
        row("day", "claude-haiku-5-5", 1_000_000, 0.02);
        c.execute("INSERT INTO tool_calls(tool_use_id, session_id, tool, target) VALUES ('t', 's', 'Bash', 'mysql -psecret')", []).unwrap();
        c.execute_batch("PRAGMA user_version = 16;").unwrap();
        migrate(&c).unwrap();
        let cost = |id: &str| c.query_row("SELECT cost FROM requests WHERE req_id = ?1", [id], |r| r.get::<_, f64>(0)).unwrap();
        assert_eq!(cost("a"), crate::pricing::cost_usd("claude-opus-5-6", 1_000_000, 0, 0, 0, 0, false));
        assert_eq!(cost("day"), 0.02, "a folded day of a model priced by size stays");
        let t: Option<String> = c.query_row("SELECT target FROM tool_calls", [], |r| r.get(0)).unwrap();
        assert!(!t.unwrap_or_default().contains("secret"));
    }

    #[test]
    fn a_response_kept_once_per_block_becomes_one() {
        let c = mem();
        for (i, (req, msg)) in [("0a1b2c3d-0000-4000-8000-000000000001", "msg_1"), ("0a1b2c3d-0000-4000-8000-000000000002", "msg_1"),
                                ("req_2", "msg_2"), ("0a1b2c3d-0000-4000-8000-000000000003", "")].into_iter().enumerate() {
            c.execute("INSERT INTO requests(req_id, msg_id, machine, session_id, ts, model, output) VALUES (?1, ?2, 'm', 's', '2026-12-01T00:00:00Z', 'claude-opus-5-6', ?3)",
                      rusqlite::params![req, msg, i as i64 + 1]).unwrap();
        }
        c.execute_batch("PRAGMA user_version = 17;").unwrap();
        migrate(&c).unwrap();
        let rows: Vec<(String, i64)> = c.prepare("SELECT req_id, output FROM requests ORDER BY rowid").unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().collect::<Result<_, _>>().unwrap();
        assert_eq!(rows, [("msg_1".into(), 2), ("req_2".into(), 3), ("0a1b2c3d-0000-4000-8000-000000000003".into(), 4)]);
    }

    #[test]
    fn what_an_older_machine_sends_is_priced_and_cleaned_here() {
        let hub = mem();
        import_rows(&hub, "requests", &[json!({"req_id": "r", "msg_id": "m", "session_id": "s", "model": "claude-opus-5-6", "input": 1_000_000, "cost": 99.0})], "box").unwrap();
        assert_eq!(hub.query_row("SELECT cost FROM requests", [], |r| r.get::<_, f64>(0)).unwrap(), crate::pricing::cost_usd("claude-opus-5-6", 1_000_000, 0, 0, 0, 0, false));
        import_rows(&hub, "tool_calls", &[json!({"tool_use_id": "t", "session_id": "s", "tool": "WebFetch", "target": "me:secret@example.com"})], "box").unwrap();
        let t: Option<String> = hub.query_row("SELECT target FROM tool_calls", [], |r| r.get(0)).unwrap();
        assert!(!t.unwrap_or_default().contains("secret"));
    }
}
