//! Tips about one session, right now: shown under the meter in its status line and
//! in the app. Cheap enough to run on every status-line refresh (a few indexed
//! queries on one session), and ranked by the dollars at stake.

use rusqlite::Connection;
use serde::Serialize;
use serde_json::Value;

use crate::calib::iso;
use crate::{actions, advise::Finding, paths, pricing};

#[derive(Serialize, Debug, Clone, PartialEq)]
pub struct Tip {
    pub id: &'static str,
    /// list-price $ this is about (for ranking)
    pub usd: f64,
    pub text: String,
    /// what to do: a slash command or a quotavore command
    pub action: Option<String>,
}

/// What we know about the session's live state (the status line JSON has it; the app
/// derives it from the last request).
#[derive(Debug, Clone, Default)]
pub struct Live {
    pub session_id: String,
    pub model: Option<String>,
    pub ctx_tokens: Option<u64>,
    pub cache_warm: Option<bool>,
    /// 1h cache (writes cost 2× input) or 5m (1.25×)
    pub cache_1h: bool,
    /// Claude Code's own count of what a cold cache would re-send (status line
    /// `prompt_cache.recache_tokens_if_cold`): more exact than the context size
    pub recache_tokens: Option<u64>,
    /// when the warm cache expires (`prompt_cache.expires_at`, epoch seconds)
    pub cache_expires_at: Option<i64>,
}

impl Live {
    pub fn from_statusline(v: &Value) -> Self {
        let g = |p: &[&str]| p.iter().try_fold(v, |acc, k| acc.get(k));
        let size = g(&["context_window", "context_window_size"]).and_then(Value::as_f64);
        let pct = g(&["context_window", "used_percentage"]).and_then(Value::as_f64);
        let usage = g(&["context_window", "current_usage"]);
        let from_usage = usage.map(|u| {
            ["input_tokens", "cache_read_input_tokens", "cache_creation_input_tokens"]
                .iter()
                .filter_map(|k| u.get(k).and_then(Value::as_u64))
                .sum::<u64>()
        });
        let ctx = from_usage.filter(|t| *t > 0).or_else(|| Some((size? * pct? / 100.0) as u64));
        let ttl = g(&["prompt_cache", "ttl"]).map(|t| t.to_string()).unwrap_or_default();
        Live {
            session_id: v.get("session_id").and_then(Value::as_str).unwrap_or_default().to_owned(),
            model: g(&["model", "id"]).and_then(Value::as_str).map(str::to_owned),
            ctx_tokens: ctx,
            cache_warm: g(&["prompt_cache", "warm"]).and_then(Value::as_bool),
            cache_1h: !ttl.contains("5m") && !ttl.contains("300"),
            recache_tokens: g(&["prompt_cache", "recache_tokens_if_cold"]).and_then(Value::as_u64),
            cache_expires_at: g(&["prompt_cache", "expires_at"]).and_then(Value::as_i64),
        }
    }

    /// From the database: context = the last main-thread request's prompt; the cache
    /// is cold once its TTL has passed since that request.
    pub fn from_db(conn: &Connection, sid: &str, now: i64) -> Self {
        let row = conn.query_row(
            "SELECT model, input + cache_read + cw5m + cw1h, cw1h > 0, ts FROM requests
             WHERE session_id = ?1 AND sidechain = 0 ORDER BY ts DESC LIMIT 1",
            [sid],
            |r| Ok((r.get::<_, Option<String>>(0)?, r.get::<_, Option<i64>>(1)?, r.get::<_, Option<bool>>(2)?, r.get::<_, String>(3)?)),
        );
        let Ok((model, ctx, one_h, ts)) = row else { return Live { session_id: sid.to_owned(), ..Default::default() } };
        let age = chrono::DateTime::parse_from_rfc3339(&ts).map(|t| now - t.timestamp()).unwrap_or(i64::MAX);
        // Claude Code refreshes a 1h cache on use; a 5m one if no 1h writes were seen
        let ttl = if one_h.unwrap_or(false) { 3600 } else { 300 };
        Live {
            session_id: sid.to_owned(),
            model,
            ctx_tokens: ctx.map(|c| c.max(0) as u64),
            cache_warm: Some(age < ttl),
            cache_1h: one_h.unwrap_or(true),
            ..Default::default()
        }
    }
}

/// Claude Code compacts this conversation by itself when its 1h cache runs out (idle
/// compaction, on by default from v2.1.290 above `CLAUDE_CODE_IDLE_COMPACT_MIN_TOKENS`,
/// 200k unless set), so a countdown would only be noise. Reads the user's settings file
/// and the environment Claude Code passes to the status line.
fn idle_compaction_covers(live: &Live, ctx: f64) -> bool {
    if !live.cache_1h {
        return false;
    }
    let env = |k: &str| std::env::var(k).ok();
    if env("DISABLE_AUTO_COMPACT").is_some() || env("DISABLE_COMPACT").is_some() {
        return false;
    }
    let settings: Value = std::fs::read(paths::claude_settings()).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or(Value::Null);
    let off = |k: &str| settings.get(k).and_then(Value::as_bool) == Some(false);
    if off("idleCompaction") || off("autoCompactEnabled") {
        return false;
    }
    let threshold = env("CLAUDE_CODE_IDLE_COMPACT_MIN_TOKENS").and_then(|v| v.parse::<f64>().ok())
        .or_else(|| settings.pointer("/env/CLAUDE_CODE_IDLE_COMPACT_MIN_TOKENS").and_then(|v| v.as_str().and_then(|s| s.parse().ok()).or(v.as_f64())))
        .unwrap_or(200_000.0);
    ctx >= threshold
}

fn k(tokens: u64) -> String {
    if tokens >= 1_000_000 { format!("{:.1}M", tokens as f64 / 1e6) } else { format!("{}k", tokens / 1000) }
}

fn money(x: f64) -> String {
    if x < 10.0 { format!("${x:.2}") } else { format!("${x:.0}") }
}

/// Recommendations the user hasn't applied, by id (from the last `advise` run).
pub(crate) fn open_findings() -> Vec<Finding> {
    let list: Vec<Finding> = std::fs::read(paths::quotavore_home().join("advice.json"))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    let journal = actions::load_journal();
    list.into_iter().filter(|f| !actions::is_active(&journal, &f.id)).collect()
}

fn sum(conn: &Connection, sql: &str, sid: &str, since: i64) -> (f64, i64) {
    conn.query_row(sql, rusqlite::params![sid, iso(since)], |r| Ok((r.get::<_, Option<f64>>(0)?.unwrap_or(0.0), r.get::<_, i64>(1)?)))
        .unwrap_or((0.0, 0))
}

/// Ranked, best first. `conn` None: only what the live state says.
pub fn for_session(conn: Option<&Connection>, live: &Live, now: i64) -> Vec<Tip> {
    let prefs = crate::prefs::Prefs::load();
    let mut out = if prefs.bool("tips.enabled") { tips(conn, live, now, &prefs) } else { Vec::new() };
    // a limit about to run out matters more than any saving
    if let Some(a) = crate::guard::current(now) {
        out.insert(0, Tip {
            id: "limit",
            usd: f64::MAX,
            text: a.title.clone(),
            action: a.fix.map(|f| format!("quotavore apply {f}")),
        });
    }
    out
}

fn tips(conn: Option<&Connection>, live: &Live, now: i64, prefs: &crate::prefs::Prefs) -> Vec<Tip> {
    let mut out = Vec::new();
    let warn_secs = prefs.num("tips.cache_expiring_secs") as i64;
    let model = live.model.as_deref().unwrap_or("claude-opus-5-5");
    let price = pricing::price_for(model);

    // in plan terms too, from the price the agent last learned (no queries on this path)
    let plan = |usd: f64| crate::guard::point_price().map(|p| format!(", {:.1}% of your 5h limit", usd / p)).unwrap_or_default();
    let ctx_now = live.recache_tokens.filter(|t| *t > 0).or(live.ctx_tokens);
    // what's stale in the context, where it sits and how long the session will likely go on
    let trimplan = conn
        .filter(|_| ctx_now.is_some_and(|c| c >= 80_000))
        .and_then(|conn| crate::trim::plan(conn, &live.session_id, live.cache_warm != Some(false), now, prefs));
    let more = trimplan.as_ref().and_then(|p| p.forecast.more_requests).map(|m| m.min(prefs.num("coldtrim.horizon_requests")));
    if let Some(ctx) = ctx_now {
        let c = ctx as f64;
        let rebuy = c * price.input * if live.cache_1h { 2.0 } else { 1.25 } / 1e6;
        // /compact reads the whole conversation and writes a summary: from the cache while it's
        // warm, as uncached input once it has expired (Claude Code's prompt-caching docs)
        let summary = prefs.num("coldtrim.summary_tokens");
        let compact_warm = c * price.cache_read / 1e6 + summary * price.output / 1e6;
        let compact_cold = c * price.input / 1e6 + summary * price.output / 1e6;
        let worth_compacting = c >= (summary * 3.0).max(80_000.0)
            && more.is_none_or(|m| crate::trim::cold_compact_pays(c, model, live.cache_1h, m, prefs));
        let left = live.cache_expires_at.map(|t| t - now);
        if live.cache_warm == Some(false) && ctx >= 80_000 {
            out.push(Tip {
                id: "cold-cache",
                usd: rebuy * 3.0,
                text: format!("cache expired: sending re-caches {} (≈{}{})", k(ctx), money(rebuy), plan(rebuy)),
                action: Some(if worth_compacting {
                    match trimplan.as_ref().and_then(|p| p.hint_short.as_deref()) {
                        Some(h) => format!("/compact {h} ≈{}", money(compact_cold)),
                        None => format!("/compact ≈{} · new topic? /clear (free)", money(compact_cold)),
                    }
                } else {
                    "new topic? /clear (free)".into()
                }),
            });
        } else if live.cache_warm == Some(true) && ctx >= 80_000 && left.is_some_and(|l| (0..=warn_secs).contains(&l))
            && !idle_compaction_covers(live, c)
        {
            let l = left.unwrap_or(0);
            let when = if l >= 60 { format!("{}m", l / 60) } else { format!("{l}s") };
            // from your own breaks at this hour: back in time (or not at all) means no tip
            let ttl = if live.cache_1h { 3600 } else { 300 };
            let back = conn.and_then(|conn| crate::trim::comeback(conn, (ttl - l).max(0), l, now));
            let compact = match trimplan.as_ref() {
                Some(p) if p.hint_short.is_some() => p.compact_cmd(true),
                _ => "/compact".into(),
            };
            let text = match back {
                Some((late, _)) if worth_compacting && crate::trim::compact_before_expiry(c, model, late, prefs) => Some(format!(
                    "cache expires in {when}; at this hour you're usually back later ({:.0}%): {compact} now ≈{} (≈{} after)",
                    late * 100.0, money(compact_warm), money(compact_cold))),
                Some(_) => None,
                None if worth_compacting => Some(format!("cache expires in {when}: away longer? {compact} now ≈{} (≈{} after)", money(compact_warm), money(compact_cold))),
                None => Some(format!("cache expires in {when}: after that the next message re-sends {} (≈{})", k(ctx), money(rebuy))),
            };
            if let Some(text) = text {
                out.push(Tip { id: "cache-expiring", usd: rebuy * 3.0, text, action: None });
            }
        } else if let Some(t) = trimplan.as_ref().and_then(|p| p.tail.as_ref()).filter(|_| live.cache_warm == Some(true)) {
            // a stale stretch at the end: summarizing it keeps the start cached
            let msgs = if t.back == 1 { "your last message".to_owned() } else { format!("your last {} messages", t.back) };
            let pick = if t.back == 1 { "your last message".to_owned() } else { format!("{} messages back", t.back) };
            out.push(Tip {
                id: "trim-tail",
                usd: t.saving_usd,
                text: format!("{msgs} added {}, {:.0}% stale: summarizing ≈{} saves ≈{} over ~{:.0} requests",
                              k(t.tokens as u64), t.stale / t.tokens * 100.0, money(t.cost_usd), money(t.saving_usd), more.unwrap_or(0.0)),
                action: Some(format!("/rewind › {pick} › Summarize from here")),
            });
        } else if ctx >= 200_000 {
            let per_msg = c * price.cache_read / 1e6;
            let stale = trimplan.as_ref().map(|p| p.stale).filter(|s| *s >= 0.1 * c)
                .map(|s| format!(", {} of it stale", k(s as u64))).unwrap_or_default();
            out.push(Tip {
                id: "big-context",
                usd: per_msg * 20.0,
                text: format!("context {}{stale}: each message re-reads it (≈{})", k(ctx), money(per_msg)),
                action: Some(if stale.is_empty() { "/compact at a checkpoint".into() } else { "trim it when the cache goes cold".into() }),
            });
        }
    }

    let Some(conn) = conn else {
        out.sort_by(|a, b| b.usd.total_cmp(&a.usd));
        return out;
    };
    let sid = live.session_id.as_str();
    let day = now - 86400;
    let findings = open_findings();
    let fix = |id: &str| findings.iter().find(|f| f.id == id).filter(|f| !f.changes.is_empty()).map(|f| format!("quotavore apply {}", f.id));

    // the prompt that is running now (or just finished)
    let turn: Option<(String, String)> = conn
        .query_row(
            "SELECT turn_id, ts FROM requests WHERE session_id = ?1 AND sidechain = 0 AND turn_id IS NOT NULL ORDER BY ts DESC LIMIT 1",
            [sid],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .ok();
    if let Some((tid, _)) = turn.as_ref().filter(|_| prefs.bool("tips.dead_end")) {
        // the last turn mostly failed: rewinding past it is cheaper than carrying it
        let (n, errors, bytes): (i64, i64, i64) = conn
            .query_row(
                "SELECT COUNT(*), COALESCE(SUM(o.is_error), 0), COALESCE(SUM(o.bytes), 0) FROM tool_calls c JOIN tool_outputs o USING (tool_use_id)
                 WHERE c.session_id = ?1 AND c.turn_id = ?2 AND c.agent_id IS NULL",
                [sid, tid.as_str()],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap_or((0, 0, 0));
        let tokens = bytes as f64 / crate::advise::BYTES_PER_TOKEN;
        if errors >= 3 && errors * 2 >= n && tokens >= prefs.num("tips.dead_end_min_tokens") {
            let per_msg = tokens * price.cache_read / 1e6;
            out.push(Tip {
                id: "dead-end",
                usd: per_msg * 20.0,
                text: format!("{errors} of {n} tool calls failed in the last turn ({} kept, ≈{} per later message)", k(tokens as u64), money(per_msg)),
                action: Some("went nowhere? /rewind past it".into()),
            });
        }
    }
    if let Some((tid, ts)) = turn {
        let fresh = chrono::DateTime::parse_from_rfc3339(&ts).is_ok_and(|t| now - t.timestamp() < 600);
        if fresh {
            let (usd, n): (f64, i64) = conn
                .query_row("SELECT SUM(cost), COUNT(*) FROM requests WHERE session_id = ?1 AND turn_id = ?2", [sid, &tid], |r| {
                    Ok((r.get::<_, Option<f64>>(0)?.unwrap_or(0.0), r.get(1)?))
                })
                .unwrap_or((0.0, 0));
            if usd >= 5.0 {
                out.push(Tip {
                    id: "big-turn",
                    usd,
                    text: format!("this prompt has run {n} requests, {} so far", money(usd)),
                    action: Some("split big asks into checkpoints".into()),
                });
            }
        }
    }

    let (usd, n) = sum(conn, "SELECT SUM(cost), COUNT(DISTINCT agent_id) FROM requests WHERE session_id = ?1 AND sidechain = 1
                               AND model LIKE '%opus%' AND ts >= ?2", sid, day);
    if usd >= 3.0 {
        if let Some(a) = fix("subagent-model") {
            out.push(Tip {
                id: "subagent-model",
                usd: usd / 2.0,
                text: format!("{n} subagents ran on Opus: {} today (Sonnet: up to ½ the cost, less depth)", money(usd)),
                action: Some(a),
            });
        }
    }

    let (usd, n) = sum(conn, "SELECT SUM(cost), COUNT(DISTINCT turn_id) FROM requests WHERE session_id = ?1
                               AND turn_origin IN ('peer','task_notification') AND ts >= ?2", sid, day);
    if usd >= 3.0 {
        out.push(Tip {
            id: "unprompted",
            usd: usd / 2.0,
            text: format!("{n} turns you didn't type: {} today (other sessions/tasks waking it)", money(usd)),
            action: Some("ask for one final report".into()),
        });
    }

    let mcp: Option<(String, f64, String)> = conn
        .query_row(
            "SELECT mcp_server, SUM(cost), MIN(project) FROM requests WHERE session_id = ?1 AND mcp_server IS NOT NULL AND ts >= ?2
             GROUP BY mcp_server ORDER BY 2 DESC LIMIT 1",
            rusqlite::params![sid, iso(day)],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .ok();
    if let Some((server, usd, project)) = mcp {
        if usd >= 3.0 {
            let id = format!("mcp:{server}@{project}");
            out.push(Tip {
                id: "mcp",
                usd: usd / 2.0,
                text: format!("{server} results: {} here today", money(usd)),
                action: fix(&id).or_else(|| Some(format!("not needed here? deny {server}"))),
            });
        }
    }

    out.sort_by(|a, b| b.usd.total_cmp(&a.usd));
    out
}

/// One status-line row: `▸ text · action`, fitted to `width` columns.
pub fn render(t: &Tip, width: usize, color: bool) -> String {
    let (dim, cyan, off) = if color { ("\x1b[2m", "\x1b[36m", "\x1b[0m") } else { ("", "", "") };
    // tips quote file names, commands and server names from transcripts: no control characters
    // (an escape sequence would rewrite the terminal), and one line
    let line = crate::transcript::printable_line;
    let mut plain = format!("▸ {}", line(&t.text));
    let mut act = t.action.as_deref().map(line).unwrap_or_default();
    let room = width.saturating_sub(4);
    if !act.is_empty() && plain.chars().count() + 3 + act.chars().count() > room {
        act.clear(); // the command doesn't fit: keep the finding, the app has the rest
    }
    if plain.chars().count() > room {
        plain = plain.chars().take(room.saturating_sub(1)).collect::<String>() + "…";
    }
    if act.is_empty() { format!("{dim}{plain}{off}") } else { format!("{dim}{plain} · {off}{cyan}{act}{off}") }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn live_state_from_the_status_line() {
        let v = json!({"session_id":"s","model":{"id":"claude-opus-5-5"},
            "context_window":{"context_window_size":1000000,"used_percentage":42.0},
            "prompt_cache":{"warm":false,"ttl":"1h"}});
        let l = Live::from_statusline(&v);
        assert_eq!((l.ctx_tokens, l.cache_warm, l.cache_1h), (Some(420_000), Some(false), true));
        let t = for_session(None, &l, 0);
        assert_eq!(t[0].id, "cold-cache");
        assert!(t[0].text.contains("420k"), "{}", t[0].text);
        // warm and big: the per-message cost instead
        let t = for_session(None, &Live { cache_warm: Some(true), ..l.clone() }, 0);
        assert_eq!(t[0].id, "big-context");
        // small and warm: nothing to say
        assert!(for_session(None, &Live { ctx_tokens: Some(50_000), cache_warm: Some(true), ..l }, 0).is_empty());
    }

    #[test]
    fn rendering_fits_the_terminal() {
        let t = Tip { id: "x", usd: 1.0, text: "a".repeat(30), action: Some("quotavore apply x".into()) };
        assert!(render(&t, 80, false).ends_with("quotavore apply x"));
        let narrow = render(&t, 40, false);
        assert!(!narrow.contains("apply") && narrow.chars().count() <= 36, "{narrow}");
        assert!(render(&t, 20, false).ends_with('…'));
        // a file name or command from a transcript can't move the cursor or set the title
        let t = Tip { id: "x", usd: 1.0, text: "drop app\u{1b}[2J.rs\nnext".into(), action: Some("/compact drop \u{1b}]0;hi\u{7}x".into()) };
        let r = render(&t, 200, true);
        assert_eq!(r.matches('\u{1b}').count(), 4, "only our own colours: {r:?}");
        assert!(!r.contains('\n') && !r.contains('\u{7}') && r.contains("app[2J.rs next"), "{r:?}");
    }

    #[test]
    fn the_cache_tips_use_claude_codes_own_counts() {
        let v = json!({"session_id":"s","model":{"id":"claude-opus-5-5"},
            "context_window":{"context_window_size":1000000,"used_percentage":42.0},
            "prompt_cache":{"warm":true,"ttl":"5m","expires_at":1090,"recache_tokens_if_cold":350000}});
        let l = Live::from_statusline(&v);
        assert_eq!((l.recache_tokens, l.cache_expires_at), (Some(350_000), Some(1090)));
        let t = for_session(None, &l, 1000);
        assert_eq!(t[0].id, "cache-expiring");
        // 5m cache, 350k: compacting now reads it from the cache (+ a 20k summary); after, uncached
        assert!(t[0].text.starts_with("cache expires in 1m: away longer? /compact now ≈$0.47 (≈$1.80 after)"), "{}", t[0].text);
        // long before expiry: no countdown
        assert!(for_session(None, &l, 0).iter().all(|t| t.id != "cache-expiring"));
        let cold = for_session(None, &Live { cache_warm: Some(false), ..l }, 2000);
        assert!(cold[0].text.contains("re-caches 350k (≈$1.75"), "{}", cold[0].text);
        assert_eq!(cold[0].action.as_deref(), Some("/compact ≈$1.80 · new topic? /clear (free)"));
    }
}
