//! `S7-5`: the `read` and `grep` companion tools over a contentless index.
//!
//! An agent routes natural-language questions to `search`, exact text to
//! `grep`, and a known file to `read` (`W/docs/zh-CN/SAG内置MCP工具.md`).  Both
//! tools here share one coordinate system with the index and with
//! [`Source`](crate::Source): **Unicode code points**, never bytes and never
//! lines.  A `grep` match's `offset` and `length` are exactly the `offset` and
//! `length` a `read` accepts, so a caller can page from a hit into its file
//! without translating anything.
//!
//! # Scope
//!
//! The file set is the index's `source_files` path map, never a directory
//! walk: a file the index does not contain cannot be read or matched, so these
//! tools cannot disagree with `search` about what the corpus is.  Every body is
//! read through the sha256-verified [`CorpusIndex::source_document`] path, so a
//! file edited or deleted since the build fails with the index's typed error
//! instead of returning text the index never saw.
//!
//! # Budgets
//!
//! `read` caps one response at [`READ_MAX_LENGTH`] code points (default
//! [`READ_DEFAULT_LENGTH`]) and reports `has_more`/`next_offset` for the next
//! page.  `grep` pages matches by count (`offset`/`length`) and by returned
//! text ([`GREP_CHARACTER_LIMIT`]); both mechanisms set `has_more`, and a
//! context window clipped to fit the budget sets `truncated`, so a caller is
//! never handed a silently shortened answer.

use std::cmp::Ordering;
use std::path::Path;

use glob::{MatchOptions, Pattern};

use crate::{CorpusIndex, ExpansionError, QueryError};

/// The `read` page size used when a caller does not name one.
pub const READ_DEFAULT_LENGTH: usize = 2_000;

/// The most code points one `read` call returns.
///
/// The reference caps a read at 10 000 code points on top of its 2 000-point
/// default (`W/core/src/sag_mcp.rs` `READ_LIMIT`), so a caller cannot use one
/// call to pull an arbitrarily large file into a context window.
pub const READ_MAX_LENGTH: usize = 10_000;

/// The `grep` page size used when a caller does not name one.
pub const GREP_DEFAULT_LENGTH: usize = 50;

/// The `grep` context window used when a caller does not name one.
pub const GREP_DEFAULT_CONTEXT_LINES: usize = 2;

/// The most code points of match plus context text one `grep` call returns.
pub const GREP_CHARACTER_LIMIT: usize = 2_000;

/// The longest `grep` query (and `search` question) in code points.
pub const TOOL_MAX_QUERY_CHARS: usize = 2_000;

/// One `read` response: a page of one indexed file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadResult {
    /// `source_files.sha256`: the file's digest at build time.
    pub version: String,
    /// The file's length in Unicode code points.
    pub total_characters: usize,
    /// Whether the next page exists.
    pub has_more: bool,
    /// The offset of the next page, when [`has_more`](Self::has_more).
    pub next_offset: Option<usize>,
    /// The requested page, as text.
    pub content: String,
}

/// One exact-text search request.
#[derive(Debug, Clone)]
pub struct GrepRequest<'a> {
    /// The literal text to find; not a regular expression.
    pub query: &'a str,
    /// A file or directory prefix to search inside, or `None` for the corpus.
    pub path: Option<&'a str>,
    /// A glob over the path relative to [`path`](Self::path), or `None`.
    pub pattern: Option<&'a str>,
    /// Whether case must match exactly (default `false`).
    pub case_sensitive: bool,
    /// Lines of context before and after each match (default 2).
    pub context_lines: usize,
    /// Matches to skip before the first returned one (default 0).
    pub offset: usize,
    /// The most matches to return (default [`GREP_DEFAULT_LENGTH`]).
    pub length: usize,
    /// Whether a match must be bounded by non-word code points (`grep -w`).
    pub word: bool,
    /// Whether a match must be a whole line (`grep -x`).
    pub whole_line: bool,
}

impl<'a> GrepRequest<'a> {
    /// A request for `query` with the documented defaults.
    pub fn new(query: &'a str) -> Self {
        GrepRequest {
            query,
            path: None,
            pattern: None,
            case_sensitive: false,
            context_lines: GREP_DEFAULT_CONTEXT_LINES,
            offset: 0,
            length: GREP_DEFAULT_LENGTH,
            word: false,
            whole_line: false,
        }
    }
}

/// One `grep` match with the context text returned for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrepMatch {
    /// `source_files.path`: the stored relative path.
    pub path: String,
    /// `source_files.sha256`: the file's digest at build time.
    pub version: String,
    /// The 1-based line the match starts on.
    pub line: usize,
    /// The match's first code point in the file.
    pub offset: usize,
    /// The match's length in code points.
    pub length: usize,
    /// The first code point of [`content`](Self::content) in the file.
    pub context_offset: usize,
    /// The context text, including the match.
    pub content: String,
    /// Whether the context window was clipped to fit the response budget.
    pub truncated: bool,
}

/// One `grep` response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrepResponse {
    /// The query the matches were found with.
    pub query: String,
    /// The matches in stable file order, then source position order.
    pub matches: Vec<GrepMatch>,
    /// The number of matches skipped before the first returned one.
    pub offset: usize,
    /// Whether at least one more match exists.
    pub has_more: bool,
    /// The `offset` of the next page, when [`has_more`](Self::has_more).
    pub next_offset: Option<usize>,
    /// Code points of match plus context text returned.
    pub returned_characters: usize,
    /// The response budget that bounded the call.
    pub character_limit: usize,
    /// Whether [`has_more`](Self::has_more) or a clipped context made the
    /// response partial.
    pub truncated: bool,
}

/// Why a file tool produced no answer.
#[derive(Debug)]
#[non_exhaustive]
pub enum ToolError {
    /// An argument was missing, empty or out of range.
    InvalidRequest {
        /// The field that failed.
        field: &'static str,
        /// What was wrong with it.
        reason: String,
    },
    /// No document in the index has the requested path.
    UnindexedPath {
        /// The path the caller asked for.
        path: String,
    },
    /// The requested path selects more than one document, so it is not a file.
    AmbiguousPath {
        /// The path the caller asked for.
        path: String,
        /// How many documents it selects.
        documents: usize,
    },
    /// A `pattern` argument is not a valid glob.
    InvalidPattern {
        /// The pattern the caller supplied.
        pattern: String,
        /// Why it did not compile.
        reason: String,
    },
    /// The index refused a read or an enumeration.
    Index(QueryError),
    /// The query could not become an FTS expression.
    Expansion(ExpansionError),
}

impl std::fmt::Display for ToolError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ToolError::InvalidRequest { field, reason } => {
                write!(formatter, "{field}: {reason}")
            }
            ToolError::UnindexedPath { path } => write!(
                formatter,
                "{path:?} names no document in this index; a file tool only sees indexed files"
            ),
            ToolError::AmbiguousPath { path, documents } => write!(
                formatter,
                "{path:?} selects {documents} documents; read needs one file path"
            ),
            ToolError::InvalidPattern { pattern, reason } => {
                write!(formatter, "pattern {pattern:?}: {reason}")
            }
            ToolError::Index(error) => write!(formatter, "{error}"),
            ToolError::Expansion(error) => write!(formatter, "{error}"),
        }
    }
}

impl std::error::Error for ToolError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            ToolError::Index(error) => Some(error),
            ToolError::Expansion(error) => Some(error),
            _ => None,
        }
    }
}

impl From<QueryError> for ToolError {
    fn from(error: QueryError) -> Self {
        ToolError::Index(error)
    }
}

impl From<ExpansionError> for ToolError {
    fn from(error: ExpansionError) -> Self {
        ToolError::Expansion(error)
    }
}

/// Read `length` code points of `path` from `offset`.
///
/// `path` must name exactly one indexed document (a file path, not a directory
/// prefix).  An `offset` at or past the file's end is clamped to the end and
/// returns empty content — the reference refuses it (`W/core/src/sag_mcp.rs`),
/// but an agent paging with a stale offset is better served by an empty page
/// than by an error.  `length` is clamped to [`READ_MAX_LENGTH`]; zero is
/// [`ToolError::InvalidRequest`], because a caller that asks for nothing has
/// made a mistake the tool should not hide.
///
/// The body comes from [`CorpusIndex::source_document`], the sha256-verified
/// read path: a changed, missing, escaping or non-UTF-8 file surfaces the
/// index's typed [`QueryError`] unchanged.
pub fn read(
    index: &CorpusIndex,
    path: &str,
    offset: usize,
    length: usize,
) -> Result<ReadResult, ToolError> {
    if length == 0 {
        return Err(ToolError::InvalidRequest {
            field: "length",
            reason: "must be greater than zero".to_owned(),
        });
    }
    let document_id = resolve_document(index, path)?;
    let document = index.source_document(document_id)?;
    let characters: Vec<char> = document.content.chars().collect();
    let total = characters.len();
    let start = offset.min(total);
    let end = start.saturating_add(length.min(READ_MAX_LENGTH)).min(total);
    let has_more = end < total;
    Ok(ReadResult {
        version: document.version,
        total_characters: total,
        has_more,
        next_offset: has_more.then_some(end),
        content: characters[start..end].iter().collect(),
    })
}

/// Find `query` literally in the indexed files, optionally inside `path`.
///
/// Matching is case-insensitive Unicode simple folding unless
/// [`GrepRequest::case_sensitive`] is set; the query is never a regular
/// expression.  Files are visited in stored `path` order and matches in source
/// position order, so the same request always pages the same way.  Only
/// documents in the index's `source_files` map are eligible: a file on disk
/// that was never indexed is neither matched nor surfaced, and a `path` that
/// names no indexed document is [`ToolError::UnindexedPath`].
///
/// [`GrepRequest::word`] requires a non-word code point (or the file boundary)
/// on both sides of a match; [`GrepRequest::whole_line`] requires the match to
/// be the line's entire text.  Both mirror `grep -w`/`-x`.
pub fn grep(index: &CorpusIndex, request: &GrepRequest<'_>) -> Result<GrepResponse, ToolError> {
    let needle: Vec<char> = request.query.chars().collect();
    if needle.is_empty() {
        return Err(ToolError::InvalidRequest {
            field: "query",
            reason: "must not be empty".to_owned(),
        });
    }
    if needle.len() > TOOL_MAX_QUERY_CHARS {
        return Err(ToolError::InvalidRequest {
            field: "query",
            reason: format!("must be at most {TOOL_MAX_QUERY_CHARS} code points"),
        });
    }
    if request.length == 0 {
        return Err(ToolError::InvalidRequest {
            field: "length",
            reason: "must be greater than zero".to_owned(),
        });
    }

    let mut files = match request.path {
        Some(path) => index.source_files_matching(&[path.to_owned()])?,
        None => index.source_files()?,
    };
    if let Some(path) = request.path {
        if files.is_empty() {
            return Err(ToolError::UnindexedPath {
                path: path.to_owned(),
            });
        }
    }

    let source_dir = index.source_dir();
    let pattern = match request.pattern {
        Some(pattern) => Some(compile_pattern(pattern)?),
        None => None,
    };
    if let Some(pattern) = &pattern {
        let base = request
            .path
            .map(|path| relative_spelling(path, source_dir))
            .unwrap_or_default();
        files.retain(|file| {
            let stored = relative_spelling(&file.path, source_dir);
            pattern_matches(pattern, &stored, &base)
        });
    }
    files.sort_by(|left, right| left.path.cmp(&right.path));

    let mut matches = Vec::new();
    let mut skipped = 0_usize;
    let mut remaining = GREP_CHARACTER_LIMIT;
    let mut has_more = false;
    let mut truncated = false;
    'files: for file in files {
        let document = index.source_document(file.document_id)?;
        let characters: Vec<char> = document.content.chars().collect();
        let line_starts = line_starts(&characters);
        let mut at = 0_usize;
        loop {
            let Some(start) = find_next(
                &characters,
                &needle,
                at,
                request.case_sensitive,
                request.word,
            ) else {
                break;
            };
            let end = start + needle.len();
            if request.whole_line && !is_whole_line(&characters, &line_starts, start, end) {
                at = start + 1;
                continue;
            }
            if skipped < request.offset {
                skipped += 1;
                at = end;
                continue;
            }
            if matches.len() == request.length {
                has_more = true;
                break 'files;
            }
            let matched = end - start;
            if matched > remaining {
                has_more = true;
                break 'files;
            }
            let line = line_of(&line_starts, start);
            let last = line_starts
                .partition_point(|line_start| *line_start < end)
                .saturating_sub(1);
            let context_start = line_starts[line.saturating_sub(request.context_lines)];
            let context_end = line_starts
                .get(last.saturating_add(request.context_lines).saturating_add(1))
                .copied()
                .unwrap_or(characters.len());
            let (context_start, context_end, clipped) =
                fit_context(start, end, context_start, context_end, remaining - matched);
            remaining -= context_end - context_start;
            truncated |= clipped;
            matches.push(GrepMatch {
                path: file.path.clone(),
                version: document.version.clone(),
                line: line + 1,
                offset: start,
                length: matched,
                context_offset: context_start,
                content: characters[context_start..context_end].iter().collect(),
                truncated: clipped,
            });
            at = end;
        }
    }
    let next_offset = has_more.then_some(request.offset + matches.len());
    Ok(GrepResponse {
        query: request.query.to_owned(),
        matches,
        offset: request.offset,
        has_more,
        next_offset,
        returned_characters: GREP_CHARACTER_LIMIT - remaining,
        character_limit: GREP_CHARACTER_LIMIT,
        truncated: truncated || has_more,
    })
}

/// Resolve `path` to exactly one indexed document.
fn resolve_document(index: &CorpusIndex, path: &str) -> Result<i64, ToolError> {
    if path.is_empty() {
        return Err(ToolError::InvalidRequest {
            field: "path",
            reason: "must not be empty".to_owned(),
        });
    }
    let mut files = index.source_files_matching(&[path.to_owned()])?;
    match files.len() {
        0 => Err(ToolError::UnindexedPath {
            path: path.to_owned(),
        }),
        1 => Ok(files.remove(0).document_id),
        documents => Err(ToolError::AmbiguousPath {
            path: path.to_owned(),
            documents,
        }),
    }
}

/// Compile a relative-path glob.
fn compile_pattern(pattern: &str) -> Result<Pattern, ToolError> {
    Pattern::new(pattern).map_err(|error| ToolError::InvalidPattern {
        pattern: pattern.to_owned(),
        reason: error.to_string(),
    })
}

/// The stored path as a source-root-relative, `/`-separated string.
///
/// A directory build stores relative paths and a JSONL build may store
/// absolute ones; this is the spelling the tools compare, mirroring the scope
/// resolution's normalisation.
fn relative_spelling(path: &str, source_dir: Option<&Path>) -> String {
    let value = path.replace('\\', "/");
    let trimmed = value.trim_end_matches('/');
    let relative = if Path::new(trimmed).is_absolute() {
        source_dir
            .and_then(|root| Path::new(trimmed).strip_prefix(root).ok())
            .map(|rest| rest.to_string_lossy().replace('\\', "/"))
            .unwrap_or_else(|| trimmed.to_owned())
    } else {
        trimmed.to_owned()
    };
    let mut relative = relative.as_str();
    while let Some(rest) = relative.strip_prefix("./") {
        relative = rest;
    }
    relative.to_owned()
}

/// Whether `stored` matches `pattern` relative to `base` (a file or prefix).
fn pattern_matches(pattern: &Pattern, stored: &str, base: &str) -> bool {
    pattern.matches_with(
        relative_to_base(stored, base),
        MatchOptions {
            case_sensitive: true,
            require_literal_separator: true,
            require_literal_leading_dot: false,
        },
    )
}

/// Every code-point offset at which a line starts.
fn line_starts(characters: &[char]) -> Vec<usize> {
    let mut starts = Vec::with_capacity(characters.len() / 40 + 1);
    starts.push(0);
    for (offset, character) in characters.iter().enumerate() {
        if *character == '\n' {
            starts.push(offset + 1);
        }
    }
    starts
}

/// The 0-based line `offset` falls on.
fn line_of(line_starts: &[usize], offset: usize) -> usize {
    line_starts
        .partition_point(|line_start| *line_start <= offset)
        .saturating_sub(1)
}

/// Whether `start..end` is a whole line (excluding the `\n` terminator).
fn is_whole_line(characters: &[char], line_starts: &[usize], start: usize, end: usize) -> bool {
    let line = line_of(line_starts, start);
    if start != line_starts[line] {
        return false;
    }
    let line_end = line_starts
        .get(line + 1)
        .map(|next| next - 1)
        .unwrap_or(characters.len());
    end == line_end
}

/// The next position at or after `from` where `needle` matches literally.
fn find_next(
    characters: &[char],
    needle: &[char],
    from: usize,
    case_sensitive: bool,
    word: bool,
) -> Option<usize> {
    let last = characters.len().checked_sub(needle.len())?;
    let mut at = from;
    while at <= last {
        let candidate = needle
            .iter()
            .enumerate()
            .all(|(index, expected)| chars_eq(characters[at + index], *expected, case_sensitive));
        if candidate {
            let end = at + needle.len();
            let bounded = !word
                || ((at == 0 || !is_word(characters[at - 1]))
                    && (end == characters.len() || !is_word(characters[end])));
            if bounded {
                return Some(at);
            }
        }
        at += 1;
    }
    None
}

/// `[^\p{L}\p{N}_]` in the reference's boundary expression.
fn is_word(character: char) -> bool {
    character.is_alphanumeric() || character == '_'
}

/// One code point compared under the request's case rule.
fn chars_eq(left: char, right: char, case_sensitive: bool) -> bool {
    if left == right {
        return true;
    }
    if case_sensitive {
        return false;
    }
    if left.is_ascii() && right.is_ascii() {
        return left.eq_ignore_ascii_case(&right);
    }
    left.to_lowercase().eq(right.to_lowercase())
}

/// Clip one context window to `budget` code points around the match.
///
/// The reference gives the window at most half the remaining budget on the
/// left, then spends the rest on the right (`W/core/src/sag_mcp.rs`).  The
/// returned third value is whether either edge moved.
fn fit_context(
    start: usize,
    end: usize,
    context_start: usize,
    context_end: usize,
    budget: usize,
) -> (usize, usize, bool) {
    let before = start - context_start;
    let after = context_end - end;
    let left = before.min(budget / 2);
    let right = after.min(budget - left);
    let take_before = before.min(budget - right);
    let fitted_start = start - take_before;
    let fitted_end = end + right;
    (
        fitted_start,
        fitted_end,
        fitted_start > context_start || fitted_end < context_end,
    )
}

/// `stored` relative to `base`, or `stored` unchanged when `base` is not a
/// prefix of it.
fn relative_to_base<'a>(stored: &'a str, base: &str) -> &'a str {
    if base.is_empty() {
        stored
    } else if let Some(rest) = stored.strip_prefix(base) {
        rest.strip_prefix('/').unwrap_or(rest)
    } else {
        stored
    }
}

/// `S7-8`: one `list` request over the index's path map.
#[derive(Debug, Clone)]
pub struct ListRequest<'a> {
    /// A file or directory prefix to list inside, or `None` for the corpus.
    pub path: Option<&'a str>,
    /// A glob over the path relative to [`path`](Self::path), or `None`.
    pub pattern: Option<&'a str>,
    /// Whether files below the selected prefix are included (default true).
    pub recursive: bool,
    /// Items to skip before the first returned one.
    pub offset: usize,
    /// The most items to return.
    pub length: usize,
}

impl<'a> ListRequest<'a> {
    /// A request with the documented defaults.
    pub fn new() -> Self {
        ListRequest {
            path: None,
            pattern: None,
            recursive: true,
            offset: 0,
            length: READ_DEFAULT_LENGTH,
        }
    }
}

impl Default for ListRequest<'_> {
    fn default() -> Self {
        ListRequest::new()
    }
}

/// One `list` item: an indexed file's stored identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListItem {
    /// `source_files.path`.
    pub path: String,
    /// `source_files.sha256`.
    pub version: String,
}

/// One `list` response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListResponse {
    /// The page's items, in path-depth-first order.
    pub items: Vec<ListItem>,
    /// The number of items skipped.
    pub offset: usize,
    /// Whether more items exist.
    pub has_more: bool,
    /// The `offset` of the next page, when [`has_more`](Self::has_more).
    pub next_offset: Option<usize>,
    /// The ordering name, always `"path_depth_first"`.
    pub order: &'static str,
}

/// List the indexed files under `path`, in stable path-depth-first order.
///
/// Only the index's `source_files` map is listed — directories that contain no
/// indexed file, and files that were never indexed, do not appear.  The
/// ordering visits a directory's entries before its siblings' leaves: `a/b`
/// comes before `a.txt`, not after it (lexicographic full-path order would
/// invert that pair).  `pattern` is a glob over the path relative to `path`;
/// `recursive = false` keeps only files directly at the selected prefix.
pub fn list(index: &CorpusIndex, request: &ListRequest<'_>) -> Result<ListResponse, ToolError> {
    if request.length == 0 {
        return Err(ToolError::InvalidRequest {
            field: "length",
            reason: "must be greater than zero".to_owned(),
        });
    }
    let files = match request.path {
        Some(path) => index.source_files_matching(&[path.to_owned()])?,
        None => index.source_files()?,
    };
    if let Some(path) = request.path {
        if files.is_empty() {
            return Err(ToolError::UnindexedPath {
                path: path.to_owned(),
            });
        }
    }
    let source_dir = index.source_dir();
    let base = request
        .path
        .map(|path| relative_spelling(path, source_dir))
        .unwrap_or_default();
    let pattern = match request.pattern {
        Some(pattern) => Some(compile_pattern(pattern)?),
        None => None,
    };
    let mut items: Vec<ListItem> = files
        .into_iter()
        .filter_map(|file| {
            let stored = relative_spelling(&file.path, source_dir);
            if let Some(pattern) = &pattern {
                if !pattern_matches(pattern, &stored, &base) {
                    return None;
                }
            }
            if !request.recursive && relative_to_base(&stored, &base).contains('/') {
                return None;
            }
            Some(ListItem {
                path: file.path,
                version: file.version,
            })
        })
        .collect();
    items.sort_by(|left, right| depth_first(&left.path, &right.path));
    let total = items.len();
    let items: Vec<ListItem> = items
        .into_iter()
        .skip(request.offset)
        .take(request.length)
        .collect();
    let has_more = request.offset + items.len() < total;
    Ok(ListResponse {
        next_offset: has_more.then_some(request.offset + items.len()),
        items,
        offset: request.offset,
        has_more,
        order: "path_depth_first",
    })
}

/// Path-depth-first comparison: a prefix (directory) sorts before its siblings.
fn depth_first(left: &str, right: &str) -> Ordering {
    let mut left = left.split('/');
    let mut right = right.split('/');
    loop {
        match (left.next(), right.next()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(one), Some(other)) => {
                let order = one.cmp(other);
                if order != Ordering::Equal {
                    return order;
                }
            }
        }
    }
}
