//! Inside the agent: keep the configured reverse SSH tunnels open (see
//! `tokenhog_core::remote`). Restarts with backoff, records state for doctor/app.

use std::fs::File;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use tokenhog_core::remote::{self, Tunnel, TunnelStatus};
use tokenhog_core::{net, paths};

struct Running {
    t: Tunnel,
    child: Option<Child>,
    started: Instant,
    next_try: Instant,
    backoff: u64,
    status: TunnelStatus,
    log: std::path::PathBuf,
}

pub struct Supervisor {
    hub_port: u16,
    tunnels: Vec<Running>,
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

fn pids_path() -> std::path::PathBuf {
    paths::tokenhog_home().join("tunnels.pids")
}

/// A previous agent killed without cleanup (kill -9, crash) leaves its ssh children
/// holding the remote port. Stop them before starting ours; only processes whose
/// command line is still one of our tunnels, so a recycled pid is never touched.
fn reap_orphans() {
    let Ok(s) = std::fs::read_to_string(pids_path()) else { return };
    for pid in s.split_whitespace().filter(|p| p.chars().all(|c| c.is_ascii_digit())) {
        #[cfg(unix)]
        {
            let args = Command::new("ps").args(["-p", pid, "-o", "args="]).output().ok()
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned()).unwrap_or_default();
            if args.contains("ssh") && args.contains("ExitOnForwardFailure=yes") && args.contains("-R 127.0.0.1:") {
                let _ = Command::new("kill").arg(pid).status();
            }
        }
        #[cfg(windows)]
        let _ = pid;
    }
    let _ = std::fs::remove_file(pids_path());
}

impl Supervisor {
    pub fn from_config(cfg: &serde_json::Value) -> Option<Self> {
        reap_orphans();
        let hub_port = net::hub_port(cfg)?;
        let list = remote::tunnels(cfg);
        if list.is_empty() {
            return None;
        }
        if !net::which("ssh") {
            eprintln!("tokenhog agent: tunnels configured but ssh isn't installed");
            return None;
        }
        let tunnels = list
            .into_iter()
            .map(|t| {
                let safe = net::sanitize_name(&t.ssh.replace('@', "_"));
                Running {
                    status: TunnelStatus { ssh: t.ssh.clone(), remote_port: t.remote_port, state: "connecting".into(), since: now(), error: None },
                    log: paths::tokenhog_home().join(format!("tunnel-{safe}.log")),
                    t,
                    child: None,
                    started: Instant::now(),
                    next_try: Instant::now(),
                    backoff: 0,
                }
            })
            .collect();
        Some(Self { hub_port, tunnels })
    }

    pub fn tick(&mut self) {
        let mut changed = false;
        for r in &mut self.tunnels {
            if let Some(c) = r.child.as_mut() {
                match c.try_wait() {
                    Ok(None) => {
                        // ExitOnForwardFailure: still running after a few seconds means the forward is in place
                        if r.status.state != "up" && r.started.elapsed() >= Duration::from_secs(5) {
                            r.status = TunnelStatus { state: "up".into(), since: now(), error: None, ..r.status.clone() };
                            r.backoff = 0;
                            eprintln!("tokenhog agent: tunnel to {} is up", r.t.ssh);
                            changed = true;
                        }
                        continue;
                    }
                    Ok(Some(_)) | Err(_) => {
                        r.child = None;
                        let err = std::fs::read_to_string(&r.log).unwrap_or_default();
                        let msg = remote::explain_ssh(&err, &r.t.ssh);
                        r.backoff = (r.backoff * 2).clamp(5, 300);
                        r.next_try = Instant::now() + Duration::from_secs(r.backoff);
                        if r.status.error.as_deref() != Some(&msg) {
                            eprintln!("tokenhog agent: tunnel to {} dropped ({msg}); retrying in {}s", r.t.ssh, r.backoff);
                        }
                        r.status = TunnelStatus { state: "down".into(), since: now(), error: Some(msg), ..r.status.clone() };
                        changed = true;
                    }
                }
            }
            if r.child.is_none() && Instant::now() >= r.next_try {
                let stderr = File::create(&r.log).map(Stdio::from).unwrap_or_else(|_| Stdio::null());
                match Command::new("ssh").args(remote::tunnel_args(&r.t, self.hub_port)).stdin(Stdio::null())
                    .stdout(Stdio::null()).stderr(stderr).spawn()
                {
                    Ok(c) => {
                        r.child = Some(c);
                        r.started = Instant::now();
                        if r.status.state != "down" {
                            r.status.state = "connecting".into();
                        }
                    }
                    Err(e) => {
                        r.status.error = Some(format!("could not start ssh: {e}"));
                        r.next_try = Instant::now() + Duration::from_secs(300);
                    }
                }
                changed = true;
            }
        }
        if changed {
            let pids: Vec<String> = self.tunnels.iter().filter_map(|r| r.child.as_ref().map(|c| c.id().to_string())).collect();
            let _ = std::fs::write(pids_path(), pids.join(" "));
            let all: Vec<&TunnelStatus> = self.tunnels.iter().map(|r| &r.status).collect();
            if let Ok(b) = serde_json::to_vec_pretty(&all) {
                let _ = std::fs::write(remote::status_path(), b);
            }
        }
    }
}

impl Drop for Supervisor {
    fn drop(&mut self) {
        for r in &mut self.tunnels {
            if let Some(c) = r.child.as_mut() {
                let _ = c.kill();
            }
        }
    }
}

// ---- the public tunnel (`tokenhog hub expose`) ------------------------------------------

use tokenhog_core::expose::{self, Expose, Status};

fn expose_pid_path() -> std::path::PathBuf {
    paths::tokenhog_home().join("expose.pid")
}

fn write_status(s: &Status) {
    if let Ok(b) = serde_json::to_vec_pretty(s) {
        let _ = std::fs::write(expose::status_path(), b);
    }
}

/// A tool left running by an agent that died without cleanup would hold the account's
/// tunnel (ngrok allows one per free account). Only a process still running our command.
fn reap_expose_orphan(e: &Expose, port: u16) {
    let Ok(pid) = std::fs::read_to_string(expose_pid_path()) else { return };
    let pid = pid.trim();
    #[cfg(unix)]
    if pid.chars().all(|c| c.is_ascii_digit()) && !pid.is_empty() {
        let args = Command::new("ps").args(["-p", pid, "-o", "args="]).output().ok()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned()).unwrap_or_default();
        // any of our tools' command lines: the tool may have been switched while the agent was down
        let _ = e;
        let to_hub = args.contains(&format!("127.0.0.1:{port}")) || args.contains(&format!("local {port}"));
        if to_hub && expose::TOOLS.iter().any(|t| args.contains(t)) {
            let _ = Command::new("kill").arg(pid).status();
        }
    }
    #[cfg(windows)]
    let _ = pid;
    let _ = std::fs::remove_file(expose_pid_path());
}

pub struct ExposeSup {
    e: Expose,
    port: u16,
    child: Option<Child>,
    started: Instant,
    next_try: Instant,
    backoff: u64,
    status: Status,
    log: std::path::PathBuf,
}

impl ExposeSup {
    pub fn from_config(cfg: &serde_json::Value) -> Option<Self> {
        let e = expose::from_config(cfg)?;
        let port = net::hub_port(cfg)?;
        if e.tool == "url" {
            write_status(&Status { tool: e.tool.clone(), state: "up".into(), url: e.url.clone(), since: now(), error: None });
            return None;
        }
        reap_expose_orphan(&e, port);
        if !net::which(&e.tool) {
            let msg = format!("{} isn't installed. {}", e.tool, expose::install_hint(&e.tool));
            eprintln!("tokenhog agent: public tunnel: {msg}");
            write_status(&Status { tool: e.tool.clone(), state: "down".into(), url: None, since: now(), error: Some(msg) });
            return None;
        }
        Some(Self {
            status: Status { tool: e.tool.clone(), state: "starting".into(), url: None, since: now(), error: None },
            log: paths::tokenhog_home().join("expose.log"),
            e,
            port,
            child: None,
            started: Instant::now(),
            next_try: Instant::now(),
            backoff: 0,
        })
    }

    pub fn tick(&mut self) {
        if let Some(c) = self.child.as_mut() {
            match c.try_wait() {
                Ok(None) => {
                    if self.status.state != "up" {
                        let log = std::fs::read_to_string(&self.log).unwrap_or_default();
                        if let Some(url) = expose::find_url(&self.e.tool, &log) {
                            eprintln!("tokenhog agent: public tunnel up at {url}");
                            expose::pin(&url);
                            self.status = Status { tool: self.e.tool.clone(), state: "up".into(), url: Some(url), since: now(), error: None };
                            self.backoff = 0;
                            write_status(&self.status);
                        }
                    } else if std::fs::metadata(&self.log).map(|m| m.len()).unwrap_or(0) > 1 << 20 {
                        // the tool logs every connection; it writes in append mode, so this just rewinds it
                        if let Ok(f) = std::fs::OpenOptions::new().write(true).open(&self.log) {
                            let _ = f.set_len(0);
                        }
                    }
                    return;
                }
                Ok(Some(_)) | Err(_) => {
                    self.child = None;
                    let log = std::fs::read_to_string(&self.log).unwrap_or_default();
                    let msg = expose::explain(&self.e.tool, &log);
                    self.backoff = (self.backoff * 2).clamp(5, 300);
                    self.next_try = Instant::now() + Duration::from_secs(self.backoff);
                    if self.status.error.as_deref() != Some(&msg) {
                        eprintln!("tokenhog agent: public tunnel ({}) stopped: {msg}; retrying in {}s", self.e.tool, self.backoff);
                    }
                    // bore lost its pinned port: ask for any port next time
                    if self.e.tool == "bore" && msg.contains("pinned port") {
                        self.e.port = None;
                    }
                    self.status = Status { tool: self.e.tool.clone(), state: "down".into(), url: None, since: now(), error: Some(msg) };
                    write_status(&self.status);
                    let _ = std::fs::remove_file(expose_pid_path());
                }
            }
        }
        if self.child.is_none() && Instant::now() >= self.next_try {
            let Some(argv) = expose::command(&self.e, self.port) else { return };
            let out = std::fs::OpenOptions::new().create(true).append(true).open(&self.log).and_then(|f| {
                f.set_len(0)?;
                Ok(f)
            });
            let (o, e) = match out {
                Ok(f) => (f.try_clone().map(Stdio::from).unwrap_or_else(|_| Stdio::null()), Stdio::from(f)),
                Err(_) => (Stdio::null(), Stdio::null()),
            };
            match Command::new(&argv[0]).args(&argv[1..]).stdin(Stdio::null()).stdout(o).stderr(e).spawn() {
                Ok(c) => {
                    let _ = std::fs::write(expose_pid_path(), c.id().to_string());
                    self.child = Some(c);
                    self.started = Instant::now();
                    if self.status.state != "down" {
                        self.status.state = "starting".into();
                        write_status(&self.status);
                    }
                }
                Err(err) => {
                    self.status.error = Some(format!("could not start {}: {err}", self.e.tool));
                    self.status.state = "down".into();
                    write_status(&self.status);
                    self.next_try = Instant::now() + Duration::from_secs(300);
                }
            }
        }
    }
}

impl Drop for ExposeSup {
    fn drop(&mut self) {
        if let Some(c) = self.child.as_mut() {
            let _ = c.kill();
            let _ = c.wait();
        }
        let _ = std::fs::remove_file(expose_pid_path());
    }
}
