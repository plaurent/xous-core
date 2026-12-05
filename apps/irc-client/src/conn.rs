//! The IRC connection: one background thread that owns the socket.
//!
//! IRC is a single long-lived, full-duplex TCP stream (TLS on 6697). A rustls
//! stream can't be split between a reader and a writer thread, so one thread
//! does both: it reads with a short timeout ([`POLL`]) and, between reads,
//! flushes whatever lines the UI has queued in the shared outbox. Received lines
//! go into a shared event queue and the UI is woken with `AppOp::Net` — once per
//! batch, not once per line, so a MOTD or NAMES burst costs a single wake-up.
//!
//! The thread answers server `PING`s itself, so the connection stays up even
//! while the UI thread is blocked in a modal dialog.
//!
//! It also keeps the link busy with its own `PING` every [`IDLE_PING`] of
//! silence. That is not optional: services/net passes the connect timeout to
//! smoltcp's `set_timeout()`, and smoltcp then closes the socket once
//! [`CONNECT_TIMEOUT`] passes without *any* packet from the server — idle or not
//! (`remote_last_ts` is only refreshed by incoming packets). An idle IRC
//! connection is silent for minutes between server pings, so without our own
//! traffic the local stack drops it, and the next read sees a bare EOF (rustls:
//! "peer closed connection without sending TLS close_notify"). Each of our
//! pings draws at least a TCP ACK and a `PONG`, which resets that timer; a link
//! that really is dead still gets dropped within [`CONNECT_TIMEOUT`].
//!
//! When TLS is enabled the server's certificate chain must be trusted first
//! (the Precursor ships with no root CAs): [`ensure_trusted`] probes the chain
//! and, if nothing offered is trusted yet, shows the trust-on-first-use modal,
//! exactly as apps/ollama-client and apps/mail do.

use std::collections::VecDeque;
use std::io::{ErrorKind, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use num_traits::ToPrimitive;

use crate::AppOp;
use crate::config::Config;

/// How long a read waits for data before checking the outbox again. This is the
/// worst-case delay before a typed message goes out.
const POLL: Duration = Duration::from_millis(250);
/// Connect timeout — and, per the module docs, how long the network stack lets
/// the connection go without receiving anything before it closes it.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(60);
/// Read timeout while the TLS handshake runs (before the short poll applies).
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);
/// Send our own `PING` after this long without hearing from the server, and
/// again every time this much more passes. Must stay well under
/// [`CONNECT_TIMEOUT`] so a reply always lands in time (see the module docs).
const IDLE_PING: Duration = Duration::from_secs(25);
/// Give up on a server whose TCP stack still answers but whose IRC side has
/// sent nothing (not even a `PONG`) for this long.
const DEAD_AFTER: Duration = Duration::from_secs(150);
/// A line longer than this without a newline is garbage; drop it.
const MAX_LINE: usize = 16 * 1024;

/// Something that happened on the connection, for the UI thread.
pub enum Event {
    /// Progress text while connecting (TLS check, DNS, TCP).
    Status(String),
    /// The socket (and TLS session) is up; registration can start.
    Connected,
    /// One protocol line from the server (without the CRLF). `PING`s are
    /// answered here and not passed on.
    Line(String),
    /// The connection has ended: `None` if we closed it, else why it failed.
    Closed(Option<String>),
}

struct Shared {
    events: VecDeque<Event>,
    outbox: VecDeque<String>,
    /// close the connection once the outbox has been flushed
    stop: bool,
    /// a wake-up is already on its way to the UI; don't send another
    notified: bool,
}

/// Handle to a running connection thread. Each connection has its own shared
/// state, so a thread that is still winding down can't disturb its successor.
pub struct Connection {
    shared: Arc<Mutex<Shared>>,
}

impl Connection {
    /// Start connecting to the configured server on a new thread.
    pub fn start(config: &Config, cid: xous::CID) -> Connection {
        let shared = Arc::new(Mutex::new(Shared {
            events: VecDeque::new(),
            outbox: VecDeque::new(),
            stop: false,
            notified: false,
        }));
        let config = config.clone();
        let s = Arc::clone(&shared);
        std::thread::Builder::new()
            .stack_size(256 * 1024) // rustls is stack-hungry
            .spawn(move || {
                let result = run(&s, &config, cid);
                if let Err(ref e) = result {
                    log::warn!("irc connection ended: {}", e);
                }
                push(&s, cid, Event::Closed(result.err()));
            })
            .expect("couldn't start the IRC connection thread");
        Connection { shared }
    }

    /// Queue a protocol line (without CRLF) to be sent.
    pub fn send(&self, line: &str) {
        log::debug!("irc >> {}", line);
        self.shared.lock().unwrap().outbox.push_back(line.to_string());
    }

    /// Flush anything queued (e.g. a `QUIT`), then close.
    pub fn close(&self) { self.shared.lock().unwrap().stop = true; }

    /// Take every event that has arrived since the last call.
    pub fn drain(&self) -> Vec<Event> {
        let mut s = self.shared.lock().unwrap();
        s.notified = false;
        s.events.drain(..).collect()
    }
}

fn push(shared: &Arc<Mutex<Shared>>, cid: xous::CID, ev: Event) {
    let wake = {
        let mut s = shared.lock().unwrap();
        s.events.push_back(ev);
        !std::mem::replace(&mut s.notified, true)
    };
    if wake {
        xous::send_message(cid, xous::Message::new_scalar(AppOp::Net.to_usize().unwrap(), 0, 0, 0, 0)).ok();
    }
}

/// Either a plain socket or a TLS session on one.
enum Stream {
    Plain(TcpStream),
    Tls(Box<rustls::StreamOwned<rustls::ClientConnection, TcpStream>>),
}

impl Stream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Stream::Plain(s) => s.read(buf),
            Stream::Tls(s) => s.read(buf),
        }
    }

    fn write_all(&mut self, buf: &[u8]) -> std::io::Result<()> {
        match self {
            Stream::Plain(s) => s.write_all(buf).and_then(|_| s.flush()),
            Stream::Tls(s) => s.write_all(buf).and_then(|_| s.flush()),
        }
    }
}

fn run(shared: &Arc<Mutex<Shared>>, config: &Config, cid: xous::CID) -> Result<(), String> {
    let host = config.host.trim().to_string();
    let port = config.port;

    if config.use_tls {
        push(shared, cid, Event::Status(format!("Checking the certificate of {}…", host)));
        ensure_trusted(&host, port)?;
    }
    if shared.lock().unwrap().stop {
        return Ok(());
    }

    push(shared, cid, Event::Status(format!("Looking up {}…", host)));
    let addr = (host.as_str(), port)
        .to_socket_addrs()
        .map_err(|e| format!("Couldn't look up {}: {}. Is Wi-Fi connected?", host, e))?
        .next()
        .ok_or_else(|| format!("{} has no address.", host))?;

    push(shared, cid, Event::Status(format!("Connecting to {}:{}…", host, port)));
    let sock = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT)
        .map_err(|e| format!("Couldn't connect to {}:{} ({}).", host, port, e))?;
    sock.set_nodelay(true).ok();

    let mut stream = if config.use_tls {
        sock.set_read_timeout(Some(HANDSHAKE_TIMEOUT)).ok();
        let mut tls = tls::Tls::new()
            .stream_owned(&host, sock)
            .map_err(|e| format!("Couldn't set up TLS for {}: {}", host, e))?;
        // Finish the handshake now, with a generous timeout. Once the short poll
        // timeout applies, a handshake interrupted by it would surface as a
        // spurious error from `write_all`.
        while tls.conn.is_handshaking() {
            tls.conn.complete_io(&mut tls.sock).map_err(|e| {
                format!(
                    "TLS handshake with {}:{} failed ({}).\n\nIf the device clock is unset, \
                     valid certificates look \"not valid yet\" — set the time and retry. If \
                     the server isn't using TLS on this port, turn TLS off under F1.",
                    host, port, e
                )
            })?;
        }
        tls.sock.set_read_timeout(Some(POLL)).ok();
        Stream::Tls(Box::new(tls))
    } else {
        sock.set_read_timeout(Some(POLL)).ok();
        Stream::Plain(sock)
    };
    push(shared, cid, Event::Connected);

    let mut rx: Vec<u8> = Vec::new();
    let mut buf = [0u8; 2048];
    let mut last_rx = Instant::now();
    let mut last_ping = Instant::now();
    loop {
        let (out, stop) = {
            let mut s = shared.lock().unwrap();
            (s.outbox.drain(..).collect::<Vec<_>>(), s.stop)
        };
        if !out.is_empty() {
            let mut bytes = Vec::new();
            for line in out {
                bytes.extend_from_slice(line.as_bytes());
                bytes.extend_from_slice(b"\r\n");
            }
            stream.write_all(&bytes).map_err(|e| format!("Lost the connection ({}).", e))?;
        }
        if stop {
            return Ok(());
        }

        match stream.read(&mut buf) {
            Ok(0) => return Err(String::from("The server closed the connection.")),
            Ok(n) => {
                last_rx = Instant::now();
                rx.extend_from_slice(&buf[..n]);
                let mut lines = Vec::new();
                while let Some(pos) = rx.iter().position(|&b| b == b'\n') {
                    let raw: Vec<u8> = rx.drain(..=pos).collect();
                    let line = String::from_utf8_lossy(&raw).trim_end_matches(['\r', '\n']).to_string();
                    if line.is_empty() {
                        continue;
                    }
                    if let Some(token) = ping_token(&line) {
                        // answer right here, so a modal on the UI thread can't time us out
                        stream
                            .write_all(format!("PONG :{}\r\n", token).as_bytes())
                            .map_err(|e| format!("Lost the connection ({}).", e))?;
                        continue;
                    }
                    log::debug!("irc << {}", line);
                    lines.push(line);
                }
                if rx.len() > MAX_LINE {
                    rx.clear();
                }
                if !lines.is_empty() {
                    let wake = {
                        let mut s = shared.lock().unwrap();
                        s.events.extend(lines.into_iter().map(Event::Line));
                        !std::mem::replace(&mut s.notified, true)
                    };
                    if wake {
                        xous::send_message(
                            cid,
                            xous::Message::new_scalar(AppOp::Net.to_usize().unwrap(), 0, 0, 0, 0),
                        )
                        .ok();
                    }
                }
            }
            Err(e)
                if matches!(
                    e.kind(),
                    ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
                ) => {}
            // the socket was closed under the TLS session: by the server, or by
            // the network stack after a stretch with no reply (see the module docs)
            Err(e) if e.kind() == ErrorKind::UnexpectedEof => {
                return Err(String::from("The connection was closed (network dropped or server hung up)."));
            }
            Err(e) => return Err(format!("Lost the connection ({}).", e)),
        }

        let idle = last_rx.elapsed();
        if idle >= DEAD_AFTER {
            return Err(format!("The server stopped answering ({}s of silence).", idle.as_secs()));
        }
        if idle >= IDLE_PING && last_ping.elapsed() >= IDLE_PING {
            last_ping = Instant::now();
            stream.write_all(b"PING :keepalive\r\n").map_err(|e| format!("Lost the connection ({}).", e))?;
        }
    }
}

/// The token of a server `PING` (`PING :token` or `:server PING :token`).
fn ping_token(line: &str) -> Option<&str> {
    let mut rest = line;
    if rest.starts_with(':') {
        rest = rest.split_once(' ')?.1;
    }
    let rest = rest.strip_prefix("PING")?;
    if !rest.is_empty() && !rest.starts_with(' ') {
        return None;
    }
    let token = rest.trim_start();
    Some(token.strip_prefix(':').unwrap_or(token))
}

/// Make sure the server's TLS certificate chain is trusted before connecting.
/// Probes `host:port` and, if nothing offered is already trusted, shows the
/// trust modal so the user can save a certificate to the PDDB.
fn ensure_trusted(host: &str, port: u16) -> Result<(), String> {
    let tls = tls::Tls::new();
    match tls.probe_port(host, port) {
        Ok(certs) if !certs.is_empty() => {
            if certs.iter().any(|c| tls.is_trusted_cert(c.clone())) || tls.trust_modal(certs) > 0 {
                Ok(())
            } else {
                Err(format!(
                    "No certificate trusted for {}:{}. TLS needs you to trust the server's \
                     certificate when it's offered — connect again and trust the root.",
                    host, port
                ))
            }
        }
        Ok(_) => Err(format!(
            "{}:{} offered no TLS certificate. Is the server using TLS on that port? \
             (Plain-text IRC is usually port 6667 — turn TLS off under F1.)",
            host, port
        )),
        Err(e) => Err(format!(
            "Couldn't check the TLS certificate of {}:{} ({}). Check Wi-Fi, the server \
             name and port, and that the device clock is set.",
            host, port, e
        )),
    }
}
