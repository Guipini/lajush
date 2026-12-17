//! `lajush mcp --http <address>`: MCP over Streamable HTTP. One `POST /mcp` carries one JSON-RPC message; a request is answered in the body (`application/json`), a notification or response gets `202 Accepted`, `initialize` starts a session named in the `Mcp-Session-Id` header every later message must carry, `DELETE /mcp` ends it, and no server-sent stream is offered (`GET` is 405), which the specification allows.
//! Each session is a [`Server`] over its own [`Core`] with shell engines in this process: no worker process, so a hard crash ends every session (the accepted divergence, see [`crate::core_shell`]), and the shell version is this server's until restart, a new session not picking up an update the install pointer moved to meanwhile. Loopback only: a non-local `Origin` is refused against DNS rebinding and `Authorization: Bearer <token>` is required, from `LAJUSH_HTTP_TOKEN` or made at start and printed on stderr.

use std::collections::HashMap;
use std::io::{self, BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use serde_json::Value;

use super::{Core, ReadLine, Server};

/// The most a request's headers and body may hold together.
const MAX_REQUEST: usize = 16 * 1024 * 1024;

/// How long one request may wait for its answer: a call's own deadline is
/// far shorter unless the client set one this long.
const ANSWER_WAIT: Duration = Duration::from_secs(24 * 60 * 60);

/// Sessions kept at once; a further `initialize` is refused with 503.
const MAX_SESSIONS: usize = 64;

/// How long a session may sit idle before it is ended
/// (`LAJUSH_HTTP_IDLE_MS`).
const IDLE_EXPIRY: Duration = Duration::from_secs(30 * 60);

/// `Retry-After` sent with the 503 when every session place is taken.
const RETRY_AFTER_SECS: u64 = 60;

/// Serves MCP over HTTP at `address` until the process is stopped.
/// Every session gets a [`Core`] of its own, created when the session starts; its shell runs in this process, so its version is this server's until restart after an update. @param config: the settings each session's Core is created from. @param address: the loopback address and port to listen on.
pub(super) fn main(config: super::Config, address: &str) -> u8 {
    let address: SocketAddr = match address.parse() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("lajush: {address} is not an address and port such as 127.0.0.1:8808: {e}");
            return 2;
        }
    };
    if !address.ip().is_loopback() {
        eprintln!("lajush: {address} is not a loopback address; lajush serves HTTP to this computer only");
        return 2;
    }
    let listener = match TcpListener::bind(address) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("lajush: cannot listen on {address}: {e}");
            return 1;
        }
    };
    let token = match std::env::var("LAJUSH_HTTP_TOKEN") {
        Ok(t) if !t.trim().is_empty() => t.trim().to_owned(),
        _ => {
            let made = new_id();
            eprintln!("lajush: token {made} (set LAJUSH_HTTP_TOKEN to choose one)");
            made
        }
    };
    let bound = match listener.local_addr() {
        Ok(a) => a.to_string(),
        Err(_) => address.to_string(),
    };
    eprintln!("lajush: serving MCP at http://{bound}/mcp");
    let idle = match std::env::var("LAJUSH_HTTP_IDLE_MS") {
        Ok(v) => match v.trim().parse::<u64>() {
            Ok(ms) if ms > 0 => Duration::from_millis(ms),
            _ => {
                eprintln!("lajush: LAJUSH_HTTP_IDLE_MS={v} must be a positive number of milliseconds");
                return 2;
            }
        },
        Err(_) => IDLE_EXPIRY,
    };
    let service = Arc::new(Service { config, token, idle, sessions: Mutex::new(HashMap::new()), starting: AtomicUsize::new(0) });
    for result in listener.incoming() {
        let stream = match result {
            Ok(stream) => stream,
            // A failed accept is logged, never swallowed: a connection left in the backlog unread looks exactly like a server that never answers.
            Err(e) => {
                super::trace(&format!("lajush: cannot accept a connection: {e}"));
                continue;
            }
        };
        let service = service.clone();
        std::thread::spawn(move || {
            let _ = service.connection(stream);
        });
    }
    0
}

/// The sessions of one HTTP server. The settings every new session's
/// Core is created from; each session gets a Core of its own.
struct Service {
    config: super::Config,
    token: String,
    /// How long a session may sit idle before it is ended.
    idle: Duration,
    sessions: Mutex<HashMap<String, Arc<Session>>>,
    /// Places reserved by `initialize`s whose session is still starting:
    /// counted against the cap under the sessions lock, so concurrent initializes cannot each start a session past it.
    starting: AtomicUsize,
}

/// One client's session: a server of its own, fed message by message.
struct Session {
    /// Messages for the server; dropping it ends the server.
    input: Mutex<Option<Sender<Vec<u8>>>>,
    /// Who waits for the answer to which request id.
    waiting: Arc<Mutex<HashMap<String, Sender<Vec<u8>>>>>,
    /// When a request last started or ended on this session.
    last_seen: Mutex<Instant>,
    /// Requests running on this session now; never expired while nonzero.
    active: AtomicUsize,
}

/// One parsed HTTP request.
struct Request {
    method: String,
    path: String,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

impl Service {
    /// Serves the requests of one connection, kept alive between them. @param stream: the accepted connection, read and written through this one handle.
    fn connection(&self, stream: TcpStream) -> io::Result<()> {
        // One handle only, never `try_clone`: a cloned socket is inheritable on Windows, so a program a command starts inherits it and holds the connection open after this side closes, and the client waits for its timeout (runs 415, 418, 423; run 425's EOF probe: accepted socket EOF in 13.6us, cloned reader no EOF within 2 s).
        let mut stream = BufReader::new(stream);
        while let Some(request) = read_request(&mut stream)? {
            let (status, headers, body) = self.answer(&request);
            write_response(stream.get_mut(), status, &headers, &body)?;
            if matches!(request.headers.get("connection"), Some(c) if c.eq_ignore_ascii_case("close")) {
                break;
            }
        }
        Ok(())
    }

    /// Answers one HTTP request: origin, token and path checked, then routed by method. @param request: the parsed request.
    fn answer(&self, request: &Request) -> (u16, Vec<(String, String)>, Vec<u8>) {
        if let Some(origin) = request.headers.get("origin")
            && !local_origin(origin)
        {
            return error(403, "an Origin other than this computer is refused");
        }
        if request.headers.get("authorization").map(String::as_str) != Some(&format!("Bearer {}", self.token)) {
            return error(401, "Authorization: Bearer <token> is needed");
        }
        if request.path != "/mcp" {
            return error(404, "the endpoint is /mcp");
        }
        let session_id = request.headers.get("mcp-session-id").cloned();
        match request.method.as_str() {
            "POST" => self.post(request, session_id),
            "DELETE" => match match session_id {
                Some(id) => self.lock().remove(&id),
                None => None,
            } {
                Some(session) => {
                    session.end();
                    (200, Vec::new(), Vec::new())
                }
                None => error(404, "no such session"),
            },
            _ => (405, vec![("Allow".into(), "POST, DELETE".into())], Vec::new()),
        }
    }

    /// Handles a `POST /mcp`: starts a session for `initialize`, else finds the named one. @param request: the parsed request carrying the JSON-RPC message. @param session_id: the `Mcp-Session-Id` header, if sent.
    fn post(&self, request: &Request, session_id: Option<String>) -> (u16, Vec<(String, String)>, Vec<u8>) {
        let Ok(message) = serde_json::from_slice::<Value>(&request.body) else {
            return error(400, "the body must be one JSON-RPC message");
        };
        let method = message.get("method").and_then(Value::as_str);
        let (session, new_id) = match (method, session_id) {
            (Some("initialize"), _) => {
                // Reserve a place before starting anything: prune, cap check and reservation under one lock, so concurrent initializes cannot each start a session past the cap.
                let (reserved, expired) = {
                    let mut sessions = self.lock();
                    let expired = self.prune_locked(&mut sessions, Instant::now());
                    let reserved = sessions.len() + self.starting.load(Ordering::Acquire) < MAX_SESSIONS;
                    if reserved {
                        self.starting.fetch_add(1, Ordering::AcqRel);
                    }
                    (reserved, expired)
                };
                for old in expired {
                    old.end();
                }
                if !reserved {
                    let (status, mut headers, body) = error(503, "too many sessions; end one or wait for one to expire");
                    headers.push(("Retry-After".to_owned(), RETRY_AFTER_SECS.to_string()));
                    return (status, headers, body);
                }
                let id = new_id();
                let session = match Session::start(self.config.clone()) {
                    Ok(s) => s,
                    Err(e) => {
                        self.starting.fetch_sub(1, Ordering::AcqRel);
                        return error(500, &format!("cannot start a session: {e}"));
                    }
                };
                {
                    let mut sessions = self.lock();
                    // Counted active under the lock, so no concurrent prune can expire it before its first request runs.
                    session.begin();
                    sessions.insert(id.clone(), session.clone());
                    self.starting.fetch_sub(1, Ordering::AcqRel);
                }
                (session, Some(id))
            }
            (_, Some(id)) => {
                let (found, expired) = {
                    let mut sessions = self.lock();
                    let expired = self.prune_locked(&mut sessions, Instant::now());
                    let found = sessions.get(&id).cloned();
                    if let Some(session) = &found {
                        // Counted active under the lock, so no concurrent prune can expire it before this request runs.
                        session.begin();
                    }
                    (found, expired)
                };
                for old in expired {
                    old.end();
                }
                match found {
                    Some(session) => (session, None),
                    None => return error(404, "no such session; initialize again"),
                }
            }
            (_, None) => return error(400, "Mcp-Session-Id is needed after initialize"),
        };
        let answer = self.post_on(&session, &message, method, request, new_id);
        session.finish();
        answer
    }

    /// Posts one message to a session already chosen (and counted active) and waits for its answer. @param session: the session the message goes to. @param message: the parsed JSON-RPC message. @param method: the message's method, if it has one. @param request: the HTTP request carrying the raw body. @param new_id: the new session id to name in the response, for `initialize`.
    fn post_on(
        &self,
        session: &Arc<Session>,
        message: &Value,
        method: Option<&str>,
        request: &Request,
        new_id: Option<String>,
    ) -> (u16, Vec<(String, String)>, Vec<u8>) {
        let mut headers = Vec::new();
        if let Some(id) = new_id {
            headers.push(("Mcp-Session-Id".to_owned(), id));
        }
        let request_id = if method.is_some() { message.get("id").map(Value::to_string) } else { None };
        let Some(request_id) = request_id else {
            // A notification or a response: nothing comes back.
            session.send(&request.body);
            return (202, headers, Vec::new());
        };
        let (tx, rx) = channel();
        session.waiting.lock().unwrap_or_else(PoisonError::into_inner).insert(request_id.clone(), tx);
        session.send(&request.body);
        match rx.recv_timeout(ANSWER_WAIT) {
            Ok(answer) => {
                if method == Some("initialize") {
                    super::trace(&format!("lajush: [{}ms] initialize answered", super::stamp_ms()));
                }
                headers.push(("Content-Type".to_owned(), "application/json".to_owned()));
                (200, headers, answer)
            }
            Err(_) => {
                session.waiting.lock().unwrap_or_else(PoisonError::into_inner).remove(&request_id);
                error(500, "the session ended before it answered")
            }
        }
    }

    /// Removes the sessions idle past the expiry at `now` (the caller ends
    /// them once the lock is dropped); a session with a request running is kept however long it has been since it last started one. @param sessions: the session map, held under its lock. @param now: the moment idle time is measured against.
    fn prune_locked(&self, sessions: &mut HashMap<String, Arc<Session>>, now: Instant) -> Vec<Arc<Session>> {
        // Expired ids are collected first and removed after, so a panic mid-scan leaves every session in the map.
        let mut expired_ids = Vec::new();
        for (id, session) in sessions.iter() {
            // Active first, then last-seen: `finish` stamps last-seen before dropping the active count, so this order never pairs a stale stamp with a finished request.
            let active = session.active.load(Ordering::Acquire);
            let idle_for = now.checked_duration_since(*session.last_seen.lock().unwrap_or_else(PoisonError::into_inner));
            if active == 0 && matches!(idle_for, Some(idle) if idle > self.idle) {
                expired_ids.push(id.clone());
            }
        }
        let mut expired = Vec::new();
        for id in expired_ids {
            if let Some(session) = sessions.remove(&id) {
                expired.push(session);
            }
        }
        expired
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Arc<Session>>> {
        self.sessions.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Session {
    /// A session whose server runs on threads of its own until it ends.
    /// The Core starts cold: no shell is built here, so `initialize` is answered at once; the shell builds with the session's first call. @param config: the settings the session's Core is created from.
    fn start(config: super::Config) -> io::Result<Arc<Self>> {
        super::trace(&format!("lajush: [{}ms] starting a session", super::stamp_ms()));
        let core = Arc::new(Core::cold(config));
        let (tx, rx): (Sender<Vec<u8>>, Receiver<Vec<u8>>) = channel();
        let rx = Mutex::new(rx);
        /// Feeds posted messages to the server, one per read. @param line: the buffer each message is appended to.
        let input: ReadLine = Box::new(move |line: &mut Vec<u8>| match rx.lock().unwrap_or_else(PoisonError::into_inner).recv() {
            Ok(message) => {
                line.extend_from_slice(&message);
                line.push(b'\n');
                Ok(message.len() + 1)
            }
            // No more messages: the server's input has ended.
            Err(_) => Ok(0),
        });
        let waiting: Arc<Mutex<HashMap<String, Sender<Vec<u8>>>>> = Arc::default();
        let output = Box::new(Answers { waiting: waiting.clone(), line: Vec::new() });
        let server = Arc::new(Server::new(core, input, output));
        std::thread::spawn(move || {
            server.spawn_follower(&mut server.state());
            server.serve();
            server.join_threads();
        });
        super::trace(&format!("lajush: [{}ms] session started", super::stamp_ms()));
        Ok(Arc::new(Self { input: Mutex::new(Some(tx)), waiting, last_seen: Mutex::new(Instant::now()), active: AtomicUsize::new(0) }))
    }

    /// Sends one message to the session's server. @param message: the raw JSON-RPC message body.
    fn send(&self, message: &[u8]) {
        if let Some(input) = self.input.lock().unwrap_or_else(PoisonError::into_inner).as_ref() {
            // One line per message: JSON text has no raw newline outside strings.
            let mut one_line = Vec::with_capacity(message.len());
            for &b in message {
                if b != b'\n' && b != b'\r' {
                    one_line.push(b);
                }
            }
            let _ = input.send(one_line);
        }
    }

    /// Counts a request as running, so the session cannot expire under it.
    fn begin(&self) {
        self.active.fetch_add(1, Ordering::AcqRel);
        *self.last_seen.lock().unwrap_or_else(PoisonError::into_inner) = Instant::now();
    }

    /// A request ended: the idle clock runs from now.
    fn finish(&self) {
        *self.last_seen.lock().unwrap_or_else(PoisonError::into_inner) = Instant::now();
        self.active.fetch_sub(1, Ordering::AcqRel);
    }

    /// Ends the server: its input ends, so it stops reading and returns.
    fn end(&self) {
        self.input.lock().unwrap_or_else(PoisonError::into_inner).take();
    }
}

/// The server's output: each whole line it writes is an answer, given to
/// whoever waits for its id. Lines no one waits for (notifications) go.
struct Answers {
    waiting: Arc<Mutex<HashMap<String, Sender<Vec<u8>>>>>,
    line: Vec<u8>,
}

impl Write for Answers {
    /// Takes output bytes, handing each complete line to whoever waits for its id. @param bytes: the bytes the server wrote.
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.line.extend_from_slice(bytes);
        loop {
            let mut end = None;
            for (i, b) in self.line.iter().enumerate() {
                if *b == b'\n' {
                    end = Some(i);
                    break;
                }
            }
            let Some(end) = end else { break };
            let line: Vec<u8> = self.line.drain(..=end).collect();
            let text = &line[..line.len() - 1];
            let id = match serde_json::from_slice::<Value>(text) {
                Ok(v) => v.get("id").map(Value::to_string),
                Err(_) => None,
            };
            if let Some(id) = id
                && let Some(waiter) = self.waiting.lock().unwrap_or_else(PoisonError::into_inner).remove(&id)
            {
                let _ = waiter.send(text.to_vec());
            }
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Whether `origin` names this computer: `localhost` or a loopback address,
/// any scheme and port. @param origin: the `Origin` header value.
fn local_origin(origin: &str) -> bool {
    let host = origin.split("://").nth(1).unwrap_or(origin);
    let host = host.split('/').next().unwrap_or(host);
    let host = match host.strip_prefix('[') {
        Some(rest) => rest.split(']').next().unwrap_or(rest),
        None => {
            let mut bare = host;
            if let Some((h, port)) = host.rsplit_once(':') {
                let mut digits = true;
                for c in port.chars() {
                    digits = digits && c.is_ascii_digit();
                }
                if digits {
                    bare = h;
                }
            }
            bare
        }
    };
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    match host.parse::<std::net::IpAddr>() {
        Ok(ip) => ip.is_loopback(),
        Err(_) => false,
    }
}

/// A new random-looking id: a session's, or a token made at start.
fn new_id() -> String {
    use sha2::{Digest, Sha256};
    use std::hash::BuildHasher;
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let nanos = match std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
        Ok(d) => d.as_nanos(),
        Err(_) => 0,
    };
    let mut hash = Sha256::new();
    hash.update(format!("{nanos}-{n}-{}-{:p}", std::process::id(), &n));
    // RandomState keys come from the OS's random source.
    for i in 0..4u64 {
        hash.update(std::collections::hash_map::RandomState::new().hash_one(i).to_le_bytes());
    }
    let mut id = String::new();
    for b in hash.finalize() {
        id.push_str(&format!("{b:02x}"));
    }
    id
}

/// Reads one request, or `None` when the connection has ended. @param reader: the connection to read from.
fn read_request(reader: &mut impl BufRead) -> io::Result<Option<Request>> {
    let mut first = String::new();
    if reader.read_line(&mut first)? == 0 {
        return Ok(None);
    }
    let mut parts = first.split_whitespace();
    let (Some(method), Some(path)) = (parts.next(), parts.next()) else {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "not an HTTP request"));
    };
    let mut headers = HashMap::new();
    let mut size = first.len();
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line)?;
        size += n;
        if n == 0 || size > MAX_REQUEST {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "headers too long or cut"));
        }
        let line = line.trim_end();
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_owned());
        }
    }
    let length: usize = match headers.get("content-length") {
        Some(v) => v.parse().unwrap_or(0),
        None => 0,
    };
    if length > MAX_REQUEST - size.min(MAX_REQUEST) {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "body too long"));
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body)?;
    let path = path.split('?').next().unwrap_or(path).to_owned();
    Ok(Some(Request { method: method.to_owned(), path, headers, body }))
}

/// Writes one HTTP response with its headers and body. @param out: the connection to write to. @param status: the HTTP status code. @param headers: extra response headers. @param body: the response body.
fn write_response(out: &mut impl Write, status: u16, headers: &[(String, String)], body: &[u8]) -> io::Result<()> {
    let reason = match status {
        200 => "OK",
        202 => "Accepted",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        503 => "Service Unavailable",
        _ => "Internal Server Error",
    };
    let mut head = format!("HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\n", body.len());
    for (name, value) in headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str("\r\n");
    out.write_all(head.as_bytes())?;
    out.write_all(body)?;
    out.flush()
}

/// A plain-text error response. @param status: the HTTP status code. @param text: the message sent as the body.
fn error(status: u16, text: &str) -> (u16, Vec<(String, String)>, Vec<u8>) {
    (status, vec![("Content-Type".to_owned(), "text/plain".to_owned())], format!("{text}\n").into_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_this_computer_is_a_local_origin() {
        for origin in ["http://localhost:3000", "https://127.0.0.1", "http://[::1]:8808", "http://LOCALHOST", "vscode-file://localhost/x"] {
            assert!(local_origin(origin), "{origin}");
        }
        for origin in ["http://example.com", "http://localhost.evil.com", "http://192.168.1.2:80", "null"] {
            assert!(!local_origin(origin), "{origin}");
        }
    }

    /// Pruning keeps a session with a request running however old its
    /// last-seen stamp is, keeps it just after that request finishes (the idle clock runs from the finish), and removes it once idle past the expiry with nothing running.
    #[test]
    fn pruning_keeps_active_and_recently_finished_sessions() {
        let service = Service {
            config: super::super::Config::default(),
            token: String::new(),
            idle: Duration::from_secs(60),
            sessions: Mutex::new(HashMap::new()),
            starting: AtomicUsize::new(0),
        };
        let old = Instant::now() - Duration::from_secs(3600);
        let session =
            Arc::new(Session { input: Mutex::new(None), waiting: Arc::default(), last_seen: Mutex::new(old), active: AtomicUsize::new(1) });
        let mut sessions = HashMap::from([("s".to_owned(), session.clone())]);
        assert!(service.prune_locked(&mut sessions, Instant::now()).is_empty(), "active is kept");
        assert_eq!(sessions.len(), 1);
        session.finish();
        assert!(service.prune_locked(&mut sessions, Instant::now()).is_empty(), "recently finished is kept");
        *session.last_seen.lock().unwrap() = old;
        assert_eq!(service.prune_locked(&mut sessions, Instant::now()).len(), 1, "idle past expiry goes");
        assert!(sessions.is_empty());
    }

    #[test]
    fn ids_differ_and_are_64_hex_digits() {
        let (a, b) = (new_id(), new_id());
        assert_ne!(a, b);
        assert_eq!(a.len(), 64);
        for c in a.chars() {
            assert!(c.is_ascii_hexdigit());
        }
    }
}
