//! Read-only local HTTP search API over a SAG2 index (`S7-6`).
//!
//! The server exposes the two modes the SAG2-Wiki HTTP contract names, and
//! nothing else:
//!
//! * `POST /v1/search` — [`sag2::CorpusIndex::retrieve_scoped`] for `"fast"`
//!   and [`sag2::search`] for `"deep"`.  The request scope comes from
//!   [`sag2::CorpusIndex::resolve_scope`], the same resolver the CLI uses.
//! * `GET /v1/status` — index path, recorded profile, document/chunk counts and
//!   whether a judge is configured.
//! * `GET /v1/folders` — distinct top-level folders of the stored source paths.
//!
//! No endpoint writes: the index is opened read-only, scoring is never
//! re-implemented here, and the default CLI/library output is untouched.
//!
//! # Wire contract
//!
//! ```text
//! POST /v1/search
//!   {"query": "...", "mode": "fast"|"deep", "paths": [...], "exclude": [...], "limit": 1..=100}
//!   -> {"request_id":"…","mode":"…","elapsed_ms":0,"results":[
//!        {"document_id":1,"title":"…","score":-1.5,"path":"a/b.md","sha256":"…",
//!         "start_char":0,"end_char":12}],"truncated":false}
//! ```
//!
//! `query` is required and trimmed; an empty or missing one is `400`.
//! `mode` is required; anything but `"fast"`/`"deep"` is `400`.  `limit`
//! defaults to 10 and must be `1..=100`.  Unknown fields are a `400` too, so a
//! caller cannot silently misspell a scope.  `deep` without a configured judge
//! is `409 decision_not_configured`.
//!
//! `score` is the mode's ranking score: BM25 for `fast`, the judge's `noul`
//! score for `deep`.  `path`/`sha256` are the `source_files` identity and are
//! `null` on a materialised index; `start_char`/`end_char` are the first span's
//! start and the last span's end in code points.  Floats use CPython's `repr`
//! text through [`sag2_json`], as the CLI's `--json` does.  The server asks
//! retrieval (and the judge loop) for one candidate beyond `limit`, so
//! `truncated` reports that more candidates exist.
//!
//! # Concurrency and bounds
//!
//! The accept loop spawns one thread per connection, capped at
//! [`MAX_CONNECTIONS`]; every request shares one read-only
//! [`CorpusIndex`] (its reader pool is already concurrency-safe).  The request
//! head is bounded by [`MAX_HEAD_BYTES`], the body by [`MAX_BODY_BYTES`], the
//! query by [`MAX_QUERY_CHARS`] and the result by [`MAX_LIMIT`].  Reads and
//! writes time out after [`IO_TIMEOUT`].
//!
//! # No authentication
//!
//! This is a localhost API.  It has no credentials, TLS, origin check or rate
//! limit: bind it to a loopback address and treat any routable bind as
//! exposing the indexed corpus.  The judge is supplied from the process, never
//! from the request, so a caller cannot make the server contact a provider it
//! was not configured with.
//!
//! ```no_run
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! use std::net::SocketAddr;
//! use sag2_server::{Server, ServerConfig};
//!
//! let config = ServerConfig::new("golden/indexes/C0.sqlite");
//! let server = Server::bind(config, "127.0.0.1:8731".parse::<SocketAddr>()?)?;
//! server.run()?;
//! # Ok(())
//! # }
//! ```

#![deny(unsafe_code)]
#![deny(missing_docs)]

use std::collections::BTreeSet;
use std::fmt;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use sag2::{
    open_recorded, CorpusIndex, Hit, Judge, OpenError, QueryError, QueryOptions, SearchOptions,
};
use sag2_json::{compact_json, Object, Value};

/// The `limit` a request gets when it names none.
pub const DEFAULT_LIMIT: usize = 10;
/// The largest `limit` the HTTP contract accepts (SAG2-Wiki's `1..=100`).
pub const MAX_LIMIT: usize = 100;
/// The longest query the request boundary accepts, in code points.
///
/// SAG2-Wiki refuses a query longer than 2000 characters at its transports
/// (`http_api.rs:788-791`); the CLI borrows the same cap.
pub const MAX_QUERY_CHARS: usize = 2000;
/// The largest request body, in bytes.
pub const MAX_BODY_BYTES: usize = 64 * 1024;
/// The largest request head (request line and headers), in bytes.
pub const MAX_HEAD_BYTES: usize = 16 * 1024;
/// The most connections served at once; beyond this a client gets `503`.
pub const MAX_CONNECTIONS: usize = 64;
/// How long one read or write may block before the connection is dropped.
pub const IO_TIMEOUT: Duration = Duration::from_secs(10);

/// How often the accept loop checks for shutdown while no connection arrives.
const ACCEPT_POLL: Duration = Duration::from_millis(5);

/// What opening the index or binding the listener can fail with.
#[derive(Debug)]
#[non_exhaustive]
pub enum ServerError {
    /// The index could not be opened read-only.
    Open(OpenError),
    /// The listener could not be bound or its address read.
    Io(io::Error),
}

impl fmt::Display for ServerError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ServerError::Open(error) => write!(formatter, "cannot open the index: {error}"),
            ServerError::Io(error) => write!(formatter, "network error: {error}"),
        }
    }
}

impl std::error::Error for ServerError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            ServerError::Open(error) => Some(error),
            ServerError::Io(error) => Some(error),
        }
    }
}

impl From<OpenError> for ServerError {
    fn from(error: OpenError) -> Self {
        ServerError::Open(error)
    }
}

impl From<io::Error> for ServerError {
    fn from(error: io::Error) -> Self {
        ServerError::Io(error)
    }
}

/// Everything the server needs to open its index and serve it.
#[derive(Debug, Clone)]
pub struct ServerConfig {
    /// The index file to open read-only.
    pub index: PathBuf,
    /// An explicit dictionary directory for a Japanese index.
    pub dictionary_dir: Option<PathBuf>,
    /// The source tree of a contentless (`source_dir`) index.
    ///
    /// A materialised index clears it at open and ignores it.
    pub source_dir: Option<PathBuf>,
}

impl ServerConfig {
    /// A config for `index` with no dictionary and no source tree.
    pub fn new(index: impl Into<PathBuf>) -> Self {
        ServerConfig {
            index: index.into(),
            dictionary_dir: None,
            source_dir: None,
        }
    }

    /// Attach the runtime dictionary directory a Japanese index records.
    pub fn with_dictionary_dir(mut self, directory: impl Into<PathBuf>) -> Self {
        self.dictionary_dir = Some(directory.into());
        self
    }

    /// Attach the source tree of a contentless index.
    pub fn with_source_dir(mut self, directory: impl Into<PathBuf>) -> Self {
        self.source_dir = Some(directory.into());
        self
    }
}

/// A bound, not yet serving, read-only search server.
///
/// [`bind`](Self::bind) opens the index and binds the listener; [`run`](Self::run)
/// serves on the calling thread and [`serve`](Self::serve) spawns a thread and
/// returns a [`ServerHandle`].  [`with_judge`](Self::with_judge) installs the
/// judge `deep` needs; without one a `deep` request is `409`.
pub struct Server {
    listener: TcpListener,
    index: CorpusIndex,
    judge: Option<Arc<dyn Judge>>,
}

impl Server {
    /// Open `config`'s index read-only and bind `addr`.
    ///
    /// Tests pass `127.0.0.1:0` and read the chosen port with
    /// [`local_addr`](Self::local_addr).  The index is opened with
    /// [`sag2::open_recorded`], so the profile and dictionary it records
    /// decide the query tokenisation.
    pub fn bind(config: ServerConfig, addr: SocketAddr) -> Result<Self, ServerError> {
        let index = open_recorded(
            &config.index,
            config.dictionary_dir.as_deref(),
            QueryOptions {
                source_dir: config.source_dir.clone(),
                ..QueryOptions::default()
            },
        )?;
        let listener = TcpListener::bind(addr)?;
        Ok(Server {
            listener,
            index,
            judge: None,
        })
    }

    /// Install the judge `deep` runs with.
    ///
    /// [`sag2::BatchedJudge`] over a real transport belongs here in a
    /// deployment; the tests use `BatchedJudge::new(OracleJudge::new())`.  The
    /// judge is process state, never request input.
    pub fn with_judge<J: Judge + 'static>(mut self, judge: J) -> Self {
        self.judge = Some(Arc::new(judge));
        self
    }

    /// The address the listener actually bound (port 0 resolves to the chosen
    /// port here).
    pub fn local_addr(&self) -> Result<SocketAddr, ServerError> {
        Ok(self.listener.local_addr()?)
    }

    /// Serve on the calling thread until the listener fails.
    pub fn run(self) -> Result<(), ServerError> {
        let (listener, state) = self.into_state();
        accept_loop(listener, state);
        Ok(())
    }

    /// Serve on a spawned thread and return its handle.
    ///
    /// Dropping the handle (or calling [`ServerHandle::shutdown`]) stops the
    /// accept loop and joins the thread.
    pub fn serve(self) -> Result<ServerHandle, ServerError> {
        let addr = self.listener.local_addr()?;
        let (listener, state) = self.into_state();
        let thread_state = Arc::clone(&state);
        let thread = thread::Builder::new()
            .name("sag2-server".to_owned())
            .spawn(move || accept_loop(listener, thread_state))?;
        Ok(ServerHandle {
            addr,
            state,
            thread: Some(thread),
        })
    }

    fn into_state(self) -> (TcpListener, Arc<State>) {
        let state = State {
            index: self.index,
            judge: self.judge,
            next_request: AtomicU64::new(1),
            open_connections: AtomicUsize::new(0),
            shutdown: AtomicBool::new(false),
        };
        (self.listener, Arc::new(state))
    }
}

/// A running server: the bound address and the thread serving it.
pub struct ServerHandle {
    addr: SocketAddr,
    state: Arc<State>,
    thread: Option<JoinHandle<()>>,
}

impl ServerHandle {
    /// The address the server is bound to.
    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    /// Stop accepting and join the accept thread.
    pub fn shutdown(mut self) {
        self.stop();
    }

    fn stop(&mut self) {
        if self.thread.is_none() {
            return;
        }
        self.state.shutdown.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for ServerHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

struct State {
    index: CorpusIndex,
    judge: Option<Arc<dyn Judge>>,
    /// Monotonic per-process request id source.
    next_request: AtomicU64,
    open_connections: AtomicUsize,
    shutdown: AtomicBool,
}

struct ConnectionGuard {
    state: Arc<State>,
}

impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        self.state.open_connections.fetch_sub(1, Ordering::SeqCst);
    }
}

fn accept_loop(listener: TcpListener, state: Arc<State>) {
    // A nonblocking accept lets the loop observe `shutdown` without a wake
    // connection, so a caller's bind address (including `0.0.0.0`) cannot
    // leave a parked thread that never joins.
    if listener.set_nonblocking(true).is_err() {
        return;
    }
    loop {
        if state.shutdown.load(Ordering::SeqCst) {
            break;
        }
        match listener.accept() {
            Ok((stream, _)) => spawn_connection(&state, stream),
            // A failed accept (idle poll, interrupt, transient resource
            // error) does not end the server; a shutdown request does.
            Err(_) => thread::sleep(ACCEPT_POLL),
        }
    }
}

fn spawn_connection(state: &Arc<State>, stream: TcpStream) {
    // Some platforms inherit the listener's nonblocking flag on accept; force
    // the per-connection socket back to blocking for the read loop.
    let _ = stream.set_nonblocking(false);
    let open = state.open_connections.fetch_add(1, Ordering::SeqCst) + 1;
    if open > MAX_CONNECTIONS {
        state.open_connections.fetch_sub(1, Ordering::SeqCst);
        reject_busy(state, stream);
        return;
    }
    let worker = Arc::clone(state);
    let spawned = thread::Builder::new()
        .name("sag2-server-conn".to_owned())
        .spawn(move || {
            let _guard = ConnectionGuard {
                state: Arc::clone(&worker),
            };
            let _ = handle_connection(&worker, stream);
        });
    if spawned.is_err() {
        // The failed spawn dropped the stream; the guard never ran.
        state.open_connections.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Serve one connection: read the request, route it and write the response.
fn handle_connection(state: &State, stream: TcpStream) -> io::Result<()> {
    let mut stream = stream;
    stream.set_read_timeout(Some(IO_TIMEOUT))?;
    stream.set_write_timeout(Some(IO_TIMEOUT))?;
    let request_id = next_request_id(state);
    match read_request(&mut stream, &request_id)? {
        ReadOutcome::Request(request) => {
            let response = route(state, &request, request_id);
            write_response(&mut stream, &response)
        }
        ReadOutcome::Rejected(response) => write_response(&mut stream, &response),
    }
}

fn next_request_id(state: &State) -> String {
    format!(
        "{:016x}",
        state.next_request.fetch_add(1, Ordering::Relaxed)
    )
}

fn reject_busy(state: &State, mut stream: TcpStream) {
    let request_id = next_request_id(state);
    let response = api_error(503, &request_id, "server_busy", "too many open connections");
    let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
    let _ = write_response(&mut stream, &response);
}

struct HttpRequest {
    method: String,
    target: String,
    body: Vec<u8>,
}

enum ReadOutcome {
    Request(HttpRequest),
    Rejected(Response),
}

enum HeadParse {
    Incomplete,
    Invalid,
    Complete {
        head_len: usize,
        method: String,
        target: String,
        content_length: Option<usize>,
        transfer_encoding: bool,
    },
}

fn parse_head(buffer: &[u8]) -> HeadParse {
    let mut headers = [httparse::EMPTY_HEADER; 32];
    let mut request = httparse::Request::new(&mut headers);
    match request.parse(buffer) {
        Ok(httparse::Status::Partial) => HeadParse::Incomplete,
        Ok(httparse::Status::Complete(head_len)) => {
            let Some(method) = request.method else {
                return HeadParse::Invalid;
            };
            let Some(target) = request.path else {
                return HeadParse::Invalid;
            };
            let mut content_length = None;
            let mut transfer_encoding = false;
            for header in request.headers.iter() {
                if header.name.eq_ignore_ascii_case("content-length") {
                    let Ok(text) = std::str::from_utf8(header.value) else {
                        return HeadParse::Invalid;
                    };
                    let Ok(value) = text.trim().parse::<usize>() else {
                        return HeadParse::Invalid;
                    };
                    content_length = Some(value);
                } else if header.name.eq_ignore_ascii_case("transfer-encoding") {
                    transfer_encoding = true;
                }
            }
            HeadParse::Complete {
                head_len,
                method: method.to_owned(),
                target: target.to_owned(),
                content_length,
                transfer_encoding,
            }
        }
        Err(_) => HeadParse::Invalid,
    }
}

fn read_request(stream: &mut TcpStream, request_id: &str) -> io::Result<ReadOutcome> {
    let mut buffer = Vec::with_capacity(1024);
    loop {
        match parse_head(&buffer) {
            HeadParse::Incomplete => {
                if buffer.len() >= MAX_HEAD_BYTES {
                    return Ok(ReadOutcome::Rejected(api_error(
                        431,
                        request_id,
                        "request_head_too_large",
                        "the request head is too large",
                    )));
                }
                let mut chunk = [0_u8; 4096];
                let read = stream.read(&mut chunk)?;
                if read == 0 {
                    return Ok(ReadOutcome::Rejected(api_error(
                        400,
                        request_id,
                        "invalid_request",
                        "the request head is incomplete",
                    )));
                }
                buffer.extend_from_slice(&chunk[..read]);
            }
            HeadParse::Invalid => {
                return Ok(ReadOutcome::Rejected(api_error(
                    400,
                    request_id,
                    "invalid_request",
                    "the request is not valid HTTP/1.x",
                )));
            }
            HeadParse::Complete {
                head_len,
                method,
                target,
                content_length,
                transfer_encoding,
            } => {
                if head_len > MAX_HEAD_BYTES {
                    return Ok(ReadOutcome::Rejected(api_error(
                        431,
                        request_id,
                        "request_head_too_large",
                        "the request head is too large",
                    )));
                }
                if transfer_encoding {
                    return Ok(ReadOutcome::Rejected(api_error(
                        400,
                        request_id,
                        "invalid_request",
                        "chunked request bodies are not supported",
                    )));
                }
                let content_length = content_length.unwrap_or(0);
                if content_length > MAX_BODY_BYTES {
                    return Ok(ReadOutcome::Rejected(api_error(
                        413,
                        request_id,
                        "request_too_large",
                        "the request body is too large",
                    )));
                }
                let mut body = buffer[head_len..].to_vec();
                if body.len() > content_length {
                    // Bytes past the declared body are not this request's.
                    body.truncate(content_length);
                }
                while body.len() < content_length {
                    let wanted = (content_length - body.len()).min(8192);
                    let mut chunk = vec![0_u8; wanted];
                    let read = stream.read(&mut chunk)?;
                    if read == 0 {
                        return Ok(ReadOutcome::Rejected(api_error(
                            400,
                            request_id,
                            "invalid_request",
                            "the request body is incomplete",
                        )));
                    }
                    body.extend_from_slice(&chunk[..read]);
                }
                return Ok(ReadOutcome::Request(HttpRequest {
                    method,
                    target,
                    body,
                }));
            }
        }
    }
}

struct Response {
    status: u16,
    body: String,
}

impl Response {
    fn json(status: u16, value: &Value) -> Self {
        Response {
            status,
            body: compact_json(value),
        }
    }
}

fn api_error(status: u16, request_id: &str, code: &str, message: &str) -> Response {
    let mut error = Object::new();
    error.insert("code", Value::Str(code.to_owned()));
    error.insert("message", Value::Str(message.to_owned()));
    let mut root = Object::new();
    root.insert("request_id", Value::Str(request_id.to_owned()));
    root.insert("error", Value::Object(error));
    Response::json(status, &Value::Object(root))
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        413 => "Payload Too Large",
        431 => "Request Header Fields Too Large",
        500 => "Internal Server Error",
        503 => "Service Unavailable",
        _ => "Error",
    }
}

fn write_response(stream: &mut TcpStream, response: &Response) -> io::Result<()> {
    let head = format!(
        "HTTP/1.1 {} {}\r\ncontent-type: application/json; charset=utf-8\r\n\
         cache-control: no-store\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
        response.status,
        reason(response.status),
        response.body.len()
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(response.body.as_bytes())?;
    stream.flush()
}

fn route(state: &State, request: &HttpRequest, request_id: String) -> Response {
    let path = request
        .target
        .split('?')
        .next()
        .unwrap_or(request.target.as_str());
    match (request.method.as_str(), path) {
        ("POST", "/v1/search") => search(state, &request.body, request_id),
        ("GET", "/v1/status") => status(state, request_id),
        ("GET", "/v1/folders") => folders(state, request_id),
        (_, "/v1/search" | "/v1/status" | "/v1/folders") => api_error(
            405,
            &request_id,
            "method_not_allowed",
            "the endpoint does not support that HTTP method",
        ),
        _ => api_error(404, &request_id, "not_found", "no such endpoint"),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Fast,
    Deep,
}

impl Mode {
    fn as_str(self) -> &'static str {
        match self {
            Mode::Fast => "fast",
            Mode::Deep => "deep",
        }
    }
}

struct SearchQuery {
    query: String,
    mode: Mode,
    paths: Vec<String>,
    exclude: Vec<String>,
    limit: usize,
}

fn parse_search(body: &[u8]) -> Result<SearchQuery, String> {
    let root: serde_json::Value = serde_json::from_slice(body)
        .map_err(|error| format!("the request body is not valid JSON: {error}"))?;
    let object = root
        .as_object()
        .ok_or_else(|| "the request body must be a JSON object".to_owned())?;
    for key in object.keys() {
        if !matches!(
            key.as_str(),
            "query" | "exclude" | "mode" | "paths" | "limit"
        ) {
            return Err(format!("unknown field {key:?}"));
        }
    }
    let query = object
        .get("query")
        .ok_or_else(|| "`query` is required".to_owned())?
        .as_str()
        .ok_or_else(|| "`query` must be a string".to_owned())?
        .trim();
    if query.is_empty() {
        return Err("`query` must not be empty".to_owned());
    }
    let query_characters = query.chars().count();
    if query_characters > MAX_QUERY_CHARS {
        return Err(format!(
            "`query` is {query_characters} characters; the limit is {MAX_QUERY_CHARS}"
        ));
    }
    let mode = match object
        .get("mode")
        .ok_or_else(|| "`mode` is required".to_owned())?
        .as_str()
    {
        Some("fast") => Mode::Fast,
        Some("deep") => Mode::Deep,
        _ => return Err("`mode` must be \"fast\" or \"deep\"".to_owned()),
    };
    let limit = match object.get("limit") {
        None => DEFAULT_LIMIT,
        Some(value) => {
            let value = value
                .as_u64()
                .ok_or_else(|| "`limit` must be an integer".to_owned())?;
            let value = usize::try_from(value)
                .map_err(|_| format!("`limit` must be between 1 and {MAX_LIMIT}"))?;
            if !(1..=MAX_LIMIT).contains(&value) {
                return Err(format!("`limit` must be between 1 and {MAX_LIMIT}"));
            }
            value
        }
    };
    Ok(SearchQuery {
        query: query.to_owned(),
        mode,
        paths: string_array(object, "paths")?,
        exclude: string_array(object, "exclude")?,
        limit,
    })
}

fn string_array(
    object: &serde_json::Map<String, serde_json::Value>,
    key: &str,
) -> Result<Vec<String>, String> {
    let Some(value) = object.get(key) else {
        return Ok(Vec::new());
    };
    let array = value
        .as_array()
        .ok_or_else(|| format!("`{key}` must be an array of strings"))?;
    let mut strings = Vec::with_capacity(array.len());
    for item in array {
        let text = item
            .as_str()
            .ok_or_else(|| format!("`{key}` must be an array of strings"))?;
        if text.is_empty() {
            return Err(format!("`{key}` entries must not be empty"));
        }
        strings.push(text.to_owned());
    }
    Ok(strings)
}

enum SearchFailure {
    BadRequest(String),
    Internal(String),
}

impl SearchFailure {
    fn into_error(self, request_id: &str) -> Response {
        match self {
            SearchFailure::BadRequest(message) => {
                api_error(400, request_id, "invalid_request", &message)
            }
            SearchFailure::Internal(message) => {
                api_error(500, request_id, "internal_error", &message)
            }
        }
    }
}

fn search(state: &State, body: &[u8], request_id: String) -> Response {
    let request = match parse_search(body) {
        Ok(request) => request,
        Err(message) => return api_error(400, &request_id, "invalid_request", &message),
    };
    if request.mode == Mode::Deep && state.judge.is_none() {
        return api_error(
            409,
            &request_id,
            "decision_not_configured",
            "deep search needs a judge configured on the server; this server has none",
        );
    }
    let started = Instant::now();
    let (results, truncated) = match run_search(state, &request) {
        Ok(outcome) => outcome,
        Err(failure) => return failure.into_error(&request_id),
    };
    let elapsed_ms = started.elapsed().as_millis().min(i64::MAX as u128) as i64;
    let mut root = Object::new();
    root.insert("request_id", Value::Str(request_id));
    root.insert("mode", Value::Str(request.mode.as_str().to_owned()));
    root.insert("elapsed_ms", Value::Int(elapsed_ms));
    root.insert("results", Value::Array(results));
    root.insert("truncated", Value::Bool(truncated));
    Response::json(200, &Value::Object(root))
}

fn run_search(state: &State, request: &SearchQuery) -> Result<(Vec<Value>, bool), SearchFailure> {
    let scope = state
        .index
        .resolve_scope(&request.paths, &request.exclude)
        .map_err(scope_failure)?;
    let expression = state
        .index
        .match_query(&request.query)
        .map_err(|error| SearchFailure::Internal(format!("cannot build the query: {error}")))?;
    match request.mode {
        Mode::Fast => fast(state, request, &expression, scope.as_deref()),
        Mode::Deep => deep(state, request, scope),
    }
}

fn scope_failure(error: QueryError) -> SearchFailure {
    match error {
        QueryError::ScopeUnsupported => SearchFailure::BadRequest(
            "paths/exclude need a contentless (source_dir) index; this index stores no path map"
                .to_owned(),
        ),
        QueryError::ScopePattern { .. } => SearchFailure::BadRequest(error.to_string()),
        other => SearchFailure::Internal(other.to_string()),
    }
}

fn fast(
    state: &State,
    request: &SearchQuery,
    expression: &str,
    scope: Option<&[i64]>,
) -> Result<(Vec<Value>, bool), SearchFailure> {
    // FTS5 rejects an empty expression, and the reference returns no
    // candidates before retrieving; an empty expression is a legal query.
    let hits = if expression.is_empty() {
        Vec::new()
    } else {
        state
            .index
            .retrieve_scoped(
                expression,
                &Default::default(),
                request.limit + 1,
                None,
                scope,
            )
            .map_err(|error| SearchFailure::Internal(format!("retrieval failed: {error}")))?
    };
    let truncated = hits.len() > request.limit;
    let results = hits
        .iter()
        .take(request.limit)
        .map(|hit| hit_value(&state.index, hit, hit.score))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| SearchFailure::Internal(error.to_string()))?;
    Ok((results, truncated))
}

fn deep(
    state: &State,
    request: &SearchQuery,
    scope: Option<Arc<[i64]>>,
) -> Result<(Vec<Value>, bool), SearchFailure> {
    let judge: &dyn Judge = &**state
        .judge
        .as_ref()
        .expect("a deep request checked the judge before this call");
    let options = SearchOptions {
        // One beyond the caller's limit so `truncated` is observable; the
        // extra candidate changes no requested result.
        candidate_k: request.limit + 1,
        scope,
        ..SearchOptions::default()
    };
    let result = sag2::search(&state.index, judge, &request.query, &options)
        .map_err(|error| SearchFailure::Internal(format!("search failed: {error}")))?;
    let truncated = result.candidates.len() > request.limit;
    let results = result
        .candidates
        .iter()
        .take(request.limit)
        .map(|candidate| hit_value(&state.index, &candidate.hit, candidate.jev_score))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| SearchFailure::Internal(error.to_string()))?;
    Ok((results, truncated))
}

/// One result row: the S7-3 identity and span fields, without the judge-only
/// scores of the CLI's fixture-facing report.
fn hit_value(index: &CorpusIndex, hit: &Hit, score: f64) -> Result<Value, QueryError> {
    let identity = index.source_identity(hit.document_id)?;
    let mut object = Object::new();
    object.insert("document_id", Value::Int(hit.document_id));
    object.insert("title", Value::Str(hit.title.clone()));
    object.insert("score", Value::Float(score));
    match identity {
        Some((path, sha256)) => {
            object.insert("path", Value::Str(path));
            object.insert("sha256", Value::Str(sha256));
        }
        None => {
            object.insert("path", Value::Null);
            object.insert("sha256", Value::Null);
        }
    }
    let (start_char, end_char) = match (hit.spans.first(), hit.spans.last()) {
        (Some(first), Some(last)) => (Value::Int(first.0 as i64), Value::Int(last.1 as i64)),
        _ => (Value::Null, Value::Null),
    };
    object.insert("start_char", start_char);
    object.insert("end_char", end_char);
    Ok(Value::Object(object))
}

fn status(state: &State, request_id: String) -> Response {
    let statistics = state.index.statistics();
    let mut root = Object::new();
    root.insert("request_id", Value::Str(request_id));
    root.insert(
        "index",
        Value::Str(state.index.path().display().to_string()),
    );
    root.insert("profile", Value::Str(state.index.profile().to_string()));
    root.insert("documents", Value::Int(statistics.document_count));
    root.insert("chunks", Value::Int(statistics.total));
    root.insert(
        "modes",
        Value::Array(vec![
            Value::Str(Mode::Fast.as_str().to_owned()),
            Value::Str(Mode::Deep.as_str().to_owned()),
        ]),
    );
    root.insert("decision_configured", Value::Bool(state.judge.is_some()));
    Response::json(200, &Value::Object(root))
}

fn folders(state: &State, request_id: String) -> Response {
    let mut names: BTreeSet<String> = BTreeSet::new();
    // A materialised index stores no `source_files`; its folder list is empty
    // rather than an error.
    if state.index.source_dir().is_some() {
        let rows = match state.index.source_files() {
            Ok(rows) => rows,
            Err(error) => {
                return api_error(
                    500,
                    &request_id,
                    "internal_error",
                    &format!("cannot read the source map: {error}"),
                )
            }
        };
        for file in rows {
            let path = file.path;
            let mut components = path.split(['/', '\\']);
            let Some(top) = components.next() else {
                continue;
            };
            if !top.is_empty() && components.next().is_some() {
                names.insert(top.to_owned());
            }
        }
    }
    let mut root = Object::new();
    root.insert("request_id", Value::Str(request_id));
    root.insert(
        "folders",
        Value::Array(names.into_iter().map(Value::Str).collect()),
    );
    Response::json(200, &Value::Object(root))
}
