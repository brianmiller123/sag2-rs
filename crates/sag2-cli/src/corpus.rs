//! Corpus input for `sag2-cli build`: a JSONL file or a directory of UTF-8
//! text files.
//!
//! Both forms produce the same rows the index build takes
//! ([`sag2::Document`]) plus the corpus fingerprint its signature records:
//!
//! * **JSONL** - one object per line, `{"title": ..., "text": ..., "path"?,
//!   "idx"?}` (the Gate C corpus shape, minus the case fields).  The
//!   fingerprint is the `sha256` of the file, like the reference's
//!   `corpus_fingerprint`.
//! * **directory** - every regular file below it, recursively, sorted by
//!   relative path.  The title is the file stem, `path` is the relative path,
//!   and the fingerprint is the `sha256` of `relpath\0sha256(bytes)\n` over the
//!   sorted list, so the same tree always fingerprints the same way.
//!
//! [`Corpus::load_skipping`] is the opt-in tolerant directory load: a file
//! that cannot be read or is not valid UTF-8 becomes a [`BuildIssue`], is left
//! out of the rows, and appears in the fingerprint as
//! `relpath\0!unreadable\n` or `relpath\0!not-utf8\n` (never as a hex digest,
//! so a skipped entry cannot collide with an indexed one).  A repaired or
//! removed input therefore changes the fingerprint and a later build picks it
//! up; a still-broken file contributes no rows either way.  [`Corpus::load_with`]
//! keeps the fail-fast behaviour: its first unreadable input is an error.

use std::fs;
use std::path::{Path, PathBuf};

use sag2::{Document, DocumentIdx};
use sag2_index::walk::{select, WalkPolicy};
use sag2_index::{BuildIssue, BuildIssueReason};
use serde::Deserialize;
use sha2::{Digest, Sha256};

/// One corpus row, owned so the command can lend [`Document`]s from a slice.
pub struct Row {
    /// The document title.
    title: String,
    /// The document text.
    text: String,
    /// The row's `path` shape: `None` = key absent, `Some(None)` = JSON null,
    /// `Some(Some(text))` = a present string.  `sag2.py:182` reads a missing
    /// key as `"document.txt"` for the insert chunking, while a present null is
    /// falsy in `chunking.py:67` and chunks as `document.md` - the same
    /// distinction `idx` needs just below.
    path: Option<Option<String>>,
    /// The row's `idx` shape: `None` = key absent, `Some(None)` = JSON null,
    /// `Some(Some(text))` = a present string.  Python's
    /// `doc.get("idx", position)` reads a missing key and an explicit null
    /// differently (`"0"` versus `"None"`), so the loader keeps them apart.
    idx: Option<Option<String>>,
}

/// A loaded corpus and the fingerprint its index records.
pub struct Corpus {
    /// The value passed to `CorpusIndex::open` as `fingerprint`.
    pub fingerprint: String,
    /// The rows, in build order.
    pub rows: Vec<Row>,
    /// Inputs [`Corpus::load_skipping`] left out, sorted by path.  Always empty
    /// for [`Corpus::load_with`] and for a JSONL input.
    pub issues: Vec<BuildIssue>,
}

#[derive(Deserialize)]
struct JsonRow {
    title: String,
    text: String,
    /// `Option<Option<_>>` with [`present`]: see [`Row::path`].
    #[serde(default, deserialize_with = "present")]
    path: Option<Option<String>>,
    /// `Option<Option<_>>` with [`present`]: a missing key leaves the outer
    /// `None`, a present null gives `Some(None)`.
    #[serde(default, deserialize_with = "present")]
    idx: Option<Option<String>>,
}

/// Keep a present value as `Some(..)`, including JSON null.
///
/// `Option<T>`'s own `Deserialize` maps both a missing key and a present null
/// to `None`; that is exactly the distinction `sag2.py:187` depends on, so the
/// field is `Option<Option<T>>` and this adapter makes the outer option mean
/// "the key is present".
fn present<'de, T, D>(deserializer: D) -> Result<Option<T>, D::Error>
where
    T: Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    T::deserialize(deserializer).map(Some)
}

impl Corpus {
    /// Load `input` with the default walker: the JSONL form, or every
    /// directory entry recursively (no filtering).
    pub fn load(input: &Path) -> Result<Self, String> {
        Self::load_with(input, None)
    }

    /// Load `input`, optionally selecting a directory input through `policy`.
    ///
    /// `policy` only changes the directory form; the caller refuses it for a
    /// JSONL input before this point, because a file holds one corpus row per
    /// line and has no tree to walk.  The first unreadable or non-UTF-8
    /// directory entry fails the load; [`Self::load_skipping`] is the opt-in
    /// tolerant variant.
    pub fn load_with(input: &Path, policy: Option<&WalkPolicy>) -> Result<Self, String> {
        Self::load_mode(input, policy, false)
    }

    /// Load `input`, recording a directory input it cannot read or decode
    /// instead of failing.
    ///
    /// Only the directory form isolates: a JSONL input is one file, so its own
    /// unreadable or non-UTF-8 failure stays terminal (the CLI refuses this
    /// mode for a file input before calling).  The returned
    /// [`Self::issues`] lists the skipped entries sorted by path, and the
    /// fingerprint still changes when one of them is repaired or removed, so a
    /// later load sees the difference.
    pub fn load_skipping(input: &Path, policy: Option<&WalkPolicy>) -> Result<Self, String> {
        Self::load_mode(input, policy, true)
    }

    fn load_mode(
        input: &Path,
        policy: Option<&WalkPolicy>,
        skip_invalid: bool,
    ) -> Result<Self, String> {
        if input.is_dir() {
            Self::from_directory(input, policy, skip_invalid)
        } else if input.is_file() {
            Self::from_jsonl(input)
        } else {
            Err(format!("corpus input {} does not exist", input.display()))
        }
    }

    /// Borrow the rows as the documents the index build takes.
    pub fn documents(&self) -> Vec<Document<'_>> {
        self.rows
            .iter()
            .map(|row| Document {
                title: &row.title,
                text: &row.text,
                // A present null is falsy for `chunking.py:67` exactly like
                // the empty string, so it becomes `Some("")`: the build then
                // chunks it as `document.md` without taking the absent-key
                // `"document.txt"` insert default.
                path: match &row.path {
                    None => None,
                    Some(None) => Some(""),
                    Some(Some(text)) => Some(text.as_str()),
                },
                idx: match &row.idx {
                    None => DocumentIdx::Absent,
                    Some(None) => DocumentIdx::Null,
                    Some(Some(text)) => DocumentIdx::Text(text),
                },
            })
            .collect()
    }

    fn from_jsonl(input: &Path) -> Result<Self, String> {
        let bytes =
            fs::read(input).map_err(|error| format!("cannot read {}: {error}", input.display()))?;
        let fingerprint = sha256_hex(&bytes);
        let text = String::from_utf8(bytes)
            .map_err(|_| format!("{} is not valid UTF-8", input.display()))?;
        let mut rows = Vec::new();
        for (index, line) in text.lines().enumerate() {
            if line.trim().is_empty() {
                continue;
            }
            let row: JsonRow = serde_json::from_str(line)
                .map_err(|error| format!("{}:{}: {error}", input.display(), index + 1))?;
            rows.push(Row {
                title: row.title,
                text: row.text,
                path: row.path,
                idx: row.idx,
            });
        }
        if rows.is_empty() {
            return Err(format!(
                "{} holds no corpus rows (one JSON object per line)",
                input.display()
            ));
        }
        Ok(Corpus {
            fingerprint,
            rows,
            issues: Vec::new(),
        })
    }

    fn from_directory(
        input: &Path,
        policy: Option<&WalkPolicy>,
        skip_invalid: bool,
    ) -> Result<Self, String> {
        let mut files = match policy {
            Some(policy) => select(input, policy).map_err(|error| error.to_string())?,
            None => {
                let mut files = Vec::new();
                collect_files(input, &mut files)?;
                files
            }
        };
        files.sort();
        if files.is_empty() {
            return Err(format!("{} holds no corpus files", input.display()));
        }
        let mut digest = Sha256::new();
        let mut rows = Vec::new();
        let mut issues = Vec::new();
        for file in files {
            let relative = file
                .strip_prefix(input)
                .unwrap_or(&file)
                .to_string_lossy()
                .into_owned();
            let bytes = match fs::read(&file) {
                Ok(bytes) => bytes,
                Err(error) if skip_invalid => {
                    // The skipped entry still names the path in the
                    // fingerprint, so repairing or removing the file changes
                    // the signature and a later build picks it up.
                    digest.update(relative.as_bytes());
                    digest.update(b"\0!unreadable\n");
                    issues.push(BuildIssue {
                        path: PathBuf::from(&relative),
                        reason: BuildIssueReason::Unreadable(error),
                    });
                    continue;
                }
                Err(error) => return Err(format!("cannot read {}: {error}", file.display())),
            };
            let text = match String::from_utf8(bytes) {
                Ok(text) => text,
                Err(_) if skip_invalid => {
                    digest.update(relative.as_bytes());
                    digest.update(b"\0!not-utf8\n");
                    issues.push(BuildIssue {
                        path: PathBuf::from(&relative),
                        reason: BuildIssueReason::NotUtf8,
                    });
                    continue;
                }
                Err(_) => return Err(format!("{} is not valid UTF-8", file.display())),
            };
            digest.update(relative.as_bytes());
            digest.update([0]);
            // Hashing the decoded text's bytes is the same digest as hashing
            // the raw file bytes; it avoids keeping a second copy of the file.
            digest.update(sha256_hex(text.as_bytes()).as_bytes());
            digest.update(b"\n");
            let title = file
                .file_stem()
                .map(|stem| stem.to_string_lossy().into_owned())
                .filter(|stem| !stem.is_empty())
                .unwrap_or_else(|| relative.clone());
            rows.push(Row {
                title,
                text,
                path: Some(Some(relative)),
                idx: None,
            });
        }
        // The files are walked in sorted order; sort explicitly because the
        // issue order is part of the report's contract.
        issues.sort_by(|left, right| left.path.cmp(&right.path));
        Ok(Corpus {
            fingerprint: hex(&digest.finalize()),
            rows,
            issues,
        })
    }
}

/// Every non-directory entry below `directory`, recursively. Symlinks are
/// followed, because `Path::is_dir` is `fs::metadata` semantics: a symlink to
/// a directory is recursed into, and a symlink to a file is read through. A
/// cycle therefore recurses until the OS refuses (`ELOOP`), surfacing as a
/// "cannot list" error; a dangling symlink is taken as a file and fails when
/// read.
fn collect_files(directory: &Path, files: &mut Vec<PathBuf>) -> Result<(), String> {
    let mut entries: Vec<PathBuf> = fs::read_dir(directory)
        .map_err(|error| format!("cannot list {}: {error}", directory.display()))?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<Result<_, _>>()
        .map_err(|error| format!("cannot list {}: {error}", directory.display()))?;
    entries.sort();
    for entry in entries {
        if entry.is_dir() {
            collect_files(&entry, files)?;
        } else {
            files.push(entry);
        }
    }
    Ok(())
}

/// `sha256` of `bytes`, lowercase hex.
fn sha256_hex(bytes: &[u8]) -> String {
    let mut digest = Sha256::new();
    digest.update(bytes);
    hex(&digest.finalize())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(all(test, unix))]
mod tests {
    use std::fs;
    use std::os::unix::fs::symlink;
    use std::path::Path;

    use sha2::{Digest, Sha256};

    use sag2_index::walk::WalkPolicy;

    use super::{Corpus, Row};

    /// The bytes `a06__latest.txt` reads: it is a symlink to
    /// `Guide/nested/a04__detail.txt`, not a file of its own.
    const DETAIL: &str = "Detail, read under its own name and under a06.\n";

    /// `(relative path, bytes, is the symlink)` of every row in build order.
    ///
    /// The order is the reference's rule for a tree walk
    /// (`build_enterprise_index.py:34`, `sorted(paths)`): `pathlib` compares
    /// paths component by component, in code-point order (`PurePath.__lt__`,
    /// `_cparts` before 3.12 and `_parts_normcase` from 3.12 on) — which for
    /// UTF-8 names, on Linux, is also how `PathBuf` orders them (the
    /// fixture's names are all UTF-8).  So `Guide` precedes `Guide-mirror`
    /// and every `Guide/…` row comes first; sorting whole path strings
    /// instead would put `Guide-mirror/…` first, `-` being under `/`.
    /// `sag2-bench`'s `corpus.rs` tests the same tree with the same
    /// expectations.
    const ROWS: [(&str, &str, bool); 7] = [
        (
            "Guide/a02__readme.txt",
            "Read this before the nested directories are walked.\n",
            false,
        ),
        (
            "Guide/a03__deep notes.txt",
            "A name with a space compares as one component.\n",
            false,
        ),
        ("Guide/nested/a04__detail.txt", DETAIL, false),
        (
            "Guide-mirror/a07__mirror.txt",
            "The mirror sorts after the guide: `Guide` precedes `Guide-mirror`.\n",
            false,
        ),
        (
            "a01__intro.txt",
            "The directory corpus begins here.\n",
            false,
        ),
        ("a06__latest.txt", DETAIL, true),
        ("文档/a05__说明.txt", "目录语料按路径分量排序。\n", false),
    ];

    /// `sha256` of `bytes`, lowercase hex, straight from `sha2`.
    fn digest(bytes: &[u8]) -> String {
        Sha256::digest(bytes)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    /// The documented formula over `rows` in order: the `sha256` of
    /// `relpath\0sha256(bytes)\n` for every row.
    fn fingerprint<const N: usize>(rows: [(&str, &str, bool); N]) -> String {
        let mut input = Vec::new();
        for (path, bytes, _) in rows {
            input.extend_from_slice(path.as_bytes());
            input.push(0);
            input.extend_from_slice(digest(bytes.as_bytes()).as_bytes());
            input.push(b'\n');
        }
        digest(&input)
    }

    /// Write [`ROWS`] below `documents`: six files and the symlink to one.
    fn write_tree(documents: &Path) {
        for (path, bytes, is_link) in ROWS {
            let file = documents.join(path);
            fs::create_dir_all(file.parent().expect("a file has a directory"))
                .expect("create the directories");
            if is_link {
                symlink("Guide/nested/a04__detail.txt", &file).expect("the file symlink");
            } else {
                fs::write(&file, bytes).expect("write the file");
            }
        }
    }

    fn path_of(row: &Row) -> &str {
        row.path
            .as_ref()
            .and_then(|path| path.as_deref())
            .expect("a directory row carries a present path")
    }

    #[test]
    fn a_directory_loads_in_the_reference_order_with_a_content_fingerprint() {
        let first = tempfile::tempdir().expect("temp dir");
        let documents = first.path().join("documents");
        write_tree(&documents);
        let corpus = Corpus::load(&documents).expect("the tree loads");

        // Seven rows, their relative paths in the reference's order.
        let paths: Vec<&str> = corpus.rows.iter().map(path_of).collect();
        assert_eq!(paths, ROWS.map(|(path, _, _)| path));
        // The title is the file stem and the text the file's bytes: the
        // symlink row reads its target under its own path.
        for (row, (path, bytes, _)) in corpus.rows.iter().zip(ROWS) {
            let stem = Path::new(path).file_stem().expect("a stem");
            assert_eq!(row.title, stem.to_string_lossy(), "{path}");
            assert_eq!(row.text, bytes, "{path}");
        }
        // The fingerprint is the documented digest over exactly those rows.
        assert_eq!(corpus.fingerprint, fingerprint(ROWS));

        // It follows the tree, not its location: a changed nested file ...
        fs::write(
            documents.join("Guide/nested/a04__detail.txt"),
            "The detail was edited.\n",
        )
        .expect("rewrite the nested file");
        let edited = Corpus::load(&documents).expect("the edited tree loads");
        assert_ne!(edited.fingerprint, corpus.fingerprint);
        // ... and a file added under `Guide/nested/` each move it, ...
        fs::write(
            documents.join("Guide/nested/a08__added.txt"),
            "Added after the first load.\n",
        )
        .expect("add a nested file");
        let added = Corpus::load(&documents).expect("the enlarged tree loads");
        assert_ne!(added.fingerprint, edited.fingerprint);
        // ... and the same tree in another directory keeps it.
        let second = tempfile::tempdir().expect("a second temp dir");
        let elsewhere = second.path().join("documents");
        write_tree(&elsewhere);
        let same_tree = Corpus::load(&elsewhere).expect("the second tree loads");
        assert_eq!(same_tree.fingerprint, corpus.fingerprint);
    }

    /// `collect_files` follows a symlink to a directory (`Path::is_dir` is
    /// `fs::metadata` semantics): the files under its target are listed under
    /// the link's own path, and the fingerprint covers them.
    #[cfg(unix)]
    #[test]
    fn a_directory_symlink_is_followed_and_its_files_listed_under_it() {
        let temporary = tempfile::tempdir().expect("temp dir");
        let documents = temporary.path().join("documents");
        write_tree(&documents);
        symlink("Guide/nested", documents.join("shortcut")).expect("the directory symlink");
        let corpus = Corpus::load(&documents).expect("the tree with the link loads");

        // Eight rows: `shortcut` sorts between `a06__latest.txt` and `文档`,
        // and its one file reads the target's bytes.
        let expected = [
            ROWS[0],
            ROWS[1],
            ROWS[2],
            ROWS[3],
            ROWS[4],
            ROWS[5],
            ("shortcut/a04__detail.txt", DETAIL, true),
            ROWS[6],
        ];
        let paths: Vec<&str> = corpus.rows.iter().map(path_of).collect();
        assert_eq!(paths, expected.map(|(path, _, _)| path));
        for (row, (path, bytes, _)) in corpus.rows.iter().zip(expected) {
            let stem = Path::new(path).file_stem().expect("a stem");
            assert_eq!(row.title, stem.to_string_lossy(), "{path}");
            assert_eq!(row.text, bytes, "{path}");
        }
        assert_eq!(corpus.fingerprint, fingerprint(expected));
    }

    /// `--walk-policy` is opt-in: the default loader keeps every entry (its
    /// fingerprint is unchanged), and the policy loads a different, filtered
    /// corpus whose fingerprint is the one a tree holding only the kept file
    /// would produce.
    #[test]
    fn the_walk_policy_is_opt_in_and_lowers_the_corpus_to_its_selection() {
        let temporary = tempfile::tempdir().expect("temp dir");
        let documents = temporary.path().join("documents");
        fs::create_dir_all(documents.join(".hidden")).expect("the hidden directory");
        fs::write(documents.join("keep.md"), "kept\n").expect("keep");
        fs::write(documents.join("drop.md"), "dropped\n").expect("drop");
        fs::write(documents.join("notes.txt"), "notes\n").expect("notes");
        fs::write(documents.join(".hidden/inside.md"), "hidden\n").expect("hidden");
        fs::write(documents.join(".gitignore"), "drop.md\n").expect("gitignore");

        let default = Corpus::load(&documents).expect("the default walk loads");
        assert_eq!(
            default.rows.iter().map(path_of).collect::<Vec<_>>(),
            [
                ".gitignore",
                ".hidden/inside.md",
                "drop.md",
                "keep.md",
                "notes.txt"
            ]
        );

        let policy = WalkPolicy::new(["md"]);
        let policed = Corpus::load_with(&documents, Some(&policy)).expect("the policy walk loads");
        assert_eq!(
            policed.rows.iter().map(path_of).collect::<Vec<_>>(),
            ["keep.md"]
        );

        let clean = tempfile::tempdir().expect("temp dir");
        let clean_root = clean.path().join("documents");
        fs::create_dir_all(&clean_root).expect("the clean directory");
        fs::write(clean_root.join("keep.md"), "kept\n").expect("keep");
        let reference = Corpus::load(&clean_root).expect("the clean tree loads");
        assert_eq!(policed.fingerprint, reference.fingerprint);
    }

    /// `--skip-invalid` is opt-in: the default load fails on the first
    /// undecodable file, the tolerant load records every one of them sorted by
    /// path and keeps the readable rows, and the skipped paths stay in the
    /// fingerprint so a repaired input is picked up by a later load.
    #[test]
    fn a_tolerant_directory_load_records_undecodable_files_in_path_order() {
        use sag2_index::BuildIssueReason;

        let temporary = tempfile::tempdir().expect("temp dir");
        let documents = temporary.path().join("documents");
        fs::create_dir_all(&documents).expect("create the directory");
        fs::write(documents.join("a-good.md"), "alpha\n").expect("write a-good");
        fs::write(documents.join("m-bad.md"), [0xff, 0xfe]).expect("write m-bad");
        fs::write(documents.join("n-bad.md"), [0x00, 0x80]).expect("write n-bad");
        fs::write(documents.join("z-good.md"), "omega\n").expect("write z-good");

        let error = match Corpus::load(&documents) {
            Ok(_) => panic!("the default load must fail on the first undecodable file"),
            Err(error) => error,
        };
        assert!(
            error.contains("m-bad.md") && error.contains("not valid UTF-8"),
            "{error}"
        );

        let corpus = Corpus::load_skipping(&documents, None).expect("the tolerant load succeeds");
        assert_eq!(
            corpus.rows.iter().map(path_of).collect::<Vec<_>>(),
            ["a-good.md", "z-good.md"]
        );
        let issues: Vec<(&str, &BuildIssueReason)> = corpus
            .issues
            .iter()
            .map(|issue| (issue.path.to_str().expect("a UTF-8 path"), &issue.reason))
            .collect();
        assert_eq!(issues.len(), 2);
        assert_eq!(issues[0].0, "m-bad.md");
        assert_eq!(issues[1].0, "n-bad.md");
        assert!(matches!(issues[0].1, BuildIssueReason::NotUtf8));
        assert!(matches!(issues[1].1, BuildIssueReason::NotUtf8));

        // Deterministic: the same tree loads to the same fingerprint and the
        // same report.
        let again = Corpus::load_skipping(&documents, None).expect("the second load succeeds");
        assert_eq!(again.fingerprint, corpus.fingerprint);
        assert_eq!(
            again
                .issues
                .iter()
                .map(|issue| issue.path.display().to_string())
                .collect::<Vec<_>>(),
            ["m-bad.md", "n-bad.md"]
        );

        // A repaired input is no longer refused and moves the fingerprint,
        // because the skipped path was part of it.
        fs::write(documents.join("m-bad.md"), "repaired\n").expect("repair m-bad");
        let repaired = Corpus::load_skipping(&documents, None).expect("the repaired tree loads");
        assert_eq!(repaired.rows.len(), 3);
        assert_eq!(repaired.issues.len(), 1);
        assert_eq!(
            repaired.issues[0].path.to_str().expect("a UTF-8 path"),
            "n-bad.md"
        );
        assert_ne!(repaired.fingerprint, corpus.fingerprint);
    }
}
