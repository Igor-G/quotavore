//! Recommendations: rules over the local database that say where tokens go
//! without earning much, what to change, and what that is worth.
//!
//! Every finding carries its evidence, an estimate in list-price dollars per
//! week, and optionally concrete settings changes. Applying, undoing and
//! checking whether a change paid off live in the CLI (`quotavore apply`).
//!
//! Estimates are deliberately simple and stated as such:
//! - **carry cost**: a tool output enters the context once (cache write) and is
//!   re-read on every later request of the same conversation until a compaction;
//! - text ≈ 4 bytes per token, an image ≈ 1,500 tokens.

use std::collections::HashMap;

use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::pricing::{self, price_for};

pub const TOKENS_PER_IMAGE: f64 = 1500.0;
/// Tool output bytes per token, measured: when one output lands between two requests the
/// context grows by its tokens. Over a month of such outputs (shell, file reads, MCP) the median
/// was 2.4, so the usual 4 (English prose) undercounts tool output by about 1.6×.
pub const BYTES_PER_TOKEN: f64 = 2.5;

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "lowercase")]
pub enum Tier {
    /// Reversible and behaviour-neutral: applied automatically when auto-apply is on.
    Auto,
    /// A real trade-off: applied only when the user says so.
    Review,
    /// Nothing to flip: a habit or workflow change.
    Advice,
}

/// Which settings file a change goes to.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "lowercase", tag = "scope", content = "dir")]
pub enum Target {
    /// ~/.claude/settings.json
    User,
    /// <project>/.claude/settings.local.json (personal, not committed)
    Project(String),
    /// a whole file (an agent definition, a skill's SKILL.md), written with `Op::Write`
    File(String),
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "lowercase", tag = "op", content = "value")]
pub enum Op {
    /// Set the key to this value.
    Set(Value),
    /// Add this value to the array at the key (once).
    Append(Value),
    /// Write the whole file (`Target::File`). `expect`: what the file held when the change was
    /// worked out (None: it must not exist); if it changed since, the change is refused.
    Write { content: String, expect: Option<String> },
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Change {
    pub target: Target,
    /// JSON path inside the settings file, e.g. ["env", "BASH_MAX_OUTPUT_LENGTH"].
    pub path: Vec<String>,
    pub op: Op,
}

/// What `quotavore applied` measures before and after a change: the share of
/// spend in some slice, so it is independent of how busy a week was.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Metric {
    TopTierSubagentShare,
    CarryShare { group: String },
    OriginShare { origin: String },
    McpShare { server: String, project: String },
    BigContextShare,
    /// what cache writes cost (5m at 1.25×, 1h at 2× input)
    CacheWriteShare,
    /// output (incl. thinking) on one model
    OutputShare { model: String },
    /// re-reading attached context of one kind (skill_listing, skill_body, claude_md, …)
    ContextShare { source: String },
    /// spend on a top-tier model in a slice: `read_only_subagents`, `skill:<name>`, `headless`
    TopTierShare { slice: String },
    /// keeping failed tool output in context
    ErrorCarryShare,
    /// keeping shell output that a later run of the same command replaced
    SupersededShare,
    /// one part of spend: big_turns | cold_resume | subagent_nested | subagent_over_100k | subagent_costly
    Part { part: String },
    None,
}

/// How the saving was worked out (shown next to it).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum Basis {
    /// Your real requests repriced under the change: exact for the same requests.
    Measured,
    /// A model of what would change (e.g. how much Claude reads back): an estimate.
    #[default]
    Modelled,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Finding {
    /// Stable id: the same problem keeps the same id across runs.
    pub id: String,
    pub tier: Tier,
    pub title: String,
    pub evidence: Vec<String>,
    /// Weekly list-price $ of the slice this finding is about.
    pub impact_usd_week: f64,
    /// Weekly $ an applied fix would plausibly save (None: can't estimate).
    pub saving_usd_week: Option<f64>,
    pub fix: String,
    pub changes: Vec<Change>,
    #[serde(default)]
    pub basis: Basis,
    pub metric: Metric,
}

/// Inputs that don't come from the database.
#[derive(Default, Clone)]
pub struct Context {
    /// ~/.claude/settings.json, to skip changes that are already in place.
    pub user_settings: Value,
    /// managed-settings.json (MDM / admin), which wins over the user's file.
    pub managed_settings: Value,
    /// Installed Claude Code version; settings newer than it are not proposed.
    pub claude_version: Option<(u32, u32, u32)>,
    pub home: String,
    /// Quotavore's own settings (thresholds, the model to suggest, hidden findings)
    pub prefs: crate::prefs::Prefs,
}

fn read_json(p: &std::path::Path) -> Value {
    std::fs::read(p).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or(Value::Null)
}

/// "2.1.333 (Claude Code)" -> (2, 1, 333)
pub fn parse_version(s: &str) -> Option<(u32, u32, u32)> {
    let v = s.split_whitespace().next()?;
    let mut it = v.split('.').map(|p| p.parse::<u32>().ok());
    Some((it.next()??, it.next()??, it.next()??))
}

/// Ask the `claude` binary for its version: on PATH, else the usual install spots
/// (the agent runs under launchd with a minimal PATH).
fn claude_version(home: &str) -> Option<(u32, u32, u32)> {
    let candidates = ["claude".to_owned(), format!("{home}/.local/bin/claude"), format!("{home}/.claude/local/claude"),
                      "/opt/homebrew/bin/claude".to_owned(), "/usr/local/bin/claude".to_owned()];
    candidates.iter().find_map(|bin| {
        let out = std::process::Command::new(bin).arg("--version").output().ok()?;
        parse_version(&String::from_utf8_lossy(&out.stdout))
    })
}

impl Context {
    pub fn load() -> Self {
        let home = dirs::home_dir().map(|h| h.display().to_string()).unwrap_or_default();
        let managed = ["/Library/Application Support/ClaudeCode/managed-settings.json", "/etc/claude-code/managed-settings.json"]
            .iter()
            .map(|p| read_json(std::path::Path::new(p)))
            .find(|v| !v.is_null())
            .unwrap_or(Value::Null);
        Self {
            user_settings: read_json(&crate::paths::claude_settings()),
            managed_settings: managed,
            claude_version: claude_version(&home),
            home,
            prefs: crate::prefs::Prefs::load(),
        }
    }
    /// A settings key as Claude Code would see it (managed first, then the user's file).
    pub(crate) fn setting(&self, path: &[&str]) -> Option<&Value> {
        [&self.managed_settings, &self.user_settings]
            .into_iter()
            .find_map(|s| path.iter().try_fold(s, |v, k| v.get(k)).filter(|v| !v.is_null()))
    }
    /// An env var set in settings (either file) or in the environment Claude Code inherits.
    pub(crate) fn env(&self, key: &str) -> Option<Value> {
        // tests see only the settings they're given, not the environment they run in
        self.setting(&["env", key]).cloned().or_else(|| if cfg!(test) { None } else { std::env::var(key).ok().map(Value::String) })
    }
    /// Any `modelSettings.<model>.<key>` in either file.
    fn per_model(&self, key: &str) -> bool {
        [&self.managed_settings, &self.user_settings].into_iter().any(|s| {
            s.get("modelSettings").and_then(Value::as_object).is_some_and(|m| m.values().any(|v| v.get(key).is_some()))
        })
    }
    /// Unknown version (no `claude` found) counts as too old: propose, don't write.
    pub(crate) fn supports(&self, min: (u32, u32, u32)) -> bool {
        self.claude_version.is_some_and(|v| v >= min)
    }
    pub(crate) fn short(&self, p: &str) -> String {
        if !self.home.is_empty() && p.starts_with(&self.home) { format!("~{}", &p[self.home.len()..]) } else { p.to_owned() }
    }
}

pub(crate) fn money(x: f64) -> String {
    if x >= 100.0 { format!("${x:.0}") } else { format!("${x:.2}") }
}

fn thousands(n: u64) -> String {
    let d = n.to_string();
    d.chars().enumerate().fold(String::new(), |mut o, (i, c)| {
        if i > 0 && (d.len() - i) % 3 == 0 {
            o.push(',');
        }
        o.push(c);
        o
    })
}

pub(crate) fn top_tier(model: &str) -> bool {
    matches!(pricing::family(model), "opus" | "fable" | "mythos")
}

/// `mcp__<prefix>__tool` prefix for an MCP server name as Claude Code reports it.
pub fn mcp_prefix(server: &str) -> String {
    let s: String = server.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' }).collect();
    format!("mcp__{s}")
}

pub(crate) fn env_change(key: &str, value: &str) -> Change {
    Change { target: Target::User, path: vec!["env".into(), key.into()], op: Op::Set(json!(value)) }
}

// ---- carry cost ----------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct Carried {
    pub session: String,
    pub agent: String,
    pub ts: String,
    pub tool: String,
    pub target: Option<String>,
    pub bytes: u64,
    pub images: u64,
    pub is_error: bool,
    /// bytes the output filter would remove (0 once the filter already ran on it)
    pub trim: u64,
    pub later_requests: usize,
    pub usd: f64,
}

impl Carried {
    pub fn tokens(&self) -> f64 {
        self.bytes as f64 / BYTES_PER_TOKEN + self.images as f64 * TOKENS_PER_IMAGE
    }
    /// Bucket used for findings and for before/after measurement.
    pub fn group(&self) -> String {
        if self.images > 0 {
            "images".into()
        } else if let Some(rest) = self.tool.strip_prefix("mcp__") {
            format!("mcp:{}", rest.split("__").next().unwrap_or(rest))
        } else {
            match self.tool.as_str() {
                "Bash" | "Monitor" => "bash".into(),
                "Read" => "read".into(),
                "WebFetch" | "WebSearch" => "web".into(),
                t => format!("tool:{t}"),
            }
        }
    }
}

struct Req {
    ts: String,
    model: String,
    /// tokens the request actually sent: the ceiling for what can still be in context
    ctx: f64,
}

/// The directory each session started in (where Claude Code reads project settings).
pub fn session_roots(conn: &Connection, from: &str) -> rusqlite::Result<HashMap<String, String>> {
    // SQLite returns the other columns from the row that holds MIN(ts)
    let mut q = conn.prepare(
        "SELECT session_id, project, MIN(ts) FROM requests
         WHERE sidechain = 0 AND session_id IN (SELECT DISTINCT session_id FROM requests WHERE ts >= ?1)
         GROUP BY session_id")?;
    let v = q.query_map([from], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?.unwrap_or_default())))?
        .collect::<Result<HashMap<_, _>, _>>()?;
    Ok(v)
}

/// Tool outputs in [from, to) and what keeping them in context cost.
///
/// Replays each conversation (session + agent): an output joins the context
/// after it is produced, is paid as a cache write once and a cache read on
/// every later request, and leaves at a compaction, or when the request's
/// real context is too small to still hold it (Claude Code clears old tool
/// results; oldest go first). So the estimate can never exceed what was sent.
pub fn carried(conn: &Connection, from: &str, to: &str) -> rusqlite::Result<Vec<Carried>> {
    let mut reqs: HashMap<(String, String), Vec<Req>> = HashMap::new();
    let mut q = conn.prepare(
        "SELECT session_id, COALESCE(agent_id,''), ts, model, input + cache_read + cw5m + cw1h FROM requests
         WHERE ts >= ?1 AND ts < ?2 ORDER BY ts")?;
    for r in q.query_map([from, to], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?,
            Req { ts: r.get(2)?, model: r.get(3)?, ctx: r.get::<_, i64>(4)? as f64 }))
    })? {
        let (s, a, req) = r?;
        reqs.entry((s, a)).or_default().push(req);
    }
    let mut compactions: HashMap<String, Vec<String>> = HashMap::new();
    let mut q = conn.prepare("SELECT session_id, ts FROM turns WHERE compact = 1 AND ts >= ?1 ORDER BY ts")?;
    for r in q.query_map([from], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
        let (s, ts) = r?;
        compactions.entry(s).or_default().push(ts);
    }

    let mut out = Vec::new();
    let mut q = conn.prepare(
        "SELECT c.session_id, COALESCE(c.agent_id,''), o.ts, c.tool, c.target,
                CASE WHEN f.after IS NOT NULL AND f.after < o.bytes THEN f.after ELSE o.bytes END,
                COALESCE(o.images,0), COALESCE(o.is_error,0), CASE WHEN f.after IS NULL THEN COALESCE(o.trim,0) ELSE 0 END
         FROM tool_outputs o JOIN tool_calls c USING(tool_use_id) LEFT JOIN filter_events f USING(tool_use_id)
         WHERE o.ts >= ?1 AND o.ts < ?2 ORDER BY o.ts")?;
    for r in q.query_map([from, to], |r| {
        Ok(Carried {
            session: r.get(0)?, agent: r.get(1)?, ts: r.get(2)?, tool: r.get(3)?, target: r.get(4)?,
            bytes: r.get::<_, i64>(5)? as u64, images: r.get::<_, i64>(6)? as u64, is_error: r.get::<_, i64>(7)? != 0,
            trim: r.get::<_, i64>(8)? as u64, later_requests: 0, usd: 0.0,
        })
    })? {
        out.push(r?);
    }
    let mut by_conv: HashMap<(String, String), Vec<usize>> = HashMap::new();
    for (i, c) in out.iter().enumerate() {
        by_conv.entry((c.session.clone(), c.agent.clone())).or_default().push(i); // already in ts order
    }
    let none: Vec<String> = Vec::new();
    for (key, idxs) in by_conv {
        let Some(list) = reqs.get(&key) else { continue };
        let comps = if key.1.is_empty() { compactions.get(&key.0).unwrap_or(&none) } else { &none };
        let tokens: Vec<f64> = idxs.iter().map(|&i| out[i].tokens()).collect();
        let mut live: std::collections::VecDeque<usize> = Default::default(); // positions in idxs
        let (mut live_sum, mut next, mut ci) = (0.0, 0usize, 0usize);
        for r in list {
            // outputs and compactions that happened before this request, in time order
            loop {
                let o = idxs.get(next).map(|&i| out[i].ts.as_str()).filter(|t| *t < r.ts.as_str());
                let c = comps.get(ci).map(String::as_str).filter(|t| *t < r.ts.as_str());
                match (o, c) {
                    (Some(ot), Some(ct)) if ct <= ot => { live.clear(); live_sum = 0.0; ci += 1; }
                    (Some(_), _) => { live.push_back(next); live_sum += tokens[next]; next += 1; }
                    (None, Some(_)) => { live.clear(); live_sum = 0.0; ci += 1; }
                    (None, None) => break,
                }
            }
            while live_sum > r.ctx * 0.9 {
                let Some(k) = live.pop_front() else { break };
                live_sum -= tokens[k];
            }
            let p = price_for(&r.model);
            for &k in &live {
                let c = &mut out[idxs[k]];
                if c.later_requests == 0 {
                    c.usd += tokens[k] * p.input * pricing::CACHE_WRITE_5M / 1e6;
                }
                c.later_requests += 1;
                c.usd += tokens[k] * p.cache_read / 1e6;
            }
        }
    }
    Ok(out)
}

// ---- rules ---------------------------------------------------------------------

pub struct Window<'a> {
    pub from: &'a str,
    pub to: &'a str,
    pub days: f64,
}

impl Window<'_> {
    pub(crate) fn weekly(&self, usd: f64) -> f64 {
        usd * 7.0 / self.days.max(1.0)
    }
}

fn total_cost(conn: &Connection, w: &Window) -> f64 {
    conn.query_row("SELECT COALESCE(SUM(cost),0) FROM requests WHERE ts >= ?1 AND ts < ?2", [w.from, w.to], |r| r.get(0))
        .unwrap_or(0.0)
}

pub fn run(conn: &Connection, ctx: &Context, w: &Window) -> anyhow::Result<Vec<Finding>> {
    let mut out = Vec::new();
    let carry = carried(conn, w.from, w.to)?;
    let roots = session_roots(conn, w.from)?;
    // sessions by the name the app shows ("Fernway (~/code/notes-app)")
    let root = |s: &str| {
        let dir = ctx.short(roots.get(s).map(String::as_str).unwrap_or("?"));
        let name = crate::dash::session_name(conn, s).unwrap_or_else(|| s[..s.len().min(8)].to_owned());
        format!("{name} ({dir})")
    };
    subagent_model(conn, ctx, w, &mut out)?;
    carry_rules(ctx, w, &carry, &mut out);
    rereads(ctx, w, &carry, &mut out);
    big_context(conn, &root, ctx, w, &mut out)?;
    unprompted(conn, &root, w, &mut out)?;
    big_turns(conn, &root, w, &mut out)?;
    cold_cache(conn, &root, ctx, w, &mut out)?;
    cache_ttl(conn, ctx, w, &mut out)?;
    effort(conn, ctx, w, &mut out)?;
    attached_context(conn, ctx, w, &mut out)?;
    subagent_patterns(conn, w, &mut out)?;
    mcp_by_project(conn, &roots, ctx, w, &mut out)?;
    context_filters(ctx, w, &carry, &mut out)?;
    crate::route::run(conn, ctx, w, &mut out)?;
    merge_mcp(&mut out);
    // the user's own cut-offs: hidden ids, and savings too small to bother with
    let min = ctx.prefs.num("advise.min_saving_usd_week");
    out.retain(|f| !ctx.prefs.hidden(&f.id) && f.saving_usd_week.unwrap_or(f.impact_usd_week) >= min);
    out.sort_by(|a, b| rank(b).total_cmp(&rank(a)));
    Ok(out)
}

/// Findings with an estimated saving first, by that saving; then the rest by the spend
/// they involve. A saving and "involved" are different quantities, so they don't compete.
fn rank(f: &Finding) -> f64 {
    match f.saving_usd_week {
        Some(s) => 1e9 + s,
        None => f.impact_usd_week,
    }
}

/// Findings that pull the same lever: moving subagent work to a cheaper model is offered
/// three ways (all subagents, only the read-only ones, one skill's), and you'd pick one.
fn lever(id: &str) -> &str {
    if id == "subagent-model" || id == "route:researcher" || id.starts_with("route:skill:") {
        "subagent-model"
    } else {
        id
    }
}

/// What these findings could save together each week, without counting anything twice:
/// alternatives (same lever) count once, at the largest; separate levers each save a share
/// of what the others leave, so they compound instead of adding up.
pub fn combined_saving<'a>(findings: impl IntoIterator<Item = &'a Finding>, total_usd_week: f64) -> f64 {
    if total_usd_week <= 0.0 {
        return 0.0;
    }
    let mut best: HashMap<&str, f64> = HashMap::new();
    for f in findings {
        if let Some(s) = f.saving_usd_week.filter(|s| *s > 0.0) {
            let e = best.entry(lever(&f.id)).or_default();
            *e = e.max(s);
        }
    }
    let kept: f64 = best.values().map(|s| 1.0 - (s / total_usd_week).min(1.0)).product();
    total_usd_week * (1.0 - kept)
}

/// "<server> results stay in context" says the same as "<server> in <project>" from another
/// angle: fold it into the project finding (which has the fix) instead of listing both.
fn merge_mcp(out: &mut Vec<Finding>) {
    let mut i = 0;
    while i < out.len() {
        let f = &out[i];
        let server = f.id.strip_prefix("carry:mcp:").map(str::to_owned);
        let folded = match server {
            Some(server) if f.changes.is_empty() => {
                let target = out.iter().enumerate()
                    .filter(|(_, g)| g.id.starts_with("mcp:") && g.id.split_once('@').is_some_and(|(s, _)| mcp_prefix(&s[4..]) == format!("mcp__{server}")))
                    .max_by(|a, b| a.1.impact_usd_week.total_cmp(&b.1.impact_usd_week))
                    .map(|(j, _)| j);
                if let Some(j) = target {
                    let head = out[i].evidence.first().cloned().unwrap_or_default();
                    let fix = out[i].fix.clone();
                    let g = &mut out[j];
                    g.evidence.push(format!("across all projects, its results kept in context: {head}"));
                    g.fix.push_str(&format!(" Where you do need it: {}", fix.to_lowercase_first()));
                    true
                } else {
                    false
                }
            }
            _ => false,
        };
        if folded { out.remove(i); } else { i += 1; }
    }
}

trait LowerFirst {
    fn to_lowercase_first(&self) -> String;
}
impl LowerFirst for String {
    fn to_lowercase_first(&self) -> String {
        let mut c = self.chars();
        c.next().map(|f| f.to_lowercase().collect::<String>() + c.as_str()).unwrap_or_default()
    }
}

fn subagent_model(conn: &Connection, ctx: &Context, w: &Window, out: &mut Vec<Finding>) -> anyhow::Result<()> {
    if ctx.env("CLAUDE_CODE_SUBAGENT_MODEL").is_some() || crate::route::by_task_installed(ctx) {
        return Ok(()); // already set, or the task-routing hook picks per launch
    }
    let mut q = conn.prepare(
        "SELECT COALESCE(a.agent_type,'general-purpose'), r.model, SUM(r.cost), COUNT(DISTINCT r.agent_id)
         FROM requests r LEFT JOIN agents a ON a.session_id = r.session_id AND a.agent_id = r.agent_id
         WHERE r.sidechain = 1 AND r.ts >= ?1 AND r.ts < ?2 GROUP BY 1, 2 ORDER BY 3 DESC")?;
    let rows: Vec<(String, String, f64, i64)> =
        q.query_map([w.from, w.to], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?.collect::<Result<_, _>>()?;
    let cheap = ctx.prefs.choice("advise.cheaper_model");
    let sonnet = price_for(&format!("claude-{cheap}-5-5"));
    let (mut impact, mut saving, mut ev) = (0.0, 0.0, Vec::new());
    let mut builtin_note = Vec::new();
    for (ty, model, cost, n) in rows {
        if !top_tier(&model) || ty == "fork" {
            continue; // forks always run on the parent's model
        }
        if ty == "Explore" || ty == "Plan" {
            builtin_note.push(format!("{ty} ({n} agent{}, {})", if n == 1 { "" } else { "s" }, money(w.weekly(cost))));
            continue; // the env var doesn't reach these built-ins
        }
        let ratio = 1.0 - sonnet.input / price_for(&model).input;
        impact += cost;
        saving += cost * ratio.max(0.0);
        ev.push(format!("{ty} on {model}: {n} agent{}, {} this period", if n == 1 { "" } else { "s" }, money(cost)));
    }
    if w.weekly(saving) < 5.0 {
        return Ok(());
    }
    if !builtin_note.is_empty() {
        ev.push(format!("not covered by this setting: {} (they need an agent file with `model:`)", builtin_note.join(", ")));
    }
    // what that spend is for: research and exploring hold up on Sonnet, coding is the trade-off
    let prof = crate::subagents::profile(conn, w.from, w.to)?;
    let purposes: Vec<String> = prof.by_purpose.iter().filter(|g| w.weekly(g.usd) >= 1.0)
        .map(|g| format!("{} {} ({} runs)", g.name, money(w.weekly(g.usd)), g.runs)).collect();
    if !purposes.is_empty() {
        ev.push(format!("by what the runs did: {}", purposes.join(", ")));
    }
    // read-only work (research, exploring code) is where Sonnet holds up best
    let read_only: f64 = prof.by_purpose.iter().filter(|g| g.name == "research" || g.name == "exploring")
        .map(|g| g.usd * g.top_tier_share).sum();
    let research_note = if read_only > 0.4 * impact {
        format!(" {:.0}% of it is read-only work (web research, reading code): to move only that and keep \
                 building and debugging on your top model, apply the researcher recommendation (route:researcher) \
                 instead.", 100.0 * read_only / impact.max(1e-9))
    } else {
        String::new()
    };
    out.push(Finding {
        id: "subagent-model".into(),
        tier: Tier::Review,
        title: format!("Subagents run on your top model: {}/week", money(w.weekly(impact))),
        evidence: ev,
        impact_usd_week: w.weekly(impact),
        saving_usd_week: Some(w.weekly(saving)),
        fix: "Run subagents that have no model of their own on Sonnet (CLAUDE_CODE_SUBAGENT_MODEL=sonnet). \
              Your main conversation keeps its model; agents that set `model:` keep theirs, and Claude can still \
              pick Opus for one agent when you ask it to. Trade-off: Sonnet is less thorough on hard coding, \
              debugging and review work; search, research and summaries hold up well. Saves up to about half: \
              Sonnet thinks more by default (high effort vs Opus's medium), so some of the gap goes to longer runs."
            .to_owned() + &research_note,
        changes: vec![env_change("CLAUDE_CODE_SUBAGENT_MODEL", &cheap)],
        basis: Basis::Modelled, metric: Metric::TopTierSubagentShare,
    });
    Ok(())
}

#[derive(Default)]
struct Agg {
    n: usize,
    bytes: u64,
    images: u64,
    usd: f64,
    by: HashMap<String, (usize, f64, u64)>, // sub-key -> (n, usd, bytes)
    /// $ above a cap: what truncating to `cap` bytes would have saved
    over_cap: f64,
}

fn carry_rules(ctx: &Context, w: &Window, carry: &[Carried], out: &mut Vec<Finding>) {
    // bashOutputMaxChars: Claude Code shows a successful command's output inline up to
    // 30,000 chars; longer output is saved to a file and Claude gets a 2,000-char preview
    // plus the path. Lowering the ceiling to BASH_CAP moves the 15K–30K band to that
    // preview; failed commands get a head-and-tail excerpt instead and aren't counted.
    let bash_cap = ctx.prefs.num("advise.bash_cap_chars") as u64;
    const BASH_PREVIEW: f64 = 2_200.0; // preview + path
    const FOLLOW_UP: f64 = 0.7; // part of it Claude reads back with grep/Read later (modelled)
    let mcp_tokens = ctx.prefs.num("advise.mcp_cap_tokens") as u64;
    let mcp_cap: u64 = mcp_tokens * 4; // bytes; default MAX_MCP_OUTPUT_TOKENS is 25k
    let mut groups: HashMap<String, Agg> = HashMap::new();
    for c in carry {
        let g = c.group();
        let a = groups.entry(g.clone()).or_default();
        a.n += 1;
        a.bytes += c.bytes;
        a.images += c.images;
        a.usd += c.usd;
        let sub = match g.as_str() {
            "images" | "web" => c.tool.clone(),
            "bash" => c.target.clone().unwrap_or_else(|| "?".into()),
            "read" => c.target.as_deref().map(|t| ctx.short(t)).unwrap_or_default(),
            _ => c.tool.rsplit("__").next().unwrap_or(&c.tool).to_owned(),
        };
        let e = a.by.entry(sub).or_default();
        e.0 += 1;
        e.1 += c.usd;
        e.2 += c.bytes;
        if g == "bash" {
            if !c.is_error && c.bytes > bash_cap {
                a.over_cap += c.usd * (1.0 - BASH_PREVIEW / c.bytes as f64).max(0.0) * FOLLOW_UP;
            }
        } else if g.starts_with("mcp:") && c.bytes > mcp_cap {
            a.over_cap += c.usd * (1.0 - mcp_cap as f64 / c.bytes as f64);
        }
    }
    let top = |a: &Agg, k: usize| -> Vec<String> {
        let mut v: Vec<_> = a.by.iter().collect();
        v.sort_by(|x, y| y.1.1.total_cmp(&x.1.1));
        v.into_iter().take(k).map(|(name, (n, usd, bytes))| {
            format!("{name}: {n} outputs, avg {:.1} KB, carried for {}", *bytes as f64 / *n as f64 / 1000.0, money(*usd))
        }).collect()
    };
    let mut gs: Vec<_> = groups.into_iter().collect();
    gs.sort_by(|a, b| b.1.usd.total_cmp(&a.1.usd));
    for (g, a) in gs {
        let wk = w.weekly(a.usd);
        if wk < 5.0 {
            continue;
        }
        let head = format!("{} outputs ({:.1} MB text, {} images) re-read by later requests: ≈{}/week",
                           a.n, a.bytes as f64 / 1e6, a.images, money(wk));
        let mut ev = vec![head];
        ev.extend(top(&a, 5));
        let (tier, title, fix, changes, saving) = match g.as_str() {
            "images" => (Tier::Advice, format!("Screenshots and images kept in context: ≈{}/week", money(wk)),
                "Every later turn re-reads an image (~1,500 tokens each). Prefer text snapshots (e.g. chrome-devtools \
                 take_snapshot, an accessibility tree) over screenshots, screenshot one element instead of the page, \
                 or do visual checks in a subagent so the images die with it.".to_owned(), vec![], None),
            "bash" => {
                let applied = ctx.setting(&["bashOutputMaxChars"]).is_some();
                let s = w.weekly(a.over_cap);
                if s >= 10.0 && !applied {
                    let mut fix = format!(
                        "Show successful shell output inline only up to {} characters (bashOutputMaxChars; default \
                         30,000). Longer output is saved to a file: Claude sees the first 2,000 characters and the \
                         path, and greps the file when it needs more. Failed commands are unaffected in this estimate.",
                        thousands(bash_cap));
                    if ctx.env("BASH_MAX_OUTPUT_LENGTH").is_some() {
                        fix.push_str(" Setting it makes Claude Code ignore your BASH_MAX_OUTPUT_LENGTH.");
                    }
                    let changes = if ctx.supports((2, 1, 261)) {
                        vec![Change { target: Target::User, path: vec!["bashOutputMaxChars".into()], op: Op::Set(json!(bash_cap)) }]
                    } else {
                        fix.push_str(" Needs Claude Code 2.1.261 or newer: update it first (claude update).");
                        vec![]
                    };
                    (Tier::Review, format!("Large shell outputs stay in context: ≈{}/week", money(wk)), fix, changes, Some(s))
                } else {
                    (Tier::Advice, format!("Shell outputs stay in context: ≈{}/week", money(wk)),
                     "Most of this is many medium outputs, not a few huge ones. Ask for quiet flags (-q, --silent), \
                      `| tail -n 50` on builds and tests, and grep before cat.".to_owned(), vec![], None)
                }
            }
            "read" => (Tier::Advice, format!("Large file reads stay in context: ≈{}/week", money(wk)),
                "Big files read whole are re-read by every later turn. Grep first and read with offset/limit; \
                 keep generated or log files out of the main conversation (a subagent can summarise them).".to_owned(),
                vec![], None),
            "web" => (Tier::Advice, format!("Web results stay in context: ≈{}/week", money(wk)),
                "Do research in a subagent: the pages it reads die with it, only its summary stays.".to_owned(), vec![], None),
            g if g.starts_with("mcp:") => {
                let server = &g[4..];
                let s = w.weekly(a.over_cap);
                let applied = ctx.env("MAX_MCP_OUTPUT_TOKENS").is_some();
                if s >= 10.0 && !applied {
                    (Tier::Review, format!("{server} returns large results: ≈{}/week carried", money(wk)),
                     format!("Cap MCP tool results at {} tokens (default 25,000).", thousands(mcp_tokens)),
                     vec![env_change("MAX_MCP_OUTPUT_TOKENS", &mcp_tokens.to_string())], Some(s))
                } else {
                    (Tier::Advice, format!("{server} results stay in context: ≈{}/week", money(wk)),
                     format!("Use {server} from a subagent for multi-step work so its results don't accumulate in the main conversation."),
                     vec![], None)
                }
            }
            _ => (Tier::Advice, format!("{} outputs stay in context: ≈{}/week", &g[g.find(':').map_or(0, |i| i + 1)..], money(wk)),
                "Large tool results are re-read on every later turn until a compaction.".to_owned(), vec![], None),
        };
        out.push(Finding {
            id: format!("carry:{g}"), tier, title, evidence: ev, impact_usd_week: wk, saving_usd_week: saving,
            fix, changes, basis: Basis::Modelled, metric: Metric::CarryShare { group: g },
        });
    }
}

fn rereads(ctx: &Context, w: &Window, carry: &[Carried], out: &mut Vec<Finding>) {
    let mut per: HashMap<(&str, &str), Vec<&Carried>> = HashMap::new();
    for c in carry.iter().filter(|c| c.tool == "Read") {
        if let Some(t) = c.target.as_deref() {
            per.entry((c.session.as_str(), t)).or_default().push(c);
        }
    }
    let mut files: HashMap<&str, (usize, usize, f64)> = HashMap::new(); // file -> (sessions, extra reads, $)
    for ((_, file), mut v) in per {
        if v.len() < 4 {
            continue;
        }
        v.sort_by(|a, b| a.ts.cmp(&b.ts));
        let extra: f64 = v[1..].iter().map(|c| c.usd).sum();
        let e = files.entry(file).or_default();
        e.0 += 1;
        e.1 += v.len() - 1;
        e.2 += extra;
    }
    let total: f64 = files.values().map(|f| f.2).sum();
    if w.weekly(total) < 3.0 {
        return;
    }
    let mut v: Vec<_> = files.into_iter().collect();
    v.sort_by(|a, b| b.1.2.total_cmp(&a.1.2));
    let skills = v.iter().any(|(f, _)| f.contains("/skills/"));
    let mut ev: Vec<String> = v.iter().take(6).map(|(f, (s, n, usd))| {
        format!("{}: re-read {n}× in {s} session(s), ≈{}", ctx.short(f), money(*usd))
    }).collect();
    if skills {
        ev.push("files under /skills/ are a skill's references: the skill tells Claude to load them again on every use".into());
    }
    out.push(Finding {
        id: "rereads".into(),
        tier: Tier::Advice,
        title: format!("The same files are read again and again: ≈{}/week", money(w.weekly(total))),
        evidence: ev,
        impact_usd_week: w.weekly(total),
        saving_usd_week: Some(w.weekly(total) * 0.5),
        fix: "Repeated reads of an unchanged file add a full copy to the context each time. For skill references, \
              move the essentials into SKILL.md or make the skill say \"read once per session\"; for project files, \
              note the key facts in CLAUDE.md."
            .into(),
        changes: vec![],
        basis: Basis::Modelled, metric: Metric::CarryShare { group: "read".into() },
    });
}

fn big_context(conn: &Connection, root: &dyn Fn(&str) -> String, ctx: &Context, w: &Window, out: &mut Vec<Finding>) -> anyhow::Result<()> {
    let window = ctx.prefs.num("advise.compact_window_tokens") as i64;
    #[allow(non_snake_case)]
    let (WINDOW, BIG) = (window, window as f64);
    let mut q = conn.prepare(
        "SELECT session_id, COUNT(*), AVG(input + cache_read + cw5m + cw1h), MAX(input + cache_read + cw5m + cw1h)
         FROM requests WHERE sidechain = 0 AND ts >= ?1 AND ts < ?2 GROUP BY session_id HAVING COUNT(*) >= 20")?;
    let rows: Vec<(String, i64, f64, i64)> = q
        .query_map([w.from, w.to], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
        .collect::<Result<_, _>>()?;
    // Requests above BIG tokens: what reading the part above BIG cost.
    let mut q = conn.prepare(
        "SELECT session_id, model, SUM(cache_read + input + cw5m + cw1h - ?3), COUNT(*) FROM requests
         WHERE sidechain = 0 AND ts >= ?1 AND ts < ?2 AND cache_read + input + cw5m + cw1h > ?3 GROUP BY session_id, model")?;
    let mut above: HashMap<String, (f64, i64)> = HashMap::new();
    for r in q.query_map(rusqlite::params![w.from, w.to, BIG as i64], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?, r.get::<_, i64>(3)?))
    })? {
        let (s, model, toks, n) = r?;
        let e = above.entry(s).or_default();
        e.0 += toks as f64 * price_for(&model).cache_read / 1e6;
        e.1 += n;
    }
    let total: f64 = above.values().map(|v| v.0).sum();
    if w.weekly(total) < 5.0 {
        return Ok(());
    }
    // What a 300k compaction window would cut: the part of each request above it (= total).
    let beyond_window: f64 = conn
        .prepare("SELECT model, SUM(cache_read + input + cw5m + cw1h - ?3) FROM requests
                  WHERE sidechain = 0 AND ts >= ?1 AND ts < ?2 AND cache_read + input + cw5m + cw1h > ?3 GROUP BY model")?
        .query_map(rusqlite::params![w.from, w.to, WINDOW], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?
        .filter_map(Result::ok)
        .map(|(m, t)| t as f64 * price_for(&m).cache_read / 1e6)
        .sum();
    let mut v: Vec<_> = rows.into_iter().filter(|r| above.contains_key(&r.0)).collect();
    v.sort_by(|a, b| above[&b.0].0.total_cmp(&above[&a.0].0));
    let ev: Vec<String> = v.iter().take(5).map(|(s, n, avg, max)| {
        let (usd, big_n) = above[s];
        format!("{}: {n} requests, avg {:.0}k / max {:.0}k tokens; re-reading the part above {}k in {big_n} of them cost ≈{}",
                root(s), avg / 1e3, *max as f64 / 1e3, WINDOW / 1000, money(usd))
    }).collect();
    // any way of moving the compaction point counts as already handled
    let applied = ctx.setting(&["autoCompactWindow"]).is_some()
        || ctx.per_model("autoCompactWindow")
        || ctx.env("CLAUDE_CODE_AUTO_COMPACT_WINDOW").is_some()
        || ctx.env("CLAUDE_AUTOCOMPACT_PCT_OVERRIDE").is_some();
    let mut fix = format!("With a 1M-token window auto-compact waits until ≈967k, so every request re-reads hundreds of \
                   thousands of tokens. Compact at {k}k instead (autoCompactWindow: {WINDOW}; models with a smaller \
                   window keep their own limit), and /clear between unrelated tasks. Trade-off: a compaction is \
                   itself one large request and keeps a summary, not every detail, so long tasks that need exact \
                   earlier output may have to re-read it.", k = WINDOW / 1000);
    let changes = if applied {
        vec![]
    } else if ctx.supports((2, 1, 288)) {
        vec![Change { target: Target::User, path: vec!["autoCompactWindow".into()], op: Op::Set(json!(WINDOW)) }]
    } else {
        fix.push_str(" Needs a recent Claude Code: update it first (claude update), or run /autocompact 300000.");
        vec![]
    };
    out.push(Finding {
        id: "big-context".into(),
        tier: if applied { Tier::Advice } else { Tier::Review },
        title: format!("Conversations run far past {}k tokens: ≈{}/week re-reading the excess", WINDOW / 1000, money(w.weekly(total))),
        evidence: ev,
        impact_usd_week: w.weekly(total),
        // compactions cost a request each and the summary stays: most, not all, of the part above the window
        saving_usd_week: Some(w.weekly(beyond_window) * 0.7),
        fix,
        changes,
        basis: Basis::Modelled, metric: Metric::BigContextShare,
    });
    Ok(())
}

fn unprompted(conn: &Connection, root: &dyn Fn(&str) -> String, w: &Window, out: &mut Vec<Finding>) -> anyhow::Result<()> {
    let mut q = conn.prepare(
        "SELECT r.turn_origin, r.session_id, '', SUM(r.cost), COUNT(DISTINCT r.turn_id), MAX(t.scheduled_task)
         FROM requests r LEFT JOIN turns t ON t.session_id = r.session_id AND t.prompt_id = r.turn_id
         WHERE r.sidechain = 0 AND r.turn_origin IN ('peer', 'task_notification', 'scheduled') AND r.ts >= ?1 AND r.ts < ?2
         GROUP BY 1, 2 ORDER BY 4 DESC")?;
    let rows: Vec<(String, String, Option<String>, f64, i64, Option<String>)> = q
        .query_map([w.from, w.to], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)))?
        .collect::<Result<_, _>>()?;
    let total = total_cost(conn, w);
    for (origin, what, fix) in [
        ("peer", "messages from other sessions or agents",
         "Each message another session or agent sends wakes this one up for a full turn on its context. Batch \
          what you ask background agents to report, ask for one final report instead of progress updates, or hold \
          inbound messages (`crossSessionInbound: \"hold\"`) in sessions that shouldn't be interrupted."),
        ("task_notification", "background tasks finishing",
         "Every background command, monitor event or agent that finishes wakes the session for a turn. Prefer one \
          wait for a batch over a notification per item; stop monitors once they've served their purpose."),
        ("scheduled", "scheduled tasks and loops",
         "These turns ran on a schedule. List them with /schedule or CronList and delete ones you no longer need; \
          a longer interval costs proportionally less."),
    ] {
        let mine: Vec<_> = rows.iter().filter(|r| r.0 == origin).collect();
        let usd: f64 = mine.iter().map(|r| r.3).sum();
        if w.weekly(usd) < 10.0 {
            continue;
        }
        let ev: Vec<String> = mine.iter().take(5).map(|(_, s, _, c, turns, task)| {
            format!("{}: {turns} turns, {}{}", root(s),
                    money(*c), task.as_ref().map(|t| format!(", task {t}")).unwrap_or_default())
        }).collect();
        out.push(Finding {
            id: format!("unprompted:{origin}"),
            tier: Tier::Advice,
            title: format!("Turns you didn't type ({what}): ≈{}/week, {:.0}% of spend",
                           money(w.weekly(usd)), 100.0 * usd / total.max(1e-9)),
            evidence: ev,
            impact_usd_week: w.weekly(usd),
            saving_usd_week: None,
            fix: fix.into(),
            changes: vec![],
            basis: Basis::Modelled, metric: Metric::OriginShare { origin: origin.into() },
        });
    }
    Ok(())
}

fn big_turns(conn: &Connection, root: &dyn Fn(&str) -> String, w: &Window, out: &mut Vec<Finding>) -> anyhow::Result<()> {
    let mut q = conn.prepare(
        "SELECT r.session_id, MAX(r.project), r.turn_origin, COUNT(*), SUM(r.cost), MIN(r.ts), MAX(r.entrypoint)
         FROM requests r WHERE r.sidechain = 0 AND r.turn_id IS NOT NULL AND r.ts >= ?1 AND r.ts < ?2
         GROUP BY r.session_id, r.turn_id HAVING SUM(r.cost) >= 15 ORDER BY 5 DESC")?;
    let rows: Vec<(String, Option<String>, Option<String>, i64, f64, String, Option<String>)> = q
        .query_map([w.from, w.to], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?)))?
        .collect::<Result<_, _>>()?;
    let usd: f64 = rows.iter().map(|r| r.4).sum();
    if rows.is_empty() {
        return Ok(());
    }
    let headless = rows.iter().any(|r| r.6.as_deref() == Some("sdk-cli"));
    let ev: Vec<String> = rows.iter().take(6).map(|(s, _, o, n, c, ts, _)| {
        let when = chrono::DateTime::parse_from_rfc3339(ts)
            .map(|t| t.with_timezone(&chrono::Local).format("%a %-d %b %H:%M").to_string())
            .unwrap_or_else(|_| ts[..ts.len().min(16)].to_owned());
        let origin = match o.as_deref() { Some("human") | None => "prompt you typed", Some("peer") => "message from another session",
                                         Some("task_notification") => "background task finishing", Some(x) => x };
        format!("{when}, {}: one {origin}, {n} requests, {}", root(s), money(*c))
    }).collect();
    out.push(Finding {
        id: "big-turns".into(),
        tier: Tier::Advice,
        title: format!("{} single turns cost $15+ each: ≈{}/week", rows.len(), money(w.weekly(usd))),
        evidence: ev,
        impact_usd_week: w.weekly(usd),
        saving_usd_week: None,
        fix: format!(
            "One instruction ran hundreds of requests. Break big asks into checkpoints (\"stop after the plan\"), \
             and check long runs with /usage or the status line.{}",
            if headless { " For `claude -p` jobs, add --max-turns or --max-budget-usd." } else { "" }),
        changes: vec![],
        basis: Basis::Modelled, metric: Metric::Part { part: "big_turns".into() },
    });
    Ok(())
}

/// Per session: what returning after the cache expired cost over reading a warm cache, and how often.
fn cold_resumes(conn: &Connection, w: &Window) -> anyhow::Result<HashMap<String, (f64, usize)>> {
    let mut q = conn.prepare(
        "SELECT session_id, COALESCE(agent_id,''), ts, model, cw5m + cw1h, cw1h
         FROM requests WHERE ts >= ?1 AND ts < ?2 ORDER BY session_id, agent_id, ts")?;
    let mut per: HashMap<String, (f64, usize)> = HashMap::new();
    let mut prev: Option<(String, String, i64)> = None;
    let mut rows = q.query([w.from, w.to])?;
    while let Some(r) = rows.next()? {
        let (s, a, ts, model, cw, cw1h): (String, String, String, String, i64, i64) =
            (r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?);
        let t = chrono::DateTime::parse_from_rfc3339(&ts).map(|d| d.timestamp()).unwrap_or(0);
        if let Some((ps, pa, pt)) = &prev {
            let ttl = if cw1h > 0 { 3600 } else { 300 };
            if *ps == s && *pa == a && cw >= 30_000 && t - pt > ttl {
                let p = price_for(&model);
                let mult = if cw1h > 0 { pricing::CACHE_WRITE_1H } else { pricing::CACHE_WRITE_5M };
                let e = per.entry(s.clone()).or_insert((0.0, 0));
                e.0 += cw as f64 * (p.input * mult - p.cache_read) / 1e6;
                e.1 += 1;
            }
        }
        prev = Some((s, a, t));
    }
    Ok(per)
}

fn cold_cache(conn: &Connection, root: &dyn Fn(&str) -> String, ctx: &Context, w: &Window, out: &mut Vec<Finding>) -> anyhow::Result<()> {
    let per = cold_resumes(conn, w)?;
    let total: f64 = per.values().map(|v| v.0).sum();
    let p = &ctx.prefs;
    let min = p.num("coldtrim.min_tokens").max(100_000.0);
    let floor = p.num("advise.min_saving_usd_week");
    // Claude Code's idle compaction: on unless turned off, from its threshold, v2.1.290+
    let idle_on = ctx.supports((2, 1, 290))
        && ctx.setting(&["idleCompaction"]).and_then(Value::as_bool) != Some(false)
        && ctx.setting(&["autoCompactEnabled"]).and_then(Value::as_bool) != Some(false)
        && ctx.env("DISABLE_AUTO_COMPACT").is_none() && ctx.env("DISABLE_COMPACT").is_none();
    let threshold: f64 = ctx.env("CLAUDE_CODE_IDLE_COMPACT_MIN_TOKENS")
        .and_then(|v| v.as_str().and_then(|s| s.parse().ok()).or(v.as_f64())).unwrap_or(200_000.0);
    let rs: Vec<crate::coldtrim::Resume> = crate::coldtrim::resumes(conn, w.from, w.to, p.num("coldtrim.min_tokens"))?
        .into_iter().filter(|r| !r.compacted).collect();
    // what a lower idle threshold would catch, and what only the gate can (5-minute cache,
    // below Claude Code's floor, or idle compaction didn't fire: the session was resumed later)
    let (idle, gate): (Vec<_>, Vec<_>) = rs.iter().partition(|r| idle_on && r.ttl_1h && r.ctx >= min && r.ctx < threshold);
    let save = |v: &[&crate::coldtrim::Resume]| v.iter().map(|r| crate::coldtrim::saving(r, p).max(0.0)).sum::<f64>();
    let describe = |v: &[&crate::coldtrim::Resume]| -> Vec<String> {
        let mut by: HashMap<&str, (usize, f64, f64)> = HashMap::new();
        for r in v {
            let e = by.entry(r.session.as_str()).or_default();
            e.0 += 1;
            e.1 = e.1.max(r.ctx);
            e.2 += crate::coldtrim::saving(r, p).max(0.0);
        }
        let mut s: Vec<_> = by.into_iter().collect();
        s.sort_by(|a, b| b.1.2.total_cmp(&a.1.2));
        s.into_iter().take(4).map(|(sid, (n, c, usd))| format!("{}: {n} cold return{}, up to {:.0}k, ≈{} to save", root(sid), if n == 1 { "" } else { "s" }, c / 1e3, money(usd))).collect()
    };
    let head = |v: &[&crate::coldtrim::Resume]| {
        let mut c: Vec<f64> = v.iter().map(|r| r.ctx).collect();
        c.sort_by(f64::total_cmp);
        format!("{} messages sent after the cache expired to conversations of {:.0}k+ tokens (median {:.0}k); each re-wrote the whole conversation",
                v.len(), min / 1e3, c.get(c.len() / 2).copied().unwrap_or(0.0) / 1e3)
    };
    let horizon = format!("counted over the next {:.0} requests at most, less a ≈{:.0}k summary (quotavore config coldtrim)",
                          p.num("coldtrim.horizon_requests"), p.num("coldtrim.summary_tokens") / 1e3);
    let mut done = false;
    let s_idle = w.weekly(save(&idle));
    if s_idle >= floor && !idle.is_empty() {
        let mut ev = vec![head(&idle), format!("Claude Code compacts idle conversations itself, but only from {:.0}k tokens", threshold / 1e3), horizon.clone()];
        ev.extend(describe(&idle));
        out.push(Finding {
            id: "cold-cache:idle".into(),
            tier: Tier::Review,
            title: format!("Idle conversations under {:.0}k aren't compacted: ≈{}/week to save", threshold / 1e3, money(s_idle)),
            evidence: ev,
            impact_usd_week: w.weekly(total),
            saving_usd_week: Some(s_idle),
            fix: format!(
                "Let Claude Code's idle compaction start at {:.0}k tokens (CLAUDE_CODE_IDLE_COMPACT_MIN_TOKENS). After about an \
                 hour away, the cache has expired and the next message would re-write everything anyway; compacting then \
                 costs only the summary, and every later message re-reads the summary instead. Trade-off: a summary keeps \
                 decisions and state, not every detail, so Claude may re-read a file it had open.", min / 1e3),
            changes: vec![env_change("CLAUDE_CODE_IDLE_COMPACT_MIN_TOKENS", &format!("{:.0}", min))],
            basis: Basis::Modelled, metric: Metric::Part { part: "cold_resume".into() },
        });
        done = true;
    }
    let installed = ctx.setting(&["hooks", "UserPromptSubmit"]).and_then(Value::as_array).is_some_and(|a| {
        a.iter().any(|m| m.get("hooks").and_then(Value::as_array).is_some_and(|h| {
            h.iter().any(|x| x.get("command").and_then(Value::as_str).is_some_and(crate::coldtrim::is_ours))
        }))
    });
    let s_gate = w.weekly(save(&gate));
    if s_gate >= floor && !gate.is_empty() && !installed {
        let five = gate.iter().filter(|r| !r.ttl_1h).count();
        let mut ev = vec![head(&gate),
                          format!("Claude Code's idle compaction didn't catch these: {}{}",
                                  if five > 0 { format!("{five} on the 5-minute cache, which it doesn't cover; ") } else { String::new() },
                                  if idle_on { "sessions resumed after they were closed aren't compacted while idle" } else { "idle compaction is off or this Claude Code is too old" }),
                          horizon.clone()];
        ev.extend(describe(&gate));
        let cmd = crate::coldtrim::command();
        let mut fix = format!(
            "Add a prompt hook that stops the first message after the cache expired on a conversation of {:.0}k+ tokens and \
             says what it costs, so you can /compact first (or /rewind › Summarize up to here to keep recent turns word for \
             word). Sending the same message again goes through. Hooks can't compact by themselves, so this is the closest to \
             automatic. `quotavore config coldtrim.mode remind` only shows the notice; `off` disables it.", min / 1e3);
        let changes = match cmd {
            Some(c) => vec![Change {
                target: Target::User,
                path: vec!["hooks".into(), "UserPromptSubmit".into()],
                op: Op::Append(json!({"hooks": [{"type": "command", "command": c, "timeout": 5}]})),
            }],
            None => {
                fix.push_str(" Install the quotavore command first.");
                vec![]
            }
        };
        out.push(Finding {
            id: "cold-cache:gate".into(),
            tier: Tier::Review,
            title: format!("Big conversations resumed on an expired cache: ≈{}/week to save by trimming first", money(s_gate)),
            evidence: ev,
            impact_usd_week: w.weekly(total),
            saving_usd_week: Some(s_gate),
            fix,
            changes,
            basis: Basis::Modelled, metric: Metric::Part { part: "cold_resume".into() },
        });
        done = true;
    }
    if done || w.weekly(total) < 5.0 {
        return Ok(());
    }
    let mut v: Vec<_> = per.into_iter().collect();
    v.sort_by(|a, b| b.1.0.total_cmp(&a.1.0));
    let ev = v.iter().take(5).map(|(s, (usd, n))| {
        format!("{}: {n} returns after the cache expired, ≈{} extra", root(s), money(*usd))
    }).collect();
    out.push(Finding {
        id: "cold-cache".into(),
        tier: Tier::Advice,
        title: format!("Coming back to big sessions after a break re-buys their context: ≈{}/week", money(w.weekly(total))),
        evidence: ev,
        impact_usd_week: w.weekly(total),
        saving_usd_week: Some(w.weekly(total) * 0.5),
        fix: "The prompt cache expires after inactivity, and the next message pays to write the whole context \
              again. Before a long break, /compact (or finish with a short summary and /clear); for a new topic, \
              start a new session instead of resuming a huge one."
            .into(),
        changes: vec![],
        basis: Basis::Modelled, metric: Metric::Part { part: "cold_resume".into() },
    });
    Ok(())
}

/// What each cache lifetime would have cost on these exact requests.
#[derive(Default, Debug, Clone, Copy, PartialEq)]
pub struct TtlCost {
    /// extra paid for writing at 1h (2×) instead of 5m (1.25×) on every write
    pub premium_1h: f64,
    /// re-writes a 5m cache pays after a 5–60 minute pause, which a 1h cache reads instead
    pub rewrites_5m: f64,
    /// share of writes that were 1h (what's in effect now)
    pub share_1h: f64,
    pub pauses: usize,
}

impl TtlCost {
    /// $ a switch would save: positive = switch to 5m (main) / 1h (when on 5m)
    pub fn saving(&self) -> f64 {
        if self.share_1h >= 0.5 { self.premium_1h - self.rewrites_5m } else { self.rewrites_5m - self.premium_1h }
    }
}

/// Reprice main-thread (`subagents` false) or subagent conversations under both TTLs.
/// A pause of 5–60 minutes is where they differ: a 1h cache is still warm, a 5m one
/// re-writes the prefix. Shorter pauses: both warm. Longer: both cold.
pub fn ttl_costs(conn: &Connection, from: &str, to: &str, subagents: bool) -> rusqlite::Result<TtlCost> {
    let mut q = conn.prepare(
        "SELECT session_id, COALESCE(agent_id,''), ts, model, cache_read, cw5m, cw1h FROM requests
         WHERE ts >= ?1 AND ts < ?2 AND sidechain = ?3 ORDER BY session_id, agent_id, ts")?;
    let mut rows = q.query(rusqlite::params![from, to, subagents as i64])?;
    let (mut c, mut w1h, mut wall) = (TtlCost::default(), 0.0, 0.0);
    let mut prev: Option<(String, String, i64)> = None;
    while let Some(r) = rows.next()? {
        let (s, a, ts, model): (String, String, String, String) = (r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?);
        let (read, cw5, cw1): (i64, i64, i64) = (r.get(4)?, r.get(5)?, r.get(6)?);
        let t = chrono::DateTime::parse_from_rfc3339(&ts).map(|d| d.timestamp()).unwrap_or(0);
        let p = price_for(&model);
        let writes = (cw5 + cw1) as f64;
        c.premium_1h += writes * p.input * (pricing::CACHE_WRITE_1H - pricing::CACHE_WRITE_5M) / 1e6;
        w1h += cw1 as f64;
        wall += writes;
        if let Some((ps, pa, pt)) = &prev {
            let gap = t - pt;
            if *ps == s && *pa == a && gap > 300 && gap <= 3600 {
                // the prefix that survived (1h: read from cache) or was re-written (5m)
                let prefix = if cw1 > 0 || read > cw5 { read } else { cw5 } as f64;
                if prefix >= 1000.0 {
                    c.rewrites_5m += prefix * (p.input * pricing::CACHE_WRITE_5M - p.cache_read) / 1e6;
                    c.pauses += 1;
                }
            }
        }
        prev = Some((s, a, t));
    }
    c.share_1h = if wall > 0.0 { w1h / wall } else { 0.0 };
    Ok(c)
}

fn cache_ttl(conn: &Connection, ctx: &Context, w: &Window, out: &mut Vec<Finding>) -> anyhow::Result<()> {
    for (subagents, key, env, who) in [
        (false, "promptCacheTtl", "CLAUDE_CODE_PROMPT_CACHE_TTL", "main conversations"),
        (true, "subagentPromptCacheTtl", "CLAUDE_CODE_SUBAGENT_PROMPT_CACHE_TTL", "subagents"),
    ] {
        let set = ctx.setting(&[key]).is_some()
            || ctx.env(env).is_some()
            || ctx.env("FORCE_PROMPT_CACHING_5M").is_some()
            || ctx.env("ENABLE_PROMPT_CACHING_1H").is_some();
        if set {
            continue;
        }
        let c = ttl_costs(conn, w.from, w.to, subagents)?;
        let save = w.weekly(c.saving());
        if save < 5.0 {
            continue;
        }
        let on_1h = c.share_1h >= 0.5;
        let (now, better) = if on_1h { ("1h", "5m") } else { ("5m", "1h") };
        let title = if on_1h {
            format!("The 1-hour cache on {who} costs more than it saves: ≈{}/week", money(save))
        } else {
            format!("A 1-hour cache would save ≈{}/week on {who}", money(save))
        };
        let mut fix = format!(
            "Your {who} write their cache for {now}. Repricing the last {:.0} days of requests: a {better} cache \
             would have cost ≈{} less per week. Only the price of cache writes changes; answers don't.",
            w.days, money(save));
        let changes = if ctx.supports((2, 1, 242)) {
            vec![Change { target: Target::User, path: vec![key.into()], op: Op::Set(json!(better)) }]
        } else {
            fix.push_str(" Needs Claude Code 2.1.242 or newer.");
            vec![]
        };
        out.push(Finding {
            id: format!("cache-ttl:{}", if subagents { "subagents" } else { "main" }),
            // only the price of cache writes changes, and cache-write share measures it: safe
            // to apply unasked, and undone by itself if it shows no effect
            tier: Tier::Auto,
            title,
            evidence: vec![
                format!("1h writes cost ≈{}/week more than 5m writes would", money(w.weekly(c.premium_1h))),
                format!("{} pauses of 5–60 min: a 5m cache re-writes ≈{}/week there, a 1h cache reads it", c.pauses,
                        money(w.weekly(c.rewrites_5m))),
                format!("now: {:.0}% of cache writes are 1h", c.share_1h * 100.0),
            ],
            impact_usd_week: w.weekly(c.premium_1h.max(c.rewrites_5m)),
            saving_usd_week: Some(save),
            fix,
            changes,
            basis: Basis::Measured,
            metric: Metric::CacheWriteShare,
        });
    }
    Ok(())
}

// ---- subagents: how they run, beyond which model ----------------------------------

fn subagent_patterns(conn: &Connection, w: &Window, out: &mut Vec<Finding>) -> anyhow::Result<()> {
    let p = crate::subagents::profile(conn, w.from, w.to)?;
    if p.runs == 0 {
        return Ok(());
    }
    let what = |r: &crate::subagents::Run| r.description.clone().unwrap_or_else(|| r.agent_type.clone());
    // 1. contexts that grow large: every request re-reads all of it
    if w.weekly(p.over_100k_usd) >= 5.0 {
        let mut big = crate::subagents::runs(conn, w.from, w.to)?;
        big.sort_by(|a, b| b.over_100k_usd.total_cmp(&a.over_100k_usd));
        let mut ev = vec![format!("a subagent's context peaks at {}k tokens at the median, {}k for the biggest tenth",
                                  p.peak_ctx_median / 1000, p.peak_ctx_p90 / 1000)];
        ev.extend(big.iter().take(4).map(|r| format!("\"{}\" ({}, {}): {} requests, peak {}k, ≈{} re-reading the part above 100k",
            what(r), r.agent_type, r.purpose, r.requests, r.peak_ctx / 1000, money(r.over_100k_usd))));
        out.push(Finding {
            id: "subagent-context".into(),
            tier: Tier::Advice,
            title: format!("Subagents grow large contexts: ≈{}/week re-reading past 100k tokens", money(w.weekly(p.over_100k_usd))),
            evidence: ev,
            impact_usd_week: w.weekly(p.over_100k_usd),
            saving_usd_week: None,
            fix: "A subagent re-reads its whole context on every step, like the main conversation, and the compaction \
                  settings for your conversation don't shorten it. Give each subagent one narrow question rather than a \
                  survey; for research, one agent per topic. Ask it to write long findings to a file and return a short \
                  summary, so neither it nor your conversation carries every page it read."
                .into(),
            changes: vec![],
            basis: Basis::Measured,
            metric: Metric::Part { part: "subagent_over_100k".into() },
        });
    }
    // 2. subagents that start subagents: each level pays the setup again and repeats context
    if w.weekly(p.nested_usd) >= 10.0 {
        out.push(Finding {
            id: "subagent-nesting".into(),
            tier: Tier::Advice,
            title: format!("Subagents start their own subagents: {} runs, ≈{}/week", p.nested_runs, money(w.weekly(p.nested_usd))),
            evidence: vec![format!("{} of {} runs were started by another subagent; {:.0}% of subagent spend",
                                   p.nested_runs, p.runs, 100.0 * p.nested_usd / p.usd.max(1e-9))],
            impact_usd_week: w.weekly(p.nested_usd),
            saving_usd_week: None,
            fix: "Each level writes its own system prompt, tools and task to a fresh cache and hands results up \
                  through one more context. When a task fans out, have the main conversation start the agents (\"run \
                  these in parallel, one level deep\") instead of an agent that starts agents."
                .into(),
            changes: vec![],
            basis: Basis::Measured,
            metric: Metric::Part { part: "subagent_nested".into() },
        });
    }
    // 3. single runs that cost a lot
    let costly: Vec<&crate::subagents::Run> = p.top.iter().filter(|r| r.usd >= 10.0).collect();
    let costly_usd: f64 = costly.iter().map(|r| r.usd).sum();
    if !costly.is_empty() && w.weekly(costly_usd) >= 10.0 {
        out.push(Finding {
            id: "subagent-runaway".into(),
            tier: Tier::Advice,
            title: format!("{} subagent run{} cost $10+ each: ≈{}/week", costly.len(), if costly.len() == 1 { "" } else { "s" }, money(w.weekly(costly_usd))),
            evidence: costly.iter().map(|r| format!("\"{}\" ({}, {} on {}): {} requests, {}", what(r), r.agent_type, r.purpose,
                                                     r.model, r.requests, money(r.usd))).collect(),
            impact_usd_week: w.weekly(costly_usd),
            saving_usd_week: None,
            fix: "Long runs usually mean an open-ended task. Give subagents a clear finish line (\"stop after the first \
                  three candidates\", \"report back after the plan\"), and split build-and-test work into separate runs \
                  you can check in between."
                .into(),
            changes: vec![],
            basis: Basis::Measured,
            metric: Metric::Part { part: "subagent_costly".into() },
        });
    }
    Ok(())
}

// ---- attached context: what rides along on every request ------------------------

/// One piece of attached context and what re-reading it cost in a period.
#[derive(Debug, Clone)]
pub struct ContextCost {
    pub kind: String,
    /// file, skill, server or hook ("" for the skill and agent listings)
    pub name: String,
    pub usd: f64,
    /// its largest size seen
    pub chars: i64,
    /// an instruction file's most lines seen, as the transcripts carried it
    pub lines: Option<i64>,
    pub sessions: usize,
    pub requests: i64,
}

/// Claude Code counts about four characters to a token for this kind of text.
const CHARS_PER_TOKEN: f64 = 4.0;

/// Each item attached in a session's main thread is re-read, at the cache-read price, by
/// every later request of that session in [from, to). A lower bound: rebuilding a cold
/// cache writes it again at 1.25-2x input, and subagents that load it aren't counted.
pub fn context_costs(conn: &Connection, from: &str, to: &str) -> anyhow::Result<Vec<ContextCost>> {
    let mut q = conn.prepare(
        "SELECT session_id, kind, CASE WHEN kind IN ('skill_listing', 'agent_listing') THEN '' ELSE name END, MIN(ts), MAX(chars), MAX(lines)
         FROM context_items WHERE sidechain = 0 AND session_id IN (SELECT DISTINCT session_id FROM requests WHERE ts >= ?1 AND ts < ?2)
         GROUP BY 1, 2, 3")?;
    type Row = (String, String, String, String, i64, Option<i64>);
    let items: Vec<Row> =
        q.query_map([from, to], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)))?.collect::<Result<_, _>>()?;
    let mut reqs = conn.prepare_cached(
        "SELECT model, COUNT(*) FROM requests WHERE session_id = ?1 AND sidechain = 0 AND ts >= ?2 AND ts >= ?3 AND ts < ?4 GROUP BY model")?;
    let mut by: HashMap<(String, String), ContextCost> = HashMap::new();
    for (sid, kind, name, first, chars, lines) in items {
        let mut usd = 0.0;
        let mut n = 0;
        for r in reqs.query_map(rusqlite::params![sid, first, from, to], |r| Ok((r.get::<_, Option<String>>(0)?, r.get::<_, i64>(1)?)))? {
            let (model, count) = r?;
            usd += chars as f64 / CHARS_PER_TOKEN * count as f64 * price_for(model.as_deref().unwrap_or("")).cache_read / 1e6;
            n += count;
        }
        if n == 0 {
            continue;
        }
        let e = by.entry((kind.clone(), name.clone())).or_insert(ContextCost { kind, name, usd: 0.0, chars: 0, lines: None, sessions: 0, requests: 0 });
        e.usd += usd;
        e.chars = e.chars.max(chars);
        e.lines = e.lines.max(lines);
        e.sessions += 1;
        e.requests += n;
    }
    let mut v: Vec<ContextCost> = by.into_values().collect();
    v.sort_by(|a, b| b.usd.total_cmp(&a.usd));
    Ok(v)
}

fn tokens(chars: i64) -> String {
    format!("≈{}k tokens", (chars as f64 / CHARS_PER_TOKEN / 1000.0).round().max(1.0))
}

fn attached_context(conn: &Connection, ctx: &Context, w: &Window, out: &mut Vec<Finding>) -> anyhow::Result<()> {
    let costs = context_costs(conn, w.from, w.to)?;
    let of = |k: &str| costs.iter().filter(|c| c.kind == k).collect::<Vec<_>>();

    // 1. the skill listing, and the skills in it nobody used in 30 days
    if let Some(l) = of("skill_listing").first().filter(|l| w.weekly(l.usd) >= 3.0) {
        let listed: Vec<String> = conn
            .query_row("SELECT name FROM context_items WHERE kind = 'skill_listing' ORDER BY ts DESC LIMIT 1", [], |r| r.get::<_, String>(0))
            .map(|n| n.split(',').filter(|s| !s.is_empty()).map(str::to_owned).collect())
            .unwrap_or_default();
        let idle_days = ctx.prefs.num("advise.unused_skill_days") as i64;
        let month = (chrono::Utc::now() - chrono::Duration::days(idle_days)).to_rfc3339();
        let mut used: std::collections::HashSet<String> = std::collections::HashSet::new();
        for sql in ["SELECT DISTINCT name FROM context_items WHERE kind = 'skill_body' AND ts >= ?1",
                    "SELECT DISTINCT skill FROM requests WHERE skill IS NOT NULL AND ts >= ?1"] {
            let mut q = conn.prepare(sql)?;
            used.extend(q.query_map([&month], |r| r.get::<_, String>(0))?.flatten());
        }
        let overridden = |n: &str| ctx.setting(&["skillOverrides", n]).is_some();
        // only skills the user wrote (~/.claude/skills/<name>): the rest come with Claude Code,
        // an account or a plugin (plugin skills aren't affected by skillOverrides at all)
        let own = |n: &str| !n.contains(':') && crate::paths::claude_dir().join("skills").join(n).join("SKILL.md").exists();
        let idle: Vec<&String> = listed.iter().filter(|n| !used.contains(*n) && !overridden(n)).collect();
        let unused: Vec<&String> = idle.iter().copied().filter(|n| own(n)).collect();
        let share = if listed.is_empty() { 0.0 } else { unused.len() as f64 / listed.len() as f64 };
        let mut ev = vec![format!("{} skills listed in every request: {} ({}), re-read for ≈{}/week",
                                  listed.len(), tokens(l.chars), format!("{} chars", l.chars), money(w.weekly(l.usd)))];
        if !idle.is_empty() {
            ev.push(format!("{} weren't used in {idle_days} days{}", idle.len(), if unused.is_empty() {
                ", none of them yours (they come with Claude Code, your account or a plugin)".to_owned()
            } else {
                format!("; yours among them: {}", unused.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", "))
            }));
        }
        let changes: Vec<Change> = unused.iter().map(|n| Change {
            target: Target::User, path: vec!["skillOverrides".into(), (*n).clone()], op: Op::Set(json!("name-only")),
        }).collect();
        out.push(Finding {
            id: "skill-listing".into(),
            tier: if changes.is_empty() { Tier::Advice } else { Tier::Review },
            title: format!("Skill descriptions ride along on every request: ≈{}/week", money(w.weekly(l.usd))),
            evidence: ev,
            impact_usd_week: w.weekly(l.usd),
            // names stay listed (a few tokens each); the descriptions go
            saving_usd_week: (!changes.is_empty()).then(|| w.weekly(l.usd) * share * 0.85),
            fix: if changes.is_empty() {
                "Every listed skill's description is re-read on every request. Keep descriptions short, and set \
                 rarely used skills to \"name-only\" in skillOverrides (Claude still sees the name and can use it)."
                    .into()
            } else {
                "List your skills that weren't used recently by name only (skillOverrides: \"name-only\"). Claude still \
                 sees each name and can use the skill when you or a scheduled task ask for it; only its description leaves \
                 every request. Trade-off: Claude is less likely to pick one of them on its own. Skills that come with \
                 Claude Code or a plugin are left alone (plugins: /plugin)."
                    .into()
            },
            changes,
            basis: Basis::Measured,
            metric: Metric::ContextShare { source: "skill_listing".into() },
        });
    }

    // 2. invoked skills whose body stays in the conversation
    let bodies: Vec<&ContextCost> = of("skill_body").into_iter().filter(|c| c.chars >= 4000).collect();
    let total: f64 = bodies.iter().map(|c| c.usd).sum();
    if w.weekly(total) >= 3.0 {
        let own = |n: &str| -> Option<String> {
            let p = crate::paths::claude_dir().join("skills").join(n).join("SKILL.md");
            p.exists().then(|| ctx.short(&p.display().to_string()))
        };
        let ev = bodies.iter().take(5).map(|c| {
            format!("{}: {} stays after it runs, in {} session{}, ≈{}/week{}", c.name, tokens(c.chars), c.sessions,
                    if c.sessions == 1 { "" } else { "s" }, money(w.weekly(c.usd)),
                    own(&c.name).map(|p| format!(" ({p})")).unwrap_or_default())
        }).collect();
        out.push(Finding {
            id: "skill-bodies".into(),
            tier: Tier::Advice,
            title: format!("Invoked skills stay in the conversation: ≈{}/week", money(w.weekly(total))),
            evidence: ev,
            impact_usd_week: w.weekly(total),
            saving_usd_week: None,
            fix: "A skill's text stays in the conversation after it runs and is re-read by every later request (after a \
                  compaction, up to 5,000 tokens of each). For your own long skills, add `context: fork` to the SKILL.md \
                  frontmatter so they run in a subagent and only the result comes back. For one-off reference skills, \
                  start a fresh session once the task that needed it is done."
                .into(),
            changes: vec![],
            basis: Basis::Measured,
            metric: Metric::ContextShare { source: "skill_body".into() },
        });
    }

    // 3. instruction files and other attached text, re-read on every request
    let files: Vec<&ContextCost> = costs.iter()
        .filter(|c| matches!(c.kind.as_str(), "claude_md" | "memory" | "nested_rule" | "agent_listing" | "mcp_instructions" | "hook"))
        .filter(|c| w.weekly(c.usd) >= 1.0)
        .collect();
    let total: f64 = files.iter().map(|c| c.usd).sum();
    if w.weekly(total) >= 3.0 {
        // the line count the transcripts carried: the file itself is never opened here, since the
        // path may come from a container or another machine (a FIFO there would hang this)
        let ev = files.iter().take(6).map(|c| {
            let what = match c.kind.as_str() {
                "claude_md" | "nested_rule" => format!("{}{}", ctx.short(&c.name), c.lines.map(|n| format!(" ({n} lines)")).unwrap_or_default()),
                "memory" => format!("memory index {}", ctx.short(&c.name)),
                "agent_listing" => "the subagent descriptions".into(),
                "mcp_instructions" => format!("{} server instructions", c.name),
                _ => format!("hook {}", c.name),
            };
            format!("{what}: {} on every request, ≈{}/week", tokens(c.chars), money(w.weekly(c.usd)))
        }).collect();
        out.push(Finding {
            id: "instruction-files".into(),
            tier: Tier::Advice,
            title: format!("Instruction files are re-read on every request: ≈{}/week", money(w.weekly(total))),
            evidence: ev,
            impact_usd_week: w.weekly(total),
            saving_usd_week: None,
            fix: "Keep each CLAUDE.md under 200 lines. Move guidance that applies to part of the code into \
                  .claude/rules/*.md with a `paths:` list so it loads only when those files are touched, and procedures \
                  into skills. @imports don't help: they load with the file. Maintainer notes in block HTML comments are \
                  stripped before sending. Only the first 200 lines (25KB) of a memory index load, so keep MEMORY.md an \
                  index of one line per entry."
                .into(),
            changes: vec![],
            basis: Basis::Measured,
            metric: Metric::ContextShare { source: "claude_md".into() },
        });
    }
    Ok(())
}

/// Effort levels by model: what Claude Code uses when nothing is pinned.
fn default_effort(model: &str) -> &'static str {
    let m = model.strip_prefix("claude-").unwrap_or(model);
    if ["opus-5-5", "opus-5-6", "sonnet-5-5", "sonnet-5-6", "haiku-5-5", "fable-5-2"].iter().any(|p| m.starts_with(p)) {
        "medium"
    } else if m.starts_with("opus-4-7") {
        "xhigh"
    } else {
        "high"
    }
}

fn effort_rank(e: &str) -> u8 {
    match e { "low" => 1, "medium" => 2, "high" => 3, "xhigh" => 4, "max" => 5, _ => 0 }
}

fn effort(conn: &Connection, ctx: &Context, w: &Window, out: &mut Vec<Finding>) -> anyhow::Result<()> {
    if ctx.env("CLAUDE_CODE_EFFORT_LEVEL").is_some() || ctx.setting(&["maxEffortLevel"]).is_some() {
        return Ok(()); // set on purpose, by the user or an admin
    }
    let mut q = conn.prepare(
        "SELECT model, SUM(output), SUM(cost) FROM requests WHERE ts >= ?1 AND ts < ?2 AND sidechain = 0 GROUP BY model")?;
    let rows: Vec<(String, i64, f64)> = q.query_map([w.from, w.to], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<Result<_, _>>()?;
    for (model, output, cost) in rows {
        let Some(pinned) = ctx.setting(&["modelSettings", &model, "effortLevel"]).and_then(Value::as_str) else { continue };
        let default = default_effort(&model);
        if effort_rank(pinned) <= effort_rank(default) {
            continue;
        }
        let out_usd = w.weekly(output as f64 * price_for(&model).output / 1e6);
        if out_usd < 10.0 {
            continue;
        }
        out.push(Finding {
            id: format!("effort:{model}"),
            tier: Tier::Review,
            title: format!("{model} is pinned to {pinned} effort (default {default}): ≈{}/week of output", money(out_usd)),
            evidence: vec![
                format!("modelSettings.{model}.effortLevel = \"{pinned}\" in your settings (saved by /effort)"),
                format!("output and thinking on this model: ≈{}/week of ≈{}/week total", money(out_usd), money(w.weekly(cost))),
                "higher effort thinks longer on every turn; the saving depends on your tasks, so it isn't estimated".into(),
            ],
            impact_usd_week: out_usd,
            saving_usd_week: None,
            fix: format!(
                "Go back to {default} (the model's default) and raise effort only for hard problems: /effort {pinned} \
                 for that session, or \"ultrathink\" in one prompt. Trade-off: less thinking on tricky debugging."),
            changes: vec![Change {
                target: Target::User,
                path: vec!["modelSettings".into(), model.clone(), "effortLevel".into()],
                op: Op::Set(json!(default)),
            }],
            basis: Basis::Modelled,
            metric: Metric::OutputShare { model },
        });
    }
    Ok(())
}

fn mcp_by_project(conn: &Connection, roots: &HashMap<String, String>, ctx: &Context, w: &Window,
                  out: &mut Vec<Finding>) -> anyhow::Result<()> {
    let mut q = conn.prepare(
        "SELECT mcp_server, session_id, COUNT(*), SUM(cost) FROM requests
         WHERE mcp_server IS NOT NULL AND ts >= ?1 AND ts < ?2 GROUP BY 1, 2")?;
    let mut agg: HashMap<(String, String), (i64, f64, i64)> = HashMap::new(); // (server, root) -> (requests, $, sessions)
    for r in q.query_map([w.from, w.to], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?, r.get::<_, f64>(3)?)))? {
        let (server, session, n, usd) = r?;
        let Some(root) = roots.get(&session).filter(|p| !p.is_empty()) else { continue };
        let e = agg.entry((server, root.clone())).or_default();
        e.0 += n;
        e.1 += usd;
        e.2 += 1;
    }
    let mut v: Vec<_> = agg.into_iter().filter(|(_, (_, usd, _))| w.weekly(*usd) >= 10.0).collect();
    v.sort_by(|a, b| b.1.1.total_cmp(&a.1.1));
    for ((server, project), (n, usd, sessions)) in v {
        let prefix = mcp_prefix(&server);
        out.push(Finding {
            id: format!("mcp:{server}@{project}"),
            tier: Tier::Review,
            title: format!("{server} in {}: {}/week", ctx.short(&project), money(w.weekly(usd))),
            evidence: vec![format!("{n} requests in {sessions} session{} were spent on {server} results", if sessions == 1 { "" } else { "s" }),
                           "if this project shouldn't use it, deny it there; other projects are unaffected".into()],
            impact_usd_week: w.weekly(usd),
            saving_usd_week: None,
            fix: format!("Deny {prefix}__* in this project's .claude/settings.local.json (personal, not committed)."),
            changes: vec![Change {
                target: Target::Project(project.clone()),
                path: vec!["permissions".into(), "deny".into()],
                op: Op::Append(json!(format!("{prefix}__*"))),
            }],
            basis: Basis::Modelled, metric: Metric::McpShare { server, project },
        });
    }
    Ok(())
}

// ---- context that doesn't help: filter on the way in, rewind dead ends ------------------

/// The part of a superseded output's carry cost paid after the newer copy arrived (modelled:
/// on average a copy is replaced halfway through its life).
const SUPERSEDED_PART: f64 = 0.5;

/// Shell outputs that a later run of the same command in the same conversation replaced,
/// with the command.
fn superseded(carry: &[Carried]) -> Vec<(&Carried, String)> {
    let mut last: HashMap<(&str, &str, &str), usize> = HashMap::new();
    let mut out = Vec::new();
    for (i, c) in carry.iter().enumerate() {
        if c.tool != "Bash" {
            continue;
        }
        let Some(t) = c.target.as_deref() else { continue };
        if let Some(j) = last.insert((c.session.as_str(), c.agent.as_str(), t), i) {
            out.push((&carry[j], t.to_owned()));
        }
    }
    out
}

fn context_filters(ctx: &Context, w: &Window, carry: &[Carried], out: &mut Vec<Finding>) -> anyhow::Result<()> {
    let bash: Vec<&Carried> = carry.iter().filter(|c| c.tool == "Bash" && c.images == 0).collect();
    // what the hook would touch: log producers, not data Claude asked for (see filter::skips)
    let filterable: Vec<&&Carried> = bash.iter().filter(|c| c.target.as_deref().is_some_and(|t| !crate::filter::skips(t))).collect();

    // 1. the output filter: replay the period's shell output through it
    let installed = ctx.setting(&["hooks", "PostToolUse"]).and_then(Value::as_array).is_some_and(|a| {
        a.iter().any(|m| m.get("hooks").and_then(Value::as_array).is_some_and(|h| {
            h.iter().any(|x| x.get("command").and_then(Value::as_str).is_some_and(crate::filter::is_ours))
        }))
    });
    let (bytes, trim): (u64, u64) = filterable.iter().fold((0, 0), |(b, t), c| (b + c.bytes, t + c.trim));
    let saving: f64 = filterable.iter().filter(|c| c.bytes > 0).map(|c| c.usd * c.trim as f64 / c.bytes as f64).sum();
    if !installed && w.weekly(saving) >= 3.0 {
        let mut per: HashMap<&str, (usize, u64, f64)> = HashMap::new();
        for c in filterable.iter().filter(|c| c.trim > 0) {
            let e = per.entry(c.target.as_deref().unwrap_or("?")).or_default();
            e.0 += 1;
            e.1 += c.trim;
            e.2 += c.usd * c.trim as f64 / c.bytes.max(1) as f64;
        }
        let mut v: Vec<_> = per.into_iter().collect();
        v.sort_by(|a, b| b.1.2.total_cmp(&a.1.2));
        let mut ev = vec![format!(
            "ran the filter over the last {:.0} days of build, test and script output: it removes {:.0}% ({:.1} of {:.1} MB); file reads, queries and diffs are never touched",
            w.days, 100.0 * trim as f64 / bytes.max(1) as f64, trim as f64 / 1e6, bytes as f64 / 1e6)];
        ev.extend(v.iter().take(5).map(|(cmd, (n, t, usd))| format!("{cmd}: {n} outputs, {:.0} KB less, ≈{}", *t as f64 / 1e3, money(w.weekly(*usd)))));
        let cmd = crate::filter::command();
        let mut fix = "Shorten shell output before Claude sees it, with a PostToolUse hook: colour codes and progress \
                       bars go, runs of repeated lines become a count, and test runs keep their failures and summary. \
                       Nothing cached changes, so it costs nothing. The full output is kept for two days and the \
                       trimmed one ends with its path, so Claude can still read it. Each rule can be turned off \
                       (quotavore config filter.*)."
            .to_owned();
        let changes = match &cmd {
            Some(cmd) => vec![Change {
                target: Target::User,
                path: vec!["hooks".into(), "PostToolUse".into()],
                op: Op::Append(json!({"matcher": "Bash", "hooks": [{"type": "command", "command": cmd, "timeout": 10}]})),
            }],
            None => {
                fix.push_str(" Install the quotavore command first (cargo install --path crates/quotavore).");
                vec![]
            }
        };
        out.push(Finding {
            id: "filter-hook".into(),
            tier: Tier::Review,
            title: format!("Shell output carries noise: the output filter saves ≈{}/week", money(w.weekly(saving))),
            evidence: ev,
            impact_usd_week: w.weekly(bash.iter().map(|c| c.usd).sum()),
            saving_usd_week: Some(w.weekly(saving)),
            fix,
            changes,
            basis: Basis::Measured,
            metric: Metric::CarryShare { group: "bash".into() },
        });
    }

    // 2. failed attempts kept in context
    let errors: Vec<&Carried> = carry.iter().filter(|c| c.is_error).collect();
    let err_usd: f64 = errors.iter().map(|c| c.usd).sum();
    if w.weekly(err_usd) >= 3.0 {
        let mut per: HashMap<String, (usize, f64)> = HashMap::new();
        for c in &errors {
            let e = per.entry(c.target.clone().map(|t| format!("{} {}", c.tool, ctx.short(&t))).unwrap_or_else(|| c.tool.clone())).or_default();
            e.0 += 1;
            e.1 += c.usd;
        }
        let mut v: Vec<_> = per.into_iter().collect();
        v.sort_by(|a, b| b.1.1.total_cmp(&a.1.1));
        let mut ev = vec![format!("{} failed tool calls stayed in context: ≈{}/week re-reading them", errors.len(), money(w.weekly(err_usd)))];
        ev.extend(v.iter().take(4).map(|(k, (n, usd))| format!("{k}: {n} failures, ≈{}", money(w.weekly(*usd)))));
        out.push(Finding {
            id: "dead-ends".into(),
            tier: Tier::Advice,
            title: format!("Failed attempts stay in context: ≈{}/week", money(w.weekly(err_usd))),
            evidence: ev,
            impact_usd_week: w.weekly(err_usd),
            saving_usd_week: None,
            fix: "When an attempt goes nowhere, /rewind (Esc Esc) to the message before it and say what you learned. \
                  Rewinding goes back to a point that is already cached, so it is cheap; carrying on re-reads every \
                  failed run on each later message. The status line suggests it after a turn that mostly failed."
                .into(),
            changes: vec![],
            basis: Basis::Modelled,
            metric: Metric::ErrorCarryShare,
        });
    }

    // 3. shell output replaced by a later run of the same command
    let sup = superseded(carry);
    let sup_usd: f64 = sup.iter().map(|(c, _)| c.usd * SUPERSEDED_PART).sum();
    if w.weekly(sup_usd) >= 5.0 {
        let mut per: HashMap<&str, (usize, f64)> = HashMap::new();
        for (c, cmd) in &sup {
            let e = per.entry(cmd.as_str()).or_default();
            e.0 += 1;
            e.1 += c.usd * SUPERSEDED_PART;
        }
        let mut v: Vec<_> = per.into_iter().collect();
        v.sort_by(|a, b| b.1.1.total_cmp(&a.1.1));
        let mut ev = vec![format!("{} shell outputs were replaced by a later run of the same command and still re-read", sup.len())];
        ev.extend(v.iter().take(5).map(|(k, (n, usd))| format!("{k}: {n} old copies, ≈{}", money(w.weekly(*usd)))));
        out.push(Finding {
            id: "superseded".into(),
            tier: Tier::Advice,
            title: format!("Old runs of the same command stay in context: ≈{}/week", money(w.weekly(sup_usd))),
            evidence: ev,
            impact_usd_week: w.weekly(sup_usd),
            saving_usd_week: None,
            fix: "Every run of a build or test adds a full copy; the old ones are dead weight. Pipe them through \
                  `| tail -n 40` (or the output filter), run long fix-and-retest loops in a subagent, and once it \
                  passes, /rewind to before the loop and keep only the result."
                .into(),
            changes: vec![],
            basis: Basis::Modelled,
            metric: Metric::SupersededShare,
        });
    }
    Ok(())
}

// ---- measurement -----------------------------------------------------------------

/// Share (0..1) of spend in [from, to) that a metric covers. None when there's no spend.
pub fn measure(conn: &Connection, m: &Metric, from: &str, to: &str) -> anyhow::Result<Option<f64>> {
    let total = total_cost(conn, &Window { from, to, days: 1.0 });
    if total <= 0.0 {
        return Ok(None);
    }
    let part: f64 = match m {
        Metric::None => return Ok(None),
        Metric::TopTierShare { slice } => crate::route::top_tier_usd(conn, slice, from, to)?,
        Metric::ErrorCarryShare => carried(conn, from, to)?.iter().filter(|c| c.is_error).map(|c| c.usd).sum(),
        Metric::Part { part } => match part.as_str() {
            "big_turns" => conn.query_row(
                "SELECT COALESCE(SUM(c), 0) FROM (SELECT SUM(cost) c FROM requests WHERE sidechain = 0 AND turn_id IS NOT NULL
                 AND ts >= ?1 AND ts < ?2 GROUP BY session_id, turn_id HAVING SUM(cost) >= 15)", [from, to], |r| r.get(0))?,
            "cold_resume" => cold_resumes(conn, &Window { from, to, days: 1.0 })?.values().map(|v| v.0).sum(),
            p => {
                let runs = crate::subagents::runs(conn, from, to)?;
                match p {
                    "subagent_nested" => runs.iter().filter(|r| r.depth > 1).map(|r| r.usd).sum(),
                    "subagent_over_100k" => runs.iter().map(|r| r.over_100k_usd).sum(),
                    "subagent_costly" => runs.iter().filter(|r| r.usd >= 10.0).map(|r| r.usd).sum(),
                    _ => return Ok(None),
                }
            }
        },
        Metric::SupersededShare => superseded(&carried(conn, from, to)?).iter().map(|(c, _)| c.usd * SUPERSEDED_PART).sum(),
        Metric::ContextShare { source } => context_costs(conn, from, to)?.iter().filter(|c| &c.kind == source).map(|c| c.usd).sum(),
        Metric::TopTierSubagentShare => {
            let mut q = conn.prepare("SELECT model, SUM(cost) FROM requests WHERE sidechain = 1 AND ts >= ?1 AND ts < ?2 GROUP BY model")?;
            let v: Vec<(String, f64)> = q.query_map([from, to], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<Result<_, _>>()?;
            v.into_iter().filter(|(m, _)| top_tier(m)).map(|(_, c)| c).sum()
        }
        Metric::CarryShare { group } => carried(conn, from, to)?.iter().filter(|c| &c.group() == group).map(|c| c.usd).sum(),
        Metric::OriginShare { origin } => conn.query_row(
            "SELECT COALESCE(SUM(cost),0) FROM requests WHERE sidechain = 0 AND turn_origin = ?3 AND ts >= ?1 AND ts < ?2",
            [from, to, origin.as_str()], |r| r.get(0))?,
        Metric::McpShare { server, project } => {
            let roots = session_roots(conn, from)?;
            let mut q = conn.prepare(
                "SELECT session_id, SUM(cost) FROM requests WHERE mcp_server = ?3 AND ts >= ?1 AND ts < ?2 GROUP BY 1")?;
            let v: Vec<(String, f64)> = q.query_map([from, to, server.as_str()], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<Result<_, _>>()?;
            v.into_iter().filter(|(s, _)| roots.get(s) == Some(project)).map(|(_, c)| c).sum()
        }
        Metric::BigContextShare => {
            let mut q = conn.prepare(
                "SELECT model, SUM(cache_read + input + cw5m + cw1h - 200000) FROM requests
                 WHERE ts >= ?1 AND ts < ?2 AND cache_read + input + cw5m + cw1h > 200000 GROUP BY model")?;
            let v: Vec<(String, i64)> = q.query_map([from, to], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<Result<_, _>>()?;
            v.into_iter().map(|(m, t)| t as f64 * price_for(&m).cache_read / 1e6).sum()
        }
        Metric::CacheWriteShare => {
            let mut q = conn.prepare("SELECT model, COALESCE(SUM(cw5m), 0), COALESCE(SUM(cw1h), 0) FROM requests WHERE ts >= ?1 AND ts < ?2 GROUP BY model")?;
            let v: Vec<(String, i64, i64)> = q.query_map([from, to], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<Result<_, _>>()?;
            v.into_iter()
                .map(|(m, a, b)| price_for(&m).input * (a as f64 * pricing::CACHE_WRITE_5M + b as f64 * pricing::CACHE_WRITE_1H) / 1e6)
                .sum()
        }
        Metric::OutputShare { model } => {
            let out: i64 = conn.query_row(
                "SELECT COALESCE(SUM(output),0) FROM requests WHERE model = ?3 AND ts >= ?1 AND ts < ?2",
                [from, to, model.as_str()], |r| r.get(0))?;
            out as f64 * price_for(model).output / 1e6
        }
    };
    Ok(Some(part / total))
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

    fn req(c: &Connection, id: &str, session: &str, agent: Option<&str>, ts: &str, cache_read: i64, cost: f64) {
        c.execute(
            "INSERT INTO requests (req_id, msg_id, machine, session_id, agent_id, ts, project, model, sidechain,
                                   turn_origin, input, cache_read, cw5m, cw1h, output, cost)
             VALUES (?1, ?1, 'm', ?2, ?3, ?4, '/p', 'claude-opus-5-5', ?5, 'human', 0, ?6, 0, 0, 0, ?7)",
            rusqlite::params![id, session, agent, ts, agent.is_some() as i64, cache_read, cost],
        ).unwrap();
    }

    #[test]
    fn combined_saving_counts_alternatives_once_and_compounds_the_rest() {
        let f = |id: &str, s: Option<f64>| Finding {
            id: id.into(), tier: Tier::Review, title: String::new(), evidence: vec![], impact_usd_week: 0.0,
            saving_usd_week: s, fix: String::new(), changes: vec![], basis: Basis::Modelled, metric: Metric::BigContextShare,
        };
        // three ways to move subagents to a cheaper model: only the largest counts
        let alts = [f("subagent-model", Some(200.0)), f("route:researcher", Some(50.0)), f("route:skill:x", Some(20.0))];
        assert!((combined_saving(&alts, 1000.0) - 200.0).abs() < 1e-9);
        // two separate levers: 20% then 10% of what's left = 28%, not 30%
        let two = [f("subagent-model", Some(200.0)), f("big-context", Some(100.0)), f("tip", None)];
        assert!((combined_saving(&two, 1000.0) - 280.0).abs() < 1e-9);
        assert_eq!(combined_saving(&two, 0.0), 0.0);
        assert!(combined_saving(&[f("a", Some(5000.0))], 1000.0) <= 1000.0);
    }

    #[test]
    fn carry_counts_later_requests_until_compaction() {
        let c = db();
        for (i, ts) in ["2026-01-01T00:00:01Z", "2026-01-01T00:00:03Z", "2026-01-01T00:00:05Z", "2026-01-01T00:00:09Z"].iter().enumerate() {
            req(&c, &format!("r{i}"), "s", None, ts, 100_000, 0.1);
        }
        c.execute("INSERT INTO tool_calls VALUES ('t1','m','s',NULL,'r0',NULL,'2026-01-01T00:00:01Z','Bash','cargo build','human')", []).unwrap();
        c.execute("INSERT INTO tool_outputs (tool_use_id, session_id, ts, bytes, images, is_error, sidechain) VALUES ('t1','s','2026-01-01T00:00:02Z',40000,0,0,0)", []).unwrap();
        // compaction between the 3rd and 4th request: only 2 later requests carry it
        c.execute("INSERT INTO turns VALUES ('s','compact:x','m','2026-01-01T00:00:06Z','human',NULL,0,1)", []).unwrap();
        let v = carried(&c, "2026-01-01", "2026-01-02").unwrap();
        assert_eq!(v.len(), 1);
        assert_eq!(v[0].later_requests, 2);
        assert_eq!(v[0].group(), "bash");
        // 40k bytes = 16k tokens: one 5m write at $4*1.25/M + two reads at $0.20/M
        let want = 40_000.0 / BYTES_PER_TOKEN * (4.0 * 1.25 + 0.20 * 2.0) / 1e6;
        assert!((v[0].usd - want).abs() < 1e-9, "{} vs {want}", v[0].usd);
    }

    #[test]
    fn carry_never_exceeds_the_real_context() {
        let c = db();
        // a 50k-token output, but the next requests only sent 20k tokens: it was cleared
        req(&c, "r0", "s", None, "2026-01-01T00:00:01Z", 20_000, 0.1);
        req(&c, "r1", "s", None, "2026-01-01T00:00:03Z", 20_000, 0.1);
        c.execute("INSERT INTO tool_calls VALUES ('t1','m','s',NULL,'r0',NULL,'2026-01-01T00:00:01Z','Read','/big.log','human')", []).unwrap();
        c.execute("INSERT INTO tool_outputs (tool_use_id, session_id, ts, bytes, images, is_error, sidechain) VALUES ('t1','s','2026-01-01T00:00:02Z',200000,0,0,0)", []).unwrap();
        let v = carried(&c, "2026-01-01", "2026-01-02").unwrap();
        assert_eq!((v[0].later_requests, v[0].usd), (0, 0.0));
    }

    #[test]
    fn subagent_rule_respects_existing_setting_and_skips_forks() {
        let c = db();
        for i in 0..50 {
            req(&c, &format!("a{i}"), "s", Some("ag1"), &format!("2026-01-01T00:{:02}:00Z", i), 1000, 1.0);
        }
        req(&c, "f1", "s", Some("fk"), "2026-01-01T01:00:00Z", 1000, 100.0);
        c.execute("INSERT INTO agents (session_id, agent_id, agent_type, spawn_depth) VALUES ('s','fk','fork',1)", []).unwrap();
        let w = Window { from: "2026-01-01", to: "2026-01-02", days: 7.0 };
        let f = run(&c, &Context::default(), &w).unwrap();
        let s = f.iter().find(|f| f.id == "subagent-model").expect("finding");
        assert!((s.impact_usd_week - 50.0).abs() < 1e-6, "fork excluded: {}", s.impact_usd_week);
        assert!((s.saving_usd_week.unwrap() - 25.0).abs() < 1e-6, "sonnet is half of opus-5-5");
        assert_eq!(s.changes, vec![env_change("CLAUDE_CODE_SUBAGENT_MODEL", "sonnet")]);

        let ctx = Context { user_settings: json!({"env": {"CLAUDE_CODE_SUBAGENT_MODEL": "haiku"}}), ..Default::default() };
        assert!(run(&c, &ctx, &w).unwrap().iter().all(|f| f.id != "subagent-model"), "already configured");

        let share = measure(&c, &Metric::TopTierSubagentShare, "2026-01-01", "2026-01-02").unwrap().unwrap();
        assert!((share - 1.0).abs() < 1e-9);
    }

    fn cached(c: &Connection, id: &str, ts: &str, read: i64, cw5: i64, cw1: i64) {
        c.execute(
            "INSERT INTO requests (req_id, msg_id, machine, session_id, ts, project, model, sidechain, input, cache_read, cw5m, cw1h, output, cost)
             VALUES (?1, ?1, 'm', 's', ?2, '/p', 'claude-opus-5-5', 0, 0, ?3, ?4, ?5, 0, 1.0)",
            rusqlite::params![id, ts, read, cw5, cw1],
        ).unwrap();
    }

    #[test]
    fn ttl_repricing_compares_premium_with_rewrites() {
        // a 1h session with no pauses: the 2× writes buy nothing
        let c = db();
        for i in 0..20 {
            cached(&c, &format!("r{i}"), &format!("2026-01-01T00:{:02}:00Z", i), 100_000, 0, 20_000);
        }
        let t = ttl_costs(&c, "2026-01-01", "2026-01-02", false).unwrap();
        assert_eq!((t.pauses, t.share_1h), (0, 1.0));
        // 400k 1h writes × $4/M × (2 − 1.25)
        assert!((t.premium_1h - 1.2).abs() < 1e-9 && t.saving() > 0.0, "{t:?}");
        // the same session with a 30-minute pause before a 300k-context request: 1h earns its keep
        cached(&c, "late", "2026-01-01T00:49:00Z", 300_000, 0, 1_000);
        let t = ttl_costs(&c, "2026-01-01", "2026-01-02", false).unwrap();
        assert_eq!(t.pauses, 1);
        // 300k re-written at 1.25 × $4 instead of read at $0.20
        assert!((t.rewrites_5m - 300_000.0 * (5.0 - 0.2) / 1e6).abs() < 1e-9);
        assert!(t.saving() < 0.0, "keep 1h: {t:?}");
    }

    #[test]
    fn effort_pinned_above_the_default_is_flagged_once() {
        let c = db();
        c.execute("INSERT INTO requests (req_id, msg_id, machine, session_id, ts, project, model, sidechain, input, cache_read, cw5m, cw1h, output, cost)
                   VALUES ('o', 'o', 'm', 's', '2026-01-01T00:00:00Z', '/p', 'claude-opus-5-5', 0, 0, 0, 0, 0, 2000000, 40.0)", []).unwrap();
        let w = Window { from: "2026-01-01", to: "2026-01-02", days: 7.0 };
        let ctx = Context { user_settings: json!({"effortLevel": "max", "modelSettings": {"claude-opus-5-5": {"effortLevel": "high"}}}), ..Default::default() };
        let mut out = Vec::new();
        effort(&c, &ctx, &w, &mut out).unwrap();
        assert_eq!(out.len(), 1, "the top-level user effortLevel doesn't reach Opus 5.5");
        assert_eq!(out[0].changes[0].path, vec!["modelSettings", "claude-opus-5-5", "effortLevel"]);
        assert_eq!(out[0].changes[0].op, Op::Set(json!("medium")));
        let ok = Context { user_settings: json!({"modelSettings": {"claude-opus-5-5": {"effortLevel": "medium"}}}), ..Default::default() };
        let mut out = Vec::new();
        effort(&c, &ok, &w, &mut out).unwrap();
        assert!(out.is_empty());
    }

    #[test]
    fn verdicts() {
        use crate::actions::verdict;
        assert_eq!(verdict(6.0, 8.0, 10.0, Some(10.0), 0.7), "worked");
        assert_eq!(verdict(1.0, 3.0, 5.0, Some(10.0), 0.7), "partial");
        assert_eq!(verdict(-3.0, -2.0, -1.0, Some(10.0), 0.7), "costs more");
        assert_eq!(verdict(-3.0, 0.0, 2.0, Some(10.0), 0.7), "no effect");
        assert_eq!(verdict(-30.0, 5.0, 40.0, Some(10.0), 0.7), "unclear");
        assert_eq!(verdict(1.0, 2.0, 3.0, None, 0.7), "worked");
    }

    #[test]
    fn versions_and_settings_scopes() {
        assert_eq!(parse_version("2.1.333 (Claude Code)"), Some((2, 1, 333)));
        assert_eq!(parse_version("garbage"), None);
        let ctx = Context {
            user_settings: json!({"modelSettings": {"claude-opus-5-5": {"autoCompactWindow": 400000}}}),
            managed_settings: json!({"bashOutputMaxChars": 8000}),
            claude_version: Some((2, 1, 260)),
            ..Default::default()
        };
        assert!(ctx.per_model("autoCompactWindow") && !ctx.per_model("effortLevel"));
        assert_eq!(ctx.setting(&["bashOutputMaxChars"]), Some(&json!(8000)), "managed settings count");
        assert!(ctx.supports((2, 1, 260)) && !ctx.supports((2, 1, 261)));
        assert!(!Context::default().supports((0, 0, 1)), "unknown version proposes nothing to write");
    }

    /// 25 main-thread requests at 450k context, one successful 20k shell output early on.
    fn big_session(c: &Connection) {
        for i in 0..25 {
            req(c, &format!("b{i}"), "s", None, &format!("2026-01-01T00:{:02}:00Z", i + 1), 450_000, 1.0);
        }
        c.execute("INSERT INTO tool_calls (tool_use_id, session_id, agent_id, ts, tool, target) VALUES ('t1','s',NULL,'2026-01-01T00:00:30Z','Bash','cargo build')", []).unwrap();
        c.execute("INSERT INTO tool_outputs (tool_use_id, session_id, ts, bytes, images, is_error, sidechain) VALUES ('t1','s','2026-01-01T00:00:30Z',20000,0,0,0)", []).unwrap();
    }

    #[test]
    fn compaction_rule_writes_the_window_setting() {
        let c = db();
        big_session(&c);
        let w = Window { from: "2026-01-01", to: "2026-01-02", days: 1.0 };
        let new = Context { claude_version: Some((2, 1, 333)), ..Default::default() };
        let f = run(&c, &new, &w).unwrap();
        let b = f.iter().find(|f| f.id == "big-context").expect("finding");
        let want = Change { target: Target::User, path: vec!["autoCompactWindow".into()], op: Op::Set(json!(300000)) };
        assert_eq!(b.changes, vec![want]);
        // 25 requests × 150k above the window × $0.20/M × 7 days × 0.7
        assert!((b.saving_usd_week.unwrap() - 25.0 * 0.15 * 0.2 * 7.0 * 0.7).abs() < 1e-6, "{:?}", b.saving_usd_week);
        // set per model (what /autocompact writes) -> nothing to change
        let done = Context { user_settings: json!({"modelSettings": {"claude-opus-5-5": {"autoCompactWindow": 300000}}}), ..new.clone() };
        assert!(run(&c, &done, &w).unwrap().iter().find(|f| f.id == "big-context").unwrap().changes.is_empty());
        // old Claude Code -> advice only
        let old = Context { claude_version: Some((2, 1, 200)), ..Default::default() };
        let o = run(&c, &old, &w).unwrap();
        let o = o.iter().find(|f| f.id == "big-context").unwrap();
        assert!(o.changes.is_empty() && o.fix.contains("claude update"));
    }

    #[test]
    fn shell_rule_counts_successful_outputs_above_the_cap() {
        let c = db();
        // 50 requests re-reading 70 successful 20k shell outputs: enough to clear the $10/week bar
        for i in 0..50 {
            req(&c, &format!("b{i}"), "s", None, &format!("2026-01-01T01:{:02}:00Z", i), 450_000, 1.0);
        }
        for i in 0..70 {
            c.execute("INSERT INTO tool_calls (tool_use_id, session_id, ts, tool, target) VALUES (?1,'s','2026-01-01T00:00:30Z','Bash','cargo build')", [format!("t{i}")]).unwrap();
            c.execute("INSERT INTO tool_outputs (tool_use_id, session_id, ts, bytes, images, is_error, sidechain) VALUES (?1,'s','2026-01-01T00:00:30Z',20000,0,0,0)", [format!("t{i}")]).unwrap();
        }
        let w = Window { from: "2026-01-01", to: "2026-01-02", days: 1.0 };
        let carry = carried(&c, w.from, w.to).unwrap();
        let usd: f64 = carry.iter().filter(|x| x.tool == "Bash").map(|x| x.usd).sum();
        let ctx = Context { claude_version: Some((2, 1, 333)), ..Default::default() };
        let mut out = Vec::new();
        carry_rules(&ctx, &w, &carry, &mut out);
        let f = out.iter().find(|f| f.id == "carry:bash").expect("finding");
        assert_eq!(f.changes, vec![Change { target: Target::User, path: vec!["bashOutputMaxChars".into()], op: Op::Set(json!(15000)) }]);
        let want = 7.0 * usd * (1.0 - 2200.0 / 20000.0) * 0.7;
        assert!((f.saving_usd_week.unwrap() - want).abs() < 1e-6);
        // a failed command of the same size saves nothing: its excerpt is a different limit
        c.execute("UPDATE tool_outputs SET is_error = 1", []).unwrap();
        let mut out = Vec::new();
        carry_rules(&ctx, &w, &carried(&c, w.from, w.to).unwrap(), &mut out);
        assert!(out.iter().find(|f| f.id == "carry:bash").unwrap().changes.is_empty());
    }

    #[test]
    fn mcp_prefix_matches_claude_code_tool_names() {
        assert_eq!(mcp_prefix("claude.ai Claude Docs"), "mcp__claude_ai_Claude_Docs");
        assert_eq!(mcp_prefix("plugin:claude-platform:docs"), "mcp__plugin_claude-platform_docs");
        assert_eq!(mcp_prefix("chrome-devtools"), "mcp__chrome-devtools");
    }

    fn plain(id: &str, saving: Option<f64>, impact: f64) -> Finding {
        Finding { id: id.into(), tier: Tier::Advice, title: id.into(), evidence: vec![format!("{id} evidence")], impact_usd_week: impact,
                  saving_usd_week: saving, fix: "Use it from a subagent.".into(), changes: vec![], basis: Basis::Modelled, metric: Metric::None }
    }

    #[test]
    fn savings_rank_above_spend_involved_and_mcp_findings_merge() {
        let mut v = vec![plain("effort", None, 124.0), plain("cold", Some(28.0), 56.0), plain("subagent", Some(237.0), 474.0)];
        v.sort_by(|a, b| rank(b).total_cmp(&rank(a)));
        assert_eq!(v.iter().map(|f| f.id.as_str()).collect::<Vec<_>>(), ["subagent", "cold", "effort"]);
        // "claude_ai_Claude_Docs results stay in context" folds into "claude.ai Claude Docs in <project>"
        let mut v = vec![plain("carry:mcp:claude_ai_Claude_Docs", None, 9.0), plain("mcp:claude.ai Claude Docs@/p", None, 13.0),
                         plain("carry:mcp:other", None, 8.0)];
        merge_mcp(&mut v);
        assert_eq!(v.iter().map(|f| f.id.as_str()).collect::<Vec<_>>(), ["mcp:claude.ai Claude Docs@/p", "carry:mcp:other"]);
        assert!(v[0].evidence.iter().any(|e| e.contains("carry:mcp:claude_ai_Claude_Docs evidence")));
        assert!(v[0].fix.ends_with("Where you do need it: use it from a subagent."));
    }

    #[test]
    fn attached_context_is_priced_by_the_requests_that_reread_it() {
        let c = db();
        let ci = |sid: &str, ts: &str, kind: &'static str, name: &str, chars: i64| {
            crate::db::insert_context_item(&c, &crate::transcript::ContextItem {
                session_id: sid.into(), ts: ts.into(), sidechain: false, kind, name: name.into(), chars, lines: Some(chars / 100) }, "m").unwrap();
        };
        // a 40,000-char CLAUDE.md attached at 10:00; 100 requests after it, 50 before
        ci("s", "2026-11-30T10:00:00Z", "claude_md", "/p/CLAUDE.md", 40_000);
        for i in 0..150 {
            let ts = if i < 50 { format!("2026-11-30T09:{:02}:00Z", i) } else { format!("2026-11-30T11:{:02}:{:02}Z", (i - 50) / 60, (i - 50) % 60) };
            c.execute("INSERT INTO requests (req_id, msg_id, machine, session_id, ts, model, sidechain, cost) VALUES (?1, ?1, 'm', 's', ?2, 'claude-opus-5-5', 0, 1.0)",
                      rusqlite::params![format!("r{i}"), ts]).unwrap();
        }
        let v = context_costs(&c, "2026-11-30T00:00:00Z", "2026-12-01T00:00:00Z").unwrap();
        let read = price_for("claude-opus-5-5").cache_read;
        assert_eq!((v[0].kind.as_str(), v[0].requests, v[0].sessions), ("claude_md", 100, 1));
        assert!((v[0].usd - 10_000.0 * 100.0 * read / 1e6).abs() < 1e-9, "10k tokens × 100 re-reads");
        let share = measure(&c, &Metric::ContextShare { source: "claude_md".into() }, "2026-11-30T00:00:00Z", "2026-12-01T00:00:00Z").unwrap().unwrap();
        assert!((share - v[0].usd / 150.0).abs() < 1e-12);
    }

    /// The path in a context row may come from a container or another machine: advise never
    /// opens it. A FIFO there would block a reader forever (and /dev/zero would never end).
    #[cfg(unix)]
    #[test]
    fn instruction_files_are_never_opened_at_advice_time() {
        let dir = std::env::temp_dir().join(format!("th-fifo-{}", crate::wire::hex(&crate::wire::random_bytes::<6>())));
        std::fs::create_dir_all(&dir).unwrap();
        let fifo = dir.join("CLAUDE.md");
        assert!(std::process::Command::new("mkfifo").arg(&fifo).status().unwrap().success());
        let name = fifo.display().to_string();
        let (tx, rx) = std::sync::mpsc::channel();
        let n2 = name.clone();
        std::thread::spawn(move || {
            let c = db();
            for (i, p) in [n2.as_str(), "/dev/zero"].iter().enumerate() {
                crate::db::insert_context_item(&c, &crate::transcript::ContextItem {
                    session_id: format!("s{i}"), ts: "2026-11-30T10:00:00Z".into(), sidechain: false, kind: "claude_md",
                    name: (*p).into(), chars: 400_000, lines: Some(4_000) }, "m").unwrap();
                for j in 0..100 {
                    c.execute("INSERT INTO requests (req_id, msg_id, machine, session_id, ts, model, sidechain, cost) VALUES (?1, ?1, 'm', ?2, ?3, 'claude-opus-5-5', 0, 1.0)",
                              rusqlite::params![format!("r{i}-{j}"), format!("s{i}"), format!("2026-11-30T11:{:02}:{:02}Z", j / 60, j % 60)]).unwrap();
                }
            }
            let w = Window { from: "2026-11-30T00:00:00Z", to: "2026-12-01T00:00:00Z", days: 1.0 };
            let mut out = Vec::new();
            attached_context(&c, &Context::default(), &w, &mut out).unwrap();
            let _ = tx.send(out);
        });
        let out = rx.recv_timeout(std::time::Duration::from_secs(20)).expect("advise blocked on a FIFO or a special file");
        let f = out.iter().find(|f| f.id == "instruction-files").expect("the finding");
        // the count comes from the transcript
        assert!(f.evidence.iter().any(|e| e.starts_with(&format!("{name} (4000 lines)"))), "{:?}", f.evidence);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
