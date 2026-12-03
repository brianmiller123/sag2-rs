//! End-to-end `explore` on the real binary: a materialised index built by
//! `sag2-cli build`, then one related-document lookup.  The library tests
//! cover the contentless (sha256 source) path.

use std::fs;
use std::process::{Command, Output};

fn run(arguments: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_sag2-cli"))
        .args(arguments)
        // A developer's exported dictionary belongs to their own indexes; the
        // default profile refuses one.
        .env_remove("SAG2_DICT_DIR")
        .output()
        .expect("the binary runs")
}

fn stdout(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).expect("stdout is UTF-8")
}

fn stderr(output: &Output) -> String {
    String::from_utf8(output.stderr.clone()).expect("stderr is UTF-8")
}

#[test]
fn explore_lists_the_related_document_and_writes_only_a_side_car() {
    let directory = tempfile::tempdir().expect("temp dir");
    let corpus = directory.path().join("corpus.jsonl");
    fs::write(
        &corpus,
        concat!(
            "{\"title\":\"Raft guide\",\"text\":\"The raft consensus protocol elects a leader through log replication.\"}\n",
            "{\"title\":\"Consensus notes\",\"text\":\"Raft leader election replicates the log for every follower.\"}\n",
            "{\"title\":\"Garden\",\"text\":\"Tomato seedlings ripen in the greenhouse while the irrigation timer waters the beds.\"}\n",
        ),
    )
    .expect("corpus writes");
    let index = directory.path().join("index.sqlite");
    let built = run(&[
        "build",
        "--input",
        corpus.to_str().expect("corpus path"),
        "--output",
        index.to_str().expect("index path"),
    ]);
    assert_eq!(built.status.code(), Some(0), "{}", stderr(&built));

    let explored = run(&[
        "explore",
        "--index",
        index.to_str().expect("index path"),
        "--document",
        "1",
    ]);
    assert_eq!(explored.status.code(), Some(0), "{}", stderr(&explored));
    let text = stdout(&explored);
    assert!(
        text.contains("related:    1"),
        "one related document: {text}"
    );
    assert!(text.contains("doc=2"), "the consensus notes relate: {text}");
    assert!(
        !text.contains("doc=3"),
        "the garden text is unrelated: {text}"
    );
    assert!(
        text.contains("evidence="),
        "the edge carries evidence: {text}"
    );

    let mut side_car = index.file_name().expect("a file name").to_os_string();
    side_car.push(".explore.json");
    let side_car = index.with_file_name(side_car);
    assert!(
        side_car.exists(),
        "the profile cache lives beside the index"
    );
    let cache: serde_json::Value =
        serde_json::from_slice(&fs::read(&side_car).expect("the side-car reads"))
            .expect("valid JSON");
    assert_eq!(cache["version"], "sag2-explore-v1");
}
