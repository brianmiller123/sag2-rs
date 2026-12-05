// Each test binary compiles this module and uses the part of it it needs.
#![allow(dead_code)]

//! A loopback HTTP/1.1 server scripted per connection, and the pieces every
//! test of the transport needs.  No dependency: a `TcpListener` on
//! `127.0.0.1:0`, one thread per connection, every complete request recorded.

use std::collections::VecDeque;
use std::io::{self, ErrorKind, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use sag2::{JudgeError, Object, Payload, Value};
use sag2_http::Sleeper;
use serde_json::{json, Map, Value as Json};

/// The API key every test sends.
pub const KEY: &str = "t9-secret-key";
/// A timeout no test waits out; the timeout test's transport uses a short one.
pub const PATIENCE: Duration = Duration::from_secs(30);
/// A judge response with two answers and a usage block.
pub const JUDGE_RESPONSE: &str = r#"{"model":"jev-1","answers":{"candidate_7":{"type":"noul","noul":0.75},"candidate_9":{"type":"noul","noul":1}},"usage":{"input_tokens":12,"output_tokens":34}}"#;
/// The status answered when the script has no step left.
const UNSCHEDULED: u16 = 599;
/// Bound for reading one request and writing one response.
const IO_TIMEOUT: Duration = Duration::from_secs(5);
/// How often the accepting thread looks for a connection.
const ACCEPT_TICK: Duration = Duration::from_millis(2);
/// How often a held connection checks for the client's close.
const HOLD_TICK: Duration = Duration::from_millis(20);
/// The largest request head the server reads.
const MAX_HEAD: usize = 64 * 1024;

/// A payload with two questions, as `BatchedJudge` builds one.
pub fn payload() -> Payload {
    Payload {
        model: "jev-1".to_owned(),
        state: r#"{"query":"anchor birthplace depicts"}"#.to_owned(),
        questions: vec![
            ("candidate_7".to_owned(), Value::Object(Object::new())),
            ("candidate_9".to_owned(), Value::Object(Object::new())),
        ],
    }
}

/// A sleeper that records every delay and returns at once.
#[derive(Clone, Default)]
pub struct Delays(Arc<Mutex<Vec<Duration>>>);

impl Delays {
    pub fn sleeper(&self) -> Sleeper {
        let delays = Arc::clone(&self.0);
        Arc::new(move |delay| record(&delays, delay))
    }

    /// The delays recorded so far, in order; the record is cleared.
    pub fn take(&self) -> Vec<Duration> {
        std::mem::take(&mut *self.0.lock().expect("delays"))
    }
}

fn record(delays: &Mutex<Vec<Duration>>, delay: Duration) -> Result<(), JudgeError> {
    delays.lock().expect("delays").push(delay);
    Ok(())
}

/// A directory under the system temp dir, unique to the test that made it
/// and removed when dropped.
pub struct Scratch(std::path::PathBuf);

impl Scratch {
    /// Creates it, named after `tag`.
    pub fn new(tag: &str) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "sag2-http-{}-{tag}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&path).expect("a scratch directory");
        Self(path)
    }

    /// The directory itself.
    pub fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Keeps every line the test binary logs from now on.  Call it before the
/// code under test runs; `logged_lines` reads what was kept.  The tests of a
/// binary run in parallel, so a test picks its lines out by its own paths.
pub fn capture_logs() {
    static INSTALL: std::sync::Once = std::sync::Once::new();
    struct Capture;
    static CAPTURE: Capture = Capture;
    impl log::Log for Capture {
        fn enabled(&self, _: &log::Metadata<'_>) -> bool {
            true
        }

        fn log(&self, record: &log::Record<'_>) {
            LOGGED
                .lock()
                .expect("the logged lines")
                .push(record.args().to_string());
        }

        fn flush(&self) {}
    }
    INSTALL.call_once(|| {
        let _ = log::set_logger(&CAPTURE);
        log::set_max_level(log::LevelFilter::Trace);
    });
}

static LOGGED: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Every line logged since the binary started keeping them, oldest first.
pub fn logged_lines() -> Vec<String> {
    LOGGED.lock().expect("the logged lines").clone()
}

/// The counts of a `failed_attempts` object, in order.
pub fn counts(failures: &Object) -> Vec<(String, i64)> {
    failures
        .iter()
        .map(|(key, value)| {
            let Value::Int(count) = value else {
                panic!("{key} is counted with an integer, got {value}")
            };
            (key.to_owned(), *count)
        })
        .collect()
}

/// The given numbers as seconds.
pub fn secs(seconds: &[u64]) -> Vec<Duration> {
    seconds
        .iter()
        .map(|seconds| Duration::from_secs(*seconds))
        .collect()
}

/// One complete request as the server read it.
#[derive(Debug, Clone)]
pub struct Request {
    pub method: String,
    pub target: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Request {
    /// The first value of header `name`, its letters' case ignored.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

/// What the server does with one connection.
#[derive(Debug, Clone)]
pub enum Step {
    /// Answer with `status` and the bytes `body`, `Content-Type:
    /// application/json` unless `headers` sets one.
    Respond {
        status: u16,
        headers: Vec<(&'static str, String)>,
        body: Vec<u8>,
    },
    /// Answer with `status` and `body`, announcing `missing` body bytes more
    /// than `body` has, then close: the client gets a cut-off body.
    Truncate {
        status: u16,
        body: String,
        missing: usize,
    },
    /// Close the connection without answering.
    Close,
    /// Hold the connection open without answering, until the client closes it
    /// or the server is dropped.
    Hold,
    /// Answer with `status` and the first `sent` bytes of `body` under a
    /// `Content-Length` of all of it, then keep the rest back for `pause`
    /// before sending it: a client reading the body waits.
    Stall {
        status: u16,
        body: String,
        sent: usize,
        pause: Duration,
    },
    /// Answer 200 from the request itself, as a judge response: one `noul`
    /// answer per key of the payload's `questions`, every answer the same
    /// score.  Test-only: it reads no question and no state and ranks
    /// nothing — a search through it completes, and what it selects is no
    /// measurement.
    Echo,
}

impl Step {
    /// A response with `status` and `body`.
    pub fn respond(status: u16, body: impl Into<String>) -> Self {
        Self::Respond {
            status,
            headers: Vec::new(),
            body: body.into().into_bytes(),
        }
    }

    /// A response with `status` and the bytes `body`: one that is not UTF-8
    /// text.
    pub fn respond_bytes(status: u16, body: impl Into<Vec<u8>>) -> Self {
        Self::Respond {
            status,
            headers: Vec::new(),
            body: body.into(),
        }
    }

    /// A response whose `Content-Length` announces `missing` bytes more than
    /// its body.
    pub fn truncate(status: u16, body: impl Into<String>, missing: usize) -> Self {
        Self::Truncate {
            status,
            body: body.into(),
            missing,
        }
    }

    /// A response whose body arrives in two parts: the first `sent` bytes at
    /// once, the rest after `pause`.
    pub fn stall(status: u16, body: impl Into<String>, sent: usize, pause: Duration) -> Self {
        Self::Stall {
            status,
            body: body.into(),
            sent,
            pause,
        }
    }

    /// The same response with one more header.
    pub fn with_header(mut self, name: &'static str, value: impl Into<String>) -> Self {
        let Self::Respond { headers, .. } = &mut self else {
            panic!("only a response carries headers")
        };
        headers.push((name, value.into()));
        self
    }

    /// A 200 answered from the request's own question keys ([`Step::Echo`]).
    pub fn echo() -> Self {
        Self::Echo
    }
}

/// A loopback server: each connection is served the next step of its script.
pub struct MockServer {
    address: SocketAddr,
    state: Arc<State>,
    accepting: Option<JoinHandle<()>>,
}

#[derive(Default)]
struct State {
    script: Mutex<VecDeque<Step>>,
    requests: Mutex<Vec<Request>>,
    running: AtomicBool,
    connections: AtomicUsize,
}

impl MockServer {
    /// Binds `127.0.0.1:0` and starts serving.
    pub fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("a loopback listener");
        listener
            .set_nonblocking(true)
            .expect("a non-blocking listener");
        let address = listener.local_addr().expect("the bound address");
        let state = Arc::new(State::default());
        state.running.store(true, Ordering::Release);
        let accepting = {
            let state = Arc::clone(&state);
            std::thread::spawn(move || accept(listener, state))
        };
        Self {
            address,
            state,
            accepting: Some(accepting),
        }
    }

    /// `http://127.0.0.1:<port>`: an endpoint `HttpTransport::new` completes.
    pub fn url(&self) -> String {
        format!("http://{}", self.address)
    }

    /// Appends a step: the next connection takes the first unused one.
    pub fn push(&self, step: Step) {
        self.state.script.lock().expect("script").push_back(step);
    }

    /// The complete requests received so far, in arrival order.
    pub fn requests(&self) -> Vec<Request> {
        self.state.requests.lock().expect("requests").clone()
    }

    /// Connections accepted and not finished yet.
    pub fn open_connections(&self) -> usize {
        self.state.connections.load(Ordering::Acquire)
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.state.running.store(false, Ordering::Release);
        if let Some(accepting) = self.accepting.take() {
            accepting.join().expect("the accepting thread");
        }
        let settled = Instant::now() + IO_TIMEOUT;
        while self.open_connections() > 0 && Instant::now() < settled {
            std::thread::sleep(HOLD_TICK);
        }
    }
}

/// Counts a connection until its thread ends, however it ends.
struct Connection<'a>(&'a State);

impl Drop for Connection<'_> {
    fn drop(&mut self) {
        self.0.connections.fetch_sub(1, Ordering::AcqRel);
    }
}

fn accept(listener: TcpListener, state: Arc<State>) {
    while state.running.load(Ordering::Acquire) {
        match listener.accept() {
            Ok((stream, _)) => {
                state.connections.fetch_add(1, Ordering::AcqRel);
                let spawned = std::thread::Builder::new().spawn({
                    let state = Arc::clone(&state);
                    move || {
                        let _connection = Connection(&state);
                        serve(stream, &state);
                    }
                });
                if spawned.is_err() {
                    state.connections.fetch_sub(1, Ordering::AcqRel);
                }
            }
            Err(error) if error.kind() == ErrorKind::WouldBlock => {
                std::thread::sleep(ACCEPT_TICK);
            }
            Err(error) if error.kind() == ErrorKind::ConnectionAborted => {}
            Err(error) => panic!("the loopback listener failed: {error}"),
        }
    }
}

fn serve(mut stream: TcpStream, state: &State) {
    // A request that never completed is not recorded and not answered.
    let Some(request) = read_request(&mut stream) else {
        return;
    };
    let step = state.script.lock().expect("script").pop_front();
    // An `Echo` step answers from the request, so the request is kept as a
    // copy and the original stays for the answer.
    state
        .requests
        .lock()
        .expect("requests")
        .push(request.clone());
    match step {
        Some(Step::Respond {
            status,
            headers,
            body,
        }) => {
            let _ = write_response(&mut stream, status, &headers, &body, 0);
        }
        Some(Step::Truncate {
            status,
            body,
            missing,
        }) => {
            let _ = write_response(&mut stream, status, &[], body.as_bytes(), missing);
        }
        Some(Step::Close) => {}
        Some(Step::Hold) => hold(&mut stream, state),
        Some(Step::Stall {
            status,
            body,
            sent,
            pause,
        }) => {
            let bytes = body.as_bytes();
            let _ = write_response(&mut stream, status, &[], &bytes[..sent], bytes.len() - sent);
            std::thread::sleep(pause);
            let _ = stream.write_all(&bytes[sent..]);
        }
        // Test-only: answered from the request itself.
        Some(Step::Echo) => {
            let _ = write_response(&mut stream, 200, &[], &echo_body(&request.body), 0);
        }
        None => {
            let _ = write_response(
                &mut stream,
                UNSCHEDULED,
                &[],
                b"the script has no step left",
                0,
            );
        }
    }
    finish(&mut stream);
}

/// Ends the connection the way a caller sees a complete response, not a reset:
/// Windows discards the receive buffer of a socket that is dropped with unread
/// data and answers the peer with `RST`, so the client would read the answer as
/// a cut-off body and retry (one test then finds two attempt files).  Half-close
/// and read what the client still sends, up to its own close.
fn finish(stream: &mut TcpStream) {
    let _ = stream.shutdown(Shutdown::Write);
    let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
    let mut sink = [0u8; 1024];
    while let Ok(read) = stream.read(&mut sink) {
        if read == 0 {
            break;
        }
    }
}

/// The body of an [`Step::Echo`] response: a judge response with one `noul`
/// answer per key of the payload's `questions`, every answer the same score,
/// and a usage block.  A body that is no such payload yields no answer.
fn echo_body(body: &[u8]) -> Vec<u8> {
    let payload: Json = serde_json::from_slice(body).unwrap_or(Json::Null);
    let answers: Map<String, Json> = payload["questions"]
        .as_object()
        .map(|questions| {
            questions
                .keys()
                .map(|key| (key.clone(), json!({"type": "noul", "noul": 0.75})))
                .collect()
        })
        .unwrap_or_default();
    serde_json::to_vec(&json!({
        "model": "echo-jev",
        "answers": answers,
        "usage": {"input_tokens": 1, "output_tokens": 1},
    }))
    .expect("an object of strings and numbers serialises")
}

fn read_request(stream: &mut TcpStream) -> Option<Request> {
    stream.set_read_timeout(Some(IO_TIMEOUT)).ok()?;
    let mut bytes = Vec::new();
    let mut buffer = [0u8; 4096];
    let head_end = loop {
        if let Some(at) = bytes.windows(4).position(|window| window == b"\r\n\r\n") {
            break at;
        }
        if bytes.len() > MAX_HEAD {
            return None;
        }
        let read = stream.read(&mut buffer).ok()?;
        if read == 0 {
            return None;
        }
        bytes.extend_from_slice(&buffer[..read]);
    };
    let head = std::str::from_utf8(&bytes[..head_end]).ok()?;
    let mut lines = head.split("\r\n");
    let mut request_line = lines.next()?.split(' ');
    let method = request_line.next()?.to_owned();
    let target = request_line.next()?.to_owned();
    let headers = lines
        .map(|line| {
            let (name, value) = line.split_once(':')?;
            Some((name.to_owned(), value.trim().to_owned()))
        })
        .collect::<Option<Vec<_>>>()?;
    let length: usize = headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, value)| value.parse().ok())
        .unwrap_or_default();
    let mut body = bytes[head_end + 4..].to_vec();
    while body.len() < length {
        let read = stream.read(&mut buffer).ok()?;
        if read == 0 {
            return None;
        }
        body.extend_from_slice(&buffer[..read]);
    }
    Some(Request {
        method,
        target,
        headers,
        body,
    })
}

/// `HTTP/1.1 <status>`, the headers, `Connection: close` and a
/// `Content-Length` `missing` bytes beyond the body; 204 and 304 carry no body.
fn write_response(
    stream: &mut TcpStream,
    status: u16,
    headers: &[(&'static str, String)],
    body: &[u8],
    missing: usize,
) -> io::Result<()> {
    stream.set_write_timeout(Some(IO_TIMEOUT))?;
    let bodyless = status == 204 || status == 304;
    let mut head = format!("HTTP/1.1 {status} {}\r\n", reason(status));
    if !headers
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case("content-type"))
    {
        head.push_str("Content-Type: application/json\r\n");
    }
    for (name, value) in headers {
        head.push_str(name);
        head.push_str(": ");
        head.push_str(value);
        head.push_str("\r\n");
    }
    if !bodyless {
        head.push_str(&format!("Content-Length: {}\r\n", body.len() + missing));
    }
    head.push_str("Connection: close\r\n\r\n");
    stream.write_all(head.as_bytes())?;
    if !bodyless {
        stream.write_all(body)?;
    }
    stream.flush()
}

fn hold(stream: &mut TcpStream, state: &State) {
    let _ = stream.set_read_timeout(Some(HOLD_TICK));
    let mut byte = [0u8; 1];
    while state.running.load(Ordering::Acquire) {
        match stream.read(&mut byte) {
            Ok(0) => return,
            Ok(_) => {}
            Err(error) if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
            Err(_) => return,
        }
    }
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        204 => "No Content",
        302 => "Found",
        304 => "Not Modified",
        307 => "Temporary Redirect",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        408 => "Request Timeout",
        413 => "Content Too Large",
        422 => "Unprocessable Content",
        429 => "Too Many Requests",
        499 => "Client Closed Request",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        UNSCHEDULED => "Unscheduled",
        _ => "Status",
    }
}
