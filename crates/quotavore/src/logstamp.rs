//! The time in front of each line the agent writes to its log. launchd sends the agent's stderr
//! straight to `agent.log`, with no times, so a log could say what went wrong but not when.

/// Puts the time in front of every line written to stderr from now on, until the guard drops.
/// Does nothing on a terminal, or when systemd's journal (which has its own times) takes the lines.
#[cfg(unix)]
pub fn start() -> Option<Guard> {
    use std::io::{BufRead, IsTerminal, Write};
    use std::os::fd::{AsRawFd, FromRawFd};
    if std::io::stderr().is_terminal() || std::env::var_os("JOURNAL_STREAM").is_some() {
        return None;
    }
    let (reader, writer) = std::io::pipe().ok()?;
    // SAFETY: plain file descriptor calls; `log` is ours alone from here on
    let log = unsafe { libc::dup(2) };
    if log < 0 {
        return None;
    }
    if unsafe { libc::dup2(writer.as_raw_fd(), 2) } < 0 {
        unsafe { libc::close(log) };
        return None;
    }
    drop(writer); // stderr is the pipe's write end now
    LOG.store(log, std::sync::atomic::Ordering::SeqCst);
    // a panic aborts the process before the thread below could write it: straight to the log
    std::panic::set_hook(Box::new(|info| {
        let fd = LOG.load(std::sync::atomic::Ordering::SeqCst);
        if fd >= 0 {
            let line = format!("{} {info}\n", stamp());
            unsafe { libc::write(fd, line.as_ptr().cast(), line.len()) };
        }
    }));
    let mut out = unsafe { std::fs::File::from_raw_fd(libc::dup(log)) };
    let t = std::thread::Builder::new().name("quotavore-log".into()).spawn(move || {
        for line in std::io::BufReader::new(reader).lines() {
            let Ok(l) = line else { break };
            let _ = writeln!(out, "{} {l}", stamp());
        }
    }).ok()?;
    Some(Guard { log, thread: Some(t) })
}

#[cfg(not(unix))]
pub fn start() -> Option<Guard> {
    None
}

#[cfg(unix)]
static LOG: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

fn stamp() -> String {
    chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string()
}

/// Dropping it writes out what's still in the pipe and points stderr back at the log.
pub struct Guard {
    #[cfg(unix)]
    log: i32,
    #[cfg(unix)]
    thread: Option<std::thread::JoinHandle<()>>,
}

#[cfg(unix)]
impl Drop for Guard {
    fn drop(&mut self) {
        // the pipe's last write end goes, so the thread reads to the end and stops
        unsafe { libc::dup2(self.log, 2) };
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        LOG.store(-1, std::sync::atomic::Ordering::SeqCst);
        unsafe { libc::close(self.log) };
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn stamps_look_like_a_date_and_time() {
        let s = super::stamp();
        assert_eq!(s.len(), 19, "{s}");
        assert!(chrono::NaiveDateTime::parse_from_str(&s, "%Y-%m-%d %H:%M:%S").is_ok(), "{s}");
    }
}
