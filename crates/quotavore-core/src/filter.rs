//! The output filter: a PostToolUse hook that shortens shell output before Claude sees it.
//!
//! Filtering on the way in is the only context trim that costs nothing: nothing has been
//! cached yet. Removing something later rewrites the cache after it.
//!
//! Rules (each can be switched off in `quotavore config`):
//! - **ansi**: colour and cursor codes;
//! - **progress**: lines redrawn with carriage returns keep their last state, and runs of
//!   progress lines ("Compiling x", "Downloading y") become their first and last line;
//! - **dedupe**: runs of the same line, or the same line with different numbers, become
//!   the first two, a count and the last;
//! - **tests**: passing-test lines from cargo, pytest, jest/vitest and go test are dropped
//!   (failures and the summary stay).
//!
//! The full output is kept for two days at `filtered/<tool_use_id>.txt` and the trimmed
//! output ends with its path, so Claude can read it when it needs to. Every trim is logged
//! to `filter.jsonl` (sizes only), which the agent loads to measure what the filter saved.

use std::io::Write as _;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::{paths, prefs::Prefs};

#[derive(Debug, Clone, Copy)]
pub struct Rules {
    pub ansi: bool,
    pub progress: bool,
    pub dedupe: bool,
    pub tests: bool,
    pub min_chars: usize,
}

impl Rules {
    pub fn from_prefs(p: &Prefs) -> Self {
        Rules {
            ansi: p.bool("filter.ansi"),
            progress: p.bool("filter.progress"),
            dedupe: p.bool("filter.dedupe"),
            tests: p.bool("filter.tests"),
            min_chars: p.num("filter.min_chars") as usize,
        }
    }
    pub fn all() -> Self {
        Rules { ansi: true, progress: true, dedupe: true, tests: true, min_chars: 1500 }
    }
}

#[derive(Debug, Default, Clone, Serialize, Deserialize, PartialEq)]
pub struct Removed {
    /// characters of colour codes
    pub ansi: usize,
    /// progress lines and redraws
    pub progress: usize,
    /// repeated lines
    pub dedupe: usize,
    /// passing tests
    pub tests: usize,
}

impl Removed {
    pub fn lines(&self) -> usize {
        self.progress + self.dedupe + self.tests
    }
    fn say(&self) -> String {
        let mut v = Vec::new();
        if self.tests > 0 { v.push(format!("{} passing tests", self.tests)); }
        if self.dedupe > 0 { v.push(format!("{} repeated lines", self.dedupe)); }
        if self.progress > 0 { v.push(format!("{} progress lines", self.progress)); }
        if self.ansi > 0 { v.push("colour codes".into()); }
        v.join(", ")
    }
}

fn strip_ansi(s: &str) -> (String, usize) {
    if !s.contains('\x1b') {
        return (s.to_owned(), 0);
    }
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if c != '\x1b' {
            out.push(c);
            continue;
        }
        match it.peek() {
            Some('[') => {
                it.next();
                // CSI: parameters, then one final byte in @..~
                for d in it.by_ref() {
                    if ('@'..='~').contains(&d) {
                        break;
                    }
                }
            }
            Some(']') => {
                it.next();
                // OSC: up to BEL or ESC \
                while let Some(d) = it.next() {
                    if d == '\x07' {
                        break;
                    }
                    if d == '\x1b' && it.peek() == Some(&'\\') {
                        it.next();
                        break;
                    }
                }
            }
            Some(_) => {
                it.next();
            }
            None => {}
        }
    }
    let n = s.len() - out.len();
    (out, n)
}

const PROGRESS_WORDS: &[&str] = &[
    "Compiling", "Downloading", "Downloaded", "Fetching", "Resolving", "Checking", "Installing", "Unpacking",
    "Updating", "Building", "Locking", "Adding", "Preparing", "Collecting", "Requirement", "Using", "Extracting",
    "Linking", "Copying", "Generating", "Processing", "Uploading", "Writing", "Pulling", "Waiting", "Verifying",
];

fn progress_word(line: &str) -> Option<&'static str> {
    let w = line.split_whitespace().next()?;
    PROGRESS_WORDS.iter().copied().find(|p| *p == w)
}

/// A bar or a bare percentage: `[=====>   ] 45%`, `45% |████  |`, `12/300`.
fn is_bar(line: &str) -> bool {
    let t = line.trim();
    if t.is_empty() {
        return false;
    }
    let bar = t.chars().filter(|c| matches!(c, '=' | '#' | '█' | '▉' | '▊' | '▋' | '▌' | '▍' | '▎' | '▏' | '░' | '▒' | '▓' | '━' | '─' | '>')).count();
    let digits_pct = t.contains('%') && t.chars().filter(|c| c.is_ascii_digit()).count() >= 1;
    bar >= 8 && digits_pct || (t.len() <= 12 && digits_pct && t.chars().all(|c| c.is_ascii_digit() || c == '%' || c == '.' || c == ' '))
}

/// Commands whose output is data Claude asked for (file contents, query results, diffs,
/// web pages): never filtered, only producers of logs (builds, tests, installs, scripts' logs).
pub fn skips(head: &str) -> bool {
    let tool = crate::subagents::as_tool("Bash", Some(head));
    tool != "Bash"
        || matches!(head.split_whitespace().next().unwrap_or(""),
                    "sqlite3" | "psql" | "mysql" | "duckdb" | "echo" | "printf" | "diff" | "stat" | "file" | "xxd" | "od" | "base64" | "env" | "printenv" | "which" | "pwd" | "date")
}

/// Digits and hex ids become one placeholder: "took 12ms" and "took 9ms" are the same shape.
fn shape(line: &str) -> String {
    if let Some(w) = progress_word(line) {
        return format!("\u{1}{w}");
    }
    let mut out = String::with_capacity(line.len());
    let mut in_num = false;
    for c in line.chars() {
        if c.is_ascii_hexdigit() && (c.is_ascii_digit() || in_num) {
            if !in_num {
                out.push('#');
                in_num = true;
            }
        } else {
            in_num = false;
            out.push(c);
        }
    }
    out
}

/// One passing test, as the common runners print it.
fn passing_test(line: &str) -> bool {
    let t = line.trim_start();
    (t.starts_with("test ") && t.ends_with(" ... ok"))                     // cargo
        || t.ends_with(" PASSED") || t.contains(" PASSED [")               // pytest -v
        || t.starts_with("✓ ") || t.starts_with("√ ") || t.starts_with("✔ ") // jest, vitest, mocha
        || t.starts_with("--- PASS: ") || t.starts_with("=== RUN ") || t.starts_with("=== PAUSE ") || t.starts_with("=== CONT ") // go test -v
        || (t.starts_with("PASS ") && t.split_whitespace().count() <= 4)   // jest file lines
        || t.starts_with("ok ") && t.contains(" - ")                       // TAP
}

fn looks_like_tests(lines: &[&str]) -> bool {
    lines.iter().filter(|l| passing_test(l)).count() >= 5
}

/// Filter one stream. Returns the text and what went.
pub fn apply(text: &str, r: &Rules) -> (String, Removed) {
    let mut rm = Removed::default();
    let mut s = std::borrow::Cow::Borrowed(text);
    if r.ansi {
        let (t, n) = strip_ansi(&s);
        rm.ansi = n;
        s = t.into();
    }
    let mut lines: Vec<String> = Vec::new();
    for raw in s.split('\n') {
        let l = if r.progress && raw.contains('\r') {
            let last = raw.trim_end_matches('\r').rsplit('\r').next().unwrap_or("");
            if raw.matches('\r').count() > 1 {
                rm.progress += 1;
            }
            last.to_owned()
        } else {
            raw.to_owned()
        };
        if r.progress && is_bar(&l) {
            rm.progress += 1;
            continue;
        }
        lines.push(l);
    }
    if r.tests {
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
        if looks_like_tests(&refs) {
            let before = lines.len();
            lines.retain(|l| !passing_test(l));
            rm.tests = before - lines.len();
        }
    }
    if r.dedupe || r.progress {
        let mut out: Vec<String> = Vec::with_capacity(lines.len());
        let mut i = 0;
        while i < lines.len() {
            let sh = shape(&lines[i]);
            let progress = sh.starts_with('\u{1}');
            // numbers may differ only in log-like lines (some words around them); data rows
            // (numbers, separators) must repeat exactly to be folded
            let wordy = sh.chars().filter(|c| c.is_alphabetic()).count() >= 6;
            let mut j = i + 1;
            while j < lines.len() && (if progress || wordy { shape(&lines[j]) == sh } else { lines[j] == lines[i] }) {
                j += 1;
            }
            let run = j - i;
            let on = if progress { r.progress } else { r.dedupe && !lines[i].trim().is_empty() };
            if on && run > 4 {
                out.push(lines[i].clone());
                out.push(lines[i + 1].clone());
                out.push(format!("… {} more like these …", run - 3));
                out.push(lines[j - 1].clone());
                if progress { rm.progress += run - 3 } else { rm.dedupe += run - 3 }
            } else {
                out.extend(lines[i..j].iter().cloned());
            }
            i = j;
        }
        lines = out;
    }
    (lines.join("\n"), rm)
}

/// The size the filter would bring an output down to (for estimates over past outputs).
pub fn filtered_len(text: &str, r: &Rules) -> usize {
    if text.len() < r.min_chars {
        return text.len();
    }
    apply(text, r).0.len()
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Event {
    pub ts: String,
    pub session_id: String,
    pub tool_use_id: String,
    pub before: usize,
    pub after: usize,
    pub removed: Removed,
}


pub fn log_path() -> std::path::PathBuf {
    paths::quotavore_home().join("filter.jsonl")
}

/// The hook: the PostToolUse JSON on stdin in, the replacement (or nothing) out.
/// Never fails the tool call: any problem means no output, so Claude sees the original.
pub fn hook(input: &str, rules: &Rules, home: &std::path::Path) -> Option<String> {
    let v: Value = serde_json::from_str(input).ok()?;
    if v.get("tool_name").and_then(Value::as_str) != Some("Bash") {
        return None;
    }
    let cmd = v.get("tool_input").and_then(|i| i.get("command")).and_then(Value::as_str).unwrap_or("");
    if crate::transcript::shell_head(cmd).is_none_or(|h| skips(&h)) {
        return None;
    }
    let resp = v.get("tool_response")?.as_object()?;
    let stdout = resp.get("stdout").and_then(Value::as_str).unwrap_or("");
    let stderr = resp.get("stderr").and_then(Value::as_str).unwrap_or("");
    let before = stdout.len() + stderr.len();
    if before < rules.min_chars || resp.get("isImage").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    let (out, mut rm) = apply(stdout, rules);
    let (err, rm2) = apply(stderr, rules);
    rm.ansi += rm2.ansi;
    rm.progress += rm2.progress;
    rm.dedupe += rm2.dedupe;
    rm.tests += rm2.tests;
    let after = out.len() + err.len();
    // worth it: a tenth and 300 characters at least
    if before - after < 300 || (after as f64) > before as f64 * 0.9 {
        return None;
    }
    let id = v.get("tool_use_id").and_then(Value::as_str).unwrap_or("x");
    let safe: String = id.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-').take(80).collect();
    let dir = home.join("filtered");
    let _ = std::fs::create_dir_all(&dir);
    let kept = dir.join(format!("{safe}.txt"));
    let full = if stderr.is_empty() { stdout.to_owned() } else { format!("{stdout}\n--- stderr ---\n{stderr}") };
    let note = if std::fs::write(&kept, full).is_ok() {
        format!("\n[quotavore trimmed this output ({}). Full output: {}]", rm.say(), kept.display())
    } else {
        format!("\n[quotavore trimmed this output ({})]", rm.say())
    };
    let mut new = resp.clone();
    if rm.lines() > 0 || rm.ansi > 0 {
        new.insert("stdout".into(), Value::String(out + &note));
        new.insert("stderr".into(), Value::String(err));
    }
    let ev = Event {
        ts: crate::actions::now_iso(),
        session_id: v.get("session_id").and_then(Value::as_str).unwrap_or_default().to_owned(),
        tool_use_id: id.to_owned(),
        before,
        after: after + note.len(),
        removed: rm,
    };
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(home.join("filter.jsonl")) {
        let _ = writeln!(f, "{}", serde_json::to_string(&ev).unwrap_or_default());
    }
    Some(json!({"hookSpecificOutput": {"hookEventName": "PostToolUse", "updatedToolOutput": Value::Object(new)}}).to_string())
}

/// Delete kept full outputs older than two days, and those of trimmed copies that are gone or
/// weren't used for a month (the agent calls this now and then).
pub fn prune_kept() {
    crate::smarttrim::prune_stash(&paths::quotavore_home().join("trimmed"), std::time::SystemTime::now());
    let Ok(rd) = std::fs::read_dir(paths::quotavore_home().join("filtered")) else { return };
    let cutoff = std::time::SystemTime::now() - std::time::Duration::from_secs(2 * 86_400);
    for e in rd.flatten() {
        if e.metadata().and_then(|m| m.modified()).is_ok_and(|t| t < cutoff) {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

/// The whole lines added to a hook's log since it was last read, with the log's key in `files` and
/// how far they reach. Only the new part is read: the logs only grow, and this runs every minute.
pub(crate) fn new_lines(conn: &rusqlite::Connection, p: &std::path::Path) -> Option<(String, Vec<u8>, i64)> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = std::fs::File::open(p).ok()?;
    let len = f.metadata().ok()?.len();
    let key = p.display().to_string();
    let offset: i64 = conn.query_row("SELECT offset FROM files WHERE path = ?1", [&key], |r| r.get(0)).unwrap_or(0);
    let start = u64::try_from(offset).ok().filter(|o| *o <= len).unwrap_or(0);
    if start == len {
        return None;
    }
    f.seek(SeekFrom::Start(start)).ok()?;
    let mut new = Vec::new();
    f.take(len - start).read_to_end(&mut new).ok()?;
    let end = new.iter().rposition(|b| *b == b'\n')?;
    new.truncate(end);
    Some((key, new, start as i64 + end as i64 + 1))
}

/// Load new lines of filter.jsonl into `filter_events`. Returns how many.
pub fn ingest_log(conn: &rusqlite::Connection) -> anyhow::Result<usize> {
    let Some((key, chunk, next)) = new_lines(conn, &log_path()) else { return Ok(0) };
    let mut n = 0;
    for line in chunk.split(|b| *b == b'\n') {
        let Ok(e) = serde_json::from_slice::<Event>(line) else { continue };
        n += conn.execute(
            "INSERT OR IGNORE INTO filter_events (tool_use_id, session_id, ts, before, after, removed) VALUES (?1,?2,?3,?4,?5,?6)",
            rusqlite::params![e.tool_use_id, e.session_id, e.ts, e.before as i64, e.after as i64, serde_json::to_string(&e.removed)?],
        )?;
    }
    conn.execute(
        "INSERT INTO files (path, offset, updated_at) VALUES (?1, ?2, ?3) ON CONFLICT(path) DO UPDATE SET offset = excluded.offset, updated_at = excluded.updated_at",
        rusqlite::params![key, next, crate::actions::now_iso()],
    )?;
    Ok(n)
}

/// The command for the hook: the quotavore command line (see `paths::cli`).
pub fn command() -> Option<String> {
    let cli = crate::paths::cli()?;
    Some(format!("{} filter", crate::paths::shell_arg(&cli.display().to_string())))
}

/// The hook command in settings: `"<quotavore>" filter`.
pub fn is_ours(cmd: &str) -> bool {
    cmd.contains(" filter") && cmd.split(['/', '\\', ' ', '\'', '"']).any(crate::paths::names_us)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colour_progress_repeats_and_passing_tests_go() {
        let r = Rules { min_chars: 0, ..Rules::all() };
        let (t, rm) = apply("\x1b[32mok\x1b[0m done\x1b]0;title\x07", &r);
        assert_eq!(t, "ok done");
        assert!(rm.ansi > 0);

        let (t, rm) = apply("start\r 10%\r 50%\r100% done\nnext", &r);
        assert_eq!(t, "100% done\nnext");
        assert_eq!(rm.progress, 1);

        let compiling: Vec<String> = (0..20).map(|i| format!("   Compiling crate{i} v0.1.{i}")).collect();
        let (t, _) = apply(&format!("{}\n    Finished release", compiling.join("\n")), &r);
        assert_eq!(t.lines().count(), 5, "first two, a count, the last, and Finished: {t}");
        assert!(t.contains("… 17 more like these …"));

        let polls: Vec<String> = (0..10).map(|i| format!("waiting for job 4{i}: pending")).collect();
        let (t, rm) = apply(&polls.join("\n"), &r);
        assert_eq!((t.lines().count(), rm.dedupe), (4, 7));

        let mut cargo: Vec<String> = (0..30).map(|i| format!("test tests::t{i} ... ok")).collect();
        cargo.push("test tests::broken ... FAILED".into());
        cargo.push("test result: FAILED. 30 passed; 1 failed".into());
        let (t, rm) = apply(&cargo.join("\n"), &r);
        assert_eq!(rm.tests, 30);
        assert_eq!(t, "test tests::broken ... FAILED\ntest result: FAILED. 30 passed; 1 failed");

        let plain = "fn main() {\n    println!(\"hi\");\n}\n";
        assert_eq!(apply(plain, &r).0, plain, "ordinary output is left alone");

        let rows: Vec<String> = (0..12).map(|i| format!("{i}|{}|0.{i}", i * 7)).collect();
        assert_eq!(apply(&rows.join("\n"), &r).0, rows.join("\n"), "data rows that differ are kept");
        assert!(skips("cat") && skips("sqlite3") && skips("git diff") && skips("grep") && !skips("cargo test") && !skips("npm install"));
    }

    #[test]
    fn the_hook_replaces_bash_output_in_its_own_shape() {
        let home = std::env::temp_dir().join(format!("quotavore-test-filter-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&home);
        let lines: Vec<String> = (0..200).map(|i| format!("test m::t{i} ... ok")).collect();
        let input = json!({
            "session_id": "s1", "tool_use_id": "toolu_1", "tool_name": "Bash", "hook_event_name": "PostToolUse",
            "tool_input": {"command": "cargo test"},
            "tool_response": {"stdout": lines.join("\n") + "\ntest result: ok. 200 passed", "stderr": "", "interrupted": false, "isImage": false},
        });
        let out = hook(&input.to_string(), &Rules::all(), &home).expect("trimmed");
        let v: Value = serde_json::from_str(&out).unwrap();
        let o = &v["hookSpecificOutput"]["updatedToolOutput"];
        assert_eq!(v["hookSpecificOutput"]["hookEventName"], "PostToolUse");
        assert_eq!(o["interrupted"], false, "the tool's other fields are kept");
        assert!(o["stdout"].as_str().unwrap().starts_with("test result: ok. 200 passed\n[quotavore trimmed"));
        // other tools and short output: no opinion
        assert!(hook(&json!({"tool_name": "Read", "tool_response": {}}).to_string(), &Rules::all(), &home).is_none());
        assert!(hook(&json!({"tool_name": "Bash", "tool_response": {"stdout": "hi", "stderr": ""}}).to_string(), &Rules::all(), &home).is_none());
        assert!(hook("not json", &Rules::all(), &home).is_none());
        let logged = std::fs::read_to_string(home.join("filter.jsonl")).unwrap();
        let e: Event = serde_json::from_str(logged.lines().next().unwrap()).unwrap();
        assert_eq!((e.tool_use_id.as_str(), e.removed.tests), ("toolu_1", 200));
        assert!(home.join("filtered/toolu_1.txt").exists());
        assert!(is_ours("'/Users/a/.cargo/bin/quotavore' filter") && !is_ours("my-filter.sh"));
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn only_the_new_whole_lines_of_a_log_are_read() {
        let c = rusqlite::Connection::open_in_memory().unwrap();
        c.execute_batch(crate::db::SCHEMA).unwrap();
        crate::db::migrate(&c).unwrap();
        let p = std::env::temp_dir().join(format!("quotavore-test-lines-{}", std::process::id()));
        std::fs::write(&p, "one\ntwo\nthr").unwrap();
        let (key, new, next) = new_lines(&c, &p).unwrap();
        assert_eq!((new.as_slice(), next), (&b"one\ntwo"[..], 8));
        let seen = |o: i64| c.execute("INSERT INTO files (path, offset) VALUES (?1, ?2) ON CONFLICT(path) DO UPDATE SET offset = excluded.offset", rusqlite::params![key, o]).unwrap();
        seen(next);
        assert!(new_lines(&c, &p).is_none(), "half a line waits for the rest");
        std::fs::write(&p, "one\ntwo\nthree\n").unwrap();
        assert_eq!(new_lines(&c, &p).map(|(_, b, n)| (b, n)), Some((b"three".to_vec(), 14)));
        seen(14);
        assert!(new_lines(&c, &p).is_none());
        std::fs::write(&p, "new\n").unwrap();
        assert_eq!(new_lines(&c, &p).unwrap().1, b"new", "a log started again is read from its start");
        let _ = std::fs::remove_file(&p);
    }
}
