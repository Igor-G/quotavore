//! Settings that follow the main machine: every paired machine ends up with the same Quotavore
//! settings, whichever machine they were changed on.
//!
//! Each setting carries the time it last changed (`sync.at`, in ms). A machine notices its own
//! changes by comparing its settings with what it saw last (`sync.seen`), whoever made them (the
//! CLI, the app, the plugin's "always" answer). Machines send what they changed with their batches;
//! the main machine takes a change that is newer than its own and sends all its settings back with
//! every reply and receipt; a machine takes those that are at least as new as its own. So the
//! newest change wins everywhere, and where neither side changed a setting since pairing (both at
//! 0), the main machine's value wins: a new machine takes on the main machine's settings.
//!
//! Only Quotavore's own settings travel (the registry in `prefs.rs`), checked against their type and
//! range, and never `collect_prompts`: whether a machine keeps prompts is decided on that machine.
//! A few that a paired machine has no business changing elsewhere go one way only (`FROM_MAIN`).
//! Nothing here touches Claude Code's settings. Everything travels inside the batches, replies and
//! receipts, sealed with each machine's own key.

use serde_json::{json, Map, Value};

use crate::config;
use crate::prefs::{Def, ALL};

/// Decided on each machine, never sent or taken.
const LOCAL: &[&str] = &["collect_prompts"];
/// Only the main machine decides these for the others: they change Claude Code's settings, send
/// parts of conversations to a model, install software or drop history. Changed on a paired machine
/// (one that joined with an invite, say) they hold there alone.
const FROM_MAIN: &[&str] = &["auto_apply", "smarttrim.enabled", "smarttrim.max_per_day", "update.auto", "history.detail_days"];
/// A change stamped further ahead than this (a clock that runs fast) counts as made now.
const AHEAD_MS: i64 = 60_000;

fn synced() -> impl Iterator<Item = &'static crate::prefs::Pref> {
    ALL.iter().filter(|p| !LOCAL.contains(&p.key))
}

fn raw(cfg: &Value, key: &str) -> Value {
    cfg.get(key).cloned().unwrap_or(Value::Null)
}

fn state(cfg: &mut Value) -> &mut Map<String, Value> {
    if !cfg.is_object() {
        *cfg = json!({});
    }
    let s = cfg.as_object_mut().unwrap().entry("sync").or_insert_with(|| json!({}));
    if !s.is_object() {
        *s = json!({});
    }
    s.as_object_mut().unwrap()
}

fn sub<'a>(cfg: &'a mut Value, k: &str) -> &'a mut Map<String, Value> {
    let m = state(cfg).entry(k).or_insert_with(|| json!({}));
    if !m.is_object() {
        *m = json!({});
    }
    m.as_object_mut().unwrap()
}

fn at(cfg: &Value, key: &str) -> i64 {
    cfg.pointer(&format!("/sync/at/{key}")).and_then(Value::as_i64).unwrap_or(0)
}

fn put(cfg: &mut Value, key: &str, v: &Value) {
    let m = cfg.as_object_mut().expect("object");
    if v.is_null() {
        m.remove(key);
    } else {
        m.insert(key.to_owned(), v.clone());
    }
}

/// Is `v` a value this setting can have? (`null` resets it to the default.)
pub fn valid(def: Def, v: &Value) -> bool {
    match (def, v) {
        (_, Value::Null) => true,
        (Def::Bool(_), Value::Bool(_)) => true,
        (Def::Num { min, max, .. }, Value::Number(n)) => n.as_f64().is_some_and(|x| (min..=max).contains(&x)),
        (Def::Choice { options, .. }, Value::String(s)) => options.contains(&s.as_str()),
        (Def::List, Value::Array(a)) => a.len() <= 100 && a.iter().all(|x| x.as_str().is_some_and(|s| s.len() <= 100)),
        _ => false,
    }
}

/// Note this machine's own changes since the last look: each gets the time `now_ms`. The first
/// look stamps nothing (what was set before counts as old, so the main machine's values win at
/// pairing), and turns on routing where the routing hook was installed before routing became a
/// setting (`hooked`). Returns whether `cfg` changed.
pub fn track(cfg: &mut Value, now_ms: i64, hooked: &dyn Fn() -> bool) -> bool {
    if cfg.get("sync").and_then(|s| s.get("seen")).is_none() {
        // until 0.7 the hook's being installed was the opt-in, and the setting's default was on
        if cfg.get("route.by_task").is_none() && hooked() {
            put(cfg, "route.by_task", &json!("on"));
        }
        let seen: Map<String, Value> = synced().map(|p| (p.key.to_owned(), raw(cfg, p.key))).collect();
        state(cfg).insert("seen".into(), Value::Object(seen));
        return true;
    }
    let mut changed = false;
    for p in synced() {
        let now = raw(cfg, p.key);
        if cfg.pointer(&format!("/sync/seen/{}", p.key)).unwrap_or(&Value::Null) != &now {
            sub(cfg, "seen").insert(p.key.into(), now);
            sub(cfg, "at").insert(p.key.into(), json!(now_ms));
            changed = true;
        }
    }
    changed
}

/// What a machine sends up: the settings it changed (stamped), with when.
pub fn mine(cfg: &Value) -> Value {
    Value::Object(synced().filter(|p| at(cfg, p.key) > 0).map(|p| (p.key.to_owned(), json!([raw(cfg, p.key), at(cfg, p.key)]))).collect())
}

/// What the main machine sends down: all of its settings, with when each last changed.
pub fn all(cfg: &Value) -> Value {
    Value::Object(synced().map(|p| (p.key.to_owned(), json!([raw(cfg, p.key), at(cfg, p.key)]))).collect())
}

/// The newest change on this machine (0 if none): the main machine pushes when it moves.
pub fn version(cfg: &Value) -> i64 {
    synced().map(|p| at(cfg, p.key)).max().unwrap_or(0)
}

/// A machine has changes the main machine hasn't been sent yet.
pub fn pending(cfg: &Value) -> bool {
    version(cfg) > cfg.pointer("/sync/sent").and_then(Value::as_i64).unwrap_or(0)
}

pub fn mark_sent(cfg: &mut Value, upto: i64) {
    state(cfg).insert("sent".into(), json!(upto));
}

/// Take settings from another machine: `from_hub` (the main machine's, which win ties) or a
/// paired machine's (only newer ones). Tracks this machine's own changes first, so one made a
/// moment ago isn't lost to an older one arriving. Returns the settings whose value changed.
pub fn merge(cfg: &mut Value, incoming: &Value, from_hub: bool, now_ms: i64, hooked: &dyn Fn() -> bool) -> Vec<String> {
    track(cfg, now_ms, hooked);
    let Some(inc) = incoming.as_object() else { return Vec::new() };
    let mut changed = Vec::new();
    for p in synced() {
        let Some([v, t]) = inc.get(p.key).and_then(Value::as_array).and_then(|a| <&[Value; 2]>::try_from(a.as_slice()).ok()) else { continue };
        let Some(t) = t.as_i64().filter(|t| *t >= 0) else { continue };
        if !valid(p.def, v) || (!from_hub && FROM_MAIN.contains(&p.key)) {
            continue;
        }
        let t = t.min(now_ms + AHEAD_MS);
        let mine = at(cfg, p.key);
        let same = &raw(cfg, p.key) == v;
        let take = if from_hub { t >= mine } else { t > mine };
        if same {
            // agree on the value: agree on the time too (it may have been capped on the way)
            if from_hub && t != mine {
                sub(cfg, "at").insert(p.key.into(), json!(t));
            }
            continue;
        }
        if take {
            put(cfg, p.key, v);
            sub(cfg, "seen").insert(p.key.into(), v.clone());
            sub(cfg, "at").insert(p.key.into(), json!(t));
            changed.push(p.key.to_owned());
        }
    }
    changed
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn hooked() -> bool {
    crate::taskmodel::hook_installed()
}

/// This machine's config, with its own changes noted (and saved if that changed anything).
pub fn refresh() -> Value {
    let mut cfg = config::load();
    if track(&mut cfg, now_ms(), &hooked) {
        let _ = config::save(&cfg);
    }
    cfg
}

/// Take another machine's settings into this machine's config (see `merge`), and say so.
pub fn take(incoming: Option<&Value>, from_hub: bool, from: &str) {
    let Some(inc) = incoming else { return };
    let mut cfg = config::load();
    let before = cfg.clone();
    let changed = merge(&mut cfg, inc, from_hub, now_ms(), &hooked);
    if cfg != before {
        let _ = config::save(&cfg);
    }
    if !changed.is_empty() {
        eprintln!("quotavore agent: settings from {from}: {}", changed.join(", "));
    }
}

/// After a batch carrying `sent` (this machine's `version` then) reached the main machine or the relay.
pub fn sent(upto: i64) {
    let mut cfg = config::load();
    if cfg.pointer("/sync/sent").and_then(Value::as_i64).unwrap_or(0) < upto {
        mark_sent(&mut cfg, upto);
        let _ = config::save(&cfg);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NO: &dyn Fn() -> bool = &|| false;

    fn fresh(v: Value) -> Value {
        let mut c = v;
        track(&mut c, 0, NO);
        c
    }

    #[test]
    fn first_look_stamps_nothing_and_later_changes_are_stamped() {
        let mut c = fresh(json!({"route.fork": "copy"}));
        assert_eq!(mine(&c), json!({}));
        assert!(!pending(&c));
        assert!(!track(&mut c, 5, NO), "nothing changed");
        c["route.fork"] = json!("summary");
        c.as_object_mut().unwrap().remove("smarttrim.enabled");
        c["tips.enabled"] = json!(false);
        assert!(track(&mut c, 7, NO));
        assert_eq!(mine(&c), json!({"route.fork": ["summary", 7], "tips.enabled": [false, 7]}));
        assert!(pending(&c));
        let v = version(&c);
        mark_sent(&mut c, v);
        assert!(!pending(&c));
        // reset to the default travels as null
        c.as_object_mut().unwrap().remove("route.fork");
        track(&mut c, 9, NO);
        assert_eq!(mine(&c)["route.fork"], json!([null, 9]));
    }

    #[test]
    fn a_new_machine_takes_the_main_machines_settings() {
        let hub = fresh(json!({"route.by_task": "on", "route.fork": "summary"}));
        let mut m = fresh(json!({"route.fork": "copy", "tips.enabled": false}));
        let changed = merge(&mut m, &all(&hub), true, 100, NO);
        assert_eq!(m["route.by_task"], json!("on"));
        assert_eq!(m["route.fork"], json!("summary"));
        assert!(m.get("tips.enabled").is_none(), "the main machine has the default");
        assert_eq!(changed.len(), 3);
        assert!(!pending(&m), "taking settings isn't a change of this machine's own");
        assert!(!track(&mut m, 200, NO));
    }

    #[test]
    fn the_newest_change_wins_on_every_machine() {
        let mut hub = fresh(json!({}));
        let mut a = fresh(json!({}));
        let mut b = fresh(json!({}));
        // a changes something; the main machine takes it and passes it on
        a["route.fork"] = json!("summary");
        track(&mut a, 1_000, NO);
        assert_eq!(merge(&mut hub, &mine(&a), false, 1_001, NO), vec!["route.fork"]);
        merge(&mut b, &all(&hub), true, 1_002, NO);
        assert_eq!(b["route.fork"], json!("summary"));
        // an older value arriving later (a batch that waited in the relay) loses
        let mut stale = fresh(json!({"route.fork": "copy"}));
        stale["sync"]["at"] = json!({"route.fork": 500});
        assert!(merge(&mut hub, &mine(&stale), false, 1_003, NO).is_empty());
        assert_eq!(hub["route.fork"], json!("summary"));
        // a change made here a moment ago isn't lost to an older one from the main machine
        b["route.fork"] = json!("fresh");
        let old = all(&hub);
        assert!(merge(&mut b, &old, true, 2_000, NO).is_empty());
        assert_eq!(b["route.fork"], json!("fresh"));
        assert_eq!(mine(&b)["route.fork"], json!(["fresh", 2_000]));
        // the main machine changes it after that: everyone follows
        merge(&mut hub, &mine(&b), false, 2_001, NO);
        hub["route.fork"] = json!("ask");
        track(&mut hub, 3_000, NO);
        merge(&mut a, &all(&hub), true, 3_001, NO);
        merge(&mut b, &all(&hub), true, 3_001, NO);
        assert_eq!((a["route.fork"].as_str(), b["route.fork"].as_str()), (Some("ask"), Some("ask")));
    }

    #[test]
    fn only_valid_settings_are_taken_and_never_collect_prompts() {
        let mut m = fresh(json!({}));
        let bad = json!({
            "route.fork": ["everything", 10],
            "route.fork_min_tokens": [-5, 10],
            "smarttrim.enabled": ["yes", 10],
            "advise.hidden": [[1, 2], 10],
            "collect_prompts": [true, 10],
            "hub": [{"url": "http://x"}, 10],
            "route.haiku": [false, -1],
            "tips.enabled": [false],
        });
        assert!(merge(&mut m, &bad, true, 100, NO).is_empty());
        assert!(m.get("collect_prompts").is_none() && m.get("hub").is_none());
        let good = json!({"route.fork_min_tokens": [80000, 10], "advise.hidden": [["carry:", "x"], 10], "route.haiku": [false, 10]});
        assert_eq!(merge(&mut m, &good, true, 100, NO).len(), 3);
        let mut h = fresh(json!({"collect_prompts": true}));
        h["collect_prompts"] = json!(false);
        track(&mut h, 5, NO);
        assert!(all(&h).get("collect_prompts").is_none() && mine(&h).get("collect_prompts").is_none());
    }

    #[test]
    fn a_paired_machine_cant_change_what_only_the_main_one_decides() {
        let mut hub = fresh(json!({}));
        let theirs = json!({"auto_apply": [true, 10], "smarttrim.enabled": [true, 10], "smarttrim.max_per_day": [500, 10],
                            "update.auto": [true, 10], "history.detail_days": [30, 10], "tips.enabled": [false, 10]});
        assert_eq!(merge(&mut hub, &theirs, false, 100, NO), vec!["tips.enabled"]);
        assert!(FROM_MAIN.iter().all(|k| hub.get(*k).is_none() && crate::prefs::find(k).is_some()));
        // the other way they travel as ever
        hub["update.auto"] = json!(true);
        track(&mut hub, 200, NO);
        let mut m = fresh(json!({}));
        assert!(merge(&mut m, &all(&hub), true, 300, NO).contains(&"update.auto".to_owned()));
    }

    #[test]
    fn a_fast_clock_cant_win_for_long() {
        let mut hub = fresh(json!({}));
        let far = json!({"route.fork": ["copy", 10_000_000]});
        merge(&mut hub, &far, false, 1_000, NO);
        assert_eq!(hub["route.fork"], json!("copy"));
        assert_eq!(all(&hub)["route.fork"][1], json!(1_000 + AHEAD_MS));
        // the machine that sent it learns the time it was given back
        let mut m = fresh(json!({"route.fork": "copy"}));
        m["sync"]["at"] = json!({"route.fork": 10_000_000});
        merge(&mut m, &all(&hub), true, 1_100, NO);
        assert_eq!(mine(&m)["route.fork"][1], json!(1_000 + AHEAD_MS));
        // so a change on the main machine a few minutes later reaches it
        hub["route.fork"] = json!("ask");
        track(&mut hub, 200_000, NO);
        merge(&mut m, &all(&hub), true, 200_100, NO);
        assert_eq!(m["route.fork"], json!("ask"));
    }

    #[test]
    fn routing_stays_on_where_the_hook_was_installed() {
        let yes: &dyn Fn() -> bool = &|| true;
        let mut c = json!({});
        track(&mut c, 0, yes);
        assert_eq!(c["route.by_task"], json!("on"));
        assert_eq!(mine(&c), json!({}), "it counts as old, like everything set before");
        let mut off = json!({"route.by_task": "off"});
        track(&mut off, 0, yes);
        assert_eq!(off["route.by_task"], json!("off"), "an explicit choice stays");
        let mut none = json!({});
        track(&mut none, 0, NO);
        assert!(none.get("route.by_task").is_none());
        // only the first look: a later reset by the main machine isn't undone
        merge(&mut c, &json!({"route.by_task": [null, 0]}), true, 10, yes);
        assert!(c.get("route.by_task").is_none());
        track(&mut c, 20, yes);
        assert!(c.get("route.by_task").is_none());
    }
}
