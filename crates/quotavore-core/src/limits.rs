//! The plan's limits changing inside a window (an upgrade from Max to Ultra, a reset by
//! Anthropic), as the database saw it.
//!
//! Inside a window the meter only climbs, so readers take the highest reading for each reset
//! time. When the limits change, the meter starts again from wherever the new limits put it,
//! under the same reset time, and the 5-hour window can go away. `refresh` runs the stored
//! readings through the status line's own rules (`meter::Current`), in the order they arrived,
//! and keeps each change it finds in `limit_changes`, with what the window has read since.
//! Readers (`calib`) count a window from its latest change.

use anyhow::Result;
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};

use crate::meter::{Current, MeterSample};

/// One change inside a window.
#[derive(Debug, Clone, PartialEq)]
pub struct Epoch {
    pub at_ms: i64,
    /// what the window read just before
    pub before: f64,
    /// what it has read since; None: it went away (no 5-hour limit on the new plan)
    pub pct: Option<f64>,
}

impl Epoch {
    /// When it happened (epoch seconds).
    pub fn at(&self) -> i64 {
        self.at_ms.div_euclid(1000)
    }
}

/// Readings looked at per transaction, so the first run on a big database doesn't hold the
/// write lock for long.
const CHUNK: i64 = 20_000;

/// Run the readings stored since the last call through the rules. Cheap when nothing is new;
/// the first run goes through every reading kept (which finds changes from before this
/// version). Returns how many readings it looked at.
pub fn refresh(conn: &Connection) -> Result<usize> {
    let local = crate::config::machine_name();
    let now_ms = chrono::Utc::now().timestamp_millis();
    let mut n = 0;
    loop {
        let k = refresh_some(conn, &local, now_ms)?;
        n += k;
        if k < CHUNK as usize {
            return Ok(n);
        }
    }
}

fn refresh_some(conn: &Connection, local: &str, now_ms: i64) -> Result<usize> {
    // the agent's own connection and the main machine's import thread both call this
    let tx = rusqlite::Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    let (mut seen, mut clock, state): (i64, i64, String) = tx
        .query_row("SELECT rowid_seen, clock_ms, state FROM limit_state WHERE id = 1", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .optional()?
        .unwrap_or((0, 0, String::new()));
    let mut cur: Current = serde_json::from_str(&state).unwrap_or_default();
    // the readings' own numbering only grows; if it ever went back, carry on from its end
    let top: i64 = tx.query_row("SELECT COALESCE(MAX(rowid), 0) FROM meter", [], |r| r.get(0))?;
    seen = seen.min(top);
    let rows: Vec<(i64, MeterSample)> = tx
        .prepare(
            "SELECT rowid, ts_ms, machine, session_id, five_pct, five_reset, week_pct, week_reset, session_cost
             FROM meter WHERE rowid > ?1 ORDER BY rowid LIMIT ?2",
        )?
        .query_map(params![seen, CHUNK], |r| {
            Ok((r.get(0)?, MeterSample {
                ts_ms: r.get::<_, Option<i64>>(1)?.unwrap_or(0),
                machine: r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                session_id: r.get(3)?,
                five_pct: r.get(4)?,
                five_reset: r.get(5)?,
                week_pct: r.get(6)?,
                week_reset: r.get(7)?,
                session_cost: r.get(8)?,
                ..Default::default()
            }))
        })?
        .collect::<Result<_, _>>()?;
    if rows.is_empty() {
        return Ok(0);
    }
    for (rowid, m) in &rows {
        seen = *rowid;
        // the rules' clock: the newest reading so far (a reading's own time can be late, from
        // another machine's batch), never ahead of the real one
        clock = clock.max(m.ts_ms).min(now_ms + 300_000);
        let now_s = clock.div_euclid(1000);
        let (five, week) = (cur.five, cur.week);
        let changes = if m.machine == local { cur.merge(m, now_s) } else { cur.merge_remote(m, now_s) };
        for c in changes {
            tx.prepare_cached(
                "INSERT OR REPLACE INTO limit_changes (kind, resets_at, at_ms, machine, session_id, before_pct, pct)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            )?
            .execute(params![c.kind, c.resets_at, c.at_ms, m.machine, m.session_id, c.before, c.pct])?;
            if let Some(pct) = c.pct {
                crate::offers::fell(&tx, c.kind, c.at_ms.div_euclid(1000), pct)?;
            }
        }
        for (kind, was, now) in [("5h", five, cur.five), ("week", week, cur.week)] {
            // a new window opened well before the old one was over: a reset that moves the window
            if let (Some(v), Some(w)) = (was, now) {
                let at = m.ts_ms.div_euclid(1000).min(now_s);
                if !v.gone && v.pct > w.pct && v.resets_at - at > 3600 && w.resets_at - v.resets_at > 3600 {
                    crate::offers::fell(&tx, kind, at, w.pct)?;
                }
            }
            // a window that went away came back: it never went (a response lacked it)
            if let (Some(v), Some(w)) = (was, now) {
                if v.gone && v.since_ms > 0 && !w.gone && w.since_ms == 0 && v.resets_at.abs_diff(w.resets_at) <= crate::meter::SAME_WINDOW_S as u64 {
                    tx.prepare_cached("DELETE FROM limit_changes WHERE kind = ?1 AND resets_at = ?2 AND at_ms = ?3")?
                        .execute(params![kind, v.resets_at, v.since_ms])?;
                    continue;
                }
            }
            // what a window that changed reads since
            let Some(w) = now.filter(|w| w.since_ms > 0) else { continue };
            if was.is_none_or(|v| v.pct != w.pct || v.gone != w.gone || v.since_ms != w.since_ms) {
                tx.prepare_cached("UPDATE limit_changes SET pct = ?1 WHERE kind = ?2 AND resets_at = ?3 AND at_ms = ?4")?
                    .execute(params![(!w.gone).then_some(w.pct), kind, w.resets_at, w.since_ms])?;
            }
        }
    }
    tx.execute(
        "INSERT OR REPLACE INTO limit_state (id, rowid_seen, clock_ms, state) VALUES (1, ?1, ?2, ?3)",
        params![seen, clock, serde_json::to_string(&cur)?],
    )?;
    tx.commit()?;
    Ok(rows.len())
}

/// The status line keeps its own copy of the meter (`meter.current.json`), worked out from each
/// reading as it comes. When the stored readings show a change it doesn't know, it takes the
/// window from them (see `Current::adopt`), so the status line shows what the dashboard does: a
/// change from before this version (whose meter file kept no session marks), or one it missed.
/// Returns whether the file changed.
pub fn sync_meter(conn: &Connection, path: &std::path::Path, now_s: i64) -> bool {
    let state: Option<String> = conn.query_row("SELECT state FROM limit_state WHERE id = 1", [], |r| r.get(0)).optional().ok().flatten();
    let Some(stored) = state.and_then(|s| serde_json::from_str::<Current>(&s).ok()) else { return false };
    let mut cur = Current::load(path);
    if !cur.adopt(&stored, now_s) {
        return false;
    }
    cur.save(path);
    true
}

/// The changes inside one window, oldest first (none on a database this version hasn't run on).
pub fn epochs(conn: &Connection, kind: &str, resets_at: i64) -> Vec<Epoch> {
    in_window(&all(conn, kind), resets_at)
}

/// Every change of one kind of window, by reset time and oldest first (a few rows at most).
pub fn all(conn: &Connection, kind: &str) -> Vec<(i64, Epoch)> {
    conn.prepare_cached("SELECT resets_at, at_ms, before_pct, pct FROM limit_changes WHERE kind = ?1 ORDER BY at_ms")
        .and_then(|mut q| {
            q.query_map([kind], |r| Ok((r.get(0)?, Epoch { at_ms: r.get(1)?, before: r.get(2)?, pct: r.get(3)? })))?.collect()
        })
        .unwrap_or_default()
}

/// The changes (from `all`) inside the window that resets at `resets_at`.
pub fn in_window(all: &[(i64, Epoch)], resets_at: i64) -> Vec<Epoch> {
    all.iter()
        .filter(|(r, _)| r.abs_diff(resets_at) <= crate::meter::SAME_WINDOW_S as u64)
        .map(|(_, e)| e.clone())
        .collect()
}

/// When the plan's limits last changed (epoch seconds), if they ever did.
pub fn last_change(conn: &Connection) -> Option<i64> {
    conn.query_row("SELECT MAX(at_ms) FROM limit_changes", [], |r| r.get::<_, Option<i64>>(0))
        .ok()
        .flatten()
        .map(|ms| ms.div_euclid(1000))
}

/// The plan has no 5-hour limit: the latest response a session showed had only the weekly one.
pub fn no_five(conn: &Connection) -> bool {
    conn.query_row("SELECT json_extract(state, '$.no_five') FROM limit_state WHERE id = 1", [], |r| r.get::<_, Option<bool>>(0))
        .ok()
        .flatten()
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(crate) fn mem() -> Connection {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(crate::db::SCHEMA).unwrap();
        crate::db::migrate(&c).unwrap();
        c
    }

    /// (time, session, 5h %, week %, session cost) from one machine that isn't this one
    pub(crate) fn read(c: &Connection, t: i64, sid: &str, five: Option<(f64, i64)>, week: (f64, i64), cost: f64) {
        c.execute(
            "INSERT INTO meter (ts_ms, machine, session_id, five_pct, five_reset, week_pct, week_reset, session_cost)
             VALUES (?1, 'laptop', ?2, ?3, ?4, ?5, ?6, ?7)",
            params![t * 1000, sid, five.map(|f| f.0), five.map(|f| f.1), week.0, week.1, cost],
        )
        .unwrap();
    }

    fn changes(c: &Connection) -> Vec<(String, i64, f64, Option<f64>)> {
        c.prepare("SELECT kind, at_ms / 1000, before_pct, pct FROM limit_changes ORDER BY at_ms, kind")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    /// What happened on Dec 12: a busy session at 94% of the week and 99% of the 5-hour window,
    /// two idle ones showing 1% and 8% from days before; the plan went from Max to Ultra and the
    /// busy session's next response said 0% of the week, with no 5-hour window at all.
    #[test]
    fn an_upgrade_restarts_the_week_and_takes_the_5_hour_window_away() {
        let c = mem();
        let t0 = 1_797_100_000;
        let (five, week) = (t0 + 3 * 3600, t0 + 4 * 86_400);
        read(&c, t0, "busy", Some((98.0, five)), (93.0, week), 950.0);
        read(&c, t0 + 10, "idle1", None, (1.0, week), 56.01);
        read(&c, t0 + 20, "idle2", None, (8.0, week), 15.89);
        read(&c, t0 + 900, "busy", Some((99.0, five)), (94.0, week), 953.07);
        assert_eq!(refresh(&c).unwrap(), 4);
        assert!(changes(&c).is_empty(), "the meter only climbed");
        // the plan changed
        let at = t0 + 1005;
        read(&c, at, "busy", None, (0.0, week), 953.65);
        read(&c, at + 5, "idle1", None, (1.0, week), 56.01);
        read(&c, at + 15, "idle2", None, (8.0, week), 15.89);
        refresh(&c).unwrap();
        assert_eq!(changes(&c), vec![("5h".into(), at, 99.0, None), ("week".into(), at, 94.0, Some(0.0))]);
        assert!(no_five(&c));
        // the idle sessions' old numbers don't count since; the busy one's new ones do
        read(&c, at + 4000, "busy", None, (3.0, week), 990.0);
        read(&c, at + 4010, "idle2", None, (8.0, week), 15.89);
        refresh(&c).unwrap();
        assert_eq!(epochs(&c, "week", week), vec![Epoch { at_ms: at * 1000, before: 94.0, pct: Some(3.0) }]);
        assert_eq!(epochs(&c, "5h", five), vec![Epoch { at_ms: at * 1000, before: 99.0, pct: None }]);
        assert_eq!(last_change(&c), Some(at));
        // nothing new: nothing to do, and nothing found twice
        assert_eq!(refresh(&c).unwrap(), 0);
        assert_eq!(changes(&c).len(), 2);
    }

    /// A database from before this version: the first run goes through what's stored.
    #[test]
    fn the_first_run_finds_a_change_from_before() {
        let c = mem();
        let t0 = 1_797_100_000;
        let week = t0 + 4 * 86_400;
        for (i, (pct, cost)) in [(60.0, 10.0), (61.0, 11.0), (2.0, 12.0), (4.0, 13.0)].into_iter().enumerate() {
            read(&c, t0 + i as i64 * 600, "s", None, (pct, week), cost);
        }
        assert_eq!(refresh(&c).unwrap(), 4);
        assert_eq!(epochs(&c, "week", week), vec![Epoch { at_ms: (t0 + 1200) * 1000, before: 61.0, pct: Some(4.0) }]);
    }

    /// Readings from this machine and another: a change either one saw counts.
    #[test]
    fn a_change_another_machine_saw_counts_here() {
        let c = mem();
        let here = crate::config::machine_name();
        let t0 = 1_797_100_000;
        let week = t0 + 4 * 86_400;
        let at = |t: i64, machine: &str, sid: &str, pct: f64, cost: f64| {
            c.execute("INSERT INTO meter (ts_ms, machine, session_id, week_pct, week_reset, session_cost) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                      params![t * 1000, machine, sid, pct, week, cost]).unwrap();
        };
        at(t0, &here, "s", 60.0, 1.0);
        at(t0 + 900, &here, "s", 62.0, 2.0);
        at(t0 + 1000, "desk", "s", 62.0, 5.0);
        at(t0 + 1100, "desk", "s", 1.0, 6.0);
        // the session here is idle and still shows the old number: it doesn't count
        at(t0 + 1200, &here, "s", 62.0, 2.0);
        refresh(&c).unwrap();
        assert_eq!(changes(&c), vec![("week".into(), t0 + 1100, 62.0, Some(1.0))]);
    }

    /// A response without the 5-hour window, on a plan that has one: once the window is back, the
    /// change it looked like is gone.
    #[test]
    fn a_5_hour_window_that_comes_back_leaves_no_change() {
        let c = mem();
        let t0 = 1_797_100_000;
        let (five, week) = (t0 + 3 * 3600, t0 + 4 * 86_400);
        read(&c, t0, "s", Some((50.0, five)), (20.0, week), 1.0);
        read(&c, t0 + 60, "s", None, (20.0, week), 2.0);
        refresh(&c).unwrap();
        assert_eq!(changes(&c), vec![("5h".into(), t0 + 60, 50.0, None)]);
        assert!(no_five(&c));
        read(&c, t0 + 60 + 600, "s", Some((52.0, five)), (21.0, week), 3.0);
        refresh(&c).unwrap();
        assert!(changes(&c).is_empty());
        assert!(!no_five(&c));
    }

    /// The status line's meter file from the version before, already read once by the new status
    /// line before the agent started (so it has a session mark), takes the change the stored
    /// readings show; once.
    #[test]
    fn the_status_line_takes_a_change_it_missed_from_the_stored_readings() {
        let c = mem();
        let dir = std::env::temp_dir().join(format!("quotavore-sync-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("meter.current.json");
        let t0 = 1_797_100_000;
        let week = t0 + 4 * 86_400;
        std::fs::write(&path, format!(r#"{{"five":null,"week":{{"pct":94.0,"resets_at":{week},"seen_ms":{}}}}}"#, (t0 + 1100) * 1000)).unwrap();
        let said = |t: i64, sid: &str, pct: f64, cost: f64| MeterSample {
            ts_ms: t * 1000,
            machine: crate::config::machine_name(),
            session_id: Some(sid.into()),
            week_pct: Some(pct),
            week_reset: Some(week),
            session_cost: Some(cost),
            ..Default::default()
        };
        read(&c, t0, "s", None, (94.0, week), 1.0);
        refresh(&c).unwrap();
        assert!(!sync_meter(&c, &path, t0 + 10), "no change yet");
        read(&c, t0 + 900, "s", None, (94.0, week), 2.0);
        read(&c, t0 + 1000, "s", None, (0.0, week), 3.0);
        refresh(&c).unwrap();
        // the new status line, before the agent: a session it hasn't seen proves nothing yet
        let cur = Current::update_file(&path, &said(t0 + 1150, "t", 0.0, 5.0), t0 + 1150);
        assert_eq!((cur.week.map(|w| w.pct), cur.sessions.len()), (Some(94.0), 1));
        assert!(sync_meter(&c, &path, t0 + 1200));
        let cur = Current::load(&path);
        assert_eq!(cur.week.map(|w| (w.pct, w.since_ms, w.before)), Some((0.0, (t0 + 1000) * 1000, Some(94.0))));
        assert_eq!(cur.sessions.len(), 1, "the file's own session marks stay");
        assert!(!sync_meter(&c, &path, t0 + 1260), "once");
        // from then on the status line counts fresh readings from the new start
        let cur = Current::update_file(&path, &said(t0 + 1300, "t", 2.0, 6.0), t0 + 1300);
        assert_eq!(cur.week.map(|w| w.pct), Some(2.0));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The upgrade happened with no session open: the next session's first reading isn't proof
    /// (it may be an old session showing up), its first response is.
    #[test]
    fn a_new_session_shows_the_change_with_its_first_response() {
        let c = mem();
        let t0 = 1_797_100_000;
        let week = t0 + 4 * 86_400;
        read(&c, t0, "old", None, (70.0, week), 30.0);
        read(&c, t0 + 60, "old", None, (71.0, week), 31.0);
        read(&c, t0 + 3600, "new", None, (5.0, week), 0.0);
        refresh(&c).unwrap();
        assert!(changes(&c).is_empty());
        read(&c, t0 + 3700, "new", None, (5.0, week), 0.4);
        refresh(&c).unwrap();
        assert_eq!(changes(&c), vec![("week".into(), t0 + 3700, 71.0, Some(5.0))]);
    }
}
