//! `B23` (`S7-8`): the MCP protocol surface and its four read-only tools.
//!
//! Every test builds its own contentless index and drives [`Server::handle`]
//! directly, so the protocol bytes are the only transport under test.

use std::fs;
use std::path::{Path, PathBuf};

use sag2::{CorpusIndex, Document, DocumentIdx, IndexOptions, QueryOptions, RebuildPolicy};
use serde_json::{json, Value};

use sag2_mcp::Server;

const A: &str = "# Harbor\n\nThe harbor holds boats and a calm harbor.\n";
const B: &str = "# Market\n\nThe market sells fish near the harbor.\n";
const C: &str = "The harbor appears again in the notes.\n";

struct Fixture {
    _directory: tempfile::TempDir,
    tree: PathBuf,
    index: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let directory = tempfile::tempdir().expect("temp dir");
        let tree = directory.path().join("sources");
        fs::create_dir_all(tree.join("notes")).expect("tree");
        fs::write(tree.join("a.md"), A).expect("a");
        fs::write(tree.join("b.md"), B).expect("b");
        fs::write(tree.join("notes/c.md"), C).expect("c");
        let index = directory.path().join("index.sqlite");
        build(&tree, &index);
        Fixture {
            _directory: directory,
            tree,
            index,
        }
    }

    fn server(&self) -> Server {
        Server::new(self.open())
    }

    fn open(&self) -> CorpusIndex {
        sag2::open_recorded(
            &self.index,
            None,
            QueryOptions {
                source_dir: Some(self.tree.clone()),
                ..QueryOptions::default()
            },
        )
        .expect("reopen")
    }
}

fn build(tree: &Path, index: &Path) {
    let documents: Vec<Document> = ["a.md", "b.md", "notes/c.md"]
        .iter()
        .map(|path| Document {
            title: path,
            text: "",
            path: Some(path),
            idx: DocumentIdx::Absent,
        })
        .collect();
    CorpusIndex::open(
        index,
        &documents,
        "mcp-fixture",
        IndexOptions {
            source_dir: Some(tree.to_path_buf()),
            rebuild: RebuildPolicy::Always,
            ..IndexOptions::default()
        },
    )
    .expect("build");
}

fn request(server: &Server, body: Value) -> Value {
    server.handle(&body).expect("a response is due")
}

fn call(server: &Server, name: &str, arguments: Value) -> Value {
    request(
        server,
        json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/call",
            "params": { "name": name, "arguments": arguments },
        }),
    )
}

fn structured(response: &Value) -> &Value {
    &response["result"]["structuredContent"]
}

#[test]
fn initialize_negotiates_a_supported_protocol_and_ignores_notifications() {
    let fixture = Fixture::new();
    let server = fixture.server();

    let reply = request(
        &server,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": { "protocolVersion": "2024-11-05", "capabilities": {}, "clientInfo": { "name": "test" } },
        }),
    );
    assert_eq!(reply["result"]["protocolVersion"], "2024-11-05");
    assert_eq!(reply["result"]["serverInfo"]["name"], "sag2-mcp");
    assert!(reply["result"]["capabilities"]["tools"].is_object());
    assert!(reply["result"]["instructions"]
        .as_str()
        .unwrap()
        .contains("read-only"));

    // An unknown requested version falls back to the server's preferred one.
    let reply = request(
        &server,
        json!({ "jsonrpc": "2.0", "id": 2, "method": "initialize", "params": {} }),
    );
    assert_eq!(
        reply["result"]["protocolVersion"],
        sag2_mcp::PROTOCOL_VERSION
    );

    // Notifications get no bytes at all, known or unknown.
    assert!(server
        .handle(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }))
        .is_none());
    assert!(server
        .handle(&json!({ "jsonrpc": "2.0", "method": "notifications/something" }))
        .is_none());

    let reply = request(
        &server,
        json!({ "jsonrpc": "2.0", "id": 3, "method": "ping" }),
    );
    assert_eq!(reply["result"], json!({}));
}

#[test]
fn tools_list_pins_the_read_only_annotations_and_schemas() {
    let fixture = Fixture::new();
    let server = fixture.server();
    let reply = request(
        &server,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }),
    );
    let tools = reply["result"]["tools"].as_array().expect("tools array");
    let names: Vec<&str> = tools
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        vec!["sag2_search", "sag2_read", "sag2_grep", "sag2_list"]
    );
    for tool in tools {
        assert_eq!(tool["annotations"]["readOnlyHint"], true, "{tool}");
        assert_eq!(tool["annotations"]["destructiveHint"], false, "{tool}");
        assert_eq!(tool["annotations"]["idempotentHint"], true, "{tool}");
        assert_eq!(tool["annotations"]["openWorldHint"], false, "{tool}");
        assert_eq!(tool["inputSchema"]["type"], "object", "{tool}");
        assert_eq!(tool["inputSchema"]["additionalProperties"], false, "{tool}");
    }
    assert_eq!(tools[0]["inputSchema"]["required"], json!(["query"]));
    assert_eq!(tools[1]["inputSchema"]["required"], json!(["path"]));
    assert_eq!(tools[2]["inputSchema"]["required"], json!(["query"]));
    assert!(tools[3]["inputSchema"].get("required").is_none());
}

#[test]
fn search_locations_round_trip_through_read() {
    let fixture = Fixture::new();
    let server = fixture.server();
    let reply = call(&server, "sag2_search", json!({ "query": "harbor" }));
    assert_eq!(reply["result"]["isError"], false, "{reply}");
    let body = structured(&reply);
    assert_eq!(body["total"], 3, "one result per matching file: {body}");
    let sources = body["sources"].as_array().expect("sources");
    let locations = body["locations"].as_array().expect("locations");
    assert_eq!(sources.len(), 3);
    assert_eq!(locations.len(), 3);

    for location in locations {
        let source_index = location["source_index"].as_u64().unwrap() as usize;
        let source = &sources[source_index];
        assert_eq!(location["path"], source["path"]);
        assert_eq!(location["offset"], source["start_char"]);
        assert_eq!(
            location["length"].as_u64().unwrap(),
            source["end_char"].as_u64().unwrap() - source["start_char"].as_u64().unwrap()
        );
        let read = call(
            &server,
            "sag2_read",
            json!({
                "path": location["path"],
                "offset": location["offset"],
                "length": location["length"],
            }),
        );
        assert_eq!(read["result"]["isError"], false, "{read}");
        assert_eq!(structured(&read)["content"], source["content"]);
        assert_eq!(structured(&read)["version"], source["version"]);
    }
}

#[test]
fn grep_locations_round_trip_through_read() {
    let fixture = Fixture::new();
    let server = fixture.server();
    let reply = call(&server, "sag2_grep", json!({ "query": "harbor" }));
    assert_eq!(reply["result"]["isError"], false, "{reply}");
    let body = structured(&reply);
    let matches = body["matches"].as_array().expect("matches");
    assert_eq!(matches.len(), 5, "{body}");
    let first = &matches[0];
    assert_eq!(first["path"], "a.md");
    assert_eq!(first["line"], 1, "the Markdown heading is line 1");
    let read = call(
        &server,
        "sag2_read",
        json!({
            "path": first["path"],
            "offset": first["offset"],
            "length": first["length"],
        }),
    );
    assert_eq!(structured(&read)["content"], "Harbor");
}

#[test]
fn search_scope_only_narrows_the_corpus() {
    let fixture = Fixture::new();
    let server = fixture.server();

    let reply = call(
        &server,
        "sag2_search",
        json!({ "query": "harbor", "path": "notes" }),
    );
    let body = structured(&reply);
    assert_eq!(body["total"], 1, "{body}");
    assert!(body["sources"]
        .as_array()
        .unwrap()
        .iter()
        .all(|source| source["path"] == "notes/c.md"));

    let reply = call(
        &server,
        "sag2_search",
        json!({ "query": "harbor", "exclude": ["notes/**"] }),
    );
    let body = structured(&reply);
    assert_eq!(body["total"], 2, "{body}");
    assert!(body["sources"]
        .as_array()
        .unwrap()
        .iter()
        .all(|source| source["path"] != "notes/c.md"));

    let reply = call(
        &server,
        "sag2_search",
        json!({ "query": "harbor", "path": "missing" }),
    );
    let body = structured(&reply);
    assert_eq!(body["total"], 0, "{body}");
    assert!(body["sources"].as_array().unwrap().is_empty());
    assert_eq!(body["has_more"], false);
}

#[test]
fn list_returns_the_indexed_files_in_depth_first_order() {
    let fixture = Fixture::new();
    let server = fixture.server();

    let reply = call(&server, "sag2_list", json!({}));
    let body = structured(&reply);
    assert_eq!(body["order"], "path_depth_first");
    let paths: Vec<&str> = body["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["path"].as_str().unwrap())
        .collect();
    assert_eq!(paths, vec!["a.md", "b.md", "notes/c.md"]);
    assert_eq!(body["has_more"], false);

    let reply = call(&server, "sag2_list", json!({ "recursive": false }));
    let body = structured(&reply);
    let paths: Vec<&str> = body["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["path"].as_str().unwrap())
        .collect();
    assert_eq!(paths, vec!["a.md", "b.md"]);

    let reply = call(&server, "sag2_list", json!({ "offset": 1, "length": 1 }));
    let body = structured(&reply);
    assert_eq!(body["items"][0]["path"], "b.md");
    assert_eq!(body["next_offset"], 2);
    assert_eq!(body["has_more"], true);
}

#[test]
fn unknown_tools_and_methods_are_protocol_errors() {
    let fixture = Fixture::new();
    let server = fixture.server();

    let reply = call(&server, "sag2_write", json!({ "path": "a.md" }));
    assert_eq!(reply["error"]["code"], -32602, "{reply}");
    assert!(reply["error"]["message"]
        .as_str()
        .unwrap()
        .contains("unknown tool"));

    let reply = request(
        &server,
        json!({ "jsonrpc": "2.0", "id": 4, "method": "resources/list" }),
    );
    assert_eq!(reply["error"]["code"], -32601, "{reply}");

    let parse = server.handle_line("{").expect("a parse error response");
    assert_eq!(parse["error"]["code"], -32700);
    assert_eq!(parse["id"], Value::Null);

    let invalid = server
        .handle_line("42")
        .expect("an invalid request response");
    assert_eq!(invalid["error"]["code"], -32600);

    // A notification carrying an unknown method still gets no response.
    assert!(server
        .handle(&json!({ "jsonrpc": "2.0", "method": "resources/list" }))
        .is_none());
}

#[test]
fn tool_failures_are_result_errors_and_no_write_tool_exists() {
    let fixture = Fixture::new();
    let server = fixture.server();

    for name in ["sag2_write", "sag2_delete", "sag2_move", "sag2_build"] {
        let reply = call(&server, name, json!({}));
        assert_eq!(reply["error"]["code"], -32602, "{name} must not exist");
    }

    let reply = call(
        &server,
        "sag2_search",
        json!({ "query": "harbor", "foo": 1 }),
    );
    assert_eq!(reply["result"]["isError"], true, "{reply}");
    assert!(reply["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("unknown argument"));

    let reply = call(&server, "sag2_read", json!({}));
    assert_eq!(reply["result"]["isError"], true, "{reply}");
    assert!(reply["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("`path` is required"));

    let reply = call(&server, "sag2_grep", json!({ "query": "" }));
    assert_eq!(reply["result"]["isError"], true, "{reply}");

    let reply = call(&server, "sag2_list", json!({ "path": "missing" }));
    assert_eq!(reply["result"]["isError"], true, "{reply}");

    // A file changed after the build is the index's typed error, not stale text.
    fs::write(fixture.tree.join("a.md"), "rewritten after the build\n").expect("edit");
    let reply = call(&server, "sag2_read", json!({ "path": "a.md" }));
    assert_eq!(reply["result"]["isError"], true, "{reply}");
    assert!(reply["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("Source changed since indexing"));
}

#[test]
fn stdio_serves_one_response_line_per_request() {
    let fixture = Fixture::new();
    let server = fixture.server();
    let input = concat!(
        "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{}}\n",
        "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/list\"}\n",
    );
    let mut output = Vec::new();
    server
        .run_stdio(std::io::Cursor::new(input.as_bytes()), &mut output)
        .expect("stdio runs");
    let lines: Vec<&str> = std::str::from_utf8(&output)
        .expect("UTF-8")
        .lines()
        .collect();
    assert_eq!(lines.len(), 2, "the notification produced no line");
    let first: Value = serde_json::from_str(lines[0]).expect("JSON");
    let second: Value = serde_json::from_str(lines[1]).expect("JSON");
    assert_eq!(first["id"], 1);
    assert_eq!(second["id"], 2);
    assert!(second["result"]["tools"].is_array());
}
