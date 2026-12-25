//! Classify one transcript line. Tolerant: unknown shapes become `Line::Skip`.
//!
//! Verified on Claude Code 2.1.332:
//! - streaming writes one assistant row per content block, all carrying the same
//!   `usage` -> callers must dedupe on (requestId, message.id);
//! - subagents live in `<session>/subagents/agent-<id>.jsonl` with the parent's
//!   sessionId and `isSidechain: true`; they never repeat parent request ids;
//! - limit hits are synthetic assistant rows with `quotaLimits`.

use memchr::memmem;
use serde::Deserialize;
use serde_json::Value;

use crate::pricing;

#[derive(Debug, Clone, Default)]
pub struct Request {
    pub req_id: String,
    pub msg_id: String,
    pub session_id: String,
    pub agent_id: Option<String>,
    pub ts: String,
    pub project: String,
    pub model: String,
    pub entrypoint: String,
    pub effort: Option<String>,
    pub sidechain: bool,
    pub input: u64,
    pub cache_read: u64,
    pub cw5m: u64,
    pub cw1h: u64,
    pub output: u64,
    pub thinking: u64,
    pub web_search: u64,
    pub web_fetch: u64,
    pub fast: bool,
    pub skill: Option<String>,
    pub mcp_server: Option<String>,
    pub mcp_tool: Option<String>,
    pub tools: String,
    pub cc_version: Option<String>,
    pub cost: f64,
    /// git branch the session was on (not stored per request; feeds session_meta)
    pub git_branch: Option<String>,
    /// tool_use blocks on this row (streaming writes one block per row).
    pub tool_uses: Vec<ToolUse>,
}

/// One tool call, with a short, low-sensitivity target: a file path, a host,
/// the program name of a shell command, a subagent type. Never command
/// arguments or file contents (the session's latest prompt is kept separately, as
/// session_meta, unless `collect_prompts` is off).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ToolUse {
    pub id: String,
    pub name: String,
    pub target: Option<String>,
}

/// What a tool returned into the context: size only.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolOutput {
    pub id: String,
    /// text bytes (images excluded: they cost by pixels, not by encoded size)
    pub bytes: u64,
    pub images: u64,
    pub is_error: bool,
    /// bytes the output filter would remove (see `filter`): what the hook would have saved
    pub trim: u64,
}

/// A prompt that started a turn (typed, injected by a peer, a task notification, a schedule...).
#[derive(Debug, Clone, Default)]
pub struct Turn {
    pub origin: String,
    pub prompt_id: Option<String>,
    pub session_id: String,
    pub ts: String,
    pub scheduled_task: Option<String>,
    pub is_meta: bool,
    pub compact: bool,
}

#[derive(Debug, Clone)]
pub struct LimitHit {
    pub ts: String,
    pub session_id: String,
    pub kind: String,
    pub status: String,
    pub resets_at: i64,
    pub overage: Option<String>,
}

#[derive(Debug)]
pub enum Line {
    Request(Box<Request>),
    Turn(Turn),
    ToolResult { session_id: String, ts: String, bytes: u64, sidechain: bool, outputs: Vec<ToolOutput> },
    LimitHit(LimitHit),
    /// What identifies a session: its /rename title, Claude Code's generated title,
    /// the latest prompt (Claude Code stores it already shortened).
    Meta { session_id: String, kind: &'static str, value: String },
    /// Text Claude Code attached to the context: instruction files, the skill listing, an
    /// invoked skill's body, an MCP server's instructions, a hook's output.
    Context(Vec<ContextItem>),
    Skip,
}

/// One piece of attached context and its size. It stays in the conversation, re-read by
/// every later request, until a compaction.
#[derive(Debug, Clone, PartialEq)]
pub struct ContextItem {
    pub session_id: String,
    pub ts: String,
    pub sidechain: bool,
    /// claude_md | memory | nested_rule | skill_listing | skill_body | mcp_instructions | hook | agent_listing
    pub kind: &'static str,
    /// file path, skill name(s), server or hook name
    pub name: String,
    pub chars: i64,
    /// lines of an instruction file, counted from the text the transcript carries (the file
    /// itself is never opened for this: its path may come from a container or another machine)
    pub lines: Option<i64>,
}

fn chars(v: Option<&Value>) -> i64 {
    match v {
        Some(Value::String(s)) => s.chars().count() as i64,
        Some(Value::Array(a)) => a.iter().map(|x| chars(Some(x))).sum(),
        _ => 0,
    }
}

fn context_line(line: &[u8]) -> Option<Line> {
    let v: Value = serde_json::from_slice(line).ok()?;
    let a = v.get("attachment")?;
    let session_id = v.get("sessionId").and_then(Value::as_str)?.to_owned();
    let ts = v.get("timestamp").and_then(Value::as_str)?.to_owned();
    let sidechain = v.get("isSidechain").and_then(Value::as_bool).unwrap_or(false);
    let item = |kind: &'static str, name: String, chars: i64| ContextItem { session_id: session_id.clone(), ts: ts.clone(), sidechain, kind, name, chars, lines: None };
    let lines = |v: Option<&Value>| v.and_then(Value::as_str).map(|t| t.lines().count() as i64);
    let s = |v: Option<&Value>| v.and_then(Value::as_str).unwrap_or_default().to_owned();
    let mut out = Vec::new();
    match a.get("type").and_then(Value::as_str)? {
        "instructions" => {
            for f in a.get("files").and_then(Value::as_array).into_iter().flatten() {
                let path = s(f.get("path"));
                let kind = if path.ends_with("MEMORY.md") && path.contains("/memory/") { "memory" } else { "claude_md" };
                out.push(ContextItem { lines: lines(f.get("content")), ..item(kind, path, chars(f.get("content"))) });
            }
        }
        "nested_memory" => {
            let c = a.get("content");
            let body = c.and_then(|c| c.get("content"));
            out.push(ContextItem { lines: lines(body), ..item("nested_rule", s(c.and_then(|c| c.get("path")).or(a.get("path"))), chars(body)) });
        }
        "skill_listing" => {
            let names: Vec<&str> = a.get("names").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).collect();
            out.push(item("skill_listing", names.join(","), chars(a.get("content"))));
        }
        "invoked_skills" => {
            for sk in a.get("skills").and_then(Value::as_array).into_iter().flatten() {
                out.push(item("skill_body", s(sk.get("name")), chars(sk.get("content"))));
            }
        }
        "mcp_instructions_delta" => {
            let names = a.get("addedNames").and_then(Value::as_array).cloned().unwrap_or_default();
            let blocks = a.get("addedBlocks").and_then(Value::as_array).cloned().unwrap_or_default();
            for (n, b) in names.iter().zip(blocks.iter()) {
                out.push(item("mcp_instructions", s(Some(n)), chars(Some(b))));
            }
        }
        "hook_additional_context" => out.push(item("hook", s(a.get("hookName")), chars(a.get("content")))),
        "agent_listing_delta" => out.push(item("agent_listing", String::new(), chars(a.get("addedLines")))),
        _ => return None,
    }
    out.retain(|i| i.chars > 0);
    (!out.is_empty()).then_some(Line::Context(out))
}

const META: [(&[u8], &str, &str, &str); 3] = [
    (br#""type":"custom-title""#, "custom-title", "customTitle", "title"),
    (br#""type":"ai-title""#, "ai-title", "aiTitle", "ai_title"),
    (br#""type":"last-prompt""#, "last-prompt", "lastPrompt", "prompt"),
];

fn meta_line(line: &[u8]) -> Option<Line> {
    let (_, ty, field, kind) = META.iter().find(|(pat, ..)| memmem::find(line, pat).is_some())?;
    let v: Value = serde_json::from_slice(line).ok()?;
    if v.get("type").and_then(Value::as_str) != Some(ty) {
        return None;
    }
    let value: String = v.get(*field).and_then(Value::as_str)?.trim().chars().take(400).collect();
    let session_id = v.get("sessionId").and_then(Value::as_str)?.to_owned();
    (!value.is_empty()).then_some(Line::Meta { session_id, kind, value })
}

// ---- raw serde shapes: every field optional -------------------------------

#[derive(Deserialize)]
struct RawRow {
    #[serde(rename = "type")]
    ty: Option<String>,
    #[serde(rename = "requestId")]
    request_id: Option<String>,
    #[serde(rename = "sessionId")]
    session_id: Option<String>,
    #[serde(rename = "agentId")]
    agent_id: Option<String>,
    uuid: Option<String>,
    timestamp: Option<String>,
    cwd: Option<String>,
    #[serde(rename = "gitBranch")]
    git_branch: Option<String>,
    entrypoint: Option<String>,
    version: Option<String>,
    #[serde(rename = "isSidechain", default)]
    is_sidechain: Option<bool>,
    effort: Option<Value>,
    #[serde(rename = "perTurnEffort")]
    per_turn_effort: Option<Value>,
    #[serde(rename = "attributionSkill")]
    skill: Option<Value>,
    #[serde(rename = "attributionMcpServer")]
    mcp_server: Option<Value>,
    #[serde(rename = "attributionMcpTool")]
    mcp_tool: Option<Value>,
    #[serde(rename = "turnOrigin")]
    turn_origin: Option<Value>,
    #[serde(rename = "quotaLimits")]
    quota: Option<RawQuota>,
    #[serde(rename = "promptId")]
    prompt_id: Option<String>,
    #[serde(rename = "scheduledTaskId")]
    scheduled_task_id: Option<Value>,
    #[serde(rename = "isMeta")]
    is_meta: Option<bool>,
    #[serde(rename = "isCompactSummary")]
    is_compact_summary: Option<bool>,
    message: Option<RawMessage>,
}

#[derive(Deserialize)]
struct RawMessage {
    id: Option<String>,
    model: Option<String>,
    usage: Option<RawUsage>,
    content: Option<Value>,
}

#[derive(Deserialize, Default)]
struct RawUsage {
    input_tokens: Option<u64>,
    cache_read_input_tokens: Option<u64>,
    cache_creation_input_tokens: Option<u64>,
    cache_creation: Option<RawCacheCreation>,
    output_tokens: Option<u64>,
    output_tokens_details: Option<RawOutDetails>,
    server_tool_use: Option<RawServerTools>,
    speed: Option<String>,
}

#[derive(Deserialize, Default)]
struct RawCacheCreation {
    ephemeral_5m_input_tokens: Option<u64>,
    ephemeral_1h_input_tokens: Option<u64>,
}

#[derive(Deserialize, Default)]
struct RawOutDetails {
    thinking_tokens: Option<u64>,
}

#[derive(Deserialize, Default)]
struct RawServerTools {
    web_search_requests: Option<u64>,
    web_fetch_requests: Option<u64>,
}

#[derive(Deserialize)]
struct RawQuota {
    status: Option<String>,
    #[serde(rename = "resetsAt")]
    resets_at: Option<i64>,
    #[serde(rename = "rateLimitType")]
    rate_limit_type: Option<String>,
    #[serde(rename = "overageStatus")]
    overage_status: Option<String>,
}

fn as_str(v: &Option<Value>) -> Option<String> {
    match v {
        Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
        Some(Value::Object(o)) => o.get("level").and_then(|l| l.as_str()).map(str::to_owned),
        _ => None,
    }
}

/// Program (and subcommand) of a shell command: "cd x && cargo build --release" -> "cargo build".
/// Never an argument: they can hold passwords (`echo … | docker login`), so the second word is kept
/// only for programs whose second word is a subcommand.
pub fn shell_head(cmd: &str) -> Option<String> {
    for seg in segments(cmd) {
        let mut words = seg.iter().map(String::as_str).filter(|w| !(w.contains('=') && !w.starts_with('-') && !w.starts_with('/')));
        let Some(first) = words.next() else { continue };
        let prog = first.rsplit('/').next().unwrap_or(first).trim_matches(|c| c == '"' || c == '\'');
        if !plain_program(prog) || matches!(prog, "cd" | "export" | "set" | "time" | "sudo" | "env" | "nohup" | "then" | "do" | "if") {
            continue;
        }
        let mut head: String = prog.chars().take(32).collect();
        if let Some(sub) = words.next().filter(|s| SUBCOMMANDS.contains(&prog) && plain_subcommand(s)) {
            head.push(' ');
            head.push_str(sub);
        }
        return Some(head);
    }
    None
}

/// Programs whose second word says what they do ("git commit"), rather than being an argument.
const SUBCOMMANDS: &[&str] = &[
    "git", "gh", "glab", "hg", "jj", "svn", "cargo", "rustup", "npm", "npx", "pnpm", "yarn", "bun", "bunx", "deno", "node-gyp", "nx", "turbo",
    "docker", "docker-compose", "podman", "kubectl", "helm", "terraform", "pulumi", "aws", "gcloud", "az", "go", "brew", "apt", "apt-get", "dnf",
    "yum", "pacman", "pip", "pip3", "pipx", "uv", "uvx", "poetry", "conda", "make", "just", "gradle", "gradlew", "mvn", "mvnw", "dotnet", "swift", "xcrun",
    "systemctl", "launchctl", "tmux", "wrangler", "vercel", "netlify", "fly", "flyctl", "heroku", "supabase", "firebase", "rails", "bundle",
    "gem", "composer", "mix", "flutter", "dart", "claude", "quotavore", "forge", "hardhat", "anchor", "prisma", "openssl", "nix", "zig",
    "stack", "cabal",
];

fn plain_program(w: &str) -> bool {
    !w.is_empty() && w.chars().all(|c| c.is_alphanumeric() || "._+-$~".contains(c))
}

fn plain_subcommand(w: &str) -> bool {
    w.len() <= 24 && w.starts_with(|c: char| c.is_ascii_alphabetic()) && w.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == ':')
}

/// The words of each command in a shell line, split where a new command starts. What's in quotes
/// stays in its word (`PASS="two words" psql` is an assignment, then psql), comments go.
fn segments(cmd: &str) -> Vec<Vec<String>> {
    let (mut out, mut seg, mut word) = (Vec::new(), Vec::new(), String::new());
    let mut quote: Option<char> = None;
    let mut chars = cmd.chars();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (Some('\''), '\\') => word.push(c),
            (_, '\\') => match chars.next() {
                Some('\n') | None => {}
                Some(n) => word.extend([c, n]),
            },
            (Some(q), _) => {
                word.push(c);
                if c == q {
                    quote = None;
                }
            }
            (None, '"' | '\'') => {
                word.push(c);
                quote = Some(c);
            }
            (None, '#') if word.is_empty() => {
                chars.by_ref().find(|c| *c == '\n');
                out.push(std::mem::take(&mut seg));
            }
            (None, '&' | ';' | '|' | '\n' | '(' | ')' | '`') => {
                if !word.is_empty() {
                    seg.push(std::mem::take(&mut word));
                }
                out.push(std::mem::take(&mut seg));
            }
            (None, c) if c.is_whitespace() => {
                if !word.is_empty() {
                    seg.push(std::mem::take(&mut word));
                }
            }
            (None, c) => word.push(c),
        }
    }
    if !word.is_empty() {
        seg.push(word);
    }
    out.push(seg);
    out
}

/// The host of a URL, without a user name or password in front of it.
fn host_of(url: &str) -> Option<String> {
    let rest = url.split_once("://").map(|(_, r)| r).unwrap_or(url);
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = host.rsplit('@').next().unwrap_or("");
    (!host.is_empty()).then(|| host.chars().take(64).collect())
}

/// A stored tool target as it's kept now: versions before 0.10.17 kept the second word of any shell
/// command, and a user name and password in a fetched URL.
pub fn clean_target(tool: &str, target: &str) -> Option<String> {
    match tool {
        "Bash" | "Monitor" => {
            let mut words = target.split_whitespace();
            let prog = words.next().filter(|p| plain_program(p))?;
            match words.next().filter(|s| SUBCOMMANDS.contains(&prog) && plain_subcommand(s)) {
                Some(sub) => Some(format!("{prog} {sub}")),
                None => Some(prog.to_owned()),
            }
        }
        "WebFetch" => host_of(target),
        _ => Some(target.to_owned()),
    }
}

fn target_of(name: &str, input: Option<&Value>) -> Option<String> {
    let g = |k: &str| input.and_then(|i| i.get(k)).and_then(Value::as_str);
    match name {
        "Read" | "Write" | "Edit" | "MultiEdit" | "NotebookEdit" => g("file_path").or(g("notebook_path")).map(str::to_owned),
        "Bash" | "Monitor" => g("command").and_then(shell_head),
        "WebFetch" => g("url").and_then(host_of),
        "Agent" | "Task" => g("subagent_type").or(Some("general-purpose")).map(str::to_owned),
        "Skill" => g("skill").map(str::to_owned),
        "Grep" | "Glob" => g("path").map(str::to_owned),
        _ => None,
    }
}

fn tool_uses(content: &Option<Value>) -> Vec<ToolUse> {
    let mut out = Vec::new();
    if let Some(Value::Array(blocks)) = content {
        for b in blocks {
            if b.get("type").and_then(Value::as_str) != Some("tool_use") {
                continue;
            }
            let Some(name) = b.get("name").and_then(Value::as_str) else { continue };
            let id = b.get("id").and_then(Value::as_str).unwrap_or_default(); // empty: counted, not stored per call
            out.push(ToolUse { id: id.to_owned(), name: name.to_owned(), target: target_of(name, b.get("input")) });
        }
    }
    out
}

fn tool_outputs(content: &Option<Value>) -> Vec<ToolOutput> {
    let mut out = Vec::new();
    if let Some(Value::Array(blocks)) = content {
        for b in blocks {
            if b.get("type").and_then(Value::as_str) != Some("tool_result") {
                continue;
            }
            let Some(id) = b.get("tool_use_id").and_then(Value::as_str) else { continue };
            let (mut bytes, mut images, mut trim) = (0u64, 0u64, 0u64);
            let rules = crate::filter::Rules::all();
            let cut = |t: &str| (t.len() - crate::filter::filtered_len(t, &rules).min(t.len())) as u64;
            match b.get("content") {
                Some(Value::String(s)) => {
                    bytes = s.len() as u64;
                    trim = cut(s);
                }
                Some(Value::Array(parts)) => {
                    for p in parts {
                        match (p.get("type").and_then(Value::as_str), p.get("text").and_then(Value::as_str)) {
                            (Some("image"), _) => images += 1,
                            (_, Some(t)) => {
                                bytes += t.len() as u64;
                                trim += cut(t);
                            }
                            _ => bytes += p.to_string().len() as u64,
                        }
                    }
                }
                Some(v) => bytes = v.to_string().len() as u64,
                None => {}
            }
            out.push(ToolOutput { id: id.to_owned(), bytes, images, is_error: b.get("is_error").and_then(Value::as_bool).unwrap_or(false), trim });
        }
    }
    out
}

/// Classify a raw transcript line without allocating for lines we don't need.
/// A session ID as Claude Code writes them (a UUID): letters, digits, `-` and `_`, at most 64.
/// Anything else is refused at the door, because IDs end up in file names, URLs and commands.
pub fn valid_session_id(s: &str) -> bool {
    (1..=64).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Text from a transcript, a skill or another machine, made safe to print: control characters
/// (escape sequences that could rewrite the terminal) are dropped; newlines and tabs stay.
pub fn printable(s: &str) -> std::borrow::Cow<'_, str> {
    if s.chars().all(|c| !c.is_control() || c == '\n' || c == '\t') {
        std::borrow::Cow::Borrowed(s)
    } else {
        std::borrow::Cow::Owned(s.chars().filter(|&c| !c.is_control() || c == '\n' || c == '\t').collect())
    }
}

/// The same on one line: newlines and tabs become spaces too. For table cells, titles, labels
/// and anything else printed inside a line (the status line, a notification).
pub fn printable_line(s: &str) -> String {
    s.chars().filter_map(|c| match c {
        '\n' | '\r' | '\t' => Some(' '),
        c if c.is_control() => None,
        c => Some(c),
    }).collect()
}

impl Line {
    /// Its session ID, if it names one: missing is allowed (older rows), malformed isn't.
    fn session_ok(&self) -> bool {
        let id = match self {
            Line::Request(r) => r.session_id.as_str(),
            Line::Turn(t) => t.session_id.as_str(),
            Line::ToolResult { session_id, .. } | Line::Meta { session_id, .. } => session_id.as_str(),
            Line::LimitHit(h) => h.session_id.as_str(),
            Line::Context(items) => return items.iter().all(|i| i.session_id.is_empty() || valid_session_id(&i.session_id)),
            Line::Skip => return true,
        };
        id.is_empty() || valid_session_id(id)
    }
}

/// One transcript line. A line whose session ID isn't a plain ID is skipped.
pub fn classify(line: &[u8]) -> Line {
    let l = classify_line(line);
    if l.session_ok() { l } else { Line::Skip }
}

fn classify_line(line: &[u8]) -> Line {
    let is_assistant = memmem::find(line, br#""type":"assistant""#).is_some();
    let is_user = !is_assistant && memmem::find(line, br#""type":"user""#).is_some();
    if !is_assistant && !is_user {
        if memmem::find(line, br#""type":"attachment""#).is_some() {
            return context_line(line).unwrap_or(Line::Skip);
        }
        return meta_line(line).unwrap_or(Line::Skip);
    }
    if is_user {
        let has_origin = memmem::find(line, br#""turnOrigin""#).is_some();
        let has_tool_result = memmem::find(line, br#""toolUseResult""#).is_some();
        if !has_origin && !has_tool_result {
            return Line::Skip;
        }
        let Ok(row) = serde_json::from_slice::<RawRow>(line) else { return Line::Skip };
        if row.ty.as_deref() != Some("user") {
            return Line::Skip;
        }
        if has_origin {
            if let Some(o) = as_str(&row.turn_origin) {
                let compact = row.is_compact_summary.unwrap_or(false);
                return Line::Turn(Turn {
                    origin: o,
                    // a compaction summary reuses the prompt id of the turn it summarises
                    prompt_id: if compact { row.uuid.map(|u| format!("compact:{u}")) } else { row.prompt_id },
                    session_id: row.session_id.unwrap_or_default(),
                    ts: row.timestamp.unwrap_or_default(),
                    scheduled_task: match row.scheduled_task_id {
                        Some(Value::String(s)) => Some(s),
                        Some(Value::Number(n)) => Some(n.to_string()),
                        _ => None,
                    },
                    is_meta: row.is_meta.unwrap_or(false),
                    compact,
                });
            }
        }
        if has_tool_result {
            return Line::ToolResult {
                outputs: tool_outputs(&row.message.as_ref().and_then(|m| m.content.clone())),
                session_id: row.session_id.unwrap_or_default(),
                ts: row.timestamp.unwrap_or_default(),
                bytes: line.len() as u64,
                sidechain: row.is_sidechain.unwrap_or(false),
            };
        }
        return Line::Skip;
    }

    // assistant
    if memmem::find(line, br#""usage""#).is_none() && memmem::find(line, br#""quotaLimits""#).is_none() {
        return Line::Skip;
    }
    let Ok(row) = serde_json::from_slice::<RawRow>(line) else { return Line::Skip };
    if row.ty.as_deref() != Some("assistant") {
        return Line::Skip;
    }
    let msg = match row.message {
        Some(m) => m,
        None => return Line::Skip,
    };
    let model = msg.model.clone().unwrap_or_else(|| "unknown".into());

    if model == "<synthetic>" {
        if let Some(q) = row.quota {
            return Line::LimitHit(LimitHit {
                ts: row.timestamp.unwrap_or_default(),
                session_id: row.session_id.unwrap_or_default(),
                kind: q.rate_limit_type.unwrap_or_else(|| "unknown".into()),
                status: q.status.unwrap_or_else(|| "unknown".into()),
                resets_at: q.resets_at.unwrap_or(0),
                overage: q.overage_status,
            });
        }
        return Line::Skip;
    }

    let Some(u) = msg.usage else { return Line::Skip };
    let cc = u.cache_creation.unwrap_or_default();
    let mut cw5m = cc.ephemeral_5m_input_tokens.unwrap_or(0);
    let cw1h = cc.ephemeral_1h_input_tokens.unwrap_or(0);
    if cw5m + cw1h == 0 {
        cw5m = u.cache_creation_input_tokens.unwrap_or(0); // older rows: no split
    }
    let stu = u.server_tool_use.unwrap_or_default();
    let fast = u.speed.as_deref() == Some("fast");
    let input = u.input_tokens.unwrap_or(0);
    let cache_read = u.cache_read_input_tokens.unwrap_or(0);
    let output = u.output_tokens.unwrap_or(0);

    let req = Request {
        // a response comes as one row per block, each with its own uuid: without a request id (some
        // gateways send none) the message's id is what they share
        req_id: row.request_id.or_else(|| msg.id.clone().filter(|m| !m.is_empty())).or(row.uuid).unwrap_or_default(),
        msg_id: msg.id.unwrap_or_default(),
        session_id: row.session_id.unwrap_or_default(),
        agent_id: row.agent_id,
        ts: row.timestamp.unwrap_or_default(),
        project: row.cwd.unwrap_or_default(),
        cost: pricing::cost_usd(&model, input, cache_read, cw5m, cw1h, output, fast),
        model,
        entrypoint: row.entrypoint.unwrap_or_else(|| "unknown".into()),
        effort: as_str(&row.per_turn_effort).or_else(|| as_str(&row.effort)),
        sidechain: row.is_sidechain.unwrap_or(false),
        input,
        cache_read,
        cw5m,
        cw1h,
        output,
        thinking: u.output_tokens_details.and_then(|d| d.thinking_tokens).unwrap_or(0),
        web_search: stu.web_search_requests.unwrap_or(0),
        web_fetch: stu.web_fetch_requests.unwrap_or(0),
        fast,
        skill: as_str(&row.skill),
        mcp_server: as_str(&row.mcp_server),
        mcp_tool: as_str(&row.mcp_tool),
        tool_uses: tool_uses(&msg.content),
        tools: String::new(),
        cc_version: row.version,
        git_branch: row.git_branch.filter(|b| !b.is_empty() && b != "HEAD"),
    };
    if req.req_id.is_empty() && req.msg_id.is_empty() {
        return Line::Skip;
    }
    let mut req = req;
    req.tools = req.tool_uses.iter().map(|t| t.name.as_str()).collect::<Vec<_>>().join(",");
    Line::Request(Box::new(req))
}

#[cfg(test)]
mod tests {
    use super::*;

    const ASSISTANT: &str = r#"{"type":"assistant","requestId":"req_1","sessionId":"s1","timestamp":"2026-11-28T18:26:23.045Z","cwd":"/p","entrypoint":"cli","effort":"high","isSidechain":false,"attributionSkill":"claude-api","message":{"id":"msg_1","model":"claude-opus-5","content":[{"type":"tool_use","name":"Bash","input":{}}],"usage":{"input_tokens":2,"cache_creation_input_tokens":14333,"cache_read_input_tokens":32125,"output_tokens":1084,"output_tokens_details":{"thinking_tokens":664},"server_tool_use":{"web_search_requests":0,"web_fetch_requests":0},"cache_creation":{"ephemeral_1h_input_tokens":14333,"ephemeral_5m_input_tokens":0},"speed":"standard"}}}"#;

    #[test]
    fn parses_real_assistant_row() {
        let Line::Request(r) = classify(ASSISTANT.as_bytes()) else { panic!("not a request") };
        assert_eq!(r.req_id, "req_1");
        assert_eq!(r.msg_id, "msg_1");
        assert_eq!(r.cw1h, 14333);
        assert_eq!(r.cw5m, 0);
        assert_eq!(r.thinking, 664);
        assert_eq!(r.tools, "Bash");
        assert_eq!(r.skill.as_deref(), Some("claude-api"));
        assert_eq!(r.effort.as_deref(), Some("high"));
        assert!(r.cost > 0.0);
    }

    #[test]
    fn limit_hit_row() {
        let l = r#"{"type":"assistant","sessionId":"s1","timestamp":"2026-11-16T22:35:55.638Z","quotaLimits":{"status":"rejected","resetsAt":1794872400,"rateLimitType":"five_hour","overageStatus":"rejected"},"message":{"id":"x","model":"<synthetic>","usage":{"input_tokens":0,"output_tokens":0,"output_tokens_details":null}}}"#;
        let Line::LimitHit(h) = classify(l.as_bytes()) else { panic!("not a limit hit") };
        assert_eq!(h.kind, "five_hour");
        assert_eq!(h.status, "rejected");
        assert_eq!(h.resets_at, 1794872400);
    }

    #[test]
    fn turn_origin_row() {
        let l = r#"{"type":"user","turnOrigin":"peer","sessionId":"s1","message":{"role":"user","content":"hi"}}"#;
        match classify(l.as_bytes()) {
            Line::Turn(t) => assert_eq!(t.origin, "peer"),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn tool_targets_are_short_and_argument_free() {
        assert_eq!(shell_head("cd /x && cargo build --release 2>&1 | tail").as_deref(), Some("cargo build"));
        assert_eq!(shell_head("FOO=1 /usr/bin/python3 -I script.py").as_deref(), Some("python3"));
        assert_eq!(shell_head("git commit -m 'secret message'").as_deref(), Some("git commit"));
        assert_eq!(shell_head("curl -s https://x.y/?token=abc").as_deref(), Some("curl"));
        assert_eq!(shell_head("   ").as_deref(), None);
        // arguments are never kept, wherever they are
        assert_eq!(shell_head("echo hunter2 | docker login -u me --password-stdin").as_deref(), Some("echo"));
        assert_eq!(shell_head(r#"PGPASSWORD="correct horse battery" psql -h db"#).as_deref(), Some("psql"));
        assert_eq!(shell_head("PASS='a b' ./deploy.sh prod").as_deref(), Some("deploy.sh"));
        assert_eq!(shell_head("TOKEN=$(echo abc123def) curl x").as_deref(), Some("echo"));
        assert_eq!(shell_head("vault login s3cr3t").as_deref(), Some("vault"));
        assert_eq!(shell_head("# don't look; secret\ncargo test").as_deref(), Some("cargo test"));
        assert_eq!(shell_head(r"X=a\ b psql").as_deref(), Some("psql"));
        assert_eq!(host_of("https://alice:s3cret@example.com/x").as_deref(), Some("example.com"));
        assert_eq!(clean_target("Bash", "echo hunter2").as_deref(), Some("echo"));
        assert_eq!(clean_target("Bash", "git commit").as_deref(), Some("git commit"));
        assert_eq!(clean_target("WebFetch", "a:b@example.com").as_deref(), Some("example.com"));
        assert_eq!(clean_target("Read", "/a b/c d").as_deref(), Some("/a b/c d"));
        assert_eq!(host_of("https://docs.x.com/a?b=c").as_deref(), Some("docs.x.com"));
        let row = r#"{"type":"assistant","requestId":"r","sessionId":"s","message":{"id":"m","model":"claude-opus-5-5","content":[{"type":"tool_use","id":"tu1","name":"Read","input":{"file_path":"/a/b.rs"}},{"type":"tool_use","id":"tu2","name":"Bash","input":{"command":"ls -la"}}],"usage":{"input_tokens":1}}}"#;
        let Line::Request(r) = classify(row.as_bytes()) else { panic!() };
        assert_eq!(r.tools, "Read,Bash");
        assert_eq!(r.tool_uses[0], ToolUse { id: "tu1".into(), name: "Read".into(), target: Some("/a/b.rs".into()) });
        assert_eq!(r.tool_uses[1].target.as_deref(), Some("ls"));
    }

    #[test]
    fn tool_result_sizes_per_call() {
        let row = r#"{"type":"user","sessionId":"s","timestamp":"t","toolUseResult":{"stdout":"x"},"message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"tu1","content":"hello","is_error":false},{"type":"tool_result","tool_use_id":"tu2","content":[{"type":"text","text":"abc"},{"type":"image","source":{"type":"base64","data":"AAAAAAAAAAAAAAAA"}}],"is_error":true}]}}"#;
        let Line::ToolResult { outputs, .. } = classify(row.as_bytes()) else { panic!() };
        assert_eq!(outputs, vec![
            ToolOutput { id: "tu1".into(), bytes: 5, images: 0, is_error: false, trim: 0 },
            ToolOutput { id: "tu2".into(), bytes: 3, images: 1, is_error: true, trim: 0 },
        ]);
    }

    #[test]
    fn session_titles_and_last_prompt() {
        let t = |l: &str| match classify(l.as_bytes()) {
            Line::Meta { session_id, kind, value } => Some((session_id, kind, value)),
            _ => None,
        };
        assert_eq!(t(r#"{"type":"custom-title","customTitle":"quotavore","sessionId":"s1"}"#), Some(("s1".into(), "title", "quotavore".into())));
        assert_eq!(t(r#"{"type":"ai-title","aiTitle":"Usage tracker","sessionId":"s1"}"#), Some(("s1".into(), "ai_title", "Usage tracker".into())));
        assert_eq!(t(r#"{"type":"last-prompt","lastPrompt":"fix the bug","leafUuid":"x","sessionId":"s1"}"#).unwrap().1, "prompt");
        // a quoted mention inside some other row is not a title
        assert!(t(r#"{"type":"system","content":"{\"type\":\"ai-title\"}","sessionId":"s1"}"#).is_none());
        assert!(t(r#"{"type":"ai-title","aiTitle":"  ","sessionId":"s1"}"#).is_none());
    }

    #[test]
    fn garbage_is_skipped_not_fatal() {
        assert!(matches!(classify(b"not json"), Line::Skip));
        assert!(matches!(classify(br#"{"type":"assistant","message":42,"usage":1}"#), Line::Skip));
        // effort as an unexpected object shape must not lose the request
        let odd = ASSISTANT.replace(r#""effort":"high""#, r#""effort":{"level":"xhigh"}"#);
        let Line::Request(r) = classify(odd.as_bytes()) else { panic!() };
        assert_eq!(r.effort.as_deref(), Some("xhigh"));
    }

    #[test]
    fn attached_context_is_sized_by_source() {
        let l = r#"{"type":"attachment","isSidechain":false,"sessionId":"s","timestamp":"2026-12-01T10:00:00Z","attachment":{"type":"instructions","files":[{"path":"/p/CLAUDE.md","type":"Project","content":"abcd"},{"path":"/h/.claude/projects/x/memory/MEMORY.md","type":"AutoMem","content":"xy"}]}}"#;
        let Line::Context(items) = classify(l.as_bytes()) else { panic!() };
        assert_eq!(items.iter().map(|i| (i.kind, i.name.as_str(), i.chars)).collect::<Vec<_>>(),
                   vec![("claude_md", "/p/CLAUDE.md", 4), ("memory", "/h/.claude/projects/x/memory/MEMORY.md", 2)]);
        // line counts come from the text in the transcript, not from the file
        assert_eq!(items.iter().map(|i| i.lines).collect::<Vec<_>>(), [Some(1), Some(1)]);
        let l = r#"{"type":"attachment","sessionId":"s","timestamp":"t","attachment":{"type":"nested_memory","path":"/p/a/CLAUDE.md","content":{"path":"/p/a/CLAUDE.md","content":"one\ntwo\nthree"}}}"#;
        let Line::Context(items) = classify(l.as_bytes()) else { panic!() };
        assert_eq!((items[0].kind, items[0].lines), ("nested_rule", Some(3)));
        let l = r#"{"type":"attachment","sessionId":"s","timestamp":"t","attachment":{"type":"skill_listing","content":"0123456789","names":["a","b"]}}"#;
        let Line::Context(items) = classify(l.as_bytes()) else { panic!() };
        assert_eq!((items[0].kind, items[0].name.as_str(), items[0].chars), ("skill_listing", "a,b", 10));
        let l = r#"{"type":"attachment","sessionId":"s","timestamp":"t","attachment":{"type":"hook_additional_context","content":["abc","de"],"hookName":"PostToolUse:Edit"}}"#;
        let Line::Context(items) = classify(l.as_bytes()) else { panic!() };
        assert_eq!((items[0].kind, items[0].chars), ("hook", 5));
        assert!(matches!(classify(br#"{"type":"attachment","sessionId":"s","timestamp":"t","attachment":{"type":"date"}}"#), Line::Skip));
    }

    #[test]
    fn refuses_odd_session_ids_and_strips_terminal_escapes() {
        assert!(valid_session_id("0a1b2c3d-4e5f-6789-abcd-ef0123456789"));
        assert!(valid_session_id("agent_x-1"));
        for bad in ["", "../x", "a b", "a;rm -rf", "x'y", "a\u{1b}[2J", &"a".repeat(65), "é"] {
            assert!(!valid_session_id(bad), "{bad:?}");
        }
        let l = r#"{"type":"user","sessionId":"../../etc","turnOrigin":"human","timestamp":"2026-01-01T00:00:00Z","message":{"content":"hi"}}"#;
        assert!(matches!(classify(l.as_bytes()), Line::Skip));
        assert_eq!(printable("plain\ttext\nok"), "plain\ttext\nok");
        assert_eq!(printable("a\u{1b}]52;c;Zm9v\u{7}b\u{9b}2Jc\r"), "a]52;c;Zm9vb2Jc");
    }
}
