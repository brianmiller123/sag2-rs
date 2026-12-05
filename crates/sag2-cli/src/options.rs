//! Shared command-line plumbing for `build` and `search`.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use sag2::{QueryMode, SearchOptions};
use sag2_core::Profile;

/// The value of the flag at `args[index]`, advancing `index` past it.
pub fn value<'a>(
    args: &'a [String],
    index: &mut usize,
    flag: &str,
    usage: &str,
) -> Result<&'a str, String> {
    *index += 1;
    args.get(*index)
        .map(String::as_str)
        .ok_or_else(|| format!("{flag} needs a value\n{usage}"))
}

/// The dictionary directory for `profile`: `--dict-dir`, else `SAG2_DICT_DIR`
/// when the profile reads a dictionary.
///
/// An explicit `--dict-dir` is passed through for every profile: it is a direct
/// instruction about the build in hand, so a profile that cannot read it still
/// reports [`sag2_core::AnalysisError::DictionaryUnused`] instead of building
/// without it.
///
/// `SAG2_DICT_DIR` is ambient state.  It outlives the build that exported it,
/// so it must not turn an unrelated `sag2-zh-v1` build into a failure: the
/// variable is consulted only for a profile that segments with a dictionary and
/// silently dropped for every other profile.  An unset variable and no flag is
/// `None`, which is not an error on its own.
pub fn dictionary_dir(profile: Profile, explicit: Option<PathBuf>) -> Option<PathBuf> {
    if explicit.is_some() {
        return explicit;
    }
    // Only a profile that segments with a dictionary reads the ambient
    // variable; every other profile drops it.
    profile.dictionary_language()?;
    std::env::var_os("SAG2_DICT_DIR")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

/// Resolve `--dict-dir`/`SAG2_DICT_DIR` against the profile the index records.
///
/// An unreadable index is left to `open_recorded` to report; this only decides
/// whether the ambient variable may be read at all, so a stale export cannot
/// fail a search over a dictionary-free index.
pub fn recorded_dictionary_dir(path: &Path, explicit: Option<PathBuf>) -> Option<PathBuf> {
    let recorded = sag2_index::inspect(path)
        .ok()
        .and_then(|existing| sag2_index::recorded_profile(&existing).ok());
    match recorded {
        Some(profile) => dictionary_dir(profile, explicit),
        None => explicit,
    }
}

/// The most query characters `sag2-cli search` accepts (`S5-9`).
///
/// W refuses an empty query *and* one longer than 2000 characters at its
/// agent boundary (`agent.rs:846-848`).  This port borrows only the length cap:
/// an empty (or punctuation-only) query is a legal FTS expression with no
/// candidates, which the reference returns as zero hits (`sag2.py:956`) and
/// `sag2-cli search` already reports; refusing it here would move bytes the
/// CLI test `an_empty_query_reports_no_hits_on_both_paths` pins.  The cap is a
/// CLI/request-boundary guard, not a library one: [`sag2::search`] has no
/// query-length option and keeps accepting what the reference accepts.
pub const MAX_QUERY_CHARS: usize = 2000;

/// One validated `sag2-cli search` invocation.
///
/// This is the search request contract: the argument parser below, the CLI and
/// (later) the HTTP surface build the same type, so they cannot drift apart on
/// a default, a bound, a mode name or the mapping into [`SearchOptions`].
#[derive(Debug, Clone, PartialEq)]
pub struct SearchRequest {
    /// `--index`: the index file to query.
    pub index: PathBuf,
    /// `--query`: the query text.
    pub query: String,
    /// `--query-mode`: how the query becomes the FTS5 expression.
    pub query_mode: QueryMode,
    /// `--judge oracle`: run the full SAG2 loop instead of BM25 retrieval.
    pub judge: bool,
    /// `--limit`: candidates retrieved and printed (default 10).
    pub limit: usize,
    /// `--dict-dir`: an explicit dictionary directory.
    pub dictionary_dir: Option<PathBuf>,
    /// `--source-dir`: the source tree of a contentless index.
    pub source_dir: Option<PathBuf>,
    /// `--path`: files or directory prefixes to search inside (repeatable).
    pub paths: Vec<String>,
    /// `--exclude`: globs over the stored paths to skip (repeatable).
    pub excludes: Vec<String>,
    /// `--with-line-columns`: append the hit's derived `line:column`.
    pub with_line_columns: bool,
    /// `--json`: emit one machine-readable result object instead of text.
    pub json: bool,
}

impl SearchRequest {
    /// Parse `search`'s arguments into a validated request.
    ///
    /// `usage` is the command's usage text, appended to every message that
    /// reports a bad argument.  `Ok(None)` means `--help` asked for that text
    /// (the caller prints it and succeeds); `Err` is the message the caller
    /// reports before exiting 3.
    pub fn parse(args: &[String], usage: &str) -> Result<Option<Self>, String> {
        let mut index_path: Option<PathBuf> = None;
        let mut query: Option<String> = None;
        let mut dictionary_dir: Option<PathBuf> = None;
        let mut source_dir: Option<PathBuf> = None;
        let mut query_mode = QueryMode::Lexical;
        let mut judge = false;
        let mut limit = 10_usize;
        let mut paths: Vec<String> = Vec::new();
        let mut excludes: Vec<String> = Vec::new();
        let mut with_line_columns = false;
        let mut json = false;
        let mut at = 0;
        while at < args.len() {
            match args[at].as_str() {
                "-h" | "--help" => return Ok(None),
                "--index" => {
                    index_path = Some(PathBuf::from(value(args, &mut at, "--index", usage)?))
                }
                "--query" => query = Some(value(args, &mut at, "--query", usage)?.to_owned()),
                "--query-mode" => {
                    let text = value(args, &mut at, "--query-mode", usage)?;
                    query_mode = match text {
                        "lexical" => QueryMode::Lexical,
                        "phrase3" => QueryMode::Phrase3,
                        other => {
                            return Err(format!(
                                "--query-mode: unknown mode {other:?}; use lexical or phrase3"
                            ))
                        }
                    };
                }
                "--judge" => {
                    let text = value(args, &mut at, "--judge", usage)?;
                    if text != "oracle" {
                        return Err(format!(
                            "--judge: unknown judge {text:?}; only the deterministic \"oracle\" \
                             fixture judge is available (omit the flag for BM25 retrieval only)"
                        ));
                    }
                    judge = true;
                }
                "--limit" => {
                    let text = value(args, &mut at, "--limit", usage)?;
                    limit = text
                        .parse()
                        .map_err(|_| format!("--limit: {text:?} is not a positive integer"))?;
                    if limit == 0 {
                        return Err("--limit must be at least 1".to_owned());
                    }
                    // SQLite takes a signed 64-bit LIMIT; a larger value wraps
                    // to a negative (unbounded) one, so reject it instead of
                    // silently returning everything.
                    if limit > i64::MAX as usize {
                        return Err(format!(
                            "--limit must be at most {} (SQLite's LIMIT is a signed 64-bit \
                             integer)",
                            i64::MAX
                        ));
                    }
                }
                "--dict-dir" => {
                    dictionary_dir = Some(PathBuf::from(value(args, &mut at, "--dict-dir", usage)?))
                }
                "--source-dir" => {
                    source_dir = Some(PathBuf::from(value(args, &mut at, "--source-dir", usage)?))
                }
                "--path" => {
                    let text = value(args, &mut at, "--path", usage)?;
                    if text.is_empty() {
                        return Err(format!("--path must not be empty\n{usage}"));
                    }
                    paths.push(text.to_owned());
                }
                "--exclude" => {
                    let text = value(args, &mut at, "--exclude", usage)?;
                    if text.is_empty() {
                        return Err(format!("--exclude must not be empty\n{usage}"));
                    }
                    excludes.push(text.to_owned());
                }
                "--with-line-columns" => with_line_columns = true,
                "--json" => json = true,
                flag => return Err(format!("unknown argument {flag}\n{usage}")),
            }
            at += 1;
        }
        let index = index_path.ok_or_else(|| format!("--index is required\n{usage}"))?;
        let query = query.ok_or_else(|| format!("--query is required\n{usage}"))?;
        // The cap counts code points, as W's `chars().count()` check does; an
        // empty query stays legal (see [`MAX_QUERY_CHARS`]).
        let query_characters = query.chars().count();
        if query_characters > MAX_QUERY_CHARS {
            return Err(format!(
                "--query: the query is {query_characters} characters; the limit is \
                 {MAX_QUERY_CHARS}"
            ));
        }
        Ok(Some(SearchRequest {
            index,
            query,
            query_mode,
            judge,
            limit,
            dictionary_dir,
            source_dir,
            paths,
            excludes,
            with_line_columns,
            json,
        }))
    }

    /// The library options this request asks for.
    ///
    /// `scope` is the already-resolved `--path`/`--exclude` document set: the
    /// caller resolves it against the opened index, so the request type stays
    /// free of database access.
    pub fn search_options(&self, scope: Option<Arc<[i64]>>) -> SearchOptions {
        SearchOptions {
            candidate_k: self.limit,
            query_mode: self.query_mode,
            scope,
            ..SearchOptions::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;

    const USAGE: &str = "sag2-cli search --index <path> --query <text>";

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    /// A request the CLI must refuse keeps its exact message: the shared
    /// contract is the one the CLI's exit-3 path prints.
    #[test]
    fn an_invalid_limit_is_refused_by_the_contract() {
        let error = SearchRequest::parse(
            &args(&[
                "--index",
                "index.sqlite",
                "--query",
                "harbour",
                "--limit",
                "0",
            ]),
            USAGE,
        )
        .expect_err("zero is not a usable limit");
        assert_eq!(error, "--limit must be at least 1");
    }

    /// The mapping the CLI used to build inline: `--limit` is `candidate_k`
    /// and `--query-mode` is the option's mode, with everything else default.
    #[test]
    fn a_request_builds_the_library_options() {
        let request = SearchRequest::parse(
            &args(&[
                "--index",
                "index.sqlite",
                "--query",
                "harbour",
                "--query-mode",
                "phrase3",
                "--limit",
                "7",
            ]),
            USAGE,
        )
        .expect("valid arguments")
        .expect("not a help request");
        assert_eq!(
            request.search_options(None),
            SearchOptions {
                candidate_k: 7,
                query_mode: QueryMode::Phrase3,
                ..SearchOptions::default()
            }
        );
    }

    /// `--path` and `--exclude` are repeatable and stay in argument order; an
    /// empty value is refused rather than resolved into a whole-corpus scope.
    #[test]
    fn path_and_exclude_flags_accumulate_in_order() {
        let request = SearchRequest::parse(
            &args(&[
                "--index",
                "index.sqlite",
                "--query",
                "harbour",
                "--path",
                "docs/a",
                "--exclude",
                "docs/a/*.md",
                "--path",
                "docs/b",
            ]),
            USAGE,
        )
        .expect("valid arguments")
        .expect("not a help request");
        assert_eq!(request.paths, vec!["docs/a", "docs/b"]);
        assert_eq!(request.excludes, vec!["docs/a/*.md"]);

        let scope: std::sync::Arc<[i64]> = vec![3, 1].into();
        assert_eq!(
            request
                .search_options(Some(std::sync::Arc::clone(&scope)))
                .scope,
            Some(scope)
        );

        let error = SearchRequest::parse(
            &args(&[
                "--index",
                "index.sqlite",
                "--query",
                "harbour",
                "--path",
                "",
            ]),
            USAGE,
        )
        .expect_err("an empty path is refused");
        assert_eq!(error, format!("--path must not be empty\n{USAGE}"));
    }

    /// The cap counts characters, accepts exactly 2000 and refuses 2001 before
    /// any index work.  An empty query is not the cap's business: the CLI's
    /// empty-query test keeps pinning its zero-hit behaviour.
    #[test]
    fn a_query_over_the_character_cap_is_refused() {
        let accepted = "é".repeat(MAX_QUERY_CHARS);
        let request = SearchRequest::parse(
            &args(&["--index", "index.sqlite", "--query", accepted.as_str()]),
            USAGE,
        )
        .expect("2000 characters are accepted")
        .expect("not a help request");
        assert_eq!(request.query.chars().count(), MAX_QUERY_CHARS);

        let refused = "é".repeat(MAX_QUERY_CHARS + 1);
        let error = SearchRequest::parse(
            &args(&["--index", "index.sqlite", "--query", refused.as_str()]),
            USAGE,
        )
        .expect_err("2001 characters are refused");
        assert_eq!(
            error,
            "--query: the query is 2001 characters; the limit is 2000"
        );

        let empty = SearchRequest::parse(&args(&["--index", "index.sqlite", "--query", ""]), USAGE)
            .expect("an empty query is still legal")
            .expect("not a help request");
        assert!(empty.query.is_empty());
    }

    /// What the skill flag guard did in a crate directory.
    #[derive(Debug, PartialEq, Eq)]
    enum SkillFlagGuard {
        /// A package copy, which ships without the skill: nothing was checked,
        /// and the guard passes.
        Skipped,
        /// The reference was read, and every flag it names is in the usage.
        Checked,
    }

    /// The skill flag guard over the crate directory `manifest_dir`: every
    /// `--flag` that `skills/sag2/references/parameters.md` names must appear
    /// in `usage`.
    ///
    /// The skill belongs to the repository, not to the crate, so the reference
    /// is read two directories above a checkout's `crates/sag2-cli`.  The one
    /// place without it is a package copy — the directory cargo names
    /// `sag2-cli-<version>` under `target/package/` and `registry/src/` —
    /// which is skipped.  Everywhere else a reference that cannot be read is
    /// an error: the guard does not go green because a checkout moved or lost
    /// the file.
    fn check_packaged_skill_flags(
        manifest_dir: &Path,
        usage: &str,
    ) -> Result<SkillFlagGuard, String> {
        const PACKAGE_COPY: &str = concat!("sag2-cli-", env!("CARGO_PKG_VERSION"));
        if manifest_dir.file_name() == Some(OsStr::new(PACKAGE_COPY)) {
            return Ok(SkillFlagGuard::Skipped);
        }
        let reference = manifest_dir.join("../../skills/sag2/references/parameters.md");
        let text = std::fs::read_to_string(&reference)
            .map_err(|error| format!("failed to read {}: {error}", reference.display()))?;
        let mut unknown = Vec::new();
        for token in text.split_whitespace() {
            let flag = token.trim_matches(|c: char| !(c.is_ascii_alphanumeric() || c == '-'));
            let named = flag
                .strip_prefix("--")
                .is_some_and(|name| name.starts_with(|c: char| c.is_ascii_alphabetic()));
            if named && !usage.contains(flag) {
                unknown.push(flag);
            }
        }
        if unknown.is_empty() {
            Ok(SkillFlagGuard::Checked)
        } else {
            Err(format!(
                "skills/sag2/references/parameters.md names flags the CLI usage does not: {unknown:?}"
            ))
        }
    }

    /// `crates/sag2-cli` under `root`, created: a checkout's crate directory,
    /// two levels below its repository root.
    fn checked_out_crate(root: &Path) -> PathBuf {
        let crate_dir = root.join("crates").join("sag2-cli");
        std::fs::create_dir_all(&crate_dir).expect("create crates/sag2-cli");
        crate_dir
    }

    /// `skills/sag2/references/parameters.md` under `root`, holding `text`.
    fn skill_reference(root: &Path, text: &str) {
        let reference = root.join("skills/sag2/references/parameters.md");
        std::fs::create_dir_all(reference.parent().expect("the references directory"))
            .expect("create skills/sag2/references");
        std::fs::write(reference, text).expect("write parameters.md");
    }

    /// The packaged skill is agent-facing documentation of this contract: every
    /// flag its parameter reference names must be one the commands' usage
    /// lists, so an interface change cannot leave the skill describing a flag
    /// that no longer exists.  Only a package copy of this crate, which ships
    /// without the skill, passes without checking.
    #[test]
    fn the_packaged_skill_documents_flags_the_cli_has() {
        let usage = format!("{}\n{}", crate::build::USAGE, crate::search::USAGE);
        check_packaged_skill_flags(Path::new(env!("CARGO_MANIFEST_DIR")), &usage)
            .expect("the skill names only flags the CLI usage has");
    }

    /// A package copy — the directory cargo unpacks the crate into — is the
    /// one place the guard skips, because the skill is not shipped with it.
    #[test]
    fn a_package_copy_passes_the_skill_flag_guard_through() {
        let root = tempfile::tempdir().expect("temp dir");
        let name = format!("sag2-cli-{}", env!("CARGO_PKG_VERSION"));
        let package_copy = root.path().join(name);
        assert_eq!(
            check_packaged_skill_flags(&package_copy, USAGE),
            Ok(SkillFlagGuard::Skipped)
        );
    }

    /// In a checkout the guard reads the reference, and a flag it names that
    /// the usage lacks fails it, naming the flag.
    #[test]
    fn a_skill_flag_the_usage_lacks_fails_the_guard() {
        let root = tempfile::tempdir().expect("temp dir");
        skill_reference(
            root.path(),
            "search --index <path> --query <text> --no-such-flag <x>",
        );
        let error = check_packaged_skill_flags(&checked_out_crate(root.path()), USAGE)
            .expect_err("--no-such-flag is not in the usage");
        assert!(
            error.contains("--no-such-flag"),
            "unexpected error: {error}"
        );
    }

    /// In a checkout a reference that names only flags the usage has is
    /// checked, and passes.
    #[test]
    fn a_skill_reference_the_usage_covers_is_checked() {
        let root = tempfile::tempdir().expect("temp dir");
        skill_reference(root.path(), "search --index <path> --query <text>");
        assert_eq!(
            check_packaged_skill_flags(&checked_out_crate(root.path()), USAGE),
            Ok(SkillFlagGuard::Checked)
        );
    }

    /// In a checkout without the reference there is nothing to check the
    /// skill against, so the guard fails, naming the file.
    #[test]
    fn a_checkout_without_the_skill_reference_fails_the_guard() {
        let root = tempfile::tempdir().expect("temp dir");
        let error = check_packaged_skill_flags(&checked_out_crate(root.path()), USAGE)
            .expect_err("the checkout has no parameters.md");
        assert!(
            error.contains("failed to read") && error.contains("parameters.md"),
            "unexpected error: {error}"
        );
    }
}
