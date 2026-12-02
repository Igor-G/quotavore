//! What subagents do and what they cost: each run (one agent id in a session) with its
//! type, purpose (from the tools it used), model, cost, size and nesting.
//!
//! Purpose comes from the tool mix: research (web search and fetch are 40%+ of its calls),
//! coding (edits and writes 15%+), exploring (reads, greps and globs 50%+), else shell.
//! That says, for instance, that most of a "general-purpose" agent's spend is research a
//! cheaper model does well.

use std::collections::HashMap;

use rusqlite::Connection;
use serde::Serialize;

#[derive(Serialize, Debug, Clone)]
pub struct Run {
    pub session_id: String,
    pub agent_id: String,
    pub agent_type: String,
    pub description: Option<String>,
    pub purpose: &'static str,
    pub model: String,
    /// 1 = started by the main conversation, 2+ = by another subagent
    pub depth: i64,
    pub usd: f64,
    pub requests: i64,
    /// the largest prompt it sent (its context at its biggest)
    pub peak_ctx: i64,
    /// what re-reading the part of each prompt above 100k tokens cost
    pub over_100k_usd: f64,
    /// what its first request cost: the system prompt, tools and task, written to a cold cache
    pub spawn_usd: f64,
}

#[derive(Serialize, Debug, Clone, Default)]
pub struct Group {
    pub name: String,
    pub runs: usize,
    pub usd: f64,
    pub median_usd: f64,
    pub p90_usd: f64,
    /// share of the group's spend on a top-tier model (Opus, Fable)
    pub top_tier_share: f64,
}

#[derive(Serialize, Debug, Clone, Default)]
pub struct Profile {
    pub runs: usize,
    pub usd: f64,
    pub median_usd: f64,
    pub by_type: Vec<Group>,
    pub by_purpose: Vec<Group>,
    pub peak_ctx_median: i64,
    pub peak_ctx_p90: i64,
    pub nested_runs: usize,
    pub nested_usd: f64,
    pub over_100k_usd: f64,
    pub spawn_usd: f64,
    /// the costliest runs, biggest first
    pub top: Vec<Run>,
}

/// A shell command counted as the tool it stands in for: reading files (grep, cat, sed…)
/// as Read, fetching the web (curl, wget) as WebFetch, the rest as Bash.
pub(crate) fn as_tool(tool: &str, target: Option<&str>) -> String {
    if tool != "Bash" {
        return tool.to_owned();
    }
    let first = target.unwrap_or("").split_whitespace().next().unwrap_or("");
    match first {
        "grep" | "rg" | "cat" | "sed" | "head" | "tail" | "ls" | "find" | "wc" | "awk" | "less" | "tree" | "jq" => "Read".into(),
        "git" if target.is_some_and(|t| t.starts_with("git show") || t.starts_with("git diff") || t.starts_with("git log")) => "Read".into(),
        "curl" | "wget" | "http" | "xh" => "WebFetch".into(),
        _ => "Bash".into(),
    }
}

fn purpose(tools: &HashMap<String, i64>) -> &'static str {
    let n: i64 = tools.values().sum();
    if n == 0 {
        return "other";
    }
    let share = |names: &[&str]| names.iter().map(|t| tools.get(*t).copied().unwrap_or(0)).sum::<i64>() as f64 / n as f64;
    if share(&["WebSearch", "WebFetch"]) >= 0.4 {
        "research"
    } else if share(&["Edit", "Write", "NotebookEdit", "MultiEdit"]) >= 0.15 {
        "coding"
    } else if share(&["Read", "Grep", "Glob", "LS"]) >= 0.5 {
        "exploring"
    } else {
        "shell and other"
    }
}

fn pct(sorted: &[f64], q: f64) -> f64 {
    if sorted.is_empty() { 0.0 } else { sorted[((sorted.len() - 1) as f64 * q).round() as usize] }
}

fn group(name: &str, runs: &[&Run]) -> Group {
    let mut c: Vec<f64> = runs.iter().map(|r| r.usd).collect();
    c.sort_by(f64::total_cmp);
    let usd: f64 = c.iter().sum();
    let top: f64 = runs.iter().filter(|r| matches!(crate::pricing::family(&r.model), "opus" | "fable" | "mythos")).map(|r| r.usd).sum();
    Group { name: name.to_owned(), runs: runs.len(), usd, median_usd: pct(&c, 0.5), p90_usd: pct(&c, 0.9), top_tier_share: if usd > 0.0 { top / usd } else { 0.0 } }
}

pub fn runs(conn: &Connection, from: &str, to: &str) -> anyhow::Result<Vec<Run>> {
    let mut q = conn.prepare(
        "SELECT r.session_id, r.agent_id, COALESCE(a.agent_type, 'general-purpose'), a.description, COALESCE(a.spawn_depth, 1),
                MAX(r.model), SUM(r.cost), COUNT(*), MAX(r.input + r.cache_read + r.cw5m + r.cw1h),
                SUM(MAX(r.input + r.cache_read + r.cw5m + r.cw1h - 100000, 0))
         FROM requests r LEFT JOIN agents a ON a.session_id = r.session_id AND a.agent_id = r.agent_id
         WHERE r.sidechain = 1 AND r.agent_id IS NOT NULL AND r.ts >= ?1 AND r.ts < ?2
         GROUP BY r.session_id, r.agent_id")?;
    let rows: Vec<(String, String, String, Option<String>, i64, Option<String>, f64, i64, i64, i64)> = q
        .query_map([from, to], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?, r.get(9)?)))?
        .collect::<Result<_, _>>()?;
    let mut tq = conn.prepare_cached("SELECT tool, target, COUNT(*) FROM tool_calls WHERE session_id = ?1 AND agent_id = ?2 GROUP BY tool, target")?;
    let mut fq = conn.prepare_cached("SELECT cost FROM requests WHERE session_id = ?1 AND agent_id = ?2 ORDER BY ts LIMIT 1")?;
    let mut out = Vec::new();
    for (sid, aid, ty, desc, depth, model, usd, n, peak, over) in rows {
        let mut tools: HashMap<String, i64> = HashMap::new();
        for (tool, target, n) in tq.query_map([&sid, &aid], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?, r.get::<_, i64>(2)?)))?.flatten() {
            *tools.entry(as_tool(&tool, target.as_deref())).or_default() += n;
        }
        let model = model.unwrap_or_default();
        let spawn_usd = fq.query_row([&sid, &aid], |r| r.get::<_, f64>(0)).unwrap_or(0.0);
        out.push(Run {
            purpose: if ty == "fork" { "fork" } else { purpose(&tools) },
            over_100k_usd: over as f64 * crate::pricing::price_for(&model).cache_read / 1e6,
            session_id: sid, agent_id: aid, agent_type: ty, description: desc, model, depth: depth.max(1), usd, requests: n,
            peak_ctx: peak, spawn_usd,
        });
    }
    Ok(out)
}

pub fn profile(conn: &Connection, from: &str, to: &str) -> anyhow::Result<Profile> {
    let runs = runs(conn, from, to)?;
    let mut p = Profile { runs: runs.len(), usd: runs.iter().map(|r| r.usd).sum(), ..Default::default() };
    let mut by: HashMap<&str, Vec<&Run>> = HashMap::new();
    let mut purposes: HashMap<&str, Vec<&Run>> = HashMap::new();
    for r in &runs {
        by.entry(r.agent_type.as_str()).or_default().push(r);
        purposes.entry(r.purpose).or_default().push(r);
    }
    p.by_type = by.iter().map(|(k, v)| group(k, v)).collect();
    p.by_type.sort_by(|a, b| b.usd.total_cmp(&a.usd));
    p.by_purpose = purposes.iter().map(|(k, v)| group(k, v)).collect();
    p.by_purpose.sort_by(|a, b| b.usd.total_cmp(&a.usd));
    let mut costs: Vec<f64> = runs.iter().map(|r| r.usd).collect();
    costs.sort_by(f64::total_cmp);
    p.median_usd = pct(&costs, 0.5);
    let mut peaks: Vec<f64> = runs.iter().map(|r| r.peak_ctx as f64).collect();
    peaks.sort_by(f64::total_cmp);
    p.peak_ctx_median = pct(&peaks, 0.5) as i64;
    p.peak_ctx_p90 = pct(&peaks, 0.9) as i64;
    p.nested_runs = runs.iter().filter(|r| r.depth > 1).count();
    p.nested_usd = runs.iter().filter(|r| r.depth > 1).map(|r| r.usd).sum();
    p.over_100k_usd = runs.iter().map(|r| r.over_100k_usd).sum();
    p.spawn_usd = runs.iter().map(|r| r.spawn_usd).sum();
    let mut top = runs.clone();
    top.sort_by(|a, b| b.usd.total_cmp(&a.usd));
    top.truncate(5);
    p.top = top;
    Ok(p)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn purpose_follows_the_tool_mix() {
        let m = |v: &[(&str, i64)]| v.iter().map(|(k, n)| ((*k).to_owned(), *n)).collect::<HashMap<_, _>>();
        assert_eq!(purpose(&m(&[("WebSearch", 5), ("WebFetch", 4), ("Bash", 10)])), "research");
        assert_eq!(purpose(&m(&[("Edit", 3), ("Bash", 10), ("Read", 4)])), "coding");
        assert_eq!(purpose(&m(&[("Read", 6), ("Grep", 3), ("Bash", 4)])), "exploring");
        assert_eq!(purpose(&m(&[("Bash", 9), ("Read", 1)])), "shell and other");
        assert_eq!(purpose(&m(&[])), "other");
        assert_eq!(as_tool("Bash", Some("grep -rn foo")), "Read");
        assert_eq!(as_tool("Bash", Some("curl -s https://x")), "WebFetch");
        assert_eq!(as_tool("Bash", Some("git diff HEAD")), "Read");
        assert_eq!(as_tool("Bash", Some("python3 run.py")), "Bash");
    }
}
