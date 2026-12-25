//! `quotavore` — quotavore.
//!
//!   quotavore statusline   status line command (Claude Code runs it after each reply)
//!   quotavore agent        watch this machine's Claude Code data into the local database
//!   quotavore agent install|uninstall|status|restart   run the agent at login
//!   quotavore setup        install the status line into ~/.claude/settings.json (with backup)
//!   quotavore unsetup      undo `setup`
//!   quotavore hub enable|disable|pair|machines         main machine: accept other machines
//!   quotavore join <line>  other machine: pair with the hub and ship usage to it
//!   quotavore doctor       is this machine connected? what exactly to fix if not
//!   quotavore report       what the database knows so far
//!   quotavore advise       recommendations with evidence and estimated savings
//!   quotavore apply <n>    apply one (journaled, backed up); `undo` reverts, `applied` checks it paid off
//!   quotavore auto on|off  let the agent apply behaviour-neutral fixes by itself
//!   quotavore track <n>    measure a habit recommendation; `trend` shows per-prompt numbers by week
//!   quotavore config       every setting, its value and default; `config <key> <value>` changes one
//!   quotavore filter       the output filter hook (Claude Code runs it after each shell command)
//!   quotavore trim [id]    when and where to trim a session, and what is stale in it (--smart: ask Haiku; --fork: a trimmed copy)
//!   quotavore coldcache    the cold-cache hook (runs on each prompt; suggests trimming an expired big context)
//!   quotavore clean        disk space Claude Code's leftovers take; `clean <kind>` moves them to a trash, `--undo` puts them back

mod actions;
mod clean;
mod httpd;
mod hub;
mod invite;
mod logstamp;
mod relay;
mod report;
mod settings;
mod ship;
mod update;

use anyhow::Result;
use clap::{Parser, Subcommand};
use serde_json::Value;
use std::collections::HashSet;
use std::io::{IsTerminal, Read, Write};
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use quotavore_core::transcript::{printable, printable_line};
use quotavore_core::{ingest::Ingestor, meter, paths, service};

#[derive(Parser)]
#[command(name = "quotavore", version, about = "Where are my Claude tokens going?")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Status line command. Reads Claude Code's JSON on stdin, records the plan meter, prints one line.
    Statusline,
    /// Watch this machine's Claude Code data and keep the local database current.
    Agent {
        #[command(subcommand)]
        action: Option<AgentAction>,
        /// Sweep once (backfill / catch up) and exit.
        #[arg(long)]
        once: bool,
    },
    /// Main machine: let other machines pair with this one and send their usage here.
    Hub {
        #[command(subcommand)]
        action: HubAction,
    },
    /// Main machine: let machines on other networks send through a relay (no ports to open).
    /// No argument: show how this machine uses one.
    Relay {
        #[command(subcommand)]
        action: Option<RelayAction>,
    },
    /// Other machine: pair with a hub using the line `quotavore hub pair` printed.
    Join {
        /// The code the main machine shows (like K7QM-4TZP, same network), its `quotavore://host:port/CODE` line, an invite (quotavore-invite-v1.…), or `invite`: the one on this Claude account.
        url: String,
        /// Name to show for this machine (default: hostname).
        #[arg(long)]
        name: Option<String>,
        /// With a short code: the main machine's address, if it can't be found on this network.
        #[arg(long)]
        host: Option<String>,
        /// With a code like 42-K7QM-4TZP: the relay the main machine uses, if not the usual one.
        #[arg(long)]
        relay: Option<String>,
        /// Also install the agent service if it isn't yet (so shipping starts now and at every login).
        #[arg(long)]
        install_agent: bool,
    },
    /// Other machine: stop sending to the main machine, and don't join by itself again.
    Leave,
    /// For the Claude Code plugin: say once that this machine joined by itself, or is out of date.
    #[command(hide = true)]
    HookNotice,
    /// Move an install from before the rename (Tokenhog, 0.9 and earlier): its data, trash, login
    /// service and the commands in Claude Code's settings. The installer runs it; again is harmless.
    #[command(hide = true)]
    Migrate,
    /// Install the newest Quotavore release (checked against its checksums) and restart the agent.
    Update {
        /// only say whether a newer release is out
        #[arg(long)]
        check: bool,
        /// don't ask first
        #[arg(long, short)]
        yes: bool,
        /// don't restart the agent afterwards
        #[arg(long, hide = true)]
        no_restart: bool,
        /// install this release instead (e.g. 0.8.0), even an older one
        #[arg(long, value_name = "VERSION")]
        to: Option<String>,
    },
    /// Check connectivity (hub, paired machines, relay, firewall) and say what to fix.
    Doctor {
        #[arg(long)]
        json: bool,
    },
    /// Point Claude Code's status line at quotavore (backs up settings.json first).
    Setup {
        #[arg(long)]
        dry_run: bool,
    },
    /// Restore the previous status line.
    Unsetup,
    /// Summarise what has been collected.
    Report {
        #[arg(long, default_value_t = 7)]
        days: i64,
    },
    /// Recommendations: what costs tokens without earning them, and what to change.
    Advise {
        #[arg(long, default_value_t = 7)]
        days: i64,
        /// Machine-readable output.
        #[arg(long)]
        json: bool,
    },
    /// Apply a recommendation by number (from `advise`) or id. Backs up and journals every change.
    Apply {
        which: String,
        /// Show what would change without writing.
        #[arg(long)]
        dry_run: bool,
        #[arg(long, default_value_t = 7)]
        days: i64,
    },
    /// Revert an applied recommendation (default: the most recent).
    Undo {
        /// Action id (a2026...) or recommendation id.
        which: Option<String>,
        /// Restore even if the setting was changed since.
        #[arg(long)]
        force: bool,
    },
    /// What has been applied, and whether it paid off.
    Applied,
    /// What one point of the plan meter costs, per model and interactive vs headless.
    Calibration,
    /// What subagents did and cost: by type and purpose, context size, nesting, costliest runs.
    Subagents {
        #[arg(long, default_value_t = 7)]
        days: i64,
    },
    /// A few lines on a plan week that reset: use, who used it, fixes, the biggest saving left.
    Week {
        /// 1 = the week just before this one, 2 = before that…
        #[arg(long, default_value_t = 1)]
        back: usize,
    },
    /// JSON snapshot the menu bar app shows (meter + pace, live sessions, who used the windows).
    Dash {
        /// Include recommendations (slower).
        #[arg(long)]
        recs: bool,
        /// Who used a window that already reset: 1 = the one before the current, 2 = before that...
        #[arg(long, value_name = "N")]
        back: Option<usize>,
        /// Which limit --back steps through: 5h or week.
        #[arg(long, default_value = "5h", value_parser = ["5h", "week"])]
        window: String,
    },
    /// Warnings before a plan limit runs out: on, off, test (sends a sample), or no argument to show.
    Alerts {
        #[arg(value_parser = ["on", "off", "test"])]
        state: Option<String>,
    },
    /// Anthropic's temporary offers (more usage for a while, a free limit reset) and how to use them.
    Offers {
        /// You used the free reset: stop showing it.
        #[arg(long)]
        used: bool,
        /// You didn't, after all.
        #[arg(long, conflicts_with = "used")]
        not_used: bool,
    },
    /// Turn auto-apply of [auto] recommendations on or off (no argument: show).
    Auto {
        #[arg(value_parser = ["on", "off"])]
        state: Option<String>,
    },
    /// Measure a recommendation you act on yourself (advice: a habit, no setting to change).
    Track {
        which: String,
        #[arg(long, default_value_t = 7)]
        days: i64,
    },
    /// Cost per prompt, requests per prompt, failed tool calls and re-runs, week by week.
    Trend {
        #[arg(long, default_value_t = 6)]
        weeks: i64,
    },
    /// Settings: no argument lists them all; a key shows one; a key and a value changes it.
    Config {
        key: Option<String>,
        value: Option<String>,
        /// Back to the default.
        #[arg(long)]
        reset: bool,
        #[arg(long)]
        json: bool,
    },
    /// Hide a recommendation (or an id prefix such as `carry:`); --show brings it back.
    Hide {
        id: String,
        #[arg(long)]
        show: bool,
    },
    /// PostToolUse hook: shortens shell output before Claude sees it (see `quotavore config filter`).
    /// With --preview FILE: show what it would do to that text.
    Filter {
        #[arg(long)]
        preview: Option<PathBuf>,
    },
    /// When and where to trim a session's context, and what in it is stale (default: the latest session).
    Trim {
        session: Option<String>,
        #[arg(long)]
        json: bool,
        /// Ask Claude Haiku now which outputs are safe to drop (≈$0.002; cached until the session moves on).
        #[arg(long)]
        smart: bool,
        /// Write a copy of the session without the stale outputs, to /resume instead (the original is kept).
        /// Only while the session is idle and its cache has expired.
        #[arg(long)]
        fork: bool,
        /// With --fork: make the copy even though the session's cache is still warm.
        #[arg(long, requires = "fork")]
        force: bool,
    },
    /// Disk space: what Claude Code keeps here and which of it is left over from sessions that ended.
    /// No kind: just show it. A kind (or `leftovers`: all but old-sessions) moves those to a trash for a week.
    Clean {
        /// gone-folders, tool-outputs, checkpoints, shell-snapshots, pasted-text, old-sessions, or leftovers
        kinds: Vec<String>,
        /// Count only what hasn't changed for this many days (default: each kind's own).
        #[arg(long)]
        days: Option<i64>,
        /// Don't ask first.
        #[arg(long, short)]
        yes: bool,
        /// Put a clean back: the latest, or the one with this id.
        #[arg(long, value_name = "ID", num_args = 0..=1, default_missing_value = "", conflicts_with_all = ["kinds", "empty"])]
        undo: Option<String>,
        /// Delete what's in the trash now instead of after a week.
        #[arg(long, conflicts_with = "kinds")]
        empty: bool,
        /// List every item, not just the largest.
        #[arg(long)]
        all: bool,
        #[arg(long)]
        json: bool,
    },
    /// UserPromptSubmit hook: on an expired cache and a big conversation, suggest trimming first
    /// (see `quotavore config coldtrim`).
    Coldcache,
    /// PreToolUse hook on the Agent tool: pick a subagent's model from its task
    /// (see `quotavore config route.by_task`).
    Taskmodel {
        /// Classify tasks instead: JSON lines of {"description", "prompt"} in, one kind per line out.
        #[arg(long, hide = true)]
        classify: bool,
        /// A call from the Quotavore mod in Claude Code: one JSON object in, one out.
        #[arg(long, hide = true)]
        from_mod: bool,
    },
}

#[derive(Subcommand)]
enum AgentAction {
    /// Run the agent at login (launchd / systemd --user / Task Scheduler).
    Install,
    /// Stop the agent and remove the login service (data is kept).
    Uninstall,
    /// Is the service installed and running?
    Status,
    /// Restart the service (e.g. after changing config).
    Restart,
    /// Load the service again, so it starts on a replaced binary (macOS needs this after an update).
    #[command(hide = true)]
    Reload,
}

#[derive(Subcommand)]
enum RelayAction {
    /// Create a box on the relay. Machines learn about it the next time they send.
    Enable {
        /// The relay to use (default: https://relay.quotavore.com; or your own, see github.com/Igor-G/quotavore-relay).
        #[arg(long)]
        url: Option<String>,
    },
    /// Delete the box; machines send directly again.
    Disable,
}

#[derive(Subcommand)]
enum HubAction {
    /// Start accepting other machines on this one.
    Enable {
        #[arg(long, default_value_t = quotavore_core::wire::DEFAULT_PORT)]
        port: u16,
        /// Interface to listen on (default all; e.g. a VPN address).
        #[arg(long, default_value = "0.0.0.0")]
        bind: String,
    },
    /// Stop accepting other machines.
    Disable,
    /// Print a one-time join line for another machine.
    Pair {
        /// Name for the new machine as shown in reports.
        #[arg(long)]
        name: Option<String>,
        /// Address the other machine should connect to (default: this machine's LAN IP).
        #[arg(long)]
        host: Option<String>,
        /// Minutes the code stays valid.
        #[arg(long, default_value_t = 15)]
        ttl: i64,
    },
    /// List paired machines.
    Machines,
    /// Remove a paired machine: it can't send here any more (what it sent stays).
    Forget { name: String },
    /// Ask a paired machine (or all of them) to install the newest release: it does within a
    /// minute of hearing from this machine (from 0.10.12 there).
    Update {
        /// The machine (see `quotavore hub machines`).
        name: Option<String>,
        /// Every machine behind, and this one.
        #[arg(long)]
        all: bool,
    },
    /// Rename a paired machine here: its sessions and usage, past and to come, show under the new name.
    Rename {
        /// Its name now (see `quotavore hub machines`).
        name: String,
        /// The name to show from now on.
        new_name: String,
    },
    /// Let machines on your Claude account join by themselves: the invite, as a skill to add on
    /// claude.ai once (`relay enable` makes it). No options: show it (and who used it lately).
    Invite {
        /// Replace the invite (the old one stops working).
        #[arg(long, conflicts_with = "off")]
        new: bool,
        /// Turn the invite off.
        #[arg(long)]
        off: bool,
        /// Where to write the skill (default: Downloads/quotavore-invite.zip).
        #[arg(long, conflicts_with = "off")]
        out: Option<std::path::PathBuf>,
        /// Also print the invite, for `quotavore join` on a machine not signed in to claude.ai.
        #[arg(long, conflicts_with = "off")]
        text: bool,
    },
}

use quotavore_core::config::private;

pub fn save_config(cfg: &Value) -> Result<()> {
    quotavore_core::config::save(cfg)
}

pub fn config() -> Value {
    quotavore_core::config::load()
}

/// Look for the plan's limits changing in the readings stored since the last call; the status
/// line's meter file takes a change it doesn't know (one from before this version, or one it missed).
fn limit_changes(conn: &quotavore_core::rusqlite::Connection) {
    match quotavore_core::limits::refresh(conn) {
        Ok(_) => {
            if quotavore_core::limits::sync_meter(conn, &paths::current_meter(), chrono::Utc::now().timestamp()) {
                eprintln!("quotavore agent: the status line's meter took a change of the plan's limits from the stored readings");
            }
        }
        Err(e) => eprintln!("quotavore agent: limit changes: {e:#}"),
    }
    // the offers Claude Code shows (more usage for a while, a free reset)
    if let Err(e) = quotavore_core::offers::refresh(conn, chrono::Utc::now().timestamp()) {
        eprintln!("quotavore agent: offers: {e:#}");
    }
}

pub fn machine_name() -> String {
    quotavore_core::config::machine_name()
}

/// Hot path. Never fails loudly: a broken status line is worse than a missing sample.
fn statusline() {
    let mut input = String::new();
    let _ = std::io::stdin().read_to_string(&mut input);
    let v: Value = serde_json::from_str(&input).unwrap_or(Value::Null);
    let now = chrono::Utc::now();
    let sample = meter::sample_from(&v, &machine_name(), now.timestamp_millis());

    if sample.five_pct.is_some() || sample.week_pct.is_some() || sample.session_cost.is_some() {
        let _ = (|| -> std::io::Result<()> {
            std::fs::create_dir_all(paths::spool_dir())?;
            let mut line = serde_json::to_vec(&sample).map_err(std::io::Error::other)?;
            line.push(b'\n');
            // single write on an O_APPEND file: concurrent sessions don't interleave
            std::fs::OpenOptions::new().create(true).append(true).open(paths::meter_spool())?.write_all(&line)
        })();
    }

    // Show the account-wide truth (max over all sessions and machines), not this
    // session's possibly stale view. Cost and context stay per-session on purpose.
    let mut shown = sample.clone();
    let _ = std::fs::create_dir_all(paths::quotavore_home());
    let cur = meter::Current::update_file(&paths::current_meter(), &sample, now.timestamp());
    cur.apply(&mut shown);

    let color = std::env::var_os("NO_COLOR").is_none();
    let mut out = meter::render(&shown, now.timestamp(), color, cur.no_five);
    if let Some(chain) = config().get("chain_command").and_then(Value::as_str) {
        // their first row goes next to ours, any others below it
        if let Some(theirs) = run_chained(chain, &input, Duration::from_secs(3)) {
            out = format!("{out} │ {theirs}");
        }
    }
    // second row: the most useful thing to know about this session right now
    if config().get("statusline_tips").and_then(Value::as_bool) != Some(false) {
        let live = quotavore_core::tips::Live::from_statusline(&v);
        let conn = quotavore_core::db::open_ro(&paths::db_path()).ok();
        let width = std::env::var("COLUMNS").ok().and_then(|c| c.parse().ok()).unwrap_or(100);
        if let Some(t) = quotavore_core::tips::for_session(conn.as_ref(), &live, now.timestamp()).first() {
            out = format!("{out}\n{}", quotavore_core::tips::render(t, width, color));
        }
    }
    println!("{out}");
}

/// Set for the status line ours was put in front of.
const CHAINED: &str = "QUOTAVORE_CHAINED";

/// Keep a pre-existing status line working: run it with the same stdin, for at most `limit` (one
/// that hangs would take ours with it).
fn run_chained(cmd: &str, input: &str, limit: Duration) -> Option<String> {
    use std::io::Read;
    use std::process::{Command, Stdio};
    // a script that runs ours in turn would go round for ever: one started from here chains nothing
    if std::env::var_os(CHAINED).is_some() {
        return None;
    }
    let (sh, c) = if cfg!(windows) { ("cmd", "/C") } else { ("sh", "-c") };
    let mut child = Command::new(sh).args([c, cmd]).env(CHAINED, "1").stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().ok()?;
    let (mut stdin, mut stdout) = (child.stdin.take()?, child.stdout.take()?);
    let input = input.to_owned();
    // one that doesn't read what it's given still shows
    std::thread::spawn(move || { let _ = stdin.write_all(input.as_bytes()); });
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut out = Vec::new();
        let _ = stdout.read_to_end(&mut out);
        let _ = tx.send(out);
    });
    let out = rx.recv_timeout(limit);
    if out.is_err() {
        let _ = child.kill();
    }
    let _ = child.wait();
    let s = String::from_utf8_lossy(&out.ok()?).trim().to_owned();
    (!s.is_empty()).then_some(s)
}

fn agent(once: bool) -> Result<()> {
    let machine = machine_name();
    std::fs::create_dir_all(paths::quotavore_home())?;
    private(&paths::quotavore_home(), 0o700);

    // One agent per machine. A second one (e.g. a service plus a manual run) exits
    // cleanly with status 0, which also tells launchd/systemd not to respawn it.
    let lock_path = paths::quotavore_home().join("agent.lock");
    let lock = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(&lock_path)?;
    if !once {
        match lock.try_lock() {
            Ok(()) => {
                let _ = std::fs::write(paths::quotavore_home().join("agent.pid"), std::process::id().to_string());
                // doctor checks the firewall rule for this exact binary
                if let Ok(exe) = std::env::current_exe().and_then(|e| e.canonicalize()) {
                    let _ = std::fs::write(paths::quotavore_home().join("agent.exe"), exe.display().to_string());
                }
            }
            Err(std::fs::TryLockError::WouldBlock) => {
                let pid = std::fs::read_to_string(paths::quotavore_home().join("agent.pid")).unwrap_or_default();
                eprintln!("quotavore agent: another agent is already running (pid {}); exiting", pid.trim());
                return Ok(());
            }
            Err(std::fs::TryLockError::Error(e)) => return Err(e.into()),
        }
    }

    let mut ing = Ingestor::open(&machine)?;
    let t = Instant::now();
    let st = ing.sweep()?;
    // the plan's limits changing inside a window; the first run reads every stored reading
    limit_changes(&ing.conn);
    eprintln!(
        "quotavore agent [{machine}]: swept {} files ({} read, {:.1} MB) -> {} requests, {} meter samples in {:.2}s",
        st.files_seen, st.files_read, st.bytes as f64 / 1e6, st.requests, st.meter_samples, t.elapsed().as_secs_f64()
    );
    let cfg = config();
    let mut shipper = ship::Hub::from_config(&cfg).map(ship::Shipper::new);
    if once {
        if let Some(s) = shipper.as_mut() {
            s.tick(&ing.conn, &machine);
        }
        return Ok(());
    }
    // open to the network only while a machine is paired or a join code is out (net::hub_listen)
    let hub_addr = |conn: &quotavore_core::rusqlite::Connection| quotavore_core::net::hub_listen(&cfg, conn, chrono::Utc::now().timestamp());
    let mut hub_run = match hub::port_from(&cfg) {
        Some(port) => Some(hub::spawn(&hub_addr(&ing.conn), port, machine.clone())?),
        None => None,
    };
    // the relay: collect what machines on other networks sent, answer codes with a nameplate
    relay::spawn(&cfg, machine.clone());
    // no main machine yet: join one with the invite from this Claude account, if there is one
    let auto_joined = invite::spawn_auto(&cfg);
    let mut last_hub_check = Instant::now();
    if let Some(h) = ship::Hub::from_config(&cfg) {
        match quotavore_core::relay::Sender::from_config(&cfg) {
            Some(r) if h.url.is_empty() => eprintln!("quotavore agent: sending to the hub through the relay at {}", r.url),
            Some(r) => eprintln!("quotavore agent: sending to the hub through the relay at {}, or directly to {}", r.url, h.url),
            None => eprintln!("quotavore agent: shipping to hub {}", h.url),
        }
    }
    reap_old_tunnels();

    use notify::{RecursiveMode, Watcher};
    let (tx, rx) = mpsc::channel();
    let mut watcher = notify::recommended_watcher(tx)?;
    let roots = paths::transcript_roots();
    let projects = roots[0].clone();
    let spool = paths::spool_dir();
    let live = paths::live_sessions_dir();
    std::fs::create_dir_all(&spool)?;
    // not there until Claude Code first runs: the sweep starts watching it then
    let mut watching = projects.exists() && match watcher.watch(&projects, RecursiveMode::Recursive) {
        Ok(()) => true,
        Err(e) => {
            eprintln!("quotavore agent: can't watch {} yet: {e}", projects.display());
            false
        }
    };
    // folders from containers and ClaudeBox; ones that appear later are picked up by the sweep
    for r in &roots[1..] {
        if let Err(e) = watcher.watch(r, RecursiveMode::Recursive) {
            eprintln!("quotavore agent: can't watch {}: {e}", r.display());
        }
    }
    watcher.watch(&spool, RecursiveMode::NonRecursive)?;
    if live.exists() {
        watcher.watch(&live, RecursiveMode::NonRecursive)?;
    }
    eprintln!("quotavore agent: watching {} (event-driven; full sweep every 60s)", projects.display());
    for r in &roots[1..] {
        eprintln!("quotavore agent: also watching {}", r.display());
    }

    const FLUSH: Duration = Duration::from_secs(2);
    let mut pending: HashSet<PathBuf> = HashSet::new();
    let mut last_auto = Instant::now() - Duration::from_secs(3000); // first check ~10 min after start
    let mut last_left_check = Instant::now();
    let mut last_flush = Instant::now();
    let mut last_sweep = Instant::now();
    let picking = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let updating = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    loop {
        // idle: look around every second or two. Files changing right after a flush: let them
        // gather until the next one instead of waking for each write.
        let wait = match FLUSH.checked_sub(last_flush.elapsed()) {
            Some(left) if !pending.is_empty() => {
                std::thread::sleep(left);
                Duration::ZERO
            }
            _ if !pending.is_empty() => Duration::ZERO,
            _ => Duration::from_secs(if shipper.is_some() { 1 } else { 2 }),
        };
        match rx.recv_timeout(wait) {
            Ok(Ok(ev)) => pending.extend(ev.paths),
            Ok(Err(e)) => eprintln!("quotavore agent: watch error: {e}"),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
        while let Ok(Ok(ev)) = rx.try_recv() {
            pending.extend(ev.paths);
        }
        if let Some(port) = hub::port_from(&cfg).filter(|_| last_hub_check.elapsed() >= Duration::from_secs(3)) {
            last_hub_check = Instant::now();
            let want = hub_addr(&ing.conn);
            if hub_run.as_ref().is_none_or(|r| r.addr != want) {
                if let Some(r) = hub_run.take() {
                    r.stop();
                }
                match hub::spawn(&want, port, machine.clone()) {
                    Ok(r) => hub_run = Some(r),
                    Err(e) => eprintln!("quotavore agent: {e}"),
                }
            }
        }
        // batch: at most one flush every two seconds while a session is streaming
        if !pending.is_empty() && last_flush.elapsed() >= FLUSH {
            let mut live_changed = false;
            for p in pending.drain() {
                if p.starts_with(&spool) {
                    let _ = ing.ingest_spool();
                } else if p.starts_with(&live) {
                    live_changed = true;
                } else if p.extension().is_some_and(|x| x == "jsonl") {
                    if let Err(e) = ing.ingest_transcript(&p) {
                        eprintln!("quotavore agent: {}: {}", printable_line(&p.display().to_string()), printable_line(&e.to_string()));
                    }
                }
            }
            if live_changed {
                let _ = ing.snapshot_live();
            }
            last_flush = Instant::now();
        }
        if last_sweep.elapsed() >= Duration::from_secs(60) {
            let _ = ing.sweep(); // safety net for missed events; ~one stat per file
            // what the output filter hook trimmed, for measuring it
            if let Err(e) = quotavore_core::filter::ingest_log(&ing.conn) {
                eprintln!("quotavore agent: filter log: {e}");
            }
            if let Err(e) = quotavore_core::taskmodel::ingest_log(&ing.conn) {
                eprintln!("quotavore agent: task routing log: {e:#}");
            }
            if let Err(e) = quotavore_core::coldtrim::ingest_log(&ing.conn) {
                eprintln!("quotavore agent: cold-cache log: {e}");
            }
            // readings other machines sent through the relay, too (cheap when nothing is new)
            limit_changes(&ing.conn);
            // the limit guard: notification, the status line's warning, the app's banner
            quotavore_core::guard::tick(&ing.conn, chrono::Utc::now().timestamp());
            // smart trim: one picker call at a time, for the biggest conversation that needs one
            if !picking.load(std::sync::atomic::Ordering::SeqCst) {
                let now = chrono::Utc::now().timestamp();
                if let Some(sid) = quotavore_core::smarttrim::due(&ing.conn, now, &quotavore_core::prefs::Prefs::load()).into_iter().next() {
                    picking.store(true, std::sync::atomic::Ordering::SeqCst);
                    let flag = picking.clone();
                    std::thread::spawn(move || {
                        let r = quotavore_core::db::open_ro(&paths::db_path()).and_then(|c| quotavore_core::smarttrim::pick(&c, &sid, now));
                        if let Err(e) = r {
                            eprintln!("quotavore agent: smart trim {sid}: {e:#}");
                            quotavore_core::smarttrim::record_failure(&sid, &format!("{e:#}"), now);
                        }
                        flag.store(false, std::sync::atomic::Ordering::SeqCst);
                    });
                }
            }
            if !watching && projects.exists() {
                watching = watcher.watch(&projects, RecursiveMode::Recursive).is_ok();
            }
            last_sweep = Instant::now();
        }
        if shipper.is_none() && auto_joined.as_ref().is_some_and(|j| j.load(std::sync::atomic::Ordering::SeqCst)) {
            shipper = ship::Hub::from_config(&config()).map(ship::Shipper::new);
        }
        // `quotavore leave` (or `forget` here) took the hub out of the config: an agent the service
        // manager doesn't restart must notice by itself
        if shipper.is_some() && last_left_check.elapsed() >= Duration::from_secs(15) {
            last_left_check = Instant::now();
            if config().get("hub").is_none() {
                eprintln!("quotavore agent: this machine left the main machine; not sending any more");
                shipper = None;
            }
        }
        if let Some(s) = shipper.as_mut() {
            s.tick(&ing.conn, &machine);
        }
        // the main machine asked for an update: install it now, not at the next hourly look
        if quotavore_core::update::ASKED.load(std::sync::atomic::Ordering::SeqCst)
            && !updating.swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            quotavore_core::update::ASKED.store(false, std::sync::atomic::Ordering::SeqCst);
            let flag = updating.clone();
            std::thread::spawn(move || {
                update::auto_tick();
                flag.store(false, std::sync::atomic::Ordering::SeqCst);
            });
        }
        if last_auto.elapsed() >= Duration::from_secs(3600) {
            quotavore_core::actions::auto_tick();
            quotavore_core::filter::prune_kept();
            // disk use for the Machines page; once a day, Quotavore's own upkeep (old meter readings,
            // the database, its old settings backups, cleaned files a week in the trash). Readings
            // that haven't reached the main machine yet are left as they are.
            quotavore_core::storage::hourly(&ing.conn, chrono::Utc::now().timestamp(), shipper.is_some());
            // a new release: ask GitHub once a day (main machine), install it with update.auto
            if !updating.swap(true, std::sync::atomic::Ordering::SeqCst) {
                let flag = updating.clone();
                std::thread::spawn(move || {
                    update::auto_tick();
                    flag.store(false, std::sync::atomic::Ordering::SeqCst);
                });
            }
            last_auto = Instant::now();
        }
    }
    drop(lock);
    Ok(())
}

fn doctor(json: bool) -> Result<()> {
    use quotavore_core::doctor::{self, Level};
    let r = doctor::run();
    if json {
        println!("{}", serde_json::to_string_pretty(&r)?);
        return Ok(());
    }
    let color = std::env::var_os("NO_COLOR").is_none() && std::io::stdout().is_terminal();
    let paint = |code: &str, s: &str| if color { format!("\x1b[{code}m{s}\x1b[0m") } else { s.to_owned() };
    println!("QUOTAVORE DOCTOR · {} · {}", printable_line(&r.machine), match r.role { "hub" => "main machine (hub)", "member" => "paired with a hub", _ => "standalone" });
    for c in &r.checks {
        let mark = match c.level {
            Level::Ok => paint("32", "✓"),
            Level::Warn => paint("33", "!"),
            Level::Fail => paint("31", "✗"),
            Level::Info => paint("2", "·"),
        };
        // checks quote machine names, addresses and errors from the hub or the relay
        println!("  {mark} {}", printable_line(&c.title));
        for l in c.detail.iter().flat_map(|d| d.lines()) {
            println!("      {}", printable_line(l));
        }
        if let Some(f) = &c.fix {
            println!("      fix: {}", printable_line(f));
        }
    }
    if r.role != "member" && quotavore_core::relay::Owner::from_config(&config()).is_none() {
        println!("\n  other network? `quotavore relay enable`: machines anywhere send through the relay (it sees only sealed data).");
        println!("  or a VPN you already run: quotavore hub pair --host <its address>");
    }
    Ok(())
}


/// SSH and public tunnels were removed in 0.5 (the relay replaces them). An 0.4 agent that was
/// killed without cleanup may have left its ssh or tunnel tool running: stop those (only if the
/// process still looks like one of ours), and drop their files.
fn reap_old_tunnels() {
    let home = paths::quotavore_home();
    #[cfg(unix)]
    for f in ["tunnels.pids", "expose.pid"] {
        let Ok(s) = std::fs::read_to_string(home.join(f)) else { continue };
        for pid in s.split_whitespace().filter(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit())) {
            let args = std::process::Command::new("ps").args(["-p", pid, "-o", "args="]).output().ok()
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned()).unwrap_or_default();
            let ssh = args.contains("ssh") && args.contains("ExitOnForwardFailure=yes") && args.contains("-R 127.0.0.1:");
            let tool = (["ngrok", "cloudflared"].iter().any(|t| args.contains(t)) && args.contains("127.0.0.1:"))
                || (args.contains("bore local") && args.contains("--to bore.pub"));
            if ssh || tool {
                let _ = std::process::Command::new("kill").arg(pid).status();
            }
        }
    }
    for f in ["tunnels.pids", "expose.pid", "tunnels-status.json", "expose-status.json", "expose.log"] {
        let _ = std::fs::remove_file(home.join(f));
    }
    for e in std::fs::read_dir(&home).into_iter().flatten().flatten() {
        let n = e.file_name().to_string_lossy().into_owned();
        if n.starts_with("tunnel-") && n.ends_with(".log") {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

fn offers(used: bool, not_used: bool) -> Result<()> {
    use quotavore_core::offers;
    let conn = quotavore_core::db::open(&paths::db_path())?;
    let now = chrono::Utc::now().timestamp();
    offers::refresh(&conn, now)?;
    if used || not_used {
        match offers::mark_current(&conn, used, now)? {
            true => println!("{}", if used { "marked as used" } else { "marked as not used" }),
            false => println!("there is no free reset to use now"),
        }
        return Ok(());
    }
    let windows = quotavore_core::calib::windows(&conn, now);
    let meters: Vec<(&str, f64, i64)> = windows.iter().map(|w| (w.name, w.pct, w.resets_at)).collect();
    let hints = offers::hints(&conn, &meters, now);
    if hints.is_empty() {
        println!("no offers now, as far as Claude Code's notices say");
    }
    for h in hints {
        let until = chrono::DateTime::from_timestamp(h.offer.until, 0).unwrap_or_default().with_timezone(&chrono::Local);
        println!("{} (until {})\n  {}", h.title, until.format("%a %-d %b, %H:%M"), h.advice);
        if h.offer.kind == "reset" {
            println!("  Use it at https://claude.ai/settings/usage. Used it already? quotavore offers --used");
        }
    }
    Ok(())
}

fn alerts(state: Option<&str>) -> Result<()> {
    use quotavore_core::guard;
    match state {
        Some("test") => {
            let sent = guard::notify("Limit warnings work", "This is how Quotavore warns you before a plan limit runs out.").join();
            println!("{}", match sent {
                Ok(guard::Sent::App) => "sent a sample notification. Nothing showed? Allow notifications for Quotavore in System Settings › Notifications.",
                Ok(guard::Sent::Off) => "not sent: notifications are off for Quotavore in System Settings › Notifications.",
                Ok(guard::Sent::Osascript) => "sent a sample notification through Script Editor (install the Quotavore app to have it show as Quotavore). \
                                              Nothing showed? Allow notifications for Script Editor in System Settings › Notifications.",
                Ok(guard::Sent::NotifySend) => "sent a sample notification with notify-send.",
                _ => "couldn't send a notification on this system; the warning still shows in Claude Code's status line.",
            });
        }
        Some(on) => {
            let mut cfg = config();
            cfg["limit_alerts"] = serde_json::json!(on == "on");
            quotavore_core::config::save(&cfg)?;
            println!("limit warnings {on}");
        }
        None => {
            println!("limit warnings {}", if guard::alerts_on() { "on" } else { "off" });
            let now = chrono::Utc::now().timestamp();
            match guard::current(now) {
                Some(a) => println!("now: {} {}", printable_line(&a.title), printable_line(&a.body)),
                None => println!("now: nothing close to a limit"),
            }
        }
    }
    Ok(())
}

fn subagents(days: i64) -> Result<()> {
    let conn = quotavore_core::db::open(&paths::db_path())?;
    let now = chrono::Utc::now();
    let iso = |t: chrono::DateTime<chrono::Utc>| t.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let p = quotavore_core::subagents::profile(&conn, &iso(now - chrono::Duration::days(days)), &iso(now + chrono::Duration::minutes(1)))?;
    if p.runs == 0 {
        println!("no subagent runs in the last {days} days");
        return Ok(());
    }
    let m = |x: f64| { let x = if x.abs() < 0.005 { 0.0 } else { x }; if x < 100.0 { format!("${x:.2}") } else { format!("${x:.0}") } };
    println!("{} subagent runs in the last {days} days, {} at list price ({} a run at the median).", p.runs, m(p.usd), m(p.median_usd));
    for (title, groups) in [("by type", &p.by_type), ("by what they did", &p.by_purpose)] {
        println!("\n  {title:<22} {:>5} {:>9} {:>9} {:>9} {:>6}", "runs", "spend", "median", "p90", "Opus");
        for g in groups.iter() {
            println!("  {:<22} {:>5} {:>9} {:>9} {:>9} {:>5.0}%", cell(&g.name, 40), g.runs, m(g.usd), m(g.median_usd), m(g.p90_usd), (g.top_tier_share * 100.0).round().abs());
        }
    }
    println!("\n  context: peaks at {}k tokens at the median, {}k for the biggest tenth; re-reading past 100k cost {}",
             p.peak_ctx_median / 1000, p.peak_ctx_p90 / 1000, m(p.over_100k_usd));
    println!("  nesting: {} runs started by another subagent, {}", p.nested_runs, m(p.nested_usd));
    println!("  setup: each run's first request (system prompt, tools, task) cost {} in all", m(p.spawn_usd));
    println!("\n  costliest runs:");
    for r in &p.top {
        println!("{}", run_row(r, &m(r.usd)));
    }
    Ok(())
}

/// A table cell from a transcript or another machine: one line, no control characters, at
/// most `n` characters.
fn cell(s: &str, n: usize) -> String {
    printable_line(s).chars().take(n).collect()
}

/// One of the costliest subagent runs: its description and type are whatever the transcript says.
fn run_row(r: &quotavore_core::subagents::Run, usd: &str) -> String {
    format!("    {usd:>7}  {} ({}, {}): {} requests, peak {}k", cell(r.description.as_deref().unwrap_or(&r.agent_type), 120),
            cell(&r.agent_type, 60), r.purpose, r.requests, r.peak_ctx / 1000)
}

/// What `quotavore trim --fork` says it wrote: the title comes from the session's own title.
fn fork_message(f: &quotavore_core::smarttrim::Forked) -> String {
    let title = cell(&f.title, 100);
    format!("Wrote \"{title}\": {} outputs replaced by a note, ≈{:.0}k tokens fewer. The original session is unchanged.\n\
             In Claude Code: /resume and pick \"{title}\", or run: claude --resume {}", f.dropped, f.tokens / 1000.0, cell(&f.id, 64))
}

/// One stale output in `quotavore trim`: the file name or command comes from the transcript,
/// the note (if Haiku picked it) from the model, shown quoted as its words.
fn item_rows(i: &quotavore_core::trim::Item, k: impl Fn(f64) -> String) -> Vec<String> {
    let what = format!("{} {}", i.tool, i.target.as_deref().map(|t| t.rsplit('/').next().unwrap_or(t)).unwrap_or(""));
    let mut out = vec![format!("  {:>6}  {:<11} {:<40} {} after it", k(i.tokens), format!("{:?}", i.why).to_lowercase(), cell(&what, 40), k(i.after))];
    if let Some(r) = i.reason.as_deref().filter(|r| !r.trim().is_empty()) {
        out.push(format!("          Haiku: \u{201c}{}\u{201d}", cell(r, 100)));
    }
    out
}

/// A stretch Haiku thinks went nowhere: its turn range is checked, its reason quoted.
fn dead_end_row(d: &quotavore_core::smarttrim::DeadEnd) -> String {
    format!("  dead end {} (Haiku: \u{201c}{}\u{201d})", cell(&d.turns, 16), cell(&d.why, 160))
}

fn week(back: usize) -> Result<()> {
    let conn = quotavore_core::db::open(&paths::db_path())?;
    match quotavore_core::summary::week(&conn, back, chrono::Utc::now().timestamp()) {
        Some(w) => {
            let d = |t: i64| chrono::DateTime::from_timestamp(t, 0).map(|d| d.with_timezone(&chrono::Local).format("%a %-d %b").to_string()).unwrap_or_default();
            println!("Plan week {} – {}", d(w.start), d(w.end));
            for l in &w.lines {
                println!("  {}", printable_line(l)); // names sessions
            }
        }
        None if back <= 1 => println!("no plan week has reset since Quotavore started: the first summary comes after the weekly limit resets"),
        None => println!("no plan week on record that far back"),
    }
    Ok(())
}

fn calibration() -> Result<()> {
    let conn = quotavore_core::db::open(&paths::db_path())?;
    let now = chrono::Utc::now().timestamp();
    let Some(r) = quotavore_core::calib::rate(&conn, now) else {
        println!("Not calibrated yet: it needs 3 five-hour windows that reached 5% in the last 3 weeks,");
        println!("with the status line installed (quotavore setup). Until then, points are upper bounds.");
        return Ok(());
    };
    let c = quotavore_core::dash::Calibration::at(&r, quotavore_core::offers::times_at(&conn, chrono::Utc::now().timestamp()));
    println!("One point of the 5-hour meter ≈ ${:.2} at list price, all work mixed ({} windows).", c.five, c.windows);
    match c.week {
        Some(w) => println!("One point of the weekly meter ≈ ${w:.2}."),
        None => println!("Weekly: not enough movement on the weekly meter yet."),
    }
    println!("\n  {:<32} {:>9} {:>10} {:>7}  {}", "kind of work", "$ / 5h pt", "$ / week pt", "spend", "basis");
    for s in &c.segs {
        let basis = if s.learned {
            format!("learned from {} stretches", s.stretches)
        } else if s.stretches > 0 {
            format!("shared price ({} of {} stretches needed)", s.stretches, 3)
        } else {
            "shared price (never ran alone long enough)".to_owned()
        };
        println!("  {:<32} {:>9} {:>10} {:>6.0}%  {basis}", cell(&s.label, 60), format!("${:.2}", s.usd_per_pct),
                 s.week_usd_per_pct.map(|w| format!("${w:.2}")).unwrap_or_else(|| "–".into()), s.share * 100.0);
    }
    println!("\nA stretch is 5+ meter points where one kind of work was 80%+ of the spend.");
    Ok(())
}

fn dash(recs: bool, back: Option<usize>, window: &str) -> Result<()> {
    let conn = quotavore_core::db::open(&paths::db_path())?;
    let now = chrono::Utc::now().timestamp();
    let v = if let Some(n) = back {
        let past = quotavore_core::calib::history(&conn, window, now, n.max(1));
        let w = past.get(n.max(1) - 1).ok_or_else(|| anyhow::anyhow!("only {} past {window} windows on record", past.len()))?;
        serde_json::to_value(quotavore_core::dash::window_usage(&conn, window, w.end(), now)?)?
    } else if recs {
        serde_json::to_value(quotavore_core::dash::recs(&conn, 7)?)?
    } else {
        serde_json::to_value(quotavore_core::dash::snapshot(&conn, chrono::Utc::now().timestamp(), &machine_name())?)?
    };
    println!("{}", serde_json::to_string_pretty(&v)?);
    Ok(())
}

fn config_cmd(key: Option<&str>, value: Option<&str>, reset: bool, json: bool) -> Result<()> {
    use quotavore_core::prefs;
    if let Some(k) = key {
        if reset {
            prefs::set(k, None)?;
        } else if let Some(v) = value {
            prefs::set(k, Some(prefs::parse(k, v)?))?;
        }
    }
    let views = prefs::views();
    let shown: Vec<&prefs::View> = views.iter().filter(|v| key.is_none_or(|k| v.key == k || v.key.starts_with(&format!("{k}.")) || v.section.eq_ignore_ascii_case(k))).collect();
    if key.is_some() && shown.is_empty() {
        anyhow::bail!("no setting `{}` (see `quotavore config`)", key.unwrap_or_default());
    }
    if json {
        println!("{}", serde_json::to_string_pretty(&shown)?);
        return Ok(());
    }
    let mut section = "";
    for v in shown {
        if v.section != section {
            section = v.section;
            println!("\n{}", section.to_uppercase());
        }
        let val = match &v.value {
            Value::Bool(b) => (if *b { "on" } else { "off" }).to_owned(),
            Value::Array(a) => if a.is_empty() { "(none)".into() } else { a.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(", ") },
            Value::String(s) => s.clone(),
            n => format!("{}{}", fmt_num(n.as_f64().unwrap_or(0.0)), if v.unit.is_empty() { String::new() } else { format!(" {}", v.unit) }),
        };
        println!("  {:<30} {:<22}{}  {}", v.key, val, if v.changed { " *" } else { "  " }, v.label);
    }
    println!("\n* changed from the default.  quotavore config <key> <value> · --reset · --json");
    Ok(())
}

fn fmt_num(x: f64) -> String {
    if x.fract() != 0.0 {
        return format!("{x}");
    }
    let d = format!("{}", x as i64);
    d.chars().enumerate().fold(String::new(), |mut o, (i, c)| {
        if i > 0 && (d.len() - i) % 3 == 0 && c != '-' {
            o.push(',');
        }
        o.push(c);
        o
    })
}

/// Hot path (every shell command): never fails, never blocks Claude Code. No output = no change.
fn trim(session: Option<&str>, json: bool, smart: bool, fork: bool, force: bool) -> Result<()> {
    use quotavore_core::{smarttrim, trim};
    let conn = quotavore_core::db::open_ro(&paths::db_path())?;
    // run from inside a session (`! quotavore trim`), it means that session
    let here = std::env::var("CLAUDE_CODE_SESSION_ID").ok().filter(|s| !s.is_empty());
    let sid: String = match session.or(here.as_deref()) {
        Some(s) => conn.query_row(
            "SELECT session_id FROM requests WHERE session_id LIKE ?1 || '%' AND sidechain = 0 ORDER BY ts DESC LIMIT 1", [s], |r| r.get(0))?,
        None => conn.query_row("SELECT session_id FROM requests WHERE sidechain = 0 ORDER BY ts DESC LIMIT 1", [], |r| r.get(0))?,
    };
    let now = chrono::Utc::now().timestamp();
    let prefs = quotavore_core::prefs::Prefs::load();
    if fork {
        match trim::fork_hold_from(&conn, &sid, now, here.as_deref() == Some(sid.as_str())) {
            Some(h @ trim::Hold::Busy) => anyhow::bail!("{h}"),
            Some(h @ trim::Hold::Warm(_)) if !force => anyhow::bail!("{h} (or pass --force)"),
            _ => {}
        }
    }
    let have = smarttrim::load(&conn, &sid).is_some();
    if (smart && !have) || (fork && !have && prefs.bool("smarttrim.enabled")) {
        eprintln!("asking Haiku which outputs are safe to drop…");
        let p = smarttrim::pick(&conn, &sid, now)?;
        eprintln!("picked {} outputs (≈{:.0}k tokens) for ${:.4}", p.drop.len(), p.tokens() / 1000.0, p.cost_usd);
    }
    if fork {
        let f = trim::fork_session(&conn, &sid, now, &prefs)?;
        if json {
            println!("{}", serde_json::to_string_pretty(&f)?);
        } else {
            println!("{}", fork_message(&f));
        }
        return Ok(());
    }
    let live = quotavore_core::tips::Live::from_db(&conn, &sid, now);
    let warm = live.cache_warm == Some(true);
    let Some(plan) = trim::plan(&conn, &sid, warm, now, &prefs) else {
        anyhow::bail!("no main-thread requests for {sid}");
    };
    let last: Option<String> = conn
        .query_row("SELECT MAX(ts) FROM requests WHERE session_id = ?1 AND sidechain = 0", [&sid], |r| r.get(0))
        .ok();
    let idle = last.as_deref().and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok()).map(|t| now - t.timestamp()).unwrap_or(0);
    let ttl = if plan.cache_1h { 3600 } else { 300 };
    let back = warm.then(|| trim::comeback(&conn, idle, (ttl - idle).max(0), now)).flatten();
    if json {
        let mut v = serde_json::to_value(&plan)?;
        v["cache_warm"] = warm.into();
        v["idle_s"] = idle.into();
        v["comeback"] = back.map(|(late, never)| serde_json::json!({"late": late, "never": never})).unwrap_or(Value::Null);
        println!("{}", serde_json::to_string_pretty(&v)?);
        return Ok(());
    }
    let k = |t: f64| format!("{:.0}k", t / 1000.0);
    println!("session {}  ·  {}  ·  context {}  ·  cache {} ({} TTL, idle {}m)", cell(&sid, 8), cell(&plan.model, 60), k(plan.ctx),
             if warm { "warm" } else { "cold" }, if plan.cache_1h { "1h" } else { "5m" }, idle / 60);
    match plan.forecast.more_requests {
        Some(m) if plan.forecast.from_history => println!("forecast: {} requests so far; sessions that got this far made ~{m:.0} more (median of {}; savings counted over at most {:.0})",
                            plan.forecast.requests, plan.forecast.sessions, prefs.num("coldtrim.horizon_requests")),
        Some(_) => println!("forecast: {} requests so far, longer than almost all past sessions; assuming it keeps going", plan.forecast.requests),
        None => println!("forecast: {} requests so far; too few past sessions this long to say how many more", plan.forecast.requests),
    }
    if let Some((late, never)) = back {
        println!("comeback: after a break like this, {:.0}% come back after the cache expired, {:.0}% don't come back", late * 100.0, never * 100.0);
    }
    println!("\nstale: {} of {} ({:.0}%)", k(plan.stale), k(plan.ctx), plan.stale / plan.ctx.max(1.0) * 100.0);
    if let Some(sm) = &plan.smart {
        println!("  smart trim: Haiku picked {} outputs (≈{}) for ${:.4}", sm.drop.len(), k(sm.tokens()), sm.cost_usd);
        for d in sm.dead_ends.iter().take(3) {
            println!("{}", dead_end_row(d));
        }
    }
    let mut items = plan.items.clone();
    items.sort_by(|a, b| b.tokens.total_cmp(&a.tokens));
    for i in items.iter().take(12) {
        for row in item_rows(i, k) {
            println!("{row}");
        }
    }
    if items.len() > 12 {
        println!("  … and {} more", items.len() - 12);
    }
    println!();
    if let Some(t) = &plan.tail {
        println!("now (warm): /rewind › {} message(s) back › Summarize from here", t.back);
        println!("  the last {} hold {} ({} stale); ≈${:.2} now, pays back after ~{:.0} requests, saves ≈${:.2} over the forecast",
                 t.back, k(t.tokens), k(t.stale), t.cost_usd, t.breakeven, t.saving_usd);
    } else if warm {
        println!("now (warm): nothing near the end worth cutting; stale outputs earlier on cost more to remove than they save while the cache is warm");
    }
    let more = plan.forecast.more_requests.map(|m| m.min(prefs.num("coldtrim.horizon_requests")));
    let pays = more.is_none_or(|m| trim::cold_compact_pays(plan.ctx, &plan.model, plan.cache_1h, m, &prefs));
    println!("{}: {}", if warm { "when the cache goes cold" } else { "now (cold)" },
             if pays { printable_line(&plan.compact_cmd(false)) } else { "compacting won't pay back over the forecast; a new topic? /clear".into() });
    if plan.stale >= 10_000.0 {
        println!("  or, word for word without the stale outputs: quotavore trim --fork {}", cell(&sid, 8));
    }
    let (n, usd) = smarttrim::spent(now - 30 * 86_400);
    if n > 0 || prefs.bool("smarttrim.enabled") {
        println!("\nsmart trim: {} · {n} picks in 30 days, ${usd:.3}", if prefs.bool("smarttrim.enabled") { "on" } else { "off" });
    }
    Ok(())
}

fn filter_hook() {
    let mut input = String::new();
    if std::io::stdin().read_to_string(&mut input).is_err() {
        return;
    }
    let rules = quotavore_core::filter::Rules::from_prefs(&quotavore_core::prefs::Prefs::load());
    if let Some(out) = quotavore_core::filter::hook(&input, &rules, &paths::quotavore_home()) {
        println!("{out}");
    }
}

fn filter_preview(p: &std::path::Path) -> Result<()> {
    let text = std::fs::read_to_string(p)?;
    let rules = quotavore_core::filter::Rules::from_prefs(&quotavore_core::prefs::Prefs::load());
    let (out, rm) = quotavore_core::filter::apply(&text, &rules);
    println!("{out}");
    eprintln!("\n{} → {} characters ({:.0}% less): {rm:?}", text.len(), out.len(), 100.0 * (1.0 - out.len() as f64 / text.len().max(1) as f64));
    Ok(())
}

/// `quotavore migrate`: see quotavore_core::rename.
fn migrate() -> anyhow::Result<()> {
    let m = quotavore_core::rename::run(true)?;
    if let Some(old) = &m.data {
        println!("  data: moved from {} to {}", old.display(), paths::quotavore_home().display());
    }
    if m.trash {
        println!("  trash: moved (quotavore clean --undo still puts things back)");
    }
    if m.commands > 0 {
        println!("  Claude Code settings: {} command{} now run{} quotavore", m.commands, if m.commands == 1 { "" } else { "s" }, if m.commands == 1 { "s" } else { "" });
    }
    if m.service {
        println!("  agent: the Tokenhog login service was replaced by Quotavore's");
    }
    if let Some(why) = &m.waiting {
        anyhow::bail!("{why}");
    }
    if m == quotavore_core::rename::Moved::default() {
        println!("nothing from Tokenhog here");
    }
    Ok(())
}

fn main() {
    let cli = Cli::parse();
    if let Some(old) = paths::migrate_legacy_home() {
        if !matches!(cli.cmd, Cmd::Statusline) {
            eprintln!("quotavore: moved your data from {} to {}", old.display(), paths::quotavore_home().display());
        }
    }
    let res = match cli.cmd {
        Cmd::Statusline => {
            statusline();
            Ok(())
        }
        Cmd::Agent { action: None, once } => {
            let stamped = logstamp::start();
            let r = agent(once);
            drop(stamped);
            r
        }
        Cmd::Agent { action: Some(a), .. } => match a {
            AgentAction::Install => service::install(),
            AgentAction::Uninstall => service::uninstall(),
            AgentAction::Status => service::status(),
            AgentAction::Restart => service::restart().map(|_| println!("agent restarted")),
            AgentAction::Reload => service::reload().map(|_| println!("agent restarted")),
        },
        Cmd::Hub { action } => match action {
            HubAction::Enable { port, bind } => hub::enable(port, &bind),
            HubAction::Disable => hub::disable(),
            HubAction::Pair { name, host, ttl } => hub::pair(name, host, ttl),
            HubAction::Machines => hub::machines(),
            HubAction::Forget { name } => invite::forget(&name),
            HubAction::Update { name, all } => hub::update(name.as_deref(), all),
            HubAction::Rename { name, new_name } => hub::rename(&name, &new_name),
            HubAction::Invite { new, off, out, text } =>
                invite::command(invite::InviteOpts { new, off, out, text }),
        },
        Cmd::Join { url, name, .. } if url == "invite" => invite::join_found(name),
        Cmd::Join { url, name, .. } if url.contains(quotavore_core::enroll::PREFIX) => invite::join(&url, name),
        Cmd::Join { url, name, host, relay, install_agent } => ship::join(&url, name, host, relay, install_agent),
        Cmd::Leave => invite::leave(),
        Cmd::HookNotice => invite::hook_notice(),
        Cmd::Migrate => migrate(),
        Cmd::Update { check, yes, no_restart, to } => update::run(check, yes, no_restart, to),
        Cmd::Relay { action } => match action {
            None => relay::status(),
            Some(RelayAction::Enable { url }) => relay::enable(url),
            Some(RelayAction::Disable) => relay::disable(),
        },
        Cmd::Doctor { json } => doctor(json),
        Cmd::Setup { dry_run } => settings::setup(dry_run),
        Cmd::Unsetup => settings::unsetup(),
        Cmd::Report { days } => report::report(days),
        Cmd::Advise { days, json } => actions::advise(days, json),
        Cmd::Apply { which, dry_run, days } => actions::apply(&which, dry_run, days),
        Cmd::Undo { which, force } => actions::undo(which.as_deref(), force),
        Cmd::Applied => actions::applied(),
        Cmd::Calibration => calibration(),
        Cmd::Week { back } => week(back),
        Cmd::Subagents { days } => subagents(days),
        Cmd::Dash { recs, back, window } => dash(recs, back, &window),
        Cmd::Auto { state } => actions::auto(state.map(|s| s == "on")),
        Cmd::Alerts { state } => alerts(state.as_deref()),
        Cmd::Offers { used, not_used } => offers(used, not_used),
        Cmd::Track { which, days } => actions::track(&which, days),
        Cmd::Trend { weeks } => actions::trend(weeks),
        Cmd::Trim { session, json, smart, fork, force } => trim(session.as_deref(), json, smart, fork, force),
        Cmd::Clean { kinds, days, yes, undo, empty, all, json } => clean::run(&kinds, days, yes, undo.as_deref(), empty, all, json),
        Cmd::Config { key, value, reset, json } => config_cmd(key.as_deref(), value.as_deref(), reset, json),
        Cmd::Hide { id, show } => quotavore_core::prefs::toggle_in_list("advise.hidden", &id, !show)
            .map(|_| println!("{} {id}", if show { "showing" } else { "hiding" })),
        Cmd::Filter { preview: None } => {
            filter_hook();
            Ok(())
        }
        Cmd::Filter { preview: Some(p) } => filter_preview(&p),
        Cmd::Taskmodel { classify, from_mod } => {
            let mut input = String::new();
            if std::io::stdin().read_to_string(&mut input).is_ok() {
                if from_mod {
                    let prefs = quotavore_core::prefs::Prefs::from_value(quotavore_core::sync::refresh());
                    println!("{}", quotavore_core::taskmodel::from_mod(&input, &prefs, &paths::quotavore_home(), chrono::Utc::now().timestamp()));
                } else if classify {
                    for l in input.lines() {
                        let v: serde_json::Value = serde_json::from_str(l).unwrap_or_default();
                        let g = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("").to_owned();
                        println!("{}", quotavore_core::taskmodel::classify(&g("description"), &g("prompt")).map_or("unclear", |k| k.as_str()));
                    }
                } else {
                    let prefs = quotavore_core::prefs::Prefs::from_value(quotavore_core::sync::refresh());
                    if let Some(out) = quotavore_core::taskmodel::hook(&input, &prefs, &paths::quotavore_home(), chrono::Utc::now().timestamp()) {
                        println!("{out}");
                    }
                }
            }
            Ok(())
        }
        Cmd::Coldcache => {
            let mut input = String::new();
            if std::io::stdin().read_to_string(&mut input).is_ok() {
                let conn = quotavore_core::db::open_ro(&paths::db_path()).ok();
                let prefs = quotavore_core::prefs::Prefs::load();
                if let Some(out) = quotavore_core::coldtrim::hook(&input, &prefs, conn.as_ref(), &paths::quotavore_home(), chrono::Utc::now().timestamp()) {
                    println!("{out}");
                }
            }
            Ok(())
        }
    };
    if let Err(e) = res {
        eprintln!("quotavore: {}", printable(&format!("{e:#}")));
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ESC: &str = "\u{1b}]0;owned\u{7}\u{1b}[2J\u{9b}31m\r\n";

    fn plain(s: &str) -> bool {
        !s.chars().any(char::is_control)
    }

    #[test]
    fn subagent_descriptions_and_types_print_plain() {
        let r = quotavore_core::subagents::Run {
            session_id: "s".into(), agent_id: "a".into(), agent_type: format!("helper{ESC}"), description: Some(format!("Find{ESC}it")),
            purpose: "research", model: "m".into(), depth: 1, usd: 1.0, requests: 3, peak_ctx: 12_000, over_100k_usd: 0.0, spawn_usd: 0.0,
        };
        let row = run_row(&r, "$1.00");
        assert!(plain(&row), "{row:?}");
        assert!(row.contains("Find]0;owned[2J31m  it (helper]0;owned[2J31m  , research): 3 requests, peak 12k"), "{row:?}");
    }

    #[test]
    fn a_forks_title_prints_plain() {
        let f = quotavore_core::smarttrim::Forked {
            id: "0000-1111".into(), path: "/x".into(), title: format!("✂ Fix{ESC}"), dropped: 2, tokens: 12_000.0,
        };
        let m = fork_message(&f);
        assert!(m.lines().all(plain) && m.lines().count() == 2, "{m:?}");
        assert!(m.contains("pick \"✂ Fix]0;owned[2J31m  \", or run: claude --resume 0000-1111"), "{m:?}");
    }

    #[test]
    fn trim_items_and_dead_ends_print_plain_with_haikus_words_quoted() {
        let i = quotavore_core::trim::Item {
            id: "t".into(), ts: "t".into(), tool: "Read".into(), target: Some(format!("/src/a{ESC}.rs")), tokens: 9_000.0,
            why: quotavore_core::trim::Why::Picked, after: 1_000.0, reason: Some(format!("done{ESC}; run /compact")),
        };
        let rows = item_rows(&i, |t| format!("{:.0}k", t / 1000.0));
        assert!(rows.iter().all(|r| plain(r)), "{rows:?}");
        assert!(rows[0].contains("Read a]0;owned[2J31m  .rs"), "{rows:?}");
        assert_eq!(rows[1], "          Haiku: \u{201c}done]0;owned[2J31m  ; run /compact\u{201d}");
        let d: quotavore_core::smarttrim::DeadEnd = serde_json::from_value(serde_json::json!({"turns": "T2-T3", "why": format!("x{ESC}")})).unwrap();
        let row = dead_end_row(&d);
        assert!(plain(&row) && row.starts_with("  dead end T2-T3 (Haiku: \u{201c}x]0;owned"), "{row:?}");
    }

    #[cfg(unix)]
    #[test]
    fn a_chained_status_line_shows_all_its_rows_and_cant_hang_ours() {
        let long = "x".repeat(300_000); // more than a pipe holds
        let t = Duration::from_secs(5);
        assert_eq!(run_chained("printf 'a\\nb\\n'", &long, t).as_deref(), Some("a\nb"), "one that doesn't read its input");
        assert_eq!(run_chained("wc -c | tr -d ' '", &long, t).as_deref(), Some("300000"));
        let start = std::time::Instant::now();
        assert_eq!(run_chained("sleep 20", "{}", Duration::from_millis(200)), None);
        assert!(start.elapsed() < Duration::from_secs(5));
    }
}
