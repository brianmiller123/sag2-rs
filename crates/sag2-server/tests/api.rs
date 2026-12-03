//! Real-TCP endpoint tests for the read-only search API.
//!
//! Every test binds `127.0.0.1:0` and talks to the server over a socket, so
//! the transport (parsing, body handling, threading) is exercised, not just
//! the handler functions.

use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

use sag2::{
    CorpusIndex, Document, DocumentIdx, IndexOptions, Judge, QueryOptions, RebuildPolicy,
    SearchOptions,
};
use sag2_server::{Server, ServerConfig, ServerHandle, MAX_BODY_BYTES, MAX_QUERY_CHARS};
use serde_json::{json, Value};
use tempfile::TempDir;

const ALPHA: &str = "The harbour anchor birthplace depicts the town.";
const BETA: &str = "The harbour market lists the anchor rope.";
const GAMMA: &str = "A distant guide about mountain trails.";
const TOP: &str = "Harbour notes at the root.";

fn corpus() -> Vec<Document<'static>> {
    vec![
        Document {
            title: "Anchor",
            text: ALPHA,
            path: Some("docs/alpha.md"),
            idx: DocumentIdx::Absent,
        },
        Document {
            title: "Beta",
            text: BETA,
            path: Some("docs/beta.md"),
            idx: DocumentIdx::Absent,
        },
        Document {
            title: "Gamma",
            text: GAMMA,
            path: Some("guides/gamma.md"),
            idx: DocumentIdx::Absent,
        },
        Document {
            title: "Top",
            text: TOP,
            path: Some("top.md"),
            idx: DocumentIdx::Absent,
        },
    ]
}

fn write_sources(root: &Path) {
    fs::create_dir_all(root.join("docs")).expect("docs dir");
    fs::create_dir_all(root.join("guides")).expect("guides dir");
    fs::write(root.join("docs/alpha.md"), ALPHA).expect("alpha");
    fs::write(root.join("docs/beta.md"), BETA).expect("beta");
    fs::write(root.join("guides/gamma.md"), GAMMA).expect("gamma");
    fs::write(root.join("top.md"), TOP).expect("top");
}

/// Build an index; `source` is the contentless source tree, `None` for a
/// materialised build.
fn build_index(root: &Path, source: Option<&Path>) -> PathBuf {
    let path = root.join("index.sqlite");
    let documents = corpus();
    let options = IndexOptions {
        index_workers: 1,
        source_dir: source.map(Path::to_path_buf),
        rebuild: RebuildPolicy::Always,
        ..IndexOptions::default()
    };
    let (handle, _) =
        CorpusIndex::open(&path, &documents, "sag2-server-api", options).expect("build the index");
    drop(handle);
    path
}

struct Fixture {
    _directory: TempDir,
    index: PathBuf,
    source: PathBuf,
}

fn contentless_fixture() -> Fixture {
    let directory = tempfile::tempdir().expect("temp dir");
    let source = directory.path().join("source");
    fs::create_dir_all(&source).expect("source dir");
    write_sources(&source);
    let index = build_index(&source, Some(&source));
    Fixture {
        _directory: directory,
        index,
        source,
    }
}

fn start(index: &Path, source: Option<&Path>) -> ServerHandle {
    let mut config = ServerConfig::new(index);
    if let Some(source) = source {
        config = config.with_source_dir(source);
    }
    Server::bind(config, "127.0.0.1:0".parse().expect("loopback"))
        .expect("bind")
        .serve()
        .expect("serve")
}

fn start_with_judge<J: Judge + 'static>(
    index: &Path,
    source: Option<&Path>,
    judge: J,
) -> ServerHandle {
    let mut config = ServerConfig::new(index);
    if let Some(source) = source {
        config = config.with_source_dir(source);
    }
    Server::bind(config, "127.0.0.1:0".parse().expect("loopback"))
        .expect("bind")
        .with_judge(judge)
        .serve()
        .expect("serve")
}

struct Reply {
    status: u16,
    body: Value,
}

fn call(addr: SocketAddr, method: &str, path: &str, body: Option<&str>) -> Reply {
    let payload = body.unwrap_or("");
    let mut stream = TcpStream::connect(addr).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("read timeout");
    let head = format!(
        "{method} {path} HTTP/1.1\r\nhost: localhost\r\n\
         content-type: application/json\r\ncontent-length: {}\r\n\
         connection: close\r\n\r\n",
        payload.len()
    );
    stream.write_all(head.as_bytes()).expect("write head");
    stream.write_all(payload.as_bytes()).expect("write body");
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).expect("read response");
    let split = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .expect("response head terminator");
    let head = std::str::from_utf8(&raw[..split]).expect("utf-8 head");
    let status = head
        .lines()
        .next()
        .expect("status line")
        .split(' ')
        .nth(1)
        .expect("status code")
        .parse()
        .expect("numeric status");
    let body = if raw.len() == split + 4 {
        Value::Null
    } else {
        serde_json::from_slice(&raw[split + 4..]).expect("JSON body")
    };
    Reply { status, body }
}

fn search(addr: SocketAddr, body: Value) -> Reply {
    call(addr, "POST", "/v1/search", Some(&body.to_string()))
}

fn open(index: &Path, source: &Path) -> CorpusIndex {
    sag2::open_recorded(
        index,
        None,
        QueryOptions {
            source_dir: Some(source.to_path_buf()),
            ..QueryOptions::default()
        },
    )
    .expect("open the index")
}

#[test]
fn fast_results_match_the_library_ranking() {
    let fixture = contentless_fixture();
    let handle = start(&fixture.index, Some(&fixture.source));
    let reply = search(
        handle.local_addr(),
        json!({"query": "anchor", "mode": "fast"}),
    );
    assert_eq!(reply.status, 200, "body: {}", reply.body);
    assert_eq!(reply.body["mode"].as_str(), Some("fast"));
    assert_eq!(reply.body["truncated"].as_bool(), Some(false));
    let results = reply.body["results"].as_array().expect("results");
    assert!(!results.is_empty());

    let index = open(&fixture.index, &fixture.source);
    let expression = index.match_query("anchor").expect("query expression");
    let expected = index
        .retrieve_scoped(&expression, &Default::default(), 10, None, None)
        .expect("library retrieval");
    assert_eq!(results.len(), expected.len());
    for (result, hit) in results.iter().zip(expected.iter()) {
        assert_eq!(result["document_id"].as_i64(), Some(hit.document_id));
        assert_eq!(result["title"].as_str(), Some(hit.title.as_str()));
        assert_eq!(result["score"].as_f64(), Some(hit.score));
        let (path, sha256) = index
            .source_identity(hit.document_id)
            .expect("source identity")
            .expect("contentless identity");
        assert_eq!(result["path"].as_str(), Some(path.as_str()));
        assert_eq!(result["sha256"].as_str(), Some(sha256.as_str()));
        assert_eq!(
            result["start_char"].as_u64(),
            Some(hit.spans.first().expect("span").0)
        );
        assert_eq!(
            result["end_char"].as_u64(),
            Some(hit.spans.last().expect("span").1)
        );
    }
}

#[test]
fn paths_and_exclude_narrow_the_scope() {
    let fixture = contentless_fixture();
    let handle = start(&fixture.index, Some(&fixture.source));
    let addr = handle.local_addr();

    let all = search(
        addr,
        json!({"query": "harbour", "mode": "fast", "limit": 10}),
    );
    assert_eq!(all.status, 200, "body: {}", all.body);
    assert_eq!(all.body["results"].as_array().expect("results").len(), 3);

    let docs = search(
        addr,
        json!({"query": "harbour", "mode": "fast", "limit": 10, "paths": ["docs"]}),
    );
    let results = docs.body["results"].as_array().expect("results");
    assert_eq!(results.len(), 2);
    for result in results {
        assert!(result["path"].as_str().expect("path").starts_with("docs/"));
    }

    let excluded = search(
        addr,
        json!({"query": "harbour", "mode": "fast", "limit": 10, "exclude": ["docs/alpha.md"]}),
    );
    assert_eq!(
        excluded.body["results"].as_array().expect("results").len(),
        2
    );

    let missing = search(
        addr,
        json!({"query": "harbour", "mode": "fast", "limit": 10, "paths": ["missing"]}),
    );
    assert_eq!(missing.status, 200);
    assert_eq!(
        missing.body["results"].as_array().expect("results").len(),
        0
    );
    assert_eq!(missing.body["truncated"].as_bool(), Some(false));
}

#[test]
fn limit_and_truncated_are_exact() {
    let fixture = contentless_fixture();
    let handle = start(&fixture.index, Some(&fixture.source));
    let addr = handle.local_addr();

    let two = search(
        addr,
        json!({"query": "harbour", "mode": "fast", "limit": 2}),
    );
    assert_eq!(two.body["results"].as_array().expect("results").len(), 2);
    assert_eq!(two.body["truncated"].as_bool(), Some(true));

    let three = search(
        addr,
        json!({"query": "harbour", "mode": "fast", "limit": 3}),
    );
    assert_eq!(three.body["results"].as_array().expect("results").len(), 3);
    assert_eq!(three.body["truncated"].as_bool(), Some(false));

    let four = search(
        addr,
        json!({"query": "harbour", "mode": "fast", "limit": 4}),
    );
    assert_eq!(four.body["results"].as_array().expect("results").len(), 3);
    assert_eq!(four.body["truncated"].as_bool(), Some(false));
}

#[test]
fn deep_without_a_judge_is_decision_not_configured() {
    let fixture = contentless_fixture();
    let handle = start(&fixture.index, Some(&fixture.source));
    let addr = handle.local_addr();

    let reply = search(addr, json!({"query": "anchor", "mode": "deep"}));
    assert_eq!(reply.status, 409, "body: {}", reply.body);
    assert_eq!(
        reply.body["error"]["code"].as_str(),
        Some("decision_not_configured")
    );

    let status = call(addr, "GET", "/v1/status", None);
    assert_eq!(status.body["decision_configured"].as_bool(), Some(false));
}

#[test]
fn deep_with_oracle_returns_the_library_ranking() {
    let fixture = contentless_fixture();
    let handle = start_with_judge(
        &fixture.index,
        Some(&fixture.source),
        sag2::BatchedJudge::new(sag2::OracleJudge::new()),
    );
    let reply = search(
        handle.local_addr(),
        json!({"query": "anchor", "mode": "deep", "limit": 5}),
    );
    assert_eq!(reply.status, 200, "body: {}", reply.body);
    assert_eq!(reply.body["mode"].as_str(), Some("deep"));
    let results = reply.body["results"].as_array().expect("results");
    assert!(!results.is_empty());

    let index = open(&fixture.index, &fixture.source);
    let options = SearchOptions {
        candidate_k: 6,
        ..SearchOptions::default()
    };
    let expected = sag2::search(
        &index,
        &sag2::BatchedJudge::new(sag2::OracleJudge::new()),
        "anchor",
        &options,
    )
    .expect("library search");
    assert_eq!(results.len(), expected.candidates.len().min(5));
    for (result, candidate) in results.iter().zip(expected.candidates.iter()) {
        assert_eq!(
            result["document_id"].as_i64(),
            Some(candidate.hit.document_id)
        );
        assert_eq!(result["title"].as_str(), Some(candidate.hit.title.as_str()));
        assert_eq!(result["score"].as_f64(), Some(candidate.jev_score));
    }
}

#[test]
fn status_and_folders_describe_the_index() {
    let fixture = contentless_fixture();
    let handle = start(&fixture.index, Some(&fixture.source));
    let addr = handle.local_addr();

    let status = call(addr, "GET", "/v1/status", None);
    assert_eq!(status.status, 200);
    assert_eq!(status.body["profile"].as_str(), Some("sag2-zh-v1"));
    assert_eq!(status.body["documents"].as_i64(), Some(4));
    assert!(status.body["chunks"].as_i64().expect("chunks") >= 4);
    assert_eq!(status.body["modes"], json!(["fast", "deep"]));
    assert_eq!(status.body["decision_configured"].as_bool(), Some(false));
    assert!(status.body["index"]
        .as_str()
        .expect("index")
        .ends_with("index.sqlite"));

    let folders = call(addr, "GET", "/v1/folders", None);
    assert_eq!(folders.status, 200);
    assert_eq!(folders.body["folders"], json!(["docs", "guides"]));
}

#[test]
fn a_materialised_index_has_null_source_fields_and_no_folders() {
    let directory = tempfile::tempdir().expect("temp dir");
    let index = build_index(directory.path(), None);
    let handle = start(&index, None);
    let addr = handle.local_addr();

    let reply = search(addr, json!({"query": "anchor", "mode": "fast"}));
    assert_eq!(reply.status, 200, "body: {}", reply.body);
    let results = reply.body["results"].as_array().expect("results");
    assert!(!results.is_empty());
    for result in results {
        assert_eq!(result["path"], json!(null));
        assert_eq!(result["sha256"], json!(null));
        assert!(result["start_char"].is_i64());
        assert!(result["end_char"].is_i64());
    }

    let folders = call(addr, "GET", "/v1/folders", None);
    assert_eq!(folders.body["folders"], json!([]));

    let scoped = search(
        addr,
        json!({"query": "anchor", "mode": "fast", "paths": ["docs"]}),
    );
    assert_eq!(scoped.status, 400, "body: {}", scoped.body);
    assert_eq!(
        scoped.body["error"]["code"].as_str(),
        Some("invalid_request")
    );
}

#[test]
fn malformed_requests_are_rejected() {
    let fixture = contentless_fixture();
    let handle = start(&fixture.index, Some(&fixture.source));
    let addr = handle.local_addr();

    let malformed = call(addr, "POST", "/v1/search", Some("{"));
    assert_eq!(malformed.status, 400);
    assert_eq!(
        malformed.body["error"]["code"].as_str(),
        Some("invalid_request")
    );

    assert_eq!(call(addr, "GET", "/v1/unknown", None).status, 404);
    assert_eq!(call(addr, "GET", "/v1/search", None).status, 405);
    assert_eq!(call(addr, "POST", "/v1/status", Some("{}")).status, 405);

    for body in [
        json!({"mode": "fast"}),
        json!({"query": "   ", "mode": "fast"}),
        json!({"query": "anchor"}),
        json!({"query": "anchor", "mode": "sql"}),
        json!({"query": "anchor", "mode": "fast", "limit": 0}),
        json!({"query": "anchor", "mode": "fast", "limit": 101}),
        json!({"query": "anchor", "mode": "fast", "limit": "ten"}),
        json!({"query": "anchor", "mode": "fast", "paths": "docs"}),
        json!({"query": "anchor", "mode": "fast", "exclude": [""]}),
        json!({"query": "anchor", "mode": "fast", "unknown": true}),
    ] {
        let reply = search(addr, body.clone());
        assert_eq!(reply.status, 400, "body: {body}");
    }

    let long = "a".repeat(MAX_QUERY_CHARS + 1);
    let reply = search(addr, json!({"query": long, "mode": "fast"}));
    assert_eq!(reply.status, 400);
}

#[test]
fn a_body_over_the_cap_is_413() {
    let fixture = contentless_fixture();
    let handle = start(&fixture.index, Some(&fixture.source));

    let mut stream = TcpStream::connect(handle.local_addr()).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("read timeout");
    let head = format!(
        "POST /v1/search HTTP/1.1\r\nhost: localhost\r\ncontent-length: {}\r\n\
         connection: close\r\n\r\n",
        MAX_BODY_BYTES + 1
    );
    stream.write_all(head.as_bytes()).expect("write head");
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).expect("read response");
    assert!(
        raw.starts_with(b"HTTP/1.1 413"),
        "got: {:?}",
        String::from_utf8_lossy(&raw[..raw.len().min(80)])
    );
}

#[test]
fn concurrent_fast_requests_are_served() {
    let fixture = contentless_fixture();
    let handle = start(&fixture.index, Some(&fixture.source));
    let addr = handle.local_addr();

    let replies: Vec<Reply> = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..8)
            .map(|_| scope.spawn(move || search(addr, json!({"query": "harbour", "mode": "fast"}))))
            .collect();
        workers
            .into_iter()
            .map(|worker| worker.join().expect("worker"))
            .collect()
    });
    for reply in replies {
        assert_eq!(reply.status, 200, "body: {}", reply.body);
        assert_eq!(reply.body["results"].as_array().expect("results").len(), 3);
    }
}
