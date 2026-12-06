//! A subagent's model from its task: a PreToolUse hook on the Agent tool.
//!
//! The Agent tool takes a `model` per launch, and it outranks the agent file's `model:`
//! and `CLAUDE_CODE_SUBAGENT_MODEL`. Claude rarely sets it, so subagents get one model
//! whatever they are asked to do. The hook reads the task (description and prompt) and:
//!
//! - **gather** (research, search, look up, collect, summarise): the cheaper model
//!   (`advise.cheaper_model`), never one above the main conversation's;
//! - **build** (edit, fix, implement, write, migrate…) and **review** (review, audit,
//!   debug, diagnose, design…): the main conversation's model, even when
//!   `CLAUDE_CODE_SUBAGENT_MODEL` would move them down (`route.keep_work_on_main`);
//! - anything unclear: left alone.
//!
//! Building and reviewing win over gathering ("research the bug, then fix it" is build),
//! and negated verbs don't count ("do not edit anything" is not build). It never touches
//! a launch that names its model, forks, built-in agents, or agents whose file sets
//! `model:`. A subagent starts a fresh context, so its model costs no cache.
//! Checked on 2.1.335: `updatedInput` with a `model` changes the model the subagent runs on,
//! without a permission decision.
//!
//! Each decision goes to `taskmodel.jsonl`, and the agent copies it into `hook_events`
//! (kind `taskmodel`) for tracking.

use std::io::Write as _;
use std::path::{Path, PathBuf};

use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::prefs::Prefs;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Gather,
    Build,
    Review,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Gather => "gather",
            Kind::Build => "build",
            Kind::Review => "review",
        }
    }
    pub fn parse(s: &str) -> Option<Kind> {
        match s {
            "gather" => Some(Kind::Gather),
            "build" => Some(Kind::Build),
            "review" => Some(Kind::Review),
            _ => None,
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            Kind::Gather => "looking things up",
            Kind::Build => "building or fixing",
            Kind::Review => "reviewing or debugging",
        }
    }
}

// Patterns: words in a row; `x*` is a prefix, `a|b` either.
const REVIEW: &[&[&str]] = &[
    &["review*"], &["audit*"], &["critique*"], &["assess*"], &["debug*"], &["diagnos*"], &["root", "cause*"],
    &["threat", "model*"], &["architect*"], &["design", "a|an|the|how"], &["security"], &["investigate", "why"],
    &["verify", "that|whether"], &["pentest*"],
];
const BUILD: &[&[&str]] = &[
    &["edit|edits|editing|edited"], &["modify|modifying|modifies"], &["implement*"], &["refactor*"],
    &["rewrite|rewriting|rewrites"], &["migrate|migrating"], &["commit|commits|committing"],
    &["fix|fixes|fixing|fixed"], &["build|building|builds"], &["prepare|preparing"], &["synthesi*"],
    &["draft|drafting"], &["write|writing|writes"], &["create|creating|creates"], &["restyle*"], &["redesign*"],
    &["update|updating", "the|a|all|every|this|these|its|their"], &["add|adding", "a|an|the|tests|support"],
    &["run", "the", "tests"], &["run", "tests"], &["cargo"], &["npm"], &["pytest"], &["deploy*"], &["install*"],
];
const GATHER: &[&[&str]] = &[
    &["research*"], &["search*"], &["look", "up"], &["lookup*"], &["find", "out|where|all|every|which|the|any"],
    &["locate*"], &["gather*"], &["collect*"], &["summari*"], &["report", "back"], &["read", "only"], &["survey*"],
    &["catalog*"], &["fetch*"], &["list", "all|every|the"], &["compile", "a", "list"],
    &["check", "the", "docs|documentation"],
];
/// Edits anywhere in the prompt keep a task off the cheaper model, however it opens.
const CHANGES: &[&[&str]] = &[
    &["edit|edits|editing"], &["modify|modifying"], &["implement*"], &["refactor*"], &["commit|committing"],
    &["fix|fixes|fixing"], &["apply", "the|a|these|your", "fix*|change*|patch*|edit*"],
];
/// The ask is in the description and the prompt's opening; later text is context.
const OPENING: usize = 300;
const NEG: &[&str] = &["not", "dont", "never", "without", "no", "nor", "avoid", "mustnt", "cannot", "cant", "wont", "neither"];

fn words(s: &str) -> Vec<String> {
    s.to_lowercase()
        .replace(['\'', '’'], "")
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_owned)
        .collect()
}

fn tok(t: &str, w: &str) -> bool {
    t.split('|').any(|a| match a.strip_suffix('*') {
        Some(p) => w.starts_with(p),
        None => w == a,
    })
}

/// A pattern somewhere in the words; with `neg`, not within four words after a negation.
fn has(ws: &[String], pats: &[&[&str]], neg: bool) -> bool {
    (0..ws.len()).any(|i| {
        pats.iter().any(|p| {
            i + p.len() <= ws.len()
                && p.iter().zip(&ws[i..]).all(|(t, w)| tok(t, w))
                && !(neg && ws[i.saturating_sub(4)..i].iter().any(|w| NEG.contains(&w.as_str())))
        })
    })
}

/// What a subagent is asked to do, from its description and the opening of its prompt;
/// None when unclear, or when a lookup also asks for edits further down.
pub fn classify(description: &str, prompt: &str) -> Option<Kind> {
    let cut = prompt.char_indices().nth(OPENING).map_or(prompt.len(), |(i, _)| i);
    let ws = words(&format!("{description}\n{}", &prompt[..cut]));
    if has(&ws, REVIEW, true) {
        Some(Kind::Review)
    } else if has(&ws, BUILD, true) {
        Some(Kind::Build)
    } else if has(&ws, GATHER, false) {
        (!has(&words(prompt), CHANGES, true)).then_some(Kind::Gather)
    } else {
        None
    }
}

/// The Agent tool's model names, cheapest first.
const MODELS: &[&str] = &["haiku", "sonnet", "opus", "fable"];

fn rank(m: &str) -> Option<usize> {
    MODELS.iter().position(|x| *x == m)
}

/// The model of the message that launches the agent (matched by its tool_use id), else the
/// main conversation's latest. Claude Code may write that message just after the hook
/// starts, so it waits up to half a second for it.
fn parent_model(transcript: &Path, tool_use_id: Option<&str>) -> Option<&'static str> {
    for _ in 0..10 {
        let (exact, latest) = scan_models(transcript, tool_use_id);
        if exact.is_some() || tool_use_id.is_none() {
            return exact.or(latest);
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    scan_models(transcript, None).1
}

fn scan_models(transcript: &Path, tool_use_id: Option<&str>) -> (Option<&'static str>, Option<&'static str>) {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(mut f) = std::fs::File::open(transcript) else { return (None, None) };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    let _ = f.seek(SeekFrom::Start(len.saturating_sub(256 * 1024)));
    let mut buf = Vec::new();
    let _ = f.read_to_end(&mut buf);
    let text = String::from_utf8_lossy(&buf);
    let model_of = |l: &str| -> Option<&'static str> {
        let v: Value = serde_json::from_str(l).ok()?;
        if v.get("isSidechain").and_then(Value::as_bool) == Some(true) {
            return None;
        }
        let m = v.get("message")?.get("model")?.as_str()?;
        let f = crate::pricing::family(m);
        MODELS.iter().find(|x| **x == f).copied()
    };
    let main: Vec<&str> = text.lines().rev().filter(|l| l.contains("\"assistant\"")).collect();
    let exact = tool_use_id.and_then(|id| main.iter().find(|l| l.contains(id)).and_then(|l| model_of(l)));
    (exact, main.iter().find_map(|l| model_of(l)))
}

/// The `model:` an agent file sets, if any, looking where Claude Code looks: the project's
/// `.claude/agents` (and its parents'), then `~/.claude/agents`. `Some("")` when the file
/// is found without one (or with `inherit`); None when no file defines the agent.
fn agent_file_model(name: &str, cwd: Option<&Path>) -> Option<String> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Some(c) = cwd {
        dirs.extend(c.ancestors().map(|a| a.join(".claude").join("agents")));
    }
    dirs.push(crate::paths::claude_dir().join("agents"));
    for d in dirs {
        let Ok(rd) = std::fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            let p = e.path();
            if p.extension().is_none_or(|x| x != "md") {
                continue;
            }
            let Ok(s) = std::fs::read_to_string(&p) else { continue };
            let Some(front) = s.strip_prefix("---").and_then(|r| r.split("\n---").next()) else { continue };
            let field = |k: &str| {
                front.lines().find_map(|l| l.strip_prefix(k).map(|v| v.trim().trim_matches(['"', '\'']).to_owned()))
            };
            let named = field("name:").unwrap_or_else(|| p.file_stem().unwrap_or_default().to_string_lossy().into_owned());
            if named == name {
                let m = field("model:").unwrap_or_default();
                return Some(if m == "inherit" { String::new() } else { m });
            }
        }
    }
    None
}

/// `CLAUDE_CODE_SUBAGENT_MODEL` as Claude Code sees it: hooks inherit the env its settings set.
fn env_subagent_model() -> Option<&'static str> {
    let v = std::env::var("CLAUDE_CODE_SUBAGENT_MODEL").ok()?;
    let f = crate::pricing::family(&v);
    MODELS.iter().find(|x| **x == f).copied()
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Event {
    pub ts: String,
    pub session_id: String,
    /// gather | build | review | "" (unclear or skipped)
    pub kind: String,
    /// set (model changed) | same (already that model) | skip-… | would (dry run)
    pub action: String,
    /// the model it runs on after the hook
    pub model: String,
    pub description: String,
}

pub struct Decision {
    pub event: Event,
    /// the launch input with `model` set, when the hook changes it
    pub input: Option<Value>,
    pub message: Option<String>,
}

fn title(m: &str) -> String {
    let mut c = m.chars();
    c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default()
}

/// What to do with one Agent launch. `parent` and `env` come from the session in the hook;
/// tests pass them in.
pub fn decide(v: &Value, p: &Prefs, parent: Option<&str>, env: Option<&str>, file_model: Option<String>, now: i64) -> Decision {
    let ti = v.get("tool_input").cloned().unwrap_or(Value::Null);
    let s = |k: &str| ti.get(k).and_then(Value::as_str).unwrap_or("").to_owned();
    let (desc, prompt, ty) = (s("description"), s("prompt"), s("subagent_type"));
    let ty = if ty.is_empty() { "general-purpose".to_owned() } else { ty };
    let mut ev = Event {
        ts: chrono::DateTime::from_timestamp_millis(now * 1000 + chrono::Utc::now().timestamp_subsec_millis() as i64)
            .map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
            .unwrap_or_default(),
        session_id: v.get("session_id").and_then(Value::as_str).unwrap_or("").to_owned(),
        kind: String::new(),
        action: String::new(),
        model: String::new(),
        description: desc.chars().take(80).collect(),
    };
    let skip = |mut ev: Event, why: &str| {
        ev.action = format!("skip-{why}");
        Decision { event: ev, input: None, message: None }
    };
    if p.choice("route.by_task") == "off" {
        return skip(ev, "off");
    }
    if !s("model").is_empty() {
        return skip(ev, "named");
    }
    if ty == "fork" {
        return skip(ev, "fork");
    }
    if ty != "general-purpose" {
        match file_model {
            None => return skip(ev, "builtin"), // built-in and plugin agents carry their own model
            Some(m) if !m.is_empty() => return skip(ev, "agent-file"),
            Some(_) => {}
        }
    }
    let Some(parent) = parent.filter(|m| rank(m).is_some()) else { return skip(ev, "parent-unknown") };
    let Some(kind) = classify(&desc, &prompt) else { return skip(ev, "unclear") };
    ev.kind = kind.as_str().to_owned();
    let default = env.filter(|m| rank(m).is_some()).unwrap_or(parent);
    let target = match kind {
        Kind::Gather => {
            let cheap = p.choice("advise.cheaper_model");
            if rank(&cheap) >= rank(parent) { parent.to_owned() } else { cheap }
        }
        _ if p.bool("route.keep_work_on_main") => parent.to_owned(),
        _ => default.to_owned(),
    };
    if target == default {
        ev.action = "same".into();
        ev.model = target;
        return Decision { event: ev, input: None, message: None };
    }
    ev.model = target.clone();
    let what = format!("“{}” runs on {} ({})", if desc.is_empty() { "this agent" } else { &desc }, title(&target), kind.label());
    if p.choice("route.by_task") == "dry-run" {
        ev.action = "would".into();
        return Decision { event: ev, input: None, message: Some(format!("Tokenhog (dry run): {what} if routing were on")) };
    }
    ev.action = "set".into();
    let mut input = ti;
    input["model"] = json!(target);
    Decision { event: ev, input: Some(input), message: Some(format!("Tokenhog: {what}")) }
}

fn log(home: &Path, e: &Event) {
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(home.join("taskmodel.jsonl")) {
        let _ = writeln!(f, "{}", serde_json::to_string(e).unwrap_or_default());
    }
}

/// PreToolUse on Agent: the hook JSON in, a changed launch or nothing out. Never blocks.
pub fn hook(input: &str, p: &Prefs, home: &Path, now: i64) -> Option<String> {
    run(input, p, home, now, env_subagent_model())
}

fn run(input: &str, p: &Prefs, home: &Path, now: i64, env: Option<&str>) -> Option<String> {
    let v: Value = serde_json::from_str(input).ok()?;
    if !matches!(v.get("tool_name").and_then(Value::as_str), Some("Agent" | "Task")) {
        return None;
    }
    let ty = v.get("tool_input").and_then(|t| t.get("subagent_type")).and_then(Value::as_str).unwrap_or("general-purpose");
    let cwd = v.get("cwd").and_then(Value::as_str).map(Path::new);
    let file_model = if ty == "general-purpose" || ty == "fork" { None } else { agent_file_model(ty, cwd) };
    let tool_use_id = v.get("tool_use_id").and_then(Value::as_str);
    let parent = v.get("transcript_path").and_then(Value::as_str).and_then(|t| parent_model(Path::new(t), tool_use_id));
    let d = decide(&v, p, parent, env, file_model, now);
    log(home, &d.event);
    let mut out = json!({});
    if let Some(i) = d.input {
        out["hookSpecificOutput"] = json!({"hookEventName": "PreToolUse", "updatedInput": i});
    }
    if let Some(m) = d.message.filter(|_| p.bool("route.by_task_notice")) {
        out["systemMessage"] = json!(m);
    }
    (out != json!({})).then(|| out.to_string())
}

/// Copy new lines of `taskmodel.jsonl` into `hook_events`.
pub fn ingest_log(conn: &Connection) -> anyhow::Result<usize> {
    let p = crate::paths::tokenhog_home().join("taskmodel.jsonl");
    let Ok(bytes) = std::fs::read(&p) else { return Ok(0) };
    let key = p.display().to_string();
    let offset: i64 = conn.query_row("SELECT offset FROM files WHERE path = ?1", [&key], |r| r.get(0)).unwrap_or(0);
    let start = if (offset as usize) <= bytes.len() { offset as usize } else { 0 };
    let chunk = &bytes[start..];
    let Some(end) = chunk.iter().rposition(|b| *b == b'\n') else { return Ok(0) };
    let mut n = 0;
    for line in chunk[..end].split(|b| *b == b'\n') {
        let Ok(e) = serde_json::from_slice::<Event>(line) else { continue };
        let action = format!("{}:{}:{}", e.action, e.kind, e.model);
        n += conn.execute(
            "INSERT OR IGNORE INTO hook_events (ts, session_id, kind, action, value) VALUES (?1, ?2, 'taskmodel', ?3, NULL)",
            rusqlite::params![e.ts, e.session_id, action],
        )?;
    }
    conn.execute(
        "INSERT INTO files (path, offset, updated_at) VALUES (?1, ?2, ?3) ON CONFLICT(path) DO UPDATE SET offset = excluded.offset, updated_at = excluded.updated_at",
        rusqlite::params![key, (start + end + 1) as i64, crate::actions::now_iso()],
    )?;
    Ok(n)
}

pub fn is_ours(cmd: &str) -> bool {
    cmd.contains(" taskmodel") && cmd.split(['/', '\\', ' ', '\'', '"']).any(|w| matches!(w, "tokenhog" | "tokenhog.exe"))
}

/// `"<tokenhog>" taskmodel`, like the filter hook's command.
pub fn command() -> Option<String> {
    crate::filter::command().map(|c| c.replacen(" filter", " taskmodel", 1))
}

/// The task a subagent transcript was started with: its first user message's text.
pub fn first_prompt(jsonl: &Path) -> Option<String> {
    use std::io::BufRead;
    let f = crate::paths::open_no_link(jsonl).ok()?;
    for line in std::io::BufReader::new(std::io::Read::take(f, 4 << 20)).lines().take(20).map_while(Result::ok) {
        if !line.contains("\"user\"") {
            continue;
        }
        let v: Value = serde_json::from_str(&line).ok()?;
        let c = v.get("message")?.get("content")?;
        if let Some(s) = c.as_str() {
            return Some(s.to_owned());
        }
        if let Some(t) = c.as_array().and_then(|a| a.iter().find_map(|b| b.get("text").and_then(Value::as_str))) {
            return Some(t.to_owned());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn k(d: &str, p: &str) -> Option<&'static str> {
        classify(d, p).map(Kind::as_str)
    }

    #[test]
    fn task_kinds() {
        assert_eq!(k("HTTP client research", "Research which HTTP client crates support HTTP/3 and report back."), Some("gather"));
        assert_eq!(k("Map parser", "Find where the config parser handles includes. Do not edit anything."), Some("gather"));
        assert_eq!(k("Fix: cache layer", "You are fixing confirmed bugs in the library."), Some("build"));
        assert_eq!(k("Independent review of the diff", "Run git diff and review it; don't change any files."), Some("review"));
        assert_eq!(k("Research then fix", "Research the error online, then fix it in src/main.rs"), Some("build"));
        assert_eq!(k("Write final report", "Read the notes and synthesize them into a research report"), Some("build"));
        assert_eq!(k("Map checkout flow", "Find where the checkout flow starts. Read only."), Some("gather"));
        assert_eq!(k("Settings and About pages", "Make the pages look right"), None, "short descriptions alone don't decide");
        assert_eq!(k("vendors", "Vendors: storage (S3, R2)"), None);
        let long = format!("Research the payment providers we could use. {} When done, edit src/pay.rs to use the best one.", "Context. ".repeat(60));
        assert_eq!(k("Payments", &long), None, "a lookup that edits later isn't sent to the cheaper model");
        let incidental = format!("Search the web for open-source licences used by these crates. {} Skip ones that need a security review.", "Details. ".repeat(60));
        assert_eq!(k("Licence lookup", &incidental), Some("gather"), "words far into the prompt don't decide the kind");
    }

    fn input(desc: &str, prompt: &str, ty: &str, model: Option<&str>) -> Value {
        let mut ti = json!({"description": desc, "prompt": prompt, "subagent_type": ty});
        if let Some(m) = model {
            ti["model"] = json!(m);
        }
        json!({"session_id": "s", "tool_name": "Agent", "tool_input": ti})
    }

    fn prefs(extra: Value) -> Prefs {
        Prefs::from_value(extra)
    }

    #[test]
    fn decisions() {
        let p = prefs(json!({}));
        let gather = input("Docs lookup", "Search the web for the tokio docs on cancellation and list all matches.", "general-purpose", None);
        let d = decide(&gather, &p, Some("opus"), None, None, 0);
        assert_eq!(d.input.as_ref().unwrap()["model"], "sonnet");
        assert_eq!(d.input.as_ref().unwrap()["prompt"], gather["tool_input"]["prompt"], "the rest of the launch is kept");
        assert!(d.message.unwrap().contains("Sonnet"));
        // never above the main conversation's model
        assert!(decide(&gather, &p, Some("haiku"), None, None, 0).input.is_none());
        // already on the cheaper model through the env var: nothing to change
        assert_eq!(decide(&gather, &p, Some("opus"), Some("sonnet"), None, 0).event.action, "same");
        // work stays on the main model even when the env var moves subagents down
        let fix = input("Fix bugs", "Fix the failing tests in crates/core.", "general-purpose", None);
        let d = decide(&fix, &p, Some("opus"), Some("sonnet"), None, 0);
        assert_eq!(d.input.unwrap()["model"], "opus");
        assert_eq!(decide(&fix, &p, Some("opus"), None, None, 0).event.action, "same");
        let off = prefs(json!({"route.keep_work_on_main": false}));
        assert_eq!(decide(&fix, &off, Some("opus"), Some("sonnet"), None, 0).event.action, "same");
        // left alone
        assert_eq!(decide(&input("x", "Search docs", "general-purpose", Some("opus")), &p, Some("opus"), None, None, 0).event.action, "skip-named");
        assert_eq!(decide(&input("x", "Search docs", "fork", None), &p, Some("opus"), None, None, 0).event.action, "skip-fork");
        assert_eq!(decide(&input("x", "Search docs", "Explore", None), &p, Some("opus"), None, None, 0).event.action, "skip-builtin");
        assert_eq!(decide(&input("x", "Search docs", "researcher", None), &p, Some("opus"), None, Some("sonnet".into()), 0).event.action, "skip-agent-file");
        assert_eq!(decide(&input("x", "Search docs", "mine", None), &p, Some("opus"), None, Some(String::new()), 0).event.action, "set");
        assert_eq!(decide(&input("x", "Make it nicer", "general-purpose", None), &p, Some("opus"), None, None, 0).event.action, "skip-unclear");
        let dry = prefs(json!({"route.by_task": "dry-run"}));
        let d = decide(&gather, &dry, Some("opus"), None, None, 0);
        assert!(d.input.is_none());
        assert_eq!(d.event.action, "would");
    }

    #[test]
    fn hook_output_and_log() {
        let dir = std::env::temp_dir().join(format!("th-taskmodel-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let t = dir.join("t.jsonl");
        std::fs::write(&t, "{\"type\":\"assistant\",\"isSidechain\":false,\"message\":{\"model\":\"claude-opus-5-5\"}}\n").unwrap();
        let mut v = input("Docs lookup", "Search the web for tokio docs.", "general-purpose", None);
        v["transcript_path"] = json!(t.display().to_string());
        let out: Value = serde_json::from_str(&run(&v.to_string(), &prefs(json!({})), &dir, 1_800_000_000, None).unwrap()).unwrap();
        assert_eq!(out["hookSpecificOutput"]["updatedInput"]["model"], "sonnet");
        assert_eq!(out["hookSpecificOutput"]["hookEventName"], "PreToolUse");
        assert!(out.get("hookSpecificOutput").unwrap().get("permissionDecision").is_none(), "never decides permissions");
        let logged = std::fs::read_to_string(dir.join("taskmodel.jsonl")).unwrap();
        assert!(logged.contains("\"action\":\"set\"") && !logged.contains("tokio docs"), "the prompt isn't logged");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
