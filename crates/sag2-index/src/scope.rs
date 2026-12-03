//! Path and exclude scope resolution (`S4-5`, `S5-7`).
//!
//! A scope is a set of `document_id`s resolved once from `source_files`, the
//! only path map a contentless index stores.  Resolution is a pure function of
//! the request and the stored paths, so the handle caches it; the query path
//! then carries the ids as one `json_each(?)` parameter.
//!
//! The rules mirror the reference's (`W/core/src/store.rs:2888-2917`):
//!
//! * each `--path` is a file or a directory prefix (a value matches a stored
//!   path equal to it, or a stored path that continues it at a `/` boundary);
//!   a directory build stores relative paths while a JSONL build may store
//!   absolute ones verbatim, so a request is also tried as the source-root
//!   absolute spelling;
//! * each `--exclude` is a glob over the stored path (`*` does not cross `/`;
//!   `**` does);
//! * a scope covering every stored document means "no filter" (`None`), while
//!   a provided scope that matches nothing stays an empty set, so the query
//!   returns no hits instead of failing.

use std::collections::VecDeque;
use std::path::Path;
use std::sync::Arc;

use glob::{MatchOptions, Pattern};

use crate::retrieve::{id_set_json, QueryError};

/// The number of resolved scopes a handle remembers.
const SCOPE_CACHE_ENTRIES: usize = 16;

/// Whether the index has a `source_files` table at all.
pub(crate) const SOURCE_FILES_TABLE_SQL: &str =
    "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='source_files')";

/// The path map a scope resolves against.
pub(crate) const SOURCE_FILES_SQL: &str =
    "SELECT document_id, path FROM source_files ORDER BY document_id";

/// One canonical scope request: the sorted, de-duplicated paths and excludes.
///
/// Two calls that differ only in argument order or in `\`/`/` spelling share
/// one cache entry and one resolved id list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ScopeKey {
    paths: Vec<String>,
    excludes: Vec<String>,
}

impl ScopeKey {
    /// Canonicalise a request against the handle's source tree (if any).
    ///
    /// An absolute path under the source tree is reduced to its relative form,
    /// which keeps `/root/a` and `a` on one cache entry.  A `.` path is the
    /// whole tree.  Resolution tries both the relative spelling and its
    /// source-root absolute form, because `source_files.path` stores whatever
    /// the builder was given (relative for a directory corpus, verbatim for a
    /// JSONL one).
    pub(crate) fn new(paths: &[String], excludes: &[String], source_dir: Option<&Path>) -> Self {
        let mut paths: Vec<String> = paths
            .iter()
            .map(|path| normalise_path(path, source_dir))
            .collect();
        paths.sort_unstable();
        paths.dedup();
        let mut excludes: Vec<String> =
            excludes.iter().map(|value| normalise_glob(value)).collect();
        excludes.sort_unstable();
        excludes.dedup();
        ScopeKey { paths, excludes }
    }

    pub(crate) fn paths(&self) -> &[String] {
        &self.paths
    }

    pub(crate) fn excludes(&self) -> &[String] {
        &self.excludes
    }
}

/// Reduce one path to the stored spelling: forward slashes, no `./`, no
/// trailing `/`; `.` becomes the empty prefix that matches the whole tree.
fn normalise_path(value: &str, source_dir: Option<&Path>) -> String {
    let value = value.replace('\\', "/");
    if Path::new(&value).is_absolute() {
        if let Some(root) = source_dir {
            if let Ok(rest) = Path::new(&value).strip_prefix(root) {
                return relative_string(&rest.to_string_lossy().replace('\\', "/"));
            }
        }
    }
    relative_string(&value)
}

fn relative_string(value: &str) -> String {
    let mut value = value;
    while let Some(rest) = value.strip_prefix("./") {
        value = rest;
    }
    let value = value.trim_end_matches('/');
    if value == "." {
        String::new()
    } else {
        value.to_owned()
    }
}

/// A glob pattern over stored paths uses `/` on every platform.
fn normalise_glob(value: &str) -> String {
    let value = value.replace('\\', "/");
    let mut value = value.as_str();
    while let Some(rest) = value.strip_prefix("./") {
        value = rest;
    }
    value.to_owned()
}

/// Compile the exclude patterns once per resolution.
pub(crate) fn patterns(excludes: &[String]) -> Result<Vec<Pattern>, QueryError> {
    excludes
        .iter()
        .map(|exclude| {
            Pattern::new(exclude).map_err(|error| QueryError::ScopePattern {
                pattern: exclude.clone(),
                reason: error.to_string(),
            })
        })
        .collect()
}

/// Whether a stored path is inside one `--path` value.
fn path_within(stored: &str, scope: &str) -> bool {
    let scope = scope.trim_end_matches('/');
    if scope.is_empty() {
        return true;
    }
    stored == scope
        || stored
            .strip_prefix(scope)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// Whether `stored` is selected by one `--path` value in either stored shape.
///
/// A key is canonicalised to the source-root-relative spelling, but the same
/// document is stored relative by a directory build and verbatim (often
/// absolute) by a JSONL build.  Trying the source-root absolute spelling as
/// well means an absolute request matches an absolute stored row, and a
/// relative request matches either shape.  A request that is already absolute
/// is matched directly by [`path_within`] first, so this only adds a
/// candidate.
pub(crate) fn path_matches(stored: &str, scope: &str, source_dir: Option<&Path>) -> bool {
    if path_within(stored, scope) {
        return true;
    }
    let Some(root) = source_dir else {
        return false;
    };
    let absolute = root.join(scope).to_string_lossy().replace('\\', "/");
    path_within(stored, &absolute)
}

/// Whether an exclude pattern matches the stored path.
fn excluded(pattern: &Pattern, stored: &str) -> bool {
    pattern.matches_with(
        stored,
        MatchOptions {
            require_literal_separator: true,
            ..MatchOptions::new()
        },
    )
}

/// Resolve one request against the index's `source_files` rows.
///
/// `None` means "no filter": nothing was asked for, or the selected set covers
/// every stored document.  `Some(ids)` is ascending; an empty slice is a
/// provided scope that matched no document, which the query turns into zero
/// hits.
pub(crate) fn resolve(
    paths: &[String],
    excludes: &[Pattern],
    rows: &[(i64, String)],
    source_dir: Option<&Path>,
) -> Option<Arc<[i64]>> {
    let mut ids: Vec<i64> = Vec::new();
    for (document_id, stored) in rows {
        let stored = stored.replace('\\', "/");
        if !paths.is_empty()
            && !paths
                .iter()
                .any(|scope| path_matches(&stored, scope, source_dir))
        {
            continue;
        }
        if excludes.iter().any(|pattern| excluded(pattern, &stored)) {
            continue;
        }
        ids.push(*document_id);
    }
    if ids.len() == rows.len() {
        return None;
    }
    ids.sort_unstable();
    Some(ids.into())
}

/// The canonical id list and its `json_each(?)` encoding.
pub(crate) fn canonical(ids: &[i64]) -> (Arc<[i64]>, String) {
    let mut ids = ids.to_vec();
    ids.sort_unstable();
    ids.dedup();
    let ids: Arc<[i64]> = ids.into();
    let json = id_set_json(ids.as_ref());
    (ids, json)
}

/// A bounded FIFO of resolved scopes (`W/core/src/store.rs:2892-2900`).
pub(crate) struct ScopeCache {
    capacity: usize,
    entries: VecDeque<(ScopeKey, Option<Arc<[i64]>>)>,
}

impl ScopeCache {
    pub(crate) fn new(capacity: usize) -> Self {
        ScopeCache {
            capacity,
            entries: VecDeque::new(),
        }
    }

    pub(crate) fn with_default_capacity() -> Self {
        ScopeCache::new(SCOPE_CACHE_ENTRIES)
    }

    /// The cached resolution, or `None` for a miss; `Some(None)` is a cached
    /// "no filter" verdict.
    pub(crate) fn get(&self, key: &ScopeKey) -> Option<Option<Arc<[i64]>>> {
        self.entries
            .iter()
            .find(|(cached, _)| cached == key)
            .map(|(_, value)| value.clone())
    }

    pub(crate) fn put(&mut self, key: ScopeKey, value: Option<Arc<[i64]>>) {
        if self.capacity == 0 {
            return;
        }
        if let Some((_, slot)) = self.entries.iter_mut().find(|(cached, _)| *cached == key) {
            *slot = value;
            return;
        }
        if self.entries.len() == self.capacity {
            self.entries.pop_front();
        }
        self.entries.push_back((key, value));
    }
}

#[cfg(test)]
mod tests {
    use super::{patterns, resolve};

    fn ids(rows: &[(i64, String)], paths: &[&str], excludes: &[&str]) -> Option<Vec<i64>> {
        let paths: Vec<String> = paths.iter().map(|path| (*path).to_owned()).collect();
        let excludes: Vec<String> = excludes.iter().map(|value| (*value).to_owned()).collect();
        let patterns = patterns(&excludes).expect("valid patterns");
        resolve(&paths, &patterns, rows, None).map(|ids| ids.to_vec())
    }

    fn rows() -> Vec<(i64, String)> {
        vec![
            (1, "a/one.md".to_owned()),
            (2, "a/nested/two.md".to_owned()),
            (3, "b/three.md".to_owned()),
        ]
    }

    #[test]
    fn a_path_is_a_file_or_a_directory_prefix() {
        assert_eq!(ids(&rows(), &["a"], &[]), Some(vec![1, 2]));
        assert_eq!(ids(&rows(), &["a/one.md"], &[]), Some(vec![1]));
        assert_eq!(
            ids(&rows(), &["a/"], &[]),
            Some(vec![1, 2]),
            "a trailing / is ignored"
        );
        assert_eq!(
            ids(&rows(), &["a/n"], &[]),
            Some(vec![]),
            "a prefix must end at a / boundary"
        );
        assert_eq!(ids(&rows(), &[], &[]), None, "no path is no filter");
        assert_eq!(
            ids(&rows(), &["a", "a/nested", "b"], &[]),
            None,
            "covering every document is no filter"
        );
    }

    #[test]
    fn excludes_are_globs_over_the_stored_path() {
        assert_eq!(ids(&rows(), &[], &["a/*.md"]), Some(vec![2, 3]));
        assert_eq!(ids(&rows(), &[], &["a/**"]), Some(vec![3]));
        assert_eq!(
            ids(&rows(), &[], &["**/two.md"]),
            Some(vec![1, 3]),
            "** crosses directories"
        );
        assert_eq!(
            ids(&rows(), &[], &["a/*.md", "a/**"]),
            Some(vec![3]),
            "patterns are cumulative"
        );
        assert_eq!(
            ids(&rows(), &[], &["nothing/*"]),
            None,
            "an exclude that matches nothing leaves every document in"
        );
    }

    #[test]
    fn an_unmatched_path_stays_an_empty_scope() {
        assert_eq!(ids(&rows(), &["zzz"], &[]), Some(vec![]));
        assert_eq!(ids(&rows(), &[], &["**"]), Some(vec![]));
    }
}
