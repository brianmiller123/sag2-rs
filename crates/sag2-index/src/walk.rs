//! Directory-input selection for `sag2-cli build --input dir` (`S6-3`).
//!
//! The library build takes `Document` rows from its caller and has no opinion
//! about a source tree; this module is the policy a *directory* input needs
//! before its files become rows.  [`select`] walks `root` and returns the files
//! the policy keeps, in sorted path order:
//!
//! * a **hidden directory** — any directory whose name starts with `.` at any
//!   depth below `root` — is skipped with its whole subtree (the root itself is
//!   always walked: a caller that names `.docs` asked for it);
//! * a file must carry an extension in the policy's **allow-list**, compared
//!   case-insensitively and without the dot (an extensionless file such as
//!   `Makefile` is not selected);
//! * `.gitignore` and `.sagignore` files are honoured in every directory,
//!   layered from `root` down, without requiring a `.git` directory.  A rule
//!   file that exists but cannot be read or parsed **fails the walk**: the
//!   policy never widens what an unreadable rule would have excluded.
//!
//! The ignore subset is the common core of gitignore syntax: blank lines and
//! `#` comments are skipped; `!` re-includes; a trailing `/` matches only a
//! directory; a pattern with a `/` is relative to the rule file's directory and
//! one without matches a file or directory name at any depth; `*`, `?`, `[...]`
//! and `**` are the [`glob`] crate's (and `*`/`?` never cross `/`).  Escaped
//! spaces and escaped `#`/`!` are not supported.
//!
//! Symlinks are followed exactly as the default CLI walker does
//! ([`std::path::Path::is_dir`] is `fs::metadata` semantics): a link to a
//! directory is descended into under the link's own path, a link to a file is
//! selected under its own name, and a cycle keeps recursing until the OS
//! refuses (`ELOOP`), which surfaces as [`WalkError::ReadDir`].  A file name
//! that is not valid UTF-8 is [`WalkError::NotUtf8`], never a silent drop; a
//! selected file whose *contents* are not UTF-8 is still the build's own
//! `BuildError::NotUtf8`, because the selector never reads file contents.

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use glob::{MatchOptions, Pattern};

/// How a directory input is filtered.
///
/// The policy is explicit: there is no `Default`, so a caller cannot select a
/// corpus without deciding.  [`WalkPolicy::text`] is the documented set the
/// `--walk-policy` CLI flag uses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WalkPolicy {
    /// Lowercase extensions without the leading dot.
    extensions: Vec<String>,
}

impl WalkPolicy {
    /// A policy over `extensions` (with or without a leading dot, any case).
    ///
    /// The list is canonicalised once: lowercased, de-duplicated and sorted.
    /// An empty list selects no file.
    pub fn new<I, S>(extensions: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut extensions: Vec<String> = extensions
            .into_iter()
            .map(|extension| {
                extension
                    .as_ref()
                    .trim_start_matches('.')
                    .to_ascii_lowercase()
            })
            .collect();
        extensions.sort_unstable();
        extensions.dedup();
        WalkPolicy { extensions }
    }

    /// The `--walk-policy` set: Markdown, text, code and config extensions.
    ///
    /// Markdown: `md`, `markdown`.  Text: `txt`, `rst`, `rtf`.  Code: `rs`,
    /// `py`, `js`, `jsx`, `ts`, `tsx`, `mjs`, `cjs`, `go`, `java`, `c`, `h`,
    /// `cpp`, `hpp`, `cc`, `cs`, `rb`, `php`, `swift`, `kt`, `kts`, `scala`,
    /// `sh`, `bash`, `zsh`, `ps1`, `sql`, `html`, `htm`, `css`, `scss`, `vue`,
    /// `svelte`, `r`, `lua`, `dart`.  Config: `json`, `jsonc`, `yaml`, `yml`,
    /// `toml`, `ini`, `cfg`, `conf`, `xml`.
    pub fn text() -> Self {
        Self::new([
            "md", "markdown", "txt", "rst", "rtf", "rs", "py", "js", "jsx", "ts", "tsx", "mjs",
            "cjs", "go", "java", "c", "h", "cpp", "hpp", "cc", "cs", "rb", "php", "swift", "kt",
            "kts", "scala", "sh", "bash", "zsh", "ps1", "sql", "html", "htm", "css", "scss", "vue",
            "svelte", "r", "lua", "dart", "json", "jsonc", "yaml", "yml", "toml", "ini", "cfg",
            "conf", "xml",
        ])
    }

    /// The canonical extension list.
    pub fn extensions(&self) -> &[String] {
        &self.extensions
    }

    fn accepts(&self, file: &Path) -> bool {
        file.extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| {
                let extension = extension.to_ascii_lowercase();
                self.extensions
                    .binary_search_by(|candidate| candidate.as_str().cmp(&extension))
                    .is_ok()
            })
    }
}

/// A failure of [`select`].
///
/// Every variant is terminal for the walk: there is no "skip and continue"
/// shape, because the policy is fail-closed.
#[derive(Debug)]
#[non_exhaustive]
pub enum WalkError {
    /// The root could not be inspected.
    Root {
        /// The root the caller named.
        path: PathBuf,
        /// The underlying I/O error.
        error: std::io::Error,
    },
    /// The root exists but is not a directory.
    NotDirectory {
        /// The root the caller named.
        path: PathBuf,
    },
    /// A directory could not be listed.
    ReadDir {
        /// The directory that failed.
        path: PathBuf,
        /// The underlying I/O error.
        error: std::io::Error,
    },
    /// A rule file exists but could not be read or parsed.
    ///
    /// The walk stops rather than indexing what the rules might have excluded.
    Rule {
        /// The rule file.
        path: PathBuf,
        /// The 1-based line of the offending rule, or `0` when the file itself
        /// could not be read.
        line: usize,
        /// What went wrong.
        message: String,
    },
    /// A selected entry's path is not valid UTF-8.
    ///
    /// The directory walk cannot classify or report such a path, and the CLI's
    /// fingerprint is a text list, so it is refused with the same error shape
    /// as a non-UTF-8 source body (`BuildError::NotUtf8`) instead of being
    /// dropped.
    NotUtf8 {
        /// The entry whose path could not be decoded.
        path: PathBuf,
    },
}

impl fmt::Display for WalkError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WalkError::Root { path, error } => {
                write!(formatter, "cannot inspect {}: {error}", path.display())
            }
            WalkError::NotDirectory { path } => {
                write!(formatter, "{} is not a directory", path.display())
            }
            WalkError::ReadDir { path, error } => {
                write!(formatter, "cannot list {}: {error}", path.display())
            }
            WalkError::Rule {
                path,
                line,
                message,
            } => {
                if *line == 0 {
                    write!(
                        formatter,
                        "cannot read ignore rules {}: {message}",
                        path.display()
                    )
                } else {
                    write!(
                        formatter,
                        "invalid ignore rule {}:{}: {message}",
                        path.display(),
                        line
                    )
                }
            }
            WalkError::NotUtf8 { path } => {
                write!(formatter, "{} is not valid UTF-8", path.display())
            }
        }
    }
}

impl std::error::Error for WalkError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            WalkError::Root { error, .. } | WalkError::ReadDir { error, .. } => Some(error),
            _ => None,
        }
    }
}

/// Select the files below `root` the policy accepts, sorted by path.
///
/// Paths are absolute when `root` is (they are `root` joined with the relative
/// path), so the caller can read them directly.  The walk is deterministic: the
/// result is sorted the same way a `Vec<PathBuf>` sort orders it, which for a
/// UTF-8 tree is component order.
pub fn select(root: &Path, policy: &WalkPolicy) -> Result<Vec<PathBuf>, WalkError> {
    let metadata = fs::metadata(root).map_err(|error| WalkError::Root {
        path: root.to_path_buf(),
        error,
    })?;
    if !metadata.is_dir() {
        return Err(WalkError::NotDirectory {
            path: root.to_path_buf(),
        });
    }
    let mut selected = Vec::new();
    let mut rules = Vec::new();
    walk(root, Path::new(""), policy, &mut rules, &mut selected)?;
    selected.sort();
    Ok(selected)
}

/// One directory's rules, applied to entries below that directory.
struct RuleSet {
    /// The directory the rule file sits in, relative to the selected root.
    base: PathBuf,
    rules: Vec<Rule>,
}

/// One parsed rule line.
struct Rule {
    pattern: Pattern,
    /// `!` prefixed: a match re-includes.
    negated: bool,
    /// Trailing `/`: matches directories only.
    directory_only: bool,
    /// No `/` in the pattern: matches a name at any depth instead of a path
    /// relative to [`RuleSet::base`].
    basename_only: bool,
}

fn walk(
    root: &Path,
    relative_dir: &Path,
    policy: &WalkPolicy,
    rules: &mut Vec<RuleSet>,
    selected: &mut Vec<PathBuf>,
) -> Result<(), WalkError> {
    let directory = root.join(relative_dir);
    let mut entries: Vec<PathBuf> = fs::read_dir(&directory)
        .map_err(|error| WalkError::ReadDir {
            path: directory.clone(),
            error,
        })?
        .map(|entry| {
            entry
                .map(|entry| entry.path())
                .map_err(|error| WalkError::ReadDir {
                    path: directory.clone(),
                    error,
                })
        })
        .collect::<Result<_, _>>()?;
    entries.sort();

    let depth = rules.len();
    if let Some(set) = read_rules(&directory, relative_dir)? {
        rules.push(set);
    }
    let result = walk_entries(root, relative_dir, &entries, policy, rules, selected);
    rules.truncate(depth);
    result
}

fn walk_entries(
    root: &Path,
    relative_dir: &Path,
    entries: &[PathBuf],
    policy: &WalkPolicy,
    rules: &mut Vec<RuleSet>,
    selected: &mut Vec<PathBuf>,
) -> Result<(), WalkError> {
    for entry in entries {
        let name = entry
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| WalkError::NotUtf8 {
                path: entry.clone(),
            })?;
        let relative = relative_dir.join(name);
        let is_directory = entry.is_dir();
        if is_directory && is_hidden(&relative) {
            continue;
        }
        if ignored(rules, &relative, is_directory) {
            continue;
        }
        if is_directory {
            walk(root, &relative, policy, rules, selected)?;
        } else if policy.accepts(&relative) {
            selected.push(entry.clone());
        }
    }
    Ok(())
}

/// Whether any directory component below the root starts with `.`.
fn is_hidden(relative: &Path) -> bool {
    relative
        .components()
        .any(|component| component.as_os_str().as_encoded_bytes().starts_with(b"."))
}

/// A relative path's components joined with `/` for rule matching.
fn path_text(relative: &Path) -> String {
    relative
        .components()
        .filter_map(|component| match component {
            std::path::Component::Normal(part) => Some(part),
            _ => None,
        })
        .map(|part| part.to_str().unwrap_or_default())
        .collect::<Vec<_>>()
        .join("/")
}

/// Read and parse a directory's rule files, `.gitignore` first so `.sagignore`
/// can override it.
fn read_rules(directory: &Path, base: &Path) -> Result<Option<RuleSet>, WalkError> {
    let mut rules = Vec::new();
    let mut present = false;
    for file in [".gitignore", ".sagignore"] {
        let path = directory.join(file);
        match fs::symlink_metadata(&path) {
            Ok(_) => {
                present = true;
                let text = fs::read_to_string(&path).map_err(|error| WalkError::Rule {
                    path: path.clone(),
                    line: 0,
                    message: error.to_string(),
                })?;
                rules.extend(parse_rules(&text, &path)?);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(WalkError::Rule {
                    path,
                    line: 0,
                    message: error.to_string(),
                })
            }
        }
    }
    Ok(present.then(|| RuleSet {
        base: base.to_path_buf(),
        rules,
    }))
}

fn parse_rules(text: &str, path: &Path) -> Result<Vec<Rule>, WalkError> {
    let mut rules = Vec::new();
    for (index, line) in text.lines().enumerate() {
        let line_number = index + 1;
        let line = line.trim_end();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (negated, line) = match line.strip_prefix('!') {
            Some(rest) => (true, rest),
            None => (false, line),
        };
        let directory_only = line.ends_with('/');
        let line = line.trim_end_matches('/');
        let anchored = line.starts_with('/');
        let line = line.trim_start_matches('/');
        if line.is_empty() {
            continue;
        }
        let basename_only = !anchored && !line.contains('/');
        let pattern = Pattern::new(line).map_err(|error| WalkError::Rule {
            path: path.to_path_buf(),
            line: line_number,
            message: error.to_string(),
        })?;
        rules.push(Rule {
            pattern,
            negated,
            directory_only,
            basename_only,
        });
    }
    Ok(rules)
}

/// Whether `rules` exclude `relative`.
///
/// Layers are applied root first and the last matching rule wins, so a nested
/// `!keep.md` re-includes a file a parent `*.md` excluded.  An excluded
/// directory is never descended into, so a negation cannot rescue a file below
/// one (gitignore's own rule).
fn ignored(rules: &[RuleSet], relative: &Path, is_directory: bool) -> bool {
    let mut ignored = false;
    for set in rules {
        let Ok(rest) = relative.strip_prefix(&set.base) else {
            continue;
        };
        let rest = path_text(rest);
        let name = relative
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default();
        for rule in &set.rules {
            if rule.directory_only && !is_directory {
                continue;
            }
            let options = MatchOptions {
                require_literal_separator: true,
                ..MatchOptions::new()
            };
            let matched = if rule.basename_only {
                rule.pattern.matches_with(name, options)
            } else {
                rule.pattern.matches_with(&rest, options)
            };
            if matched {
                ignored = !rule.negated;
            }
        }
    }
    ignored
}

#[cfg(all(test, unix))]
mod tests {
    use std::fs;
    use std::os::unix::ffi::OsStringExt;
    use std::os::unix::fs::symlink;
    use std::path::{Path, PathBuf};

    use super::{select, WalkError, WalkPolicy};

    fn write(root: &Path, relative: &str, contents: &str) {
        let path = root.join(relative);
        fs::create_dir_all(path.parent().expect("a parent")).expect("create the directory");
        fs::write(path, contents).expect("write the file");
    }

    fn names(root: &Path, selected: &[PathBuf]) -> Vec<String> {
        selected
            .iter()
            .map(|path| {
                path.strip_prefix(root)
                    .expect("a selected path is below the root")
                    .to_string_lossy()
                    .into_owned()
            })
            .collect()
    }

    fn policy() -> WalkPolicy {
        WalkPolicy::new(["md", "txt"])
    }

    #[test]
    fn hidden_directories_are_skipped_at_any_depth() {
        let temporary = tempfile::tempdir().expect("temp dir");
        let root = temporary.path().join("docs");
        write(&root, "visible.md", "visible");
        write(&root, ".hidden/inside.md", "hidden");
        write(&root, "a/.nested/deep.md", "hidden deeper");
        write(&root, "a/plain.md", "plain");

        let selected = select(&root, &policy()).expect("the tree is selectable");
        assert_eq!(names(&root, &selected), ["a/plain.md", "visible.md"]);

        // A hidden *root* is the caller's explicit choice and is walked.
        let hidden_root = temporary.path().join(".docs");
        write(&hidden_root, "kept.md", "kept");
        let selected = select(&hidden_root, &policy()).expect("the hidden root is walked");
        assert_eq!(names(&hidden_root, &selected), ["kept.md"]);
    }

    #[test]
    fn the_extension_allow_list_is_case_insensitive_and_exact() {
        let temporary = tempfile::tempdir().expect("temp dir");
        let root = temporary.path();
        write(root, "one.md", "one");
        write(root, "two.MD", "two");
        write(root, "three.txt", "three");
        write(root, "four.json", "four");
        write(root, "five.md.bak", "five");
        write(root, "Makefile", "six");
        write(root, "notes", "seven");

        let selected = select(root, &policy()).expect("the tree is selectable");
        assert_eq!(names(root, &selected), ["one.md", "three.txt", "two.MD"]);
    }

    #[test]
    fn ignore_files_apply_without_a_git_directory() {
        let temporary = tempfile::tempdir().expect("temp dir");
        let root = temporary.path().join("docs");
        write(&root, "keep.md", "keep");
        write(&root, "drop.md", "drop");
        write(&root, "notes.txt", "notes");
        write(&root, "vendor/lib.md", "vendored");
        write(&root, "vendor/keep.md", "vendored keep");
        write(&root, "nested/keep.md", "nested keep");
        write(&root, "nested/drop.md", "nested drop");
        fs::write(root.join(".sagignore"), "drop.md\nvendor/\n").expect("sagignore");
        fs::write(root.join(".gitignore"), "*.txt\n").expect("gitignore");
        fs::write(root.join("nested/.sagignore"), "!drop.md\n").expect("nested sagignore");

        assert!(!root.join(".git").exists(), "no repository is required");
        let selected = select(&root, &policy()).expect("the tree is selectable");
        assert_eq!(
            names(&root, &selected),
            ["keep.md", "nested/drop.md", "nested/keep.md"]
        );
    }

    #[test]
    fn an_unreadable_rule_file_fails_closed() {
        let temporary = tempfile::tempdir().expect("temp dir");
        let root = temporary.path();
        write(root, "keep.md", "keep");
        // A directory where a rule file should be is unreadable for every user,
        // including root, and is exactly the fail-closed shape: the walk must
        // not fall back to "no rules".
        fs::create_dir(root.join(".sagignore")).expect("blocking directory");

        let error = select(root, &policy()).expect_err("an unreadable rule file stops the walk");
        assert!(
            matches!(error, WalkError::Rule { ref path, .. } if path.ends_with(".sagignore")),
            "{error:?}"
        );
    }

    #[test]
    fn a_malformed_rule_file_fails_closed() {
        let temporary = tempfile::tempdir().expect("temp dir");
        let root = temporary.path();
        write(root, "keep.md", "keep");
        fs::write(root.join(".sagignore"), "ok.md\n[unclosed\n").expect("sagignore");

        let error = select(root, &policy()).expect_err("a malformed rule file stops the walk");
        assert!(
            matches!(error, WalkError::Rule { line: 2, .. }),
            "{error:?}"
        );
    }

    // APFS refuses a non-UTF-8 name (`EILSEQ`), so the fixture cannot exist on
    // macOS; the refusal is exercised where the filesystem allows the name.
    #[cfg(not(target_os = "macos"))]
    #[test]
    fn a_non_utf8_path_is_refused_not_dropped() {
        let temporary = tempfile::tempdir().expect("temp dir");
        let root = temporary.path();
        let name = std::ffi::OsString::from_vec(b"bad\xff.md".to_vec());
        fs::write(root.join(&name), "content").expect("write the file");

        let error = select(root, &policy()).expect_err("a non-UTF-8 name is refused");
        assert!(matches!(error, WalkError::NotUtf8 { .. }), "{error:?}");
    }

    #[test]
    fn a_directory_symlink_is_followed_under_its_own_name() {
        let temporary = tempfile::tempdir().expect("temp dir");
        let root = temporary.path().join("docs");
        write(&root, "real/one.md", "one");
        symlink("real", root.join("linked")).expect("directory symlink");

        let selected = select(&root, &policy()).expect("the tree is selectable");
        assert_eq!(names(&root, &selected), ["linked/one.md", "real/one.md"]);
    }

    #[test]
    fn a_file_symlink_is_selected_under_its_own_name() {
        let temporary = tempfile::tempdir().expect("temp dir");
        let root = temporary.path().join("docs");
        write(&root, "real.md", "real");
        symlink("real.md", root.join("alias.md")).expect("file symlink");
        symlink("missing.md", root.join("dangling.md")).expect("dangling symlink");

        let selected = select(&root, &policy()).expect("the tree is selectable");
        assert_eq!(
            names(&root, &selected),
            ["alias.md", "dangling.md", "real.md"]
        );
    }
}
