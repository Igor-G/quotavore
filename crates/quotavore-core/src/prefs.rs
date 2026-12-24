//! Every knob Quotavore has, in one registry: what it does, its type, range and default.
//! The CLI (`quotavore config`) and the app's settings view are both generated from it,
//! so a new knob shows up in both by being listed here.
//!
//! Values live in config.json under their key (a missing key means the default).

use anyhow::{bail, Result};
use serde::Serialize;
use serde_json::Value;

use crate::config;

#[derive(Debug, Clone, Copy)]
pub enum Def {
    Bool(bool),
    Num { v: f64, min: f64, max: f64, unit: &'static str },
    Choice { v: &'static str, options: &'static [&'static str] },
    /// a list of strings (ids, names)
    List,
}

pub struct Pref {
    pub key: &'static str,
    pub section: &'static str,
    pub label: &'static str,
    pub help: &'static str,
    pub def: Def,
}

const fn n(v: f64, min: f64, max: f64, unit: &'static str) -> Def {
    Def::Num { v, min, max, unit }
}

pub const ALL: &[Pref] = &[
    // ---- recommendations
    Pref { key: "advise.min_saving_usd_week", section: "Recommendations", label: "Smallest saving worth showing",
           help: "Recommendations worth less than this a week are left out.", def: n(3.0, 0.0, 500.0, "$/week") },
    Pref { key: "advise.hidden", section: "Recommendations", label: "Hidden recommendations",
           help: "Recommendation ids (or id prefixes such as carry:) you don't want to see.", def: Def::List },
    Pref { key: "advise.cheaper_model", section: "Recommendations", label: "Cheaper model to suggest",
           help: "The model suggested for subagents, read-only agents and skills that don't need the top one.",
           def: Def::Choice { v: "sonnet", options: &["sonnet", "haiku"] } },
    Pref { key: "advise.bash_cap_chars", section: "Recommendations", label: "Shell output cap",
           help: "The bashOutputMaxChars value suggested (Claude Code's default is 30,000).", def: n(15_000.0, 2_000.0, 30_000.0, "characters") },
    Pref { key: "advise.mcp_cap_tokens", section: "Recommendations", label: "MCP result cap",
           help: "The MAX_MCP_OUTPUT_TOKENS value suggested (Claude Code's default is 25,000).", def: n(10_000.0, 1_000.0, 25_000.0, "tokens") },
    Pref { key: "advise.compact_window_tokens", section: "Recommendations", label: "Compact conversations at",
           help: "The context size past which a conversation counts as too big, and the autoCompactWindow suggested.",
           def: n(300_000.0, 100_000.0, 1_000_000.0, "tokens") },
    Pref { key: "advise.unused_skill_days", section: "Recommendations", label: "A skill counts as unused after",
           help: "Your own skills not used for this long are suggested to be listed by name only.", def: n(30.0, 7.0, 365.0, "days") },
    // ---- automatic fixes
    Pref { key: "auto_apply", section: "Automatic fixes", label: "Apply safe fixes automatically",
           help: "Fixes marked auto (reversible, no behaviour change) are applied without asking.", def: Def::Bool(false) },
    Pref { key: "auto.revert_no_effect", section: "Automatic fixes", label: "Undo automatic fixes that do nothing",
           help: "An automatic fix whose measured saving stays near zero after the minimum days is undone.", def: Def::Bool(true) },
    // ---- tracking
    Pref { key: "track.baseline_days", section: "Tracking", label: "Compare against the days before",
           help: "How many days before a fix form its baseline.", def: n(14.0, 3.0, 60.0, "days") },
    Pref { key: "track.min_days", section: "Tracking", label: "Days before a verdict",
           help: "Days of data after a fix before its result counts (and before an automatic fix can be undone).",
           def: n(3.0, 1.0, 30.0, "days") },
    Pref { key: "track.worked_share", section: "Tracking", label: "Worked means at least",
           help: "Share of the estimated saving a fix must deliver to count as worked (less is partial).", def: n(70.0, 10.0, 100.0, "%") },
    Pref { key: "track.rework_pct", section: "Tracking", label: "Flag more rework above",
           help: "A fix that saves money but raises requests per prompt, failed tool calls or re-runs by more than this is flagged.",
           def: n(20.0, 5.0, 200.0, "%") },
    // ---- limit guard
    Pref { key: "limit_alerts", section: "Limit guard", label: "Warn before a limit runs out",
           help: "Notifications when a plan window will run out before it resets. Off, the weekly summary and offers aren't sent either.", def: Def::Bool(true) },
    Pref { key: "guard.near_pct", section: "Limit guard", label: "Warn when a window reaches",
           help: "Any window at or past this share warns.", def: n(90.0, 50.0, 99.0, "%") },
    Pref { key: "guard.pace_5h_pct", section: "Limit guard", label: "Pace warning from (5-hour)",
           help: "A 5-hour window on pace to run out warns from this share used.", def: n(40.0, 10.0, 95.0, "%") },
    Pref { key: "guard.pace_week_pct", section: "Limit guard", label: "Pace warning from (week)",
           help: "The weekly window on pace to run out warns from this share used.", def: n(60.0, 10.0, 95.0, "%") },
    Pref { key: "guard.soon_5h_min", section: "Limit guard", label: "Runs out soon (5-hour)",
           help: "A 5-hour window that runs out within this many minutes at the recent pace warns urgently.", def: n(45.0, 5.0, 240.0, "minutes") },
    Pref { key: "guard.soon_week_hours", section: "Limit guard", label: "Runs out soon (week)",
           help: "The weekly window running out within this many hours warns urgently.", def: n(12.0, 1.0, 72.0, "hours") },
    Pref { key: "guard.week_summary", section: "Limit guard", label: "Weekly summary",
           help: "A notification with last week's summary when the weekly window resets.", def: Def::Bool(true) },
    Pref { key: "guard.offers", section: "Limit guard", label: "Offers from Anthropic",
           help: "A notification when there is extra usage or a free limit reset, when the reset is worth using, and before either ends.", def: Def::Bool(true) },
    // ---- cold cache
    Pref { key: "coldtrim.mode", section: "Cold cache", label: "When the cache has expired",
           help: "gate: stop the first message after the cache expired on a big conversation and suggest /compact (sending it again goes through); remind: only say what it costs; off. Needs the hook from the cold-cache recommendation.",
           def: Def::Choice { v: "gate", options: &["gate", "remind", "off"] } },
    Pref { key: "coldtrim.fork", section: "Cold cache", label: "Make a trimmed copy when it stops a message",
           help: "When the gate stops a message and 10k+ tokens of old tool output can go, it writes a copy of the conversation without them (everything else word for word) and puts your message on the clipboard: /resume, pick the ✂ copy and send it there. The conversation itself is never changed.",
           def: Def::Bool(true) },
    Pref { key: "coldtrim.min_tokens", section: "Cold cache", label: "Trim conversations from",
           help: "Context size from which an expired cache is worth trimming; also the CLAUDE_CODE_IDLE_COMPACT_MIN_TOKENS value suggested (Claude Code's floor is 100,000).",
           def: n(150_000.0, 50_000.0, 1_000_000.0, "tokens") },
    Pref { key: "coldtrim.resend_minutes", section: "Cold cache", label: "Sending again goes through within",
           help: "After the gate stops a message, sending the same session a message within this time passes.", def: n(10.0, 1.0, 120.0, "minutes") },
    Pref { key: "coldtrim.summary_tokens", section: "Cold cache", label: "Assumed summary size",
           help: "How big a compaction summary is, for the estimates.", def: n(20_000.0, 2_000.0, 100_000.0, "tokens") },
    Pref { key: "coldtrim.horizon_requests", section: "Cold cache", label: "Count savings over the next",
           help: "Later requests the smaller context is counted for (fewer is more conservative).", def: n(50.0, 5.0, 1_000.0, "requests") },
    // ---- smart trim
    Pref { key: "smarttrim.enabled", section: "Smart trim", label: "Let Haiku pick what to trim",
           help: "When a big conversation's cache is about to expire (or has), Claude Haiku reads a short digest of it (your prompts, Claude's remarks, each big tool output's command or file and first line) through your own Claude Code, and picks the outputs safe to drop. About $0.002 a time. The picks word the /compact suggestion and drive quotavore trim --fork.",
           def: Def::Bool(false) },
    Pref { key: "smarttrim.min_tokens", section: "Smart trim", label: "Pick for conversations from",
           help: "Context size from which a conversation gets a smart trim pick.", def: n(100_000.0, 30_000.0, 1_000_000.0, "tokens") },
    Pref { key: "smarttrim.max_per_day", section: "Smart trim", label: "At most",
           help: "Picker calls in any 24 hours.", def: n(30.0, 1.0, 500.0, "calls a day") },
    // ---- status line tips
    Pref { key: "tips.enabled", section: "Status line tips", label: "Show tips in the status line",
           help: "One tip under the meter when something in the session is worth acting on.", def: Def::Bool(true) },
    Pref { key: "tips.cache_expiring_secs", section: "Status line tips", label: "Warn before the cache expires",
           help: "Seconds before a warm cache expires to say so, with what /compact costs now and after.", def: n(600.0, 0.0, 1800.0, "seconds") },
    Pref { key: "tips.dead_end", section: "Status line tips", label: "Suggest /rewind after a failed attempt",
           help: "When the last turn mostly failed and its output is big, suggest rewinding past it.", def: Def::Bool(true) },
    Pref { key: "tips.dead_end_min_tokens", section: "Status line tips", label: "Dead end worth rewinding from",
           help: "Smallest failed-attempt output (tokens) worth a /rewind tip.", def: n(8_000.0, 1_000.0, 100_000.0, "tokens") },
    // ---- output filter
    Pref { key: "filter.ansi", section: "Output filter", label: "Strip colour codes",
           help: "Remove terminal colour and cursor codes from shell output.", def: Def::Bool(true) },
    Pref { key: "filter.progress", section: "Output filter", label: "Collapse progress bars",
           help: "Keep only the last state of lines redrawn with carriage returns, and drop download/compile progress lines.",
           def: Def::Bool(true) },
    Pref { key: "filter.dedupe", section: "Output filter", label: "Collapse repeated lines",
           help: "Runs of the same line (or the same line with different numbers) become one line and a count.", def: Def::Bool(true) },
    Pref { key: "filter.tests", section: "Output filter", label: "Only failures from test runs",
           help: "When a test run fails, keep the failures and the summary and drop the passing tests.", def: Def::Bool(true) },
    Pref { key: "filter.min_chars", section: "Output filter", label: "Leave short output alone",
           help: "Outputs shorter than this pass through untouched.", def: n(1_500.0, 0.0, 30_000.0, "characters") },
    // ---- routing
    Pref { key: "route.min_usd_week", section: "Model routing", label: "Smallest spend worth routing",
           help: "Agents and skills spending less than this a week on the top model aren't suggested a cheaper one.",
           def: n(5.0, 0.0, 500.0, "$/week") },
    Pref { key: "route.read_only_share", section: "Model routing", label: "Read-only means at least",
           help: "Share of a skill's or agent's tool calls that read, search or fetch for it to count as read-only.",
           def: n(70.0, 30.0, 100.0, "%") },
    Pref { key: "route.by_task", section: "Model routing", label: "Pick each subagent's model from its task",
           help: "On: the Claude Code plugin (or the task-routing hook) picks each subagent's model when it starts; dry-run only records what it would do; off. Lookups and research go to the cheaper model; building, fixing and reviewing keep the model they would get anyway; unclear tasks are left alone (or asked of Haiku). Like every setting, it follows the main machine to the paired ones.",
           def: Def::Choice { v: "off", options: &["on", "dry-run", "off"] } },
    Pref { key: "route.keep_work_on_main", section: "Model routing", label: "Move building and reviewing up to your main model",
           help: "Off: routing only ever moves a subagent down. On: building, fixing and reviewing run on your main model even when CLAUDE_CODE_SUBAGENT_MODEL sets a cheaper one.", def: Def::Bool(false) },
    Pref { key: "route.lower_named", section: "Model routing", label: "Move lookups down even when Claude names a model",
           help: "When Claude asks for a pricier model than the cheaper one for a clear lookup or research task, run it on the cheaper one. A model Claude names is never moved up.", def: Def::Bool(true) },
    Pref { key: "route.haiku", section: "Model routing", label: "Ask Haiku when a task is unclear",
           help: "With the Quotavore mod in Claude Code: when the rules can't tell what a subagent is for, Claude Haiku reads its description and the start of its task and says, through your own Claude Code (a small fraction of a cent each).", def: Def::Bool(true) },
    Pref { key: "route.fork", section: "Model routing", label: "When Claude forks a big conversation",
           help: "A fork starts with a copy of the whole conversation and runs on your main model. With the Quotavore mod: ask asks you each time; summary starts a fresh subagent instead, with a briefing written from the conversation; fresh starts one with only the task Claude writes for it; copy lets the fork run.",
           def: Def::Choice { v: "ask", options: &["ask", "summary", "fresh", "copy"] } },
    Pref { key: "route.fork_min_tokens", section: "Model routing", label: "Big conversation means",
           help: "Smaller conversations fork as Claude asks.", def: n(50_000.0, 0.0, 1_000_000.0, "tokens") },
    Pref { key: "route.by_task_notice", section: "Model routing", label: "Say when it changes a subagent's model",
           help: "A one-line notice in Claude Code, such as “Docs lookup” runs on Sonnet (looking things up).", def: Def::Bool(true) },
    // ---- history
    Pref { key: "history.detail_days", section: "History", label: "Keep every request and tool call for",
           help: "Older days keep their totals per session, project, model and day, so costs and tokens stay exact; what goes is each request and tool call on its own, which recommendations (the last few weeks) and fix tracking (up to 60 days before a fix) read. Keeps Quotavore's database small.",
           def: n(60.0, 30.0, 3650.0, "days") },
    // ---- updates
    Pref { key: "update.check", section: "Updates", label: "Check for new versions",
           help: "Once a day the main machine asks GitHub for the latest Quotavore release (one request, nothing about you in it) and tells your other machines. The app and Claude Code then say when this machine or one of your others is behind.", def: Def::Bool(true) },
    Pref { key: "update.auto", section: "Updates", label: "Update automatically",
           help: "Each machine installs a new release by itself within a day, checked against the release's checksums like `quotavore update`. The Claude Code plugin follows the Quotavore installed on each machine either way.", def: Def::Bool(false) },
    // ---- privacy
    Pref { key: "collect_prompts", section: "Privacy", label: "Keep your last prompt per session",
           help: "Used only to name sessions in the app on this machine; never sent to your other machines, the relay or anywhere else.", def: Def::Bool(true) },
];

pub fn find(key: &str) -> Option<&'static Pref> {
    ALL.iter().find(|p| p.key == key)
}

/// One load of config.json, read many times.
#[derive(Clone, Default, Debug)]
pub struct Prefs(Value);

impl Prefs {
    pub fn load() -> Self {
        Prefs(config::load())
    }
    pub fn from_value(v: Value) -> Self {
        Prefs(v)
    }
    pub fn bool(&self, key: &str) -> bool {
        let d = match find(key).map(|p| p.def) {
            Some(Def::Bool(b)) => b,
            _ => false,
        };
        self.0.get(key).and_then(Value::as_bool).unwrap_or(d)
    }
    pub fn num(&self, key: &str) -> f64 {
        let Some(Def::Num { v, min, max, .. }) = find(key).map(|p| p.def) else { return 0.0 };
        self.0.get(key).and_then(Value::as_f64).map(|x| x.clamp(min, max)).unwrap_or(v)
    }
    pub fn choice(&self, key: &str) -> String {
        let Some(Def::Choice { v, options }) = find(key).map(|p| p.def) else { return String::new() };
        self.0.get(key).and_then(Value::as_str).filter(|s| options.contains(s)).unwrap_or(v).to_owned()
    }
    pub fn list(&self, key: &str) -> Vec<String> {
        self.0.get(key).and_then(Value::as_array).map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_owned)).collect()).unwrap_or_default()
    }
    /// A recommendation the user hid (by id or id prefix).
    pub fn hidden(&self, id: &str) -> bool {
        self.list("advise.hidden").iter().any(|h| id == h || (h.ends_with(':') && id.starts_with(h.as_str())))
    }
}

pub fn num(key: &str) -> f64 {
    Prefs::load().num(key)
}
pub fn bool(key: &str) -> bool {
    Prefs::load().bool(key)
}

/// Parse a value typed by the user for a key.
pub fn parse(key: &str, raw: &str) -> Result<Value> {
    let Some(p) = find(key) else { bail!("no setting `{key}` (see `quotavore config`)") };
    Ok(match p.def {
        Def::Bool(_) => match raw.to_ascii_lowercase().as_str() {
            "on" | "true" | "yes" | "1" => Value::Bool(true),
            "off" | "false" | "no" | "0" => Value::Bool(false),
            _ => bail!("{key} is on or off"),
        },
        Def::Num { min, max, unit, .. } => {
            let x: f64 = raw.replace([',', '_'], "").trim_end_matches('%').parse().map_err(|_| anyhow::anyhow!("{key} is a number ({unit})"))?;
            if !(min..=max).contains(&x) {
                bail!("{key} goes from {min} to {max} {unit}");
            }
            serde_json::json!(x)
        }
        Def::Choice { options, .. } => {
            if !options.contains(&raw) {
                bail!("{key} is one of {}", options.join(", "));
            }
            Value::String(raw.to_owned())
        }
        Def::List => Value::Array(raw.split(',').map(str::trim).filter(|s| !s.is_empty()).map(|s| Value::String(s.to_owned())).collect()),
    })
}

/// Set (Some) or reset to the default (None).
pub fn set(key: &str, value: Option<Value>) -> Result<()> {
    if find(key).is_none() {
        bail!("no setting `{key}` (see `quotavore config`)");
    }
    let mut cfg = config::load();
    if !cfg.is_object() {
        cfg = Value::Object(Default::default());
    }
    let m = cfg.as_object_mut().expect("object");
    match value {
        Some(v) => m.insert(key.to_owned(), v),
        None => m.remove(key),
    };
    config::save(&cfg)
}

/// Add or remove one entry of a list setting.
pub fn toggle_in_list(key: &str, item: &str, on: bool) -> Result<()> {
    let mut v = Prefs::load().list(key);
    v.retain(|x| x != item);
    if on {
        v.push(item.to_owned());
    }
    set(key, Some(Value::Array(v.into_iter().map(Value::String).collect())))
}

#[derive(Serialize, Debug)]
pub struct View {
    pub key: &'static str,
    pub section: &'static str,
    pub label: &'static str,
    pub help: &'static str,
    /// bool | num | choice | list
    pub kind: &'static str,
    pub value: Value,
    pub default: Value,
    pub changed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max: Option<f64>,
    pub unit: &'static str,
    pub options: &'static [&'static str],
}

pub fn views() -> Vec<View> {
    let p = Prefs::load();
    ALL.iter()
        .map(|d| {
            let (kind, value, default, min, max, unit, options): (_, Value, Value, _, _, _, &'static [&'static str]) = match d.def {
                Def::Bool(b) => ("bool", p.bool(d.key).into(), b.into(), None, None, "", &[]),
                Def::Num { v, min, max, unit } => ("num", p.num(d.key).into(), v.into(), Some(min), Some(max), unit, &[]),
                Def::Choice { v, options } => ("choice", p.choice(d.key).into(), v.into(), None, None, "", options),
                Def::List => ("list", p.list(d.key).into(), Value::Array(vec![]), None, None, "", &[]),
            };
            View { key: d.key, section: d.section, label: d.label, help: d.help, kind, changed: value != default, value, default, min, max, unit, options }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn defaults_ranges_and_hidden_prefixes() {
        let p = Prefs::from_value(json!({"guard.near_pct": 120, "advise.hidden": ["carry:", "rereads"], "advise.cheaper_model": "gpt"}));
        assert_eq!(p.num("guard.near_pct"), 99.0, "clamped to the range");
        assert_eq!(p.num("guard.pace_5h_pct"), 40.0, "default");
        assert!(p.bool("limit_alerts"));
        assert_eq!(p.choice("advise.cheaper_model"), "sonnet", "unknown values fall back");
        assert!(p.hidden("carry:bash") && p.hidden("rereads") && !p.hidden("rereads-2"));
        assert_eq!(parse("guard.near_pct", "85%").unwrap(), json!(85.0));
        assert!(parse("guard.near_pct", "10").is_err());
        assert_eq!(parse("tips.enabled", "off").unwrap(), json!(false));
        assert!(parse("nope", "1").is_err());
        assert!(ALL.iter().all(|a| ALL.iter().filter(|b| b.key == a.key).count() == 1), "keys are unique");
    }
}
