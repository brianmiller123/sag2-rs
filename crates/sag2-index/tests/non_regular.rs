//! A non-regular index path is refused before SQLite opens it: `open` on a
//! FIFO with no writer blocks for ever, so every call here runs on a worker
//! thread with a receive timeout and fails the test instead of hanging the
//! suite if the refusal regresses.

#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::Duration;

use sag2_index::{
    inspect, CorpusIndex, Document, DocumentIdx, IndexOptions, OpenError, RebuildPolicy,
};

/// How long a bounded call may take before the test calls it a block.
const WAIT: Duration = Duration::from_secs(5);

fn documents() -> Vec<Document<'static>> {
    vec![
        Document {
            title: "Anchor",
            text: "Alice Paul birthplace.",
            path: None,
            idx: DocumentIdx::Absent,
        },
        Document {
            title: "Mill",
            text: "the river runs past the mill",
            path: None,
            idx: DocumentIdx::Absent,
        },
    ]
}

/// A FIFO at the index path, made with the POSIX `mkfifo` utility (the crate
/// has no `libc` dev-dependency).
fn fifo(directory: &Path) -> PathBuf {
    let path = directory.join("index.sqlite");
    let status = std::process::Command::new("mkfifo")
        .arg(&path)
        .status()
        .expect("run mkfifo");
    assert!(status.success(), "mkfifo {path:?} failed: {status}");
    path
}

/// Runs `call` on a worker thread; a call that has not returned in [`WAIT`]
/// is the blocking `open` this refusal prevents.
fn bounded<T: Send + 'static>(what: &str, call: impl FnOnce() -> T + Send + 'static) -> T {
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = sender.send(call());
    });
    match receiver.recv_timeout(WAIT) {
        Ok(value) => value,
        Err(mpsc::RecvTimeoutError::Timeout) => {
            panic!("{what} did not return within {WAIT:?}: it opened the non-regular path")
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => panic!("{what} panicked"),
    }
}

#[test]
fn a_fifo_at_an_index_path_is_refused_before_it_is_opened() {
    let temp = tempfile::tempdir().expect("a temporary directory");
    let path = fifo(temp.path());

    let inspected = path.clone();
    let error = bounded("inspect", move || inspect(&inspected)).expect_err("a FIFO is no index");
    match error {
        OpenError::NotARegularFile(refused) => assert_eq!(refused, path),
        other => panic!("inspect refused the FIFO with {other:?}"),
    }

    // `sag2-cli build --output` and `search --index` reach the file through
    // `CorpusIndex::open`; it must take the same refusal, not the blocking
    // open the check prevents.
    let opened = path.clone();
    let error = bounded("CorpusIndex::open", move || {
        CorpusIndex::open(
            &opened,
            &documents(),
            "non-regular-fixture",
            IndexOptions {
                rebuild: RebuildPolicy::Always,
                ..IndexOptions::default()
            },
        )
        .err()
    })
    .expect("CorpusIndex::open returned no error");
    match error {
        OpenError::NotARegularFile(refused) => assert_eq!(refused, path),
        other => panic!("CorpusIndex::open refused the FIFO with {other:?}"),
    }
}
