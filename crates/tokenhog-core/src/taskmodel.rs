//! A subagent's model from its task: a PreToolUse hook on the Agent tool.
//!
//! The Agent tool takes a `model` per launch, and it outranks the agent file's `model:`
//! and `CLAUDE_CODE_SUBAGENT_MODEL`. Claude rarely sets it, so subagents get one model
//! whatever they are asked to do. The hook reads the task (description and prompt) and:
//!
//! - **gather** (research, search, look up, collect, summarise): the cheaper model
//!   (`advise.cheaper_model`), never one above what the subagent would get anyway;
//! - **build** (edit, fix, implement, write, migrate…) and **review** (review, audit,
//!   debug, diagnose, design…): the model it would get anyway (`route.keep_work_on_main`
//!   moves them up to the main conversation's);
//! - anything unclear: left alone, or decided with Claude Haiku's read in the mod.
//!
//! Building and reviewing win over gathering ("research the bug, then fix it" is build),
//! and negated verbs don't count ("do not edit anything" is not build). A launch that names
//! its model moves only when it's a clear lookup on a pricier model (`route.lower_named`);
//! forks, built-in agents and agents whose file sets `model:` are never touched. A subagent starts a fresh context, so its model costs no cache.
//! Checked on 2.1.335: `updatedInput` with a `model` changes the model the subagent runs on,
//! without a permission decision.
//!
//! Where the Tokenhog mod runs (see `from_mod`), it routes at `agent.spawn` instead, and this
//! hook steps aside.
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
    &["edit|edits|editing|edited"], &["modify|modifying|modifies"], &["implement|implements|implementing"], &["refactor*"],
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
    &["check", "the", "docs|documentation"], &["scan|scans|scanning"], &["census"], &["explor*"], &["inventory"],
    &["analy*"], &["compar*"], &["map", "out|the|where|how"],
];
/// Edits anywhere in the prompt keep a task off the cheaper model, however it opens.
const CHANGES: &[&[&str]] = &[
    &["edit|edits|editing"], &["modify|modifying"], &["implement|implements|implementing"], &["refactor*"], &["commit|committing"],
    &["fix|fixes|fixing"], &["apply", "the|a|these|your", "fix*|change*|patch*|edit*"],
];
/// The ask is in the description and the prompt's opening; later text is context.
const OPENING: usize = 400;
const NEG: &[&str] = &["not", "dont", "never", "without", "no", "nor", "avoid", "mustnt", "cannot", "cant", "wont", "neither"];
/// Words that may stand before a verb that is an instruction: "Please fix", "Your task is to
/// fix", "You will fix", "2 fix". Anything else ("who writes Python", "they can use to build",
/// "the menu rules create") makes the verb part of a description, not the ask.
const LEAD: &[&str] = &[
    "please", "now", "first", "next", "finally", "also", "you", "youll", "will", "must", "should", "can", "to", "is",
    "your", "task", "job", "goal", "need", "needs", "want", "asked", "i", "id", "we", "like", "carefully", "go",
    "ahead", "so", "just", "step", "then", "and", "or", "here", "help", "me", "us",
];
/// "Write your notes to …" is how a lookup hands back what it found, not a change.
const NOTES: &[&str] = &["notes", "findings", "results", "output", "summary", "answer", "answers", "observations"];
/// Words that start a new clause inside a sentence.
const JOINS: &[&str] = &["and", "then", "or", "but", "also"];

fn words(s: &str) -> Vec<String> {
    s.to_lowercase()
        .replace(['\'', '’'], "")
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_owned)
        .collect()
}

/// The text cut into clauses: at sentence and list punctuation, commas, line breaks and
/// joining words ("read it and fix it" is two asks).
fn clauses(s: &str) -> Vec<Vec<String>> {
    let mut out = Vec::new();
    for part in s.split(|c: char| matches!(c, '.' | '!' | '?' | ';' | ':' | ',' | '\n' | '(' | ')' | '•')) {
        let mut cur = Vec::new();
        for w in words(part) {
            if JOINS.contains(&w.as_str()) && !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
            }
            cur.push(w);
        }
        if !cur.is_empty() {
            out.push(cur);
        }
    }
    out
}

fn tok(t: &str, w: &str) -> bool {
    t.split('|').any(|a| match a.strip_suffix('*') {
        Some(p) => w.starts_with(p),
        None => w == a,
    })
}

fn at(ws: &[String], i: usize, p: &[&str]) -> bool {
    i + p.len() <= ws.len() && p.iter().zip(&ws[i..]).all(|(t, w)| tok(t, w))
}

fn negated(ws: &[String], i: usize) -> bool {
    ws[i.saturating_sub(4)..i].iter().any(|w| NEG.contains(&w.as_str()))
}

fn notes_after(ws: &[String], i: usize) -> bool {
    ws[i].starts_with("writ") && ws[i + 1..].iter().take(4).any(|w| NOTES.contains(&w.as_str()))
}

/// A pattern somewhere in the words; with `neg`, not within four words after a negation.
fn has(ws: &[String], pats: &[&[&str]], neg: bool) -> bool {
    (0..ws.len()).any(|i| pats.iter().any(|p| at(ws, i, p) && !(neg && negated(ws, i)) && !notes_after(ws, i)))
}

/// A pattern used as an instruction: opening its clause, after nothing but lead-in words.
fn asks(cls: &[Vec<String>], pats: &[&[&str]]) -> bool {
    cls.iter().any(|ws| {
        (0..ws.len().min(7)).any(|i| {
            ws[..i].iter().all(|w| LEAD.contains(&w.as_str()) || w.chars().all(|c| c.is_ascii_digit()))
                // "Editing after export:" opening a list item names a topic; it isn't an order
                && !(i == 0 && ws[0].ends_with("ing"))
                && pats.iter().any(|p| at(ws, i, p))
                && !negated(ws, i)
                && !notes_after(ws, i)
        })
    })
}

fn kind_of(review: bool, build: bool, gather: bool) -> Option<Kind> {
    if review {
        Some(Kind::Review)
    } else if build {
        Some(Kind::Build)
    } else if gather {
        Some(Kind::Gather)
    } else {
        None
    }
}

/// What a subagent is asked to do. The short description says it best ("Docs lookup",
/// "Fix: cache layer", "Price scan"), so it decides when it names a kind; otherwise the
/// instructions in the prompt's opening do. Verbs inside descriptions of the world ("a
/// owner who writes Python", "tools they can use to build a forecast") are not instructions.
/// None when unclear, or when a lookup also asks for edits further down.
pub fn classify(description: &str, prompt: &str) -> Option<Kind> {
    let cut = prompt.char_indices().nth(OPENING).map_or(prompt.len(), |(i, _)| i);
    let d = words(description);
    let opening = clauses(&prompt[..cut]);
    let from_desc = kind_of(has(&d, REVIEW, true), has(&d, BUILD, true), has(&d, GATHER, false));
    let from_prompt = kind_of(asks(&opening, REVIEW), asks(&opening, BUILD), asks(&opening, GATHER) || has(&opening.concat(), GATHER, false));
    let kind = match (from_desc, from_prompt) {
        (Some(Kind::Gather), Some(Kind::Build)) => Some(Kind::Build),
        (Some(k), _) => Some(k),
        (None, k) => k,
    };
    match kind {
        Some(Kind::Gather) if asks(&clauses(prompt), CHANGES) => None,
        k => k,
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
    /// how the kind was found when not by the rules: `haiku`
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub via: String,
}

pub struct Decision {
    pub event: Event,
    /// the launch input with `model` set, when the hook changes it
    pub input: Option<Value>,
    pub message: Option<String>,
}

fn event(session_id: &str, desc: &str, now: i64) -> Event {
    Event {
        ts: chrono::DateTime::from_timestamp_millis(now * 1000 + chrono::Utc::now().timestamp_subsec_millis() as i64)
            .map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
            .unwrap_or_default(),
        session_id: session_id.to_owned(),
        kind: String::new(),
        action: String::new(),
        model: String::new(),
        description: desc.chars().take(80).collect(),
        via: String::new(),
    }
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
    let mut ev = event(v.get("session_id").and_then(Value::as_str).unwrap_or(""), &desc, now);
    // Haiku's read of a task the rules couldn't place (from the mod); the rules still come first.
    let hint = v.get("hint").and_then(Value::as_str).filter(|h| !h.is_empty());
    if hint.is_some() {
        ev.via = "haiku".into();
    }
    let hint = hint.and_then(Kind::parse);
    let skip = |mut ev: Event, why: &str| {
        ev.action = format!("skip-{why}");
        Decision { event: ev, input: None, message: None }
    };
    if p.choice("route.by_task") == "off" {
        return skip(ev, "off");
    }
    if ty == "fork" {
        return skip(ev, "fork");
    }
    let named = s("model");
    if !named.is_empty() {
        // Claude named a model. Only a clear lookup on a pricier one than it needs moves down;
        // nothing named is ever moved up.
        let cheap = p.choice("advise.cheaper_model");
        let kind = classify(&desc, &prompt).or(hint);
        let lower = p.bool("route.lower_named")
            && kind == Some(Kind::Gather)
            && rank(&crate::pricing::family(&named)).zip(rank(&cheap)).is_some_and(|(n, c)| n > c);
        if !lower {
            return skip(ev, "named");
        }
        ev.kind = Kind::Gather.as_str().to_owned();
        return change(ev, ti, p, cheap, Kind::Gather, &desc);
    }
    if ty != "general-purpose" {
        match file_model {
            None => return skip(ev, "builtin"), // built-in and plugin agents carry their own model
            Some(m) if !m.is_empty() => return skip(ev, "agent-file"),
            Some(_) => {}
        }
    }
    let Some(parent) = parent.filter(|m| rank(m).is_some()) else { return skip(ev, "parent-unknown") };
    let Some(kind) = classify(&desc, &prompt).or(hint) else { return skip(ev, "unclear") };
    ev.kind = kind.as_str().to_owned();
    let default = env.filter(|m| rank(m).is_some()).unwrap_or(parent);
    let target = match kind {
        Kind::Gather => {
            let cheap = p.choice("advise.cheaper_model");
            if rank(&cheap) >= rank(default) { default.to_owned() } else { cheap }
        }
        // Opt-in only: building and reviewing on the main model even when subagents default lower.
        _ if p.bool("route.keep_work_on_main") => parent.to_owned(),
        _ => default.to_owned(),
    };
    if target == default {
        ev.action = "same".into();
        ev.model = target;
        return Decision { event: ev, input: None, message: None };
    }
    change(ev, ti, p, target, kind, &desc)
}

fn change(mut ev: Event, ti: Value, p: &Prefs, target: String, kind: Kind, desc: &str) -> Decision {
    ev.model = target.clone();
    let what = format!("“{}” runs on {} ({})", if desc.is_empty() { "this agent" } else { desc }, title(&target), kind.label());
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
    if mod_owns(home, v.get("session_id").and_then(Value::as_str).unwrap_or("")) {
        return None; // the Tokenhog mod routes this session's subagents, after the permission check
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

// ---- the Tokenhog mod (plugin/hooks/register.ts)
//
// A Claude Code mod hears `agent.spawn` after the permission check, so the model it sets is
// never bounced by auto mode, and it can ask Haiku and the user. It calls `tokenhog
// taskmodel --from-mod` with one JSON object; `op` says what for:
// - `session`: this session is the mod's; the PreToolUse hook steps aside for it;
// - `spawn`: a subagent's model (as `decide`), and whether to ask Haiku first;
// - `fork`: what to do with a fork of a big conversation, or (with `choice`) what was done.

fn session_ok(id: &str) -> bool {
    !id.is_empty() && id.len() <= 100 && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

fn mod_owns(home: &Path, session_id: &str) -> bool {
    session_ok(session_id) && home.join("mod-sessions").join(session_id).exists()
}

fn mark_session(home: &Path, session_id: &str) {
    if !session_ok(session_id) {
        return;
    }
    let dir = home.join("mod-sessions");
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    let _ = std::fs::write(dir.join(session_id), b"");
    let month = std::time::Duration::from_secs(30 * 86_400);
    for e in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
        if e.metadata().and_then(|m| m.modified()).is_ok_and(|t| t.elapsed().is_ok_and(|a| a > month)) {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

/// One call from the mod: JSON in, JSON out (`{}` when there's nothing to do).
pub fn from_mod(input: &str, p: &Prefs, home: &Path, now: i64) -> String {
    mod_call(input, p, home, now, env_subagent_model()).to_string()
}

/// The task-routing hook is in the user's Claude Code settings. Until 0.7 that was the opt-in to
/// routing; now `route.by_task` is (see `sync::track`, which turns it on where the hook was).
pub fn hook_installed() -> bool {
    let v: Value = std::fs::read_to_string(crate::paths::claude_settings())
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    v["hooks"]["PreToolUse"].as_array().is_some_and(|a| {
        a.iter().any(|m| m["hooks"].as_array().is_some_and(|h| h.iter().any(|x| x["command"].as_str().is_some_and(is_ours))))
    })
}

fn mod_call(input: &str, p: &Prefs, home: &Path, now: i64, env: Option<&str>) -> Value {
    let Ok(m) = serde_json::from_str::<Value>(input) else { return json!({}) };
    let s = |k: &str| m.get(k).and_then(Value::as_str).unwrap_or("").to_owned();
    match s("op").as_str() {
        "session" => {
            mark_session(home, &s("session_id"));
            json!({})
        }
        "fork" => {
            let mut ev = event(&s("session_id"), &s("description"), now);
            if let Some(c) = m.get("choice").and_then(Value::as_str) {
                if matches!(c, "summary" | "fresh" | "copy") {
                    ev.action = format!("fork-{c}");
                    log(home, &ev);
                }
                return json!({});
            }
            let tokens = m.get("context_tokens").and_then(Value::as_f64).unwrap_or(0.0);
            let mode = if tokens < p.num("route.fork_min_tokens") { "copy".to_owned() } else { p.choice("route.fork") };
            if mode != "ask" {
                ev.action = format!("fork-{mode}");
                log(home, &ev);
            }
            json!({ "mode": mode })
        }
        // routing is opt-in (`route.by_task`, on by applying the recommendation): off, nothing is logged
        "spawn" if p.choice("route.by_task") == "off" => json!({}),
        "spawn" => {
            let ty = Some(s("subagent_type")).filter(|t| !t.is_empty()).unwrap_or_else(|| "general-purpose".into());
            let v = json!({
                "session_id": s("session_id"),
                "hint": s("hint"),
                "tool_input": { "description": s("description"), "prompt": s("prompt"), "subagent_type": ty, "model": s("model") },
            });
            let cwd = Some(s("cwd")).filter(|c| !c.is_empty()).map(PathBuf::from);
            let file_model = if ty == "general-purpose" { None } else { agent_file_model(&ty, cwd.as_deref()) };
            let fam = crate::pricing::family(&s("parent_model"));
            let parent = MODELS.iter().find(|x| **x == fam).copied();
            let d = decide(&v, p, parent, env, file_model, now);
            let haiku = d.event.action == "skip-unclear" && s("hint").is_empty() && p.bool("route.haiku");
            if !haiku {
                log(home, &d.event);
            }
            json!({
                "model": d.input.as_ref().and_then(|i| i.get("model")).cloned().unwrap_or(Value::Null),
                "haiku": haiku,
                "message": d.message.filter(|_| p.bool("route.by_task_notice")),
            })
        }
        _ => json!({}),
    }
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
        let mut action = format!("{}:{}:{}", e.action, e.kind, e.model);
        if !e.via.is_empty() {
            action = format!("{action}:{}", e.via);
        }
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

    /// Research prompts describe the world with verbs a builder uses: none of that is the ask.
    #[test]
    fn verbs_that_describe_arent_instructions() {
        let p = "Survey how small cafes price seasonal menus, for an owner who writes Python and wants \
                 tools they can use to build a forecast. Note where the menu rules create a predictable gap. \
                 Save your notes to /tmp/notes/menus.md and write your findings there as you go.";
        assert_eq!(k("Seasonal menu pricing scan", p), Some("gather"));
        assert_eq!(k("Menu research", p), Some("gather"));
        assert_eq!(k("", p), Some("gather"), "the prompt alone reads as a survey too");
        assert_eq!(k("Regional bakery census", "List every bakery in the region that ships nationwide. Who builds their sites?"), Some("gather"));
        assert_eq!(k("Exhaustive supplier comparison", "Compare suppliers that teams can use to create invoices automatically."), Some("gather"));
        // real instructions still count, wherever the clause starts
        assert_eq!(k("", "Read the parser, then fix the off-by-one in src/lex.rs"), Some("build"));
        assert_eq!(k("", "Your task is to build the export screen."), Some("build"));
        assert_eq!(k("", "1. Implement the cache. 2. Run the tests."), Some("build"));
        assert_eq!(k("Cafe research", "Research cafe menus, then edit menus.md to add what you found."), Some("build"), "a lookup that edits is building");
        assert_eq!(k("", "Please review the diff for races."), Some("review"));
        assert_eq!(k("Editor tools research", "Research desktop editors. Cover:\n- Editing after export\n- Fixing typos in bulk"), Some("gather"), "topics in a list aren't orders");
        assert_eq!(k("Pricing scan", "Scan prices; look for teams with no security review."), Some("gather"), "a word in passing isn't the ask");
    }

    fn input(desc: &str, prompt: &str, ty: &str, model: Option<&str>) -> Value {
        let mut ti = json!({"description": desc, "prompt": prompt, "subagent_type": ty});
        if let Some(m) = model {
            ti["model"] = json!(m);
        }
        json!({"session_id": "s", "tool_name": "Agent", "tool_input": ti})
    }

    /// Routing on (it's opt-in), plus `extra`.
    fn prefs(extra: Value) -> Prefs {
        let mut v = json!({"route.by_task": "on"});
        v.as_object_mut().unwrap().extend(extra.as_object().cloned().unwrap_or_default());
        Prefs::from_value(v)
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
        // by default routing never moves a subagent up: work keeps the env var's model
        let fix = input("Fix bugs", "Fix the failing tests in crates/core.", "general-purpose", None);
        assert_eq!(decide(&fix, &p, Some("opus"), Some("sonnet"), None, 0).event.action, "same");
        assert_eq!(decide(&fix, &p, Some("opus"), None, None, 0).event.action, "same");
        // a lookup never goes above the env var's model either
        assert_eq!(decide(&gather, &p, Some("opus"), Some("haiku"), None, 0).event.action, "same");
        // opting in moves building up to the main model
        let up = prefs(json!({"route.keep_work_on_main": true}));
        assert_eq!(decide(&fix, &up, Some("opus"), Some("sonnet"), None, 0).input.unwrap()["model"], "opus");
        // a model Claude names: a clear lookup moves down, nothing moves up, other work is kept
        let named = input("Docs lookup", "Search the web for the tokio docs.", "general-purpose", Some("opus"));
        assert_eq!(decide(&named, &p, Some("opus"), Some("sonnet"), None, 0).input.unwrap()["model"], "sonnet");
        let keep = prefs(json!({"route.lower_named": false}));
        assert_eq!(decide(&named, &keep, Some("opus"), Some("sonnet"), None, 0).event.action, "skip-named");
        let named_fix = input("Fix bugs", "Fix the failing tests.", "general-purpose", Some("opus"));
        assert_eq!(decide(&named_fix, &p, Some("opus"), Some("sonnet"), None, 0).event.action, "skip-named");
        let named_cheap = input("Docs lookup", "Search the docs.", "general-purpose", Some("haiku"));
        assert_eq!(decide(&named_cheap, &p, Some("opus"), Some("sonnet"), None, 0).event.action, "skip-named");
        // left alone
        assert_eq!(decide(&input("x", "Make it nicer", "general-purpose", Some("opus")), &p, Some("opus"), None, None, 0).event.action, "skip-named");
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

    #[test]
    fn mod_calls() {
        let dir = std::env::temp_dir().join(format!("th-taskmodel-mod-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let p = prefs(json!({}));
        let call = |v: &Value, p: &Prefs| mod_call(&v.to_string(), p, &dir, 1_800_000_000, None);
        let spawn = |desc: &str, prompt: &str| {
            json!({"op": "spawn", "session_id": "s1", "description": desc, "prompt": prompt, "parent_model": "claude-opus-5-5"})
        };
        // a clear lookup moves down; no need for Haiku
        let out = call(&spawn("Docs lookup", "Search the web for tokio docs."), &p);
        assert_eq!((out["model"].as_str(), out["haiku"].as_bool()), (Some("sonnet"), Some(false)));
        // unclear: ask Haiku first, then decide with its read
        let unclear = spawn("x", "Make it nicer");
        let out = call(&unclear, &p);
        assert_eq!((out["model"].is_null(), out["haiku"].as_bool()), (true, Some(true)));
        let mut h = unclear.clone();
        h["hint"] = json!("gather");
        assert_eq!(call(&h, &p)["model"], "sonnet");
        h["hint"] = json!("unclear");
        let out = call(&h, &p);
        assert_eq!((out["model"].is_null(), out["haiku"].as_bool()), (true, Some(false)), "Haiku can't tell either: left alone");
        // the rules come first: a fix stays where it is whatever Haiku says
        let mut fix = spawn("Fix the parser", "Fix the bug in parser.rs");
        fix["hint"] = json!("gather");
        assert!(call(&fix, &p)["model"].is_null());
        assert_eq!(call(&unclear, &prefs(json!({"route.haiku": false})))["haiku"], false);
        assert!(call(&spawn("Docs lookup", "Search the web for tokio docs."), &prefs(json!({"route.by_task": "dry-run"})))["model"].is_null());
        // forks: small conversations fork as asked; big ones by route.fork
        let fork = |t: f64| json!({"op": "fork", "session_id": "s1", "description": "Try the other fix", "context_tokens": t});
        assert_eq!(call(&fork(10_000.0), &p)["mode"], "copy");
        assert_eq!(call(&fork(200_000.0), &p)["mode"], "ask");
        assert_eq!(call(&fork(200_000.0), &prefs(json!({"route.fork": "summary"})))["mode"], "summary");
        assert_eq!(call(&json!({"op": "fork", "session_id": "s1", "choice": "fresh"}), &p), json!({}));
        let logged = std::fs::read_to_string(dir.join("taskmodel.jsonl")).unwrap();
        assert!(logged.contains("\"via\":\"haiku\"") && logged.contains("fork-summary") && logged.contains("fork-fresh"));
        assert!(!logged.contains("tokio docs") && !logged.contains("nicer"), "prompts aren't logged");
        assert_eq!(logged.lines().filter(|l| l.contains("\"description\":\"x\"")).count(), 3, "the Haiku round trips log once each");
        // the session is the mod's: the PreToolUse hook steps aside
        let mut v = input("Docs lookup", "Search the web for tokio docs.", "general-purpose", None);
        v["session_id"] = json!("s1");
        assert!(!mod_owns(&dir, "s1"));
        call(&json!({"op": "session", "session_id": "s1"}), &p);
        assert!(mod_owns(&dir, "s1"));
        assert!(run(&v.to_string(), &p, &dir, 0, None).is_none());
        call(&json!({"op": "session", "session_id": "../x"}), &p);
        assert!(!dir.join("x").exists() && !mod_owns(&dir, "../x"));
        assert_eq!(call(&json!({"op": "nonsense"}), &p), json!({}));
        assert_eq!(mod_call("not json", &p, &dir, 0, None), json!({}));
        let lookup = spawn("Docs lookup", "Search the web for tokio docs.").to_string();
        assert_eq!(mod_call(&lookup, &Prefs::from_value(json!({})), &dir, 0, None), json!({}), "routing is opt-in");
        let before = std::fs::read_to_string(dir.join("taskmodel.jsonl")).unwrap_or_default();
        mod_call(&lookup, &prefs(json!({"route.by_task": "off"})), &dir, 0, None);
        assert_eq!(std::fs::read_to_string(dir.join("taskmodel.jsonl")).unwrap_or_default(), before, "off logs nothing");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
