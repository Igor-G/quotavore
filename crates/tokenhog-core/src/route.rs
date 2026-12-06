//! Model routing: which work can run on a cheaper model, made concrete as files Claude Code
//! already understands. No hook can pick a model per request, and switching the main
//! conversation's model rebuilds its cache, so routing happens where a fresh context starts
//! anyway:
//!
//! - **a read-only agent** (`~/.claude/agents/researcher.md`, `model: sonnet`): Claude hands
//!   research and code-reading to it; building and debugging stay on the main model;
//! - **a skill's `model:`** for your own skills whose work is read-only and that mostly start
//!   their own session (scheduled searches, reports), so the switch costs nothing;
//! - **headless and scheduled runs** (`claude -p`, scheduled tasks): advice to pass `--model`.
//!
//! Read-only means most of the tool calls read, search or fetch (`route.read_only_share`).

use std::collections::HashMap;

use rusqlite::Connection;

use crate::advise::{money, top_tier, Basis, Change, Context, Finding, Metric, Op, Target, Tier, Window};
use crate::pricing::price_for;
use crate::subagents;

const READS: &[&str] = &["Read", "Grep", "Glob", "LS", "WebSearch", "WebFetch", "NotebookRead", "ToolSearch"];

/// Share of tool calls that only read, search or fetch (shell commands counted as what they do).
fn read_share(calls: &[(String, Option<String>, i64)]) -> f64 {
    let n: i64 = calls.iter().map(|c| c.2).sum();
    if n == 0 {
        return 0.0;
    }
    let r: i64 = calls.iter().filter(|(t, tg, _)| READS.contains(&subagents::as_tool(t, tg.as_deref()).as_str())).map(|c| c.2).sum();
    r as f64 / n as f64
}

fn ratio(cheap: &str, model: &str) -> f64 {
    (1.0 - price_for(&format!("claude-{cheap}-5-5")).input / price_for(model).input).max(0.0)
}

pub fn researcher_md(model: &str) -> String {
    format!(
        "---\n\
name: researcher\n\
description: Use for read-only work - web research, finding where something is in the code, reading docs, logs and diffs, and summarising what it found. Not for editing files or running builds.\n\
tools: Read, Grep, Glob, WebSearch, WebFetch, Bash\n\
model: {model}\n\
---\n\
\n\
You research and report back; you never change anything. Read, search and fetch what the\n\
task needs (use Bash only for read-only commands such as git log, rg or ls), then answer\n\
with a short, specific summary: the facts, file paths with line numbers, and links. Say\n\
what you could not confirm.\n\
\n\
<!-- Written by Tokenhog (tokenhog undo removes it). -->\n")
}

/// Add `model: x` to a SKILL.md's front matter (None: no front matter, or it already has one).
pub fn with_model(skill_md: &str, model: &str) -> Option<String> {
    let rest = skill_md.strip_prefix("---\n")?;
    let end = rest.find("\n---")?;
    let front = &rest[..end];
    if front.lines().any(|l| l.starts_with("model:")) {
        return None;
    }
    Some(format!("---\n{front}\nmodel: {model}{}", &rest[end..]))
}

/// Top-tier spend in a slice, for measuring (Metric::TopTierShare).
pub fn top_tier_usd(conn: &Connection, slice: &str, from: &str, to: &str) -> anyhow::Result<f64> {
    if slice == "gather_subagents" {
        let mut q = conn.prepare(
            "SELECT r.model, SUM(r.cost) FROM requests r JOIN agents a ON a.session_id = r.session_id AND a.agent_id = r.agent_id
             WHERE r.sidechain = 1 AND a.task_kind = 'gather' AND r.ts >= ?1 AND r.ts < ?2 GROUP BY 1")?;
        let v: Vec<(String, f64)> = q.query_map([from, to], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<Result<_, _>>()?;
        return Ok(v.into_iter().filter(|(m, _)| top_tier(m)).map(|(_, c)| c).sum());
    }
    if slice == "read_only_subagents" {
        return Ok(subagents::runs(conn, from, to)?
            .iter()
            .filter(|r| matches!(r.purpose, "research" | "exploring") && top_tier(&r.model))
            .map(|r| r.usd)
            .sum());
    }
    let (sql, arg) = match slice.strip_prefix("skill:") {
        Some(skill) => ("SELECT model, SUM(cost) FROM requests WHERE skill = ?3 AND ts >= ?1 AND ts < ?2 GROUP BY model", skill),
        None => ("SELECT model, SUM(cost) FROM requests WHERE (entrypoint LIKE 'sdk%' OR turn_origin = 'scheduled') AND ts >= ?1 AND ts < ?2 AND ?3 = ?3 GROUP BY model", ""),
    };
    let mut q = conn.prepare(sql)?;
    let v: Vec<(String, f64)> = q.query_map([from, to, arg], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<Result<_, _>>()?;
    Ok(v.into_iter().filter(|(m, _)| top_tier(m)).map(|(_, c)| c).sum())
}

pub(crate) fn run(conn: &Connection, ctx: &Context, w: &Window, out: &mut Vec<Finding>) -> anyhow::Result<()> {
    let cheap = ctx.prefs.choice("advise.cheaper_model");
    let min = ctx.prefs.num("route.min_usd_week");
    let need = ctx.prefs.num("route.read_only_share") / 100.0;
    by_task(conn, ctx, w, &cheap, min, out)?;
    researcher(conn, w, &cheap, min, out)?;
    skills(conn, w, &cheap, min, need, out)?;
    headless(conn, w, &cheap, min, need, out)?;
    Ok(())
}

/// The task-routing hook (`tokenhog taskmodel`) is in the user's PreToolUse hooks.
pub(crate) fn by_task_installed(ctx: &Context) -> bool {
    ctx.setting(&["hooks", "PreToolUse"]).and_then(serde_json::Value::as_array).is_some_and(|a| {
        a.iter().any(|m| m.get("hooks").and_then(serde_json::Value::as_array).is_some_and(|h| {
            h.iter().any(|x| x.get("command").and_then(serde_json::Value::as_str).is_some_and(crate::taskmodel::is_ours))
        }))
    })
}

/// Pick each subagent's model from its task (see `taskmodel.rs`): lookups and research to the
/// cheaper model, building and reviewing on the main one. Spend by task kind comes from the
/// task each general-purpose subagent was given (`agents.task_kind`).
fn by_task(conn: &Connection, ctx: &Context, w: &Window, cheap: &str, min: f64, out: &mut Vec<Finding>) -> anyhow::Result<()> {
    if by_task_installed(ctx) {
        return Ok(());
    }
    let mut q = conn.prepare(
        "SELECT COALESCE(a.task_kind, ''), r.model, SUM(r.cost), COUNT(DISTINCT r.session_id || r.agent_id)
         FROM requests r JOIN agents a ON a.session_id = r.session_id AND a.agent_id = r.agent_id
         WHERE r.sidechain = 1 AND a.agent_type = 'general-purpose' AND r.ts >= ?1 AND r.ts < ?2 GROUP BY 1, 2")?;
    let rows: Vec<(String, String, f64, i64)> =
        q.query_map([w.from, w.to], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?.collect::<Result<_, _>>()?;
    let sum = |f: &dyn Fn(&str, &str) -> bool| -> (f64, i64) {
        rows.iter().filter(|(k, m, _, _)| f(k, m)).fold((0.0, 0), |(u, n), r| (u + r.2, n + r.3))
    };
    let work = |k: &str| k == "build" || k == "review";
    let (gather_top, gather_n) = sum(&|k, m| k == "gather" && top_tier(m));
    let (work_top, work_n) = sum(&|k, m| work(k) && top_tier(m));
    let (work_cheap, _) = sum(&|k, m| work(k) && !top_tier(m));
    let (unclear, _) = sum(&|k, _| k.is_empty());
    let saving: f64 = rows.iter().filter(|(k, m, _, _)| k == "gather" && top_tier(m)).map(|r| r.2 * ratio(cheap, &r.1)).sum();
    let env = ctx.env("CLAUDE_CODE_SUBAGENT_MODEL").and_then(|v| v.as_str().map(str::to_owned));
    let moved_down = env.as_deref().is_some_and(|m| !top_tier(m));
    let examples = |kind: &str| -> Vec<String> {
        conn.prepare(
            "SELECT a.description FROM agents a JOIN requests r ON a.session_id = r.session_id AND a.agent_id = r.agent_id
             WHERE a.task_kind = ?1 AND a.description IS NOT NULL AND r.ts >= ?2 AND r.ts < ?3
             GROUP BY a.session_id, a.agent_id ORDER BY SUM(r.cost) DESC LIMIT 3")
            .and_then(|mut q| q.query_map([kind, w.from, w.to], |r| r.get::<_, String>(0))?.collect())
            .unwrap_or_default()
    };
    let quote = |v: Vec<String>| v.into_iter().map(|d| format!("\"{d}\"")).collect::<Vec<_>>().join(", ");
    let mut ev = vec![
        format!("lookups and research: {gather_n} runs, ≈{}/week on your top model (for example {})", money(w.weekly(gather_top)), quote(examples("gather"))),
        format!("building, fixing and reviewing: {work_n} runs, ≈{}/week on your top model (for example {})", money(w.weekly(work_top)), quote(examples("review"))),
    ];
    if unclear > 0.0 {
        ev.push(format!("unclear tasks, left alone: ≈{}/week", money(w.weekly(unclear))));
    }
    ev.push("the kind comes from each task's description and the opening of its prompt; an edit asked for anywhere keeps a task off the cheaper model".into());
    let cmd = crate::taskmodel::command();
    let mut fix = format!(
        "Add a hook that picks each subagent's model from its task when Claude doesn't name one: lookups and research \
         on {cheap}, building, fixing and reviewing on your main model, anything unclear left alone. It never changes \
         forks, built-in agents or agents whose file sets a model, and says in one line when it changes one. A subagent \
         starts a fresh context, so the model costs no cache. `tokenhog config route.by_task dry-run` only records what \
         it would do.");
    let (title, saving_week, impact) = if moved_down {
        let m = env.clone().unwrap_or_default();
        let extra: f64 = rows.iter().filter(|(k, mm, _, _)| work(k) && top_tier(mm)).map(|r| r.2 * ratio(&m, &r.1)).sum();
        fix.push_str(&format!(
            " CLAUDE_CODE_SUBAGENT_MODEL={m} also moves building and reviewing to {m}; with the hook, that work stays \
             on your main model (≈{}/week more than {m} alone) while lookups keep the saving.",
            money(w.weekly(extra))));
        let name = m[..1].to_uppercase() + &m[1..];
        (format!("Subagents that build and review run on {name}: keep them on your main model"), None, w.weekly(work_top + work_cheap))
    } else {
        (format!("Subagent lookups and research run on your top model: ≈{}/week", money(w.weekly(gather_top))),
         Some(w.weekly(saving)), w.weekly(gather_top))
    };
    if impact < min || (!moved_down && w.weekly(saving) < min.min(3.0)) {
        return Ok(());
    }
    let changes = match cmd {
        Some(c) => vec![Change {
            target: Target::User,
            path: vec!["hooks".into(), "PreToolUse".into()],
            op: Op::Append(serde_json::json!({"matcher": "Agent|Task", "hooks": [{"type": "command", "command": c, "timeout": 5}]})),
        }],
        None => {
            fix.push_str(" Install the tokenhog command first.");
            vec![]
        }
    };
    out.push(Finding {
        id: "route:by-task".into(),
        tier: Tier::Review,
        title,
        evidence: ev,
        impact_usd_week: impact,
        saving_usd_week: saving_week,
        fix,
        changes,
        basis: Basis::Modelled,
        metric: Metric::TopTierShare { slice: "gather_subagents".into() },
    });
    Ok(())
}

fn researcher(conn: &Connection, w: &Window, cheap: &str, min: f64, out: &mut Vec<Finding>) -> anyhow::Result<()> {
    let file = crate::paths::claude_dir().join("agents").join("researcher.md");
    if file.exists() {
        return Ok(());
    }
    let runs = subagents::runs(conn, w.from, w.to)?;
    let ro: Vec<&subagents::Run> = runs
        .iter()
        .filter(|r| matches!(r.purpose, "research" | "exploring") && top_tier(&r.model) && r.agent_type != "fork")
        .collect();
    let usd: f64 = ro.iter().map(|r| r.usd).sum();
    if w.weekly(usd) < min {
        return Ok(());
    }
    // Claude decides per task which agent to use: assume it routes about half of it
    const ROUTED: f64 = 0.5;
    let saving: f64 = ro.iter().map(|r| r.usd * ratio(cheap, &r.model)).sum::<f64>() * ROUTED;
    let mut by: HashMap<&str, (usize, f64)> = HashMap::new();
    for r in &ro {
        let e = by.entry(r.agent_type.as_str()).or_default();
        e.0 += 1;
        e.1 += r.usd;
    }
    let mut v: Vec<_> = by.into_iter().collect();
    v.sort_by(|a, b| b.1.1.total_cmp(&a.1.1));
    let mut ev = vec![format!("{} subagent runs only read, searched or fetched, on your top model: ≈{}/week", ro.len(), money(w.weekly(usd)))];
    ev.extend(v.iter().take(4).map(|(t, (n, u))| format!("{t}: {n} runs, ≈{}", money(w.weekly(*u)))));
    let mut examples: Vec<&&subagents::Run> = ro.iter().filter(|r| r.description.is_some()).collect();
    examples.sort_by(|a, b| b.usd.total_cmp(&a.usd));
    let ex: Vec<String> = examples.iter().take(3).filter_map(|r| r.description.clone()).map(|d| format!("\"{d}\"")).collect();
    if !ex.is_empty() {
        ev.push(format!("for example {}", ex.join(", ")));
    }
    out.push(Finding {
        id: "route:researcher".into(),
        tier: Tier::Review,
        title: format!("Research and code reading run on your top model: ≈{}/week", money(w.weekly(usd))),
        evidence: ev,
        impact_usd_week: w.weekly(usd),
        saving_usd_week: Some(w.weekly(saving)),
        fix: format!(
            "Add a read-only `researcher` agent on {cheap} (~/.claude/agents/researcher.md). Claude picks it for \
             research and for finding things in code; building, debugging and review stay on your main model, unlike \
             moving every subagent. A subagent starts with a fresh context, so the cheaper model costs no cache. \
             The saving assumes Claude routes about half of that work to it; tracking shows how much it really does."),
        changes: vec![Change {
            target: Target::File(file.display().to_string()),
            path: vec![],
            op: Op::Write { content: researcher_md(cheap), expect: None },
        }],
        basis: Basis::Modelled,
        metric: Metric::TopTierShare { slice: "read_only_subagents".into() },
    });
    Ok(())
}

/// A skill name that is one plain folder under ~/.claude/skills: letters, digits, `.`, `_`, `-`,
/// not starting with a dot (so never `.` or `..`). A plugin's `plugin:skill` isn't.
pub fn valid_skill_name(s: &str) -> bool {
    (1..=128).contains(&s.len())
        && !s.starts_with('.')
        && !s.contains("..")
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

fn skills(conn: &Connection, w: &Window, cheap: &str, min: f64, need: f64, out: &mut Vec<Finding>) -> anyhow::Result<()> {
    let mut q = conn.prepare("SELECT skill, model, SUM(cost) FROM requests WHERE skill IS NOT NULL AND ts >= ?1 AND ts < ?2 GROUP BY 1, 2")?;
    let rows: Vec<(String, String, f64)> = q.query_map([w.from, w.to], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<Result<_, _>>()?;
    let mut per: HashMap<String, (f64, f64)> = HashMap::new(); // skill -> (top-tier $, saving $)
    for (skill, model, usd) in rows {
        if top_tier(&model) {
            let e = per.entry(skill).or_default();
            e.0 += usd;
            e.1 += usd * ratio(cheap, &model);
        }
    }
    for (skill, (usd, save)) in per {
        if w.weekly(usd) < min {
            continue;
        }
        let mut tq = conn.prepare_cached(
            "SELECT tool, target, COUNT(*) FROM tool_calls WHERE req_id IN (SELECT req_id FROM requests WHERE skill = ?1 AND ts >= ?2 AND ts < ?3) GROUP BY 1, 2")?;
        let calls: Vec<(String, Option<String>, i64)> =
            tq.query_map([&skill, w.from, w.to], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<Result<_, _>>()?;
        let share = read_share(&calls);
        if share < need {
            continue;
        }
        // where it runs: its own session (the model switch is free) or mid-conversation
        let own_session: f64 = conn.query_row(
            "SELECT COALESCE(SUM(CASE WHEN r.turn_id = f.turn_id THEN r.cost END), 0) / MAX(SUM(r.cost), 1e-9)
             FROM requests r JOIN (SELECT session_id, turn_id, MIN(ts) FROM requests WHERE sidechain = 0 GROUP BY session_id) f USING (session_id)
             WHERE r.skill = ?1 AND r.ts >= ?2 AND r.ts < ?3",
            [&skill, w.from, w.to], |r| r.get(0)).unwrap_or(0.0);
        let path = crate::paths::claude_dir().join("skills").join(&skill).join("SKILL.md");
        // the name comes from transcripts (maybe another machine's): only a plain folder name
        // may point at a file to edit
        let mine = valid_skill_name(&skill) && path.exists();
        let current = if mine { std::fs::read_to_string(&path).ok() } else { None };
        let edited = current.as_deref().and_then(|c| with_model(c, cheap));
        let ev = vec![
            format!("{skill} ran on your top model: ≈{}/week", money(w.weekly(usd))),
            format!("{:.0}% of its tool calls read, search or fetch", share * 100.0),
            format!("{:.0}% of its spend is in sessions it started", own_session * 100.0),
        ];
        let (tier, changes, fix) = match (&edited, own_session >= 0.6) {
            (Some(new), true) => (
                Tier::Review,
                vec![Change {
                    target: Target::File(path.display().to_string()),
                    path: vec![],
                    op: Op::Write { content: new.clone(), expect: current.clone() },
                }],
                format!("Add `model: {cheap}` to the skill's front matter. It mostly starts its own session, so the \
                         switch happens before anything is cached. Trade-off: {cheap} is less careful on judgement-heavy \
                         steps; its work here is mostly reading and searching."),
            ),
            _ => (
                Tier::Advice,
                vec![],
                format!("Its work is mostly reading and searching, which {cheap} does well. It runs inside other \
                         conversations, and switching the conversation's model rebuilds its cache, so give it \
                         `context: fork` and `model: {cheap}` in its front matter if it doesn't need the conversation \
                         (it then runs as a subagent and returns a summary){}.",
                        if mine { "" } else { "; it isn't one of your own skills, so ask its author or copy it" }),
            ),
        };
        out.push(Finding {
            id: format!("route:skill:{skill}"),
            tier,
            title: format!("{skill} runs on your top model, mostly reading: ≈{}/week", money(w.weekly(usd))),
            evidence: ev,
            impact_usd_week: w.weekly(usd),
            saving_usd_week: Some(w.weekly(save)),
            fix,
            changes,
            basis: Basis::Measured,
            metric: Metric::TopTierShare { slice: format!("skill:{skill}") },
        });
    }
    Ok(())
}

fn headless(conn: &Connection, w: &Window, cheap: &str, min: f64, need: f64, out: &mut Vec<Finding>) -> anyhow::Result<()> {
    let usd = top_tier_usd(conn, "headless", w.from, w.to)?;
    if w.weekly(usd) < min {
        return Ok(());
    }
    let mut q = conn.prepare(
        "SELECT tool, target, COUNT(*) FROM tool_calls WHERE session_id IN
            (SELECT DISTINCT session_id FROM requests WHERE (entrypoint LIKE 'sdk%' OR turn_origin = 'scheduled') AND ts >= ?1 AND ts < ?2)
         GROUP BY 1, 2")?;
    let calls: Vec<(String, Option<String>, i64)> = q.query_map([w.from, w.to], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<Result<_, _>>()?;
    let share = read_share(&calls);
    let mut tq = conn.prepare(
        "SELECT COALESCE(t.scheduled_task, CASE WHEN r.entrypoint LIKE 'sdk%' THEN 'claude -p' ELSE 'scheduled' END), SUM(r.cost), COUNT(DISTINCT r.session_id)
         FROM requests r LEFT JOIN turns t ON t.session_id = r.session_id AND t.scheduled_task IS NOT NULL
         WHERE (r.entrypoint LIKE 'sdk%' OR r.turn_origin = 'scheduled') AND r.ts >= ?1 AND r.ts < ?2
         GROUP BY 1 ORDER BY 2 DESC LIMIT 4")?;
    let jobs: Vec<(String, f64, i64)> = tq.query_map([w.from, w.to], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<Result<_, _>>()?;
    let mut ev = vec![format!("headless and scheduled runs on your top model: ≈{}/week; {:.0}% of their tool calls read, search or fetch",
                              money(w.weekly(usd)), share * 100.0)];
    ev.extend(jobs.iter().map(|(j, u, n)| format!("{}: {n} sessions, ≈{}", j.chars().take(60).collect::<String>(), money(w.weekly(*u)))));
    let saving = if share >= need { Some(w.weekly(usd) * ratio(cheap, "claude-opus-5-5")) } else { None };
    out.push(Finding {
        id: "route:headless".into(),
        tier: Tier::Advice,
        title: format!("Scheduled and headless runs use your top model: ≈{}/week", money(w.weekly(usd))),
        evidence: ev,
        impact_usd_week: w.weekly(usd),
        saving_usd_week: saving,
        fix: format!(
            "Jobs nobody watches rarely need the top model. Pass `--model {cheap}` to `claude -p`, set the model in \
             the scheduled task, or put `model: {cheap}` in the skill the job runs. Each run starts a fresh session, \
             so there is no cache to lose."),
        changes: vec![],
        basis: Basis::Modelled,
        metric: Metric::TopTierShare { slice: "headless".into() },
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_goes_into_the_front_matter_once() {
        let md = "---\nname: s\ndescription: d\n---\n\n# S\n";
        let new = with_model(md, "sonnet").unwrap();
        assert_eq!(new, "---\nname: s\ndescription: d\nmodel: sonnet\n---\n\n# S\n");
        assert!(with_model(&new, "sonnet").is_none());
        assert!(with_model("# no front matter", "sonnet").is_none());
        assert!(researcher_md("sonnet").contains("\nmodel: sonnet\n"));
    }

    #[test]
    fn shell_reads_count_as_reads() {
        let c = vec![("Bash".to_owned(), Some("rg foo".to_owned()), 3), ("Edit".to_owned(), None, 1)];
        assert!((read_share(&c) - 0.75).abs() < 1e-9);
    }

    #[test]
    fn skill_names_are_plain_folder_names() {
        for ok in ["deep-research", "my_skill.v2", "a"] {
            assert!(valid_skill_name(ok), "{ok}");
        }
        for bad in ["", "..", "../x", "a/b", ".hidden", "plugin:skill", "a..b", "a b", "a\\b"] {
            assert!(!valid_skill_name(bad), "{bad}");
        }
    }
}
