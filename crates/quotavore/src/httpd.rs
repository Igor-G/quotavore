//! The hub's HTTP server: just enough HTTP/1.1 for Quotavore's own clients, with the limits a
//! server on a shared network needs.
//!
//! - Every connection has a deadline: the request head within 10 s, the whole body within 30 s.
//!   A client that stalls is dropped; it never holds anything up.
//! - At most 32 connections at once, and 4 from one address (an IPv6 address counts by its /64);
//!   more are closed straight away.
//! - At most 48 MiB of bodies are held at once, and 16 MiB from one address: past that, a
//!   request waits its turn by being refused (503) before its body is read. A body that arrives
//!   slower than 32 KiB/s after its first 5 s is cut off, so a trickle can't hold its share.
//! - The head is checked first (see `Handler::admit`): an unknown route, a stranger or a body
//!   over the limit is answered without reading the body.
//! - Requests are handled one at a time on one thread (it owns the database connection); that
//!   thread never touches a socket, so a slow client can't stop it.
//!
//! One request per connection (`Connection: close`). No chunked bodies: Quotavore's clients
//! always send a length.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const MAX_CONNS: usize = 32;
const MAX_PER_IP: usize = 4;
const HEAD_DEADLINE: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 10 });
const BODY_DEADLINE: Duration = Duration::from_secs(30);
const MAX_HEAD: usize = 16 * 1024;
const MAX_INFLIGHT: u64 = 48 * 1024 * 1024;
/// Of that, what one address (IPv6: one /64) may hold: one direct batch at its largest.
const MAX_INFLIGHT_PER_IP: u64 = 16 * 1024 * 1024;
/// After the first seconds of a body, the slowest it may arrive on average.
const MIN_RATE_AFTER: Duration = Duration::from_secs(5);
const MIN_RATE: u64 = 32 * 1024;

/// Body bytes being read or handled right now: in all, and by address.
static INFLIGHT: Mutex<(u64, Option<HashMap<IpAddr, u64>>)> = Mutex::new((0, None));

/// Takes `n` bytes of the in-flight allowance until dropped; None if there isn't room, in all or
/// for this address.
struct Reserved(u64, IpAddr);

impl Reserved {
    fn take(n: u64, who: IpAddr) -> Option<Self> {
        let mut g = INFLIGHT.lock().unwrap_or_else(|p| p.into_inner());
        let (all, by) = &mut *g;
        let by = by.get_or_insert_with(HashMap::new);
        let mine = by.get(&who).copied().unwrap_or(0);
        if all.checked_add(n)? > MAX_INFLIGHT || mine.checked_add(n)? > MAX_INFLIGHT_PER_IP {
            return None;
        }
        *all += n;
        by.insert(who, mine + n);
        Some(Reserved(n, who))
    }
}

impl Drop for Reserved {
    fn drop(&mut self) {
        let mut g = INFLIGHT.lock().unwrap_or_else(|p| p.into_inner());
        let (all, by) = &mut *g;
        *all = all.saturating_sub(self.0);
        if let Some(by) = by.as_mut() {
            if let Some(m) = by.get_mut(&self.1) {
                *m = m.saturating_sub(self.0);
                if *m == 0 {
                    by.remove(&self.1);
                }
            }
        }
    }
}

/// Who a connection counts against: its address, or for IPv6 its /64 (one home or server gets a
/// whole /64, so single addresses would cost a stranger nothing).
fn bucket(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => {
                let s = v6.segments();
                IpAddr::V6(std::net::Ipv6Addr::new(s[0], s[1], s[2], s[3], 0, 0, 0, 0))
            }
        },
        v4 => v4,
    }
}

/// A request's line and headers, before its body is read.
pub struct Head {
    pub method: String,
    pub path: String,
    headers: Vec<(String, String)>,
    pub remote: Option<SocketAddr>,
    length: u64,
}

impl Head {
    /// The body's length as announced (0 without one).
    pub fn length(&self) -> u64 {
        self.length
    }

    pub fn header(&self, name: &str) -> Option<String> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.clone())
    }
}

/// What the server asks of the hub.
pub trait Handler: Send + 'static {
    /// May this request send a body of its length? `Ok(limit)` to read it, or the answer to give
    /// instead (without reading).
    fn admit(&mut self, head: &Head) -> Result<u64, (u16, Vec<u8>)>;
    /// The answer to a request whose body was read.
    fn handle(&mut self, head: &Head, body: &[u8]) -> (u16, Vec<u8>);
}

enum Job {
    Admit(Arc<Head>, mpsc::Sender<Result<u64, (u16, Vec<u8>)>>),
    Handle(Arc<Head>, Vec<u8>, mpsc::Sender<(u16, Vec<u8>)>),
}

pub struct Server {
    stop: Arc<AtomicBool>,
    threads: Vec<std::thread::JoinHandle<()>>,
}

impl Server {
    pub fn start(bind: &str, port: u16, mut handler: impl Handler) -> std::io::Result<Server> {
        let listener = TcpListener::bind((bind, port))?;
        listener.set_nonblocking(true)?;
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel::<Job>();

        let s = stop.clone();
        let worker = std::thread::Builder::new().name("quotavore-hub".into()).spawn(move || loop {
            match rx.recv_timeout(Duration::from_millis(200)) {
                Ok(Job::Admit(h, back)) => {
                    let _ = back.send(handler.admit(&h));
                }
                Ok(Job::Handle(h, body, back)) => {
                    let _ = back.send(handler.handle(&h, &body));
                }
                Err(mpsc::RecvTimeoutError::Timeout) if !s.load(Ordering::Relaxed) => {}
                Err(_) => return,
            }
        })?;

        let s = stop.clone();
        let open: Arc<Mutex<HashMap<IpAddr, usize>>> = Arc::default();
        let acceptor = std::thread::Builder::new().name("quotavore-hub-accept".into()).spawn(move || {
            while !s.load(Ordering::Relaxed) {
                let (sock, addr) = match listener.accept() {
                    Ok(c) => c,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(50));
                        continue;
                    }
                    Err(_) => {
                        std::thread::sleep(Duration::from_millis(50));
                        continue;
                    }
                };
                // over the limits: close it before reading anything
                let who = bucket(addr.ip());
                {
                    let mut o = open.lock().unwrap_or_else(|p| p.into_inner());
                    let total: usize = o.values().sum();
                    if total >= MAX_CONNS || o.get(&who).copied().unwrap_or(0) >= MAX_PER_IP {
                        continue;
                    }
                    *o.entry(who).or_insert(0) += 1;
                }
                let give_back = move |slots: &Mutex<HashMap<IpAddr, usize>>| {
                    let mut o = slots.lock().unwrap_or_else(|p| p.into_inner());
                    if let Some(n) = o.get_mut(&who) {
                        *n = n.saturating_sub(1);
                        if *n == 0 {
                            o.remove(&who);
                        }
                    }
                };
                let (tx, slots) = (tx.clone(), open.clone());
                let spawned = std::thread::Builder::new().name("quotavore-hub-conn".into()).spawn(move || {
                    let _ = serve(sock, addr, &tx);
                    give_back(&slots);
                });
                if spawned.is_err() {
                    // no thread to be had: give the slot back and drop the connection
                    give_back(&open);
                }
            }
        })?;
        Ok(Server { stop, threads: vec![acceptor, worker] })
    }

    /// Stop listening and handling. Connections still open finish on their own (they can't reach
    /// the handler any more).
    pub fn stop(mut self) {
        self.stop.store(true, Ordering::Relaxed);
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

/// One connection: read the head, ask whether to read the body, read it, answer.
fn serve(sock: TcpStream, addr: SocketAddr, jobs: &mpsc::Sender<Job>) -> std::io::Result<()> {
    sock.set_nonblocking(false)?;
    sock.set_nodelay(true)?;
    sock.set_write_timeout(Some(Duration::from_secs(10)))?;
    let started = Instant::now();
    let mut out = sock.try_clone()?;
    let mut r = BufReader::new(sock);

    let head = match read_head(&mut r, addr, started) {
        Ok(h) => Arc::new(h),
        Err(code) => return respond(&mut out, code, b""),
    };
    let (back, answer) = mpsc::channel();
    if jobs.send(Job::Admit(head.clone(), back)).is_err() {
        return Ok(());
    }
    let limit = match answer.recv() {
        Ok(Ok(limit)) => limit,
        Ok(Err((code, body))) => return respond(&mut out, code, &body),
        Err(_) => return Ok(()),
    };
    if head.length > limit {
        return respond(&mut out, 413, b"too large");
    }
    // room for it among the bodies held right now (in all, and from this address), or try again later
    let Some(_held) = Reserved::take(head.length, bucket(addr.ip())) else { return respond(&mut out, 503, b"busy; try again shortly") };
    if head.header("expect").is_some_and(|e| e.eq_ignore_ascii_case("100-continue")) {
        out.write_all(b"HTTP/1.1 100 Continue\r\n\r\n")?;
    }
    let mut body = vec![0u8; head.length as usize];
    let deadline = started + HEAD_DEADLINE + BODY_DEADLINE;
    let body_started = Instant::now();
    let mut got = 0;
    while got < body.len() {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() || too_slow(got as u64, body_started.elapsed()) {
            return respond(&mut out, 408, b"");
        }
        r.get_ref().set_read_timeout(Some(left.min(Duration::from_secs(10))))?;
        match r.read(&mut body[got..]) {
            Ok(0) => return Ok(()),
            Ok(n) => got += n,
            Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {
                return respond(&mut out, 408, b"")
            }
            Err(e) => return Err(e),
        }
    }
    let (back, answer) = mpsc::channel();
    if jobs.send(Job::Handle(head, body, back)).is_err() {
        return Ok(());
    }
    match answer.recv() {
        Ok((code, body)) => respond(&mut out, code, &body),
        Err(_) => Ok(()),
    }
}

/// Has a body arrived too slowly (after its first seconds) to keep holding its share?
fn too_slow(got: u64, spent: Duration) -> bool {
    spent > MIN_RATE_AFTER && (got as u128) < MIN_RATE as u128 * spent.as_millis() / 1000
}

/// The request line and headers, within the head deadline and size. An HTTP status on failure.
fn read_head(r: &mut BufReader<TcpStream>, addr: SocketAddr, started: Instant) -> Result<Head, u16> {
    let mut lines: Vec<String> = Vec::new();
    let mut size = 0;
    loop {
        // one line, read piece by piece: the deadline is checked before every read, and each read
        // waits only for what's left of it, so trickling a byte at a time doesn't stretch it
        let mut line = Vec::new();
        while !line.ends_with(b"\n") {
            let left = (started + HEAD_DEADLINE).saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(408);
            }
            r.get_ref().set_read_timeout(Some(left)).map_err(|_| 400u16)?;
            let buf = r.fill_buf().map_err(|e| {
                if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) { 408u16 } else { 400 }
            })?;
            if buf.is_empty() {
                return Err(400);
            }
            let n = buf.iter().position(|&b| b == b'\n').map_or(buf.len(), |i| i + 1).min(MAX_HEAD + 1 - size);
            line.extend_from_slice(&buf[..n]);
            r.consume(n);
            size += n;
            if size > MAX_HEAD {
                return Err(431);
            }
        }
        let line = String::from_utf8(line).map_err(|_| 400u16)?;
        let line = line.trim_end_matches(['\r', '\n']).to_owned();
        if line.is_empty() {
            if lines.is_empty() {
                continue; // a stray blank line before the request line is allowed
            }
            break;
        }
        lines.push(line);
    }
    let mut first = lines[0].split(' ');
    let (Some(method), Some(path), Some(version)) = (first.next(), first.next(), first.next()) else { return Err(400) };
    if !version.starts_with("HTTP/1.") || first.next().is_some() {
        return Err(400);
    }
    let mut headers = Vec::new();
    for l in &lines[1..] {
        let Some((k, v)) = l.split_once(':') else { return Err(400) };
        headers.push((k.trim().to_owned(), v.trim().to_owned()));
    }
    let get = |n: &str| headers.iter().find(|(k, _): &&(String, String)| k.eq_ignore_ascii_case(n)).map(|(_, v)| v.as_str());
    if get("transfer-encoding").is_some() {
        return Err(411); // a length is required
    }
    let length = match get("content-length") {
        Some(v) => v.parse::<u64>().map_err(|_| 400u16)?,
        None => 0,
    };
    Ok(Head { method: method.to_owned(), path: path.to_owned(), headers, remote: Some(addr), length })
}

fn respond(out: &mut TcpStream, code: u16, body: &[u8]) -> std::io::Result<()> {
    let reason = match code {
        200 => "OK",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        408 => "Request Timeout",
        409 => "Conflict",
        411 => "Length Required",
        413 => "Payload Too Large",
        429 => "Too Many Requests",
        503 => "Service Unavailable",
        431 => "Request Header Fields Too Large",
        500 => "Internal Server Error",
        _ => "",
    };
    let head = format!("HTTP/1.1 {code} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
    out.write_all(head.as_bytes())?;
    out.write_all(body)?;
    out.flush()?;
    let _ = out.shutdown(std::net::Shutdown::Write);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    struct Echo;
    impl Handler for Echo {
        fn admit(&mut self, h: &Head) -> Result<u64, (u16, Vec<u8>)> {
            match (h.method.as_str(), h.path.as_str()) {
                ("GET", "/ok") => Ok(0),
                ("POST", "/in") if h.header("x-key").as_deref() == Some("yes") => Ok(1024),
                ("POST", "/in") => Err((403, b"who are you".to_vec())),
                _ => Err((404, vec![])),
            }
        }
        fn handle(&mut self, h: &Head, body: &[u8]) -> (u16, Vec<u8>) {
            (200, format!("{} {} {}", h.method, h.path, body.len()).into_bytes())
        }
    }

    fn ask(port: u16, raw: &[u8]) -> String {
        let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        s.write_all(raw).unwrap();
        let mut out = String::new();
        let _ = s.read_to_string(&mut out);
        out
    }

    fn start() -> (Server, u16) {
        let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        (Server::start("127.0.0.1", port, Echo).unwrap(), port)
    }

    #[test]
    fn answers_routes_and_refuses_strangers_without_reading() {
        let (srv, port) = start();
        assert!(ask(port, b"GET /ok HTTP/1.1\r\nHost: x\r\n\r\n").starts_with("HTTP/1.1 200 OK"));
        let r = ask(port, b"POST /in HTTP/1.1\r\nx-key: yes\r\nContent-Length: 5\r\n\r\nhello");
        assert!(r.starts_with("HTTP/1.1 200") && r.ends_with("POST /in 5"), "{r}");
        // a stranger with a big body that never arrives: refused at once, nothing read
        assert!(ask(port, b"POST /in HTTP/1.1\r\nContent-Length: 100000\r\n\r\n").starts_with("HTTP/1.1 403"));
        assert!(ask(port, b"PUT /anything HTTP/1.1\r\nContent-Length: 100000\r\n\r\n").starts_with("HTTP/1.1 404"));
        assert!(ask(port, b"POST /in HTTP/1.1\r\nx-key: yes\r\nContent-Length: 5000\r\n\r\n").starts_with("HTTP/1.1 413"));
        assert!(ask(port, b"POST /in HTTP/1.1\r\nx-key: yes\r\nTransfer-Encoding: chunked\r\n\r\n").starts_with("HTTP/1.1 411"));
        srv.stop();
    }

    #[test]
    fn a_stalled_client_holds_nothing_up() {
        let (srv, port) = start();
        // admitted, promises a body, sends none, keeps the connection open
        let mut stalled = TcpStream::connect(("127.0.0.1", port)).unwrap();
        stalled.write_all(b"POST /in HTTP/1.1\r\nx-key: yes\r\nContent-Length: 1000\r\n\r\n").unwrap();
        // and one that never finishes its head
        let mut slow = TcpStream::connect(("127.0.0.1", port)).unwrap();
        slow.write_all(b"GET /ok HTTP/1.1\r\n").unwrap();
        std::thread::sleep(Duration::from_millis(200));
        let t = Instant::now();
        assert!(ask(port, b"GET /ok HTTP/1.1\r\n\r\n").starts_with("HTTP/1.1 200"));
        assert!(t.elapsed() < Duration::from_secs(2), "the server waited on a stalled client");
        drop((stalled, slow));
        srv.stop();
    }

    #[test]
    fn trickling_the_head_doesnt_stretch_its_deadline() {
        let (srv, port) = start();
        let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.set_read_timeout(Some(Duration::from_millis(50))).unwrap();
        let t = Instant::now();
        let mut out = Vec::new();
        // a byte every 200 ms, never a line end: cut off at the 1 s deadline (10 s outside tests)
        while t.elapsed() < Duration::from_secs(4) {
            if s.write_all(b"G").is_err() {
                break;
            }
            let mut buf = [0u8; 256];
            match s.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    out.extend_from_slice(&buf[..n]);
                    break;
                }
                Err(_) => std::thread::sleep(Duration::from_millis(150)),
            }
        }
        assert!(t.elapsed() < Duration::from_secs(3), "the head deadline was stretched");
        assert!(out.is_empty() || out.starts_with(b"HTTP/1.1 408"), "{}", String::from_utf8_lossy(&out));
        srv.stop();
    }

    #[test]
    fn counts_ipv6_by_its_64_and_holds_a_bounded_amount_of_bodies() {
        let a: IpAddr = "2001:db8:1:2::1".parse().unwrap();
        let b: IpAddr = "2001:db8:1:2:ffff::9".parse().unwrap();
        let c: IpAddr = "2001:db8:1:3::1".parse().unwrap();
        assert_eq!(bucket(a), bucket(b));
        assert_ne!(bucket(a), bucket(c));
        assert_eq!(bucket("::ffff:192.0.2.1".parse().unwrap()), "192.0.2.1".parse::<IpAddr>().unwrap());
        // (other tests hold a few bytes now and then, from 127.0.0.1)
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        assert!(Reserved::take(MAX_INFLIGHT + 1, ip("192.0.2.1")).is_none());
        assert!(Reserved::take(u64::MAX, ip("192.0.2.1")).is_none(), "no overflow");
        // one address holds at most its share; others still get theirs
        let a = Reserved::take(MAX_INFLIGHT_PER_IP, ip("192.0.2.1")).expect("room");
        assert!(Reserved::take(1024, ip("192.0.2.1")).is_none(), "this address holds its share");
        let b = Reserved::take(MAX_INFLIGHT_PER_IP, ip("192.0.2.2")).expect("room for another address");
        assert!(Reserved::take(1024 * 1024, ip("192.0.2.3")).is_some());
        drop(a);
        assert!(Reserved::take(1024, ip("192.0.2.1")).is_some(), "given back when done");
        drop(b);
        // a trickle loses its share after the first seconds; a steady body keeps it
        assert!(!too_slow(0, Duration::from_secs(4)));
        assert!(too_slow(100 * 1024, Duration::from_secs(10)));
        assert!(!too_slow(400 * 1024, Duration::from_secs(10)));
    }

    #[test]
    fn caps_connections_per_address() {
        let (srv, port) = start();
        let held: Vec<TcpStream> = (0..MAX_PER_IP).map(|_| {
            let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
            s.write_all(b"GET /ok HTTP/1.1\r\n").unwrap();
            s
        }).collect();
        std::thread::sleep(Duration::from_millis(300));
        // the next one from the same address is closed without an answer
        assert_eq!(ask(port, b"GET /ok HTTP/1.1\r\n\r\n"), "");
        drop(held);
        std::thread::sleep(Duration::from_millis(300));
        assert!(ask(port, b"GET /ok HTTP/1.1\r\n\r\n").starts_with("HTTP/1.1 200"));
        srv.stop();
    }
}
