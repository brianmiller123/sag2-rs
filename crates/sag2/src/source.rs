//! A content-addressed citation over a contentless index (`S7-4`).
//!
//! [`Source`] ties a passage to the file it came from: the index's stored
//! relative path, the file's `sha256` at build time, the code-point range the
//! caller cites, and the passage text read back through the same sha256-verified
//! path the retrieval materialiser uses.  Two citations of the same passage are
//! therefore recognisable across calls, processes and index rebuilds.
//!
//! # The id rule
//!
//! [`Source::source_id`] is the lowercase hex SHA-256 of
//!
//! ```text
//! path NUL version NUL start_char NUL end_char
//! ```
//!
//! where `path` is [`sag2_index::SourceDocument::path`], `version` is
//! [`sag2_index::SourceDocument::version`], and the two offsets are written as
//! decimal [`usize`] values.  The range is **raw**: code-point offsets exactly
//! as the caller supplied them, with no merging of overlapping spans, no
//! clamping and no line/column derivation.  A passage cited as `(3, 9)` and the
//! same one cited as `(9, 3)` are different requests (the second is refused),
//! and a hit whose spans are `[(3, 6), (6, 9)]` is cited as `(3, 9)` by the
//! caller that wants one range.
//!
//! The id is stable while the file's bytes are: re-indexing an unchanged file
//! keeps `version`, so the id is unchanged; editing the file changes
//! `source_files.sha256`, so every range in it gets a new id even when the
//! cited text happens to read the same.

use sha2::{Digest, Sha256};

use crate::{CorpusIndex, QueryError};

/// One cited passage of a contentless index's source file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Source {
    /// The stable citation id; see the [module docs](self) for the rule.
    pub source_id: String,
    /// `source_files.path`: the relative path the builder stored.
    pub path: String,
    /// `source_files.sha256`: the file's digest at build time.
    pub version: String,
    /// The first cited code point (inclusive).
    pub start_char: usize,
    /// The last cited code point (exclusive).
    pub end_char: usize,
    /// The cited text, read through the sha256-verified source path.
    pub content: String,
}

impl Source {
    /// Cite `start_char..end_char` of `document_id`'s source file.
    ///
    /// The offsets index the file's **code points**, the same coordinate system
    /// as [`Hit::spans`](crate::Hit::spans) and the index's `start_char`/
    /// `end_char` columns.  A range that is inverted or runs past the file is
    /// [`SourceError::Range`] rather than a clamped or truncated citation.
    ///
    /// The body comes from [`CorpusIndex::source_document`], so the file errors
    /// ([`QueryError::SourceIo`], [`QueryError::SourceChanged`],
    /// [`QueryError::SourcePath`], [`QueryError::SourceNotUtf8`]) surface
    /// unchanged in [`SourceError::Read`]; a materialised index, which has no
    /// source tree, answers [`QueryError::SourceMissing`].
    pub fn read(
        index: &CorpusIndex,
        document_id: i64,
        start_char: usize,
        end_char: usize,
    ) -> Result<Self, SourceError> {
        let document = index
            .source_document(document_id)
            .map_err(SourceError::Read)?;
        let characters = document.content.chars().count();
        if start_char > end_char || end_char > characters {
            return Err(SourceError::Range {
                start_char,
                end_char,
                characters,
            });
        }
        let content = document
            .content
            .chars()
            .skip(start_char)
            .take(end_char - start_char)
            .collect();
        Ok(Source {
            source_id: source_id(&document.path, &document.version, start_char, end_char),
            path: document.path,
            version: document.version,
            start_char,
            end_char,
            content,
        })
    }
}

/// Why a [`Source::read`] produced no citation.
#[derive(Debug)]
#[non_exhaustive]
pub enum SourceError {
    /// The source file could not be read or no longer matches the index.
    ///
    /// These are the index's own typed errors, passed through unchanged.
    Read(QueryError),
    /// The requested code-point range is inverted or past the file's end.
    Range {
        /// The requested start (inclusive).
        start_char: usize,
        /// The requested end (exclusive).
        end_char: usize,
        /// The document's length in code points.
        characters: usize,
    },
}

impl std::fmt::Display for SourceError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SourceError::Read(error) => write!(formatter, "{error}"),
            SourceError::Range {
                start_char,
                end_char,
                characters,
            } => write!(
                formatter,
                "citation range {start_char}..{end_char} is not a span of a {characters}-code-point source"
            ),
        }
    }
}

impl std::error::Error for SourceError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            SourceError::Read(error) => Some(error),
            SourceError::Range { .. } => None,
        }
    }
}

/// The documented id rule; see the [module docs](self).
fn source_id(path: &str, version: &str, start_char: usize, end_char: usize) -> String {
    let mut digest = Sha256::new();
    digest.update(path.as_bytes());
    digest.update([0]);
    digest.update(version.as_bytes());
    digest.update([0]);
    digest.update(start_char.to_string().as_bytes());
    digest.update([0]);
    digest.update(end_char.to_string().as_bytes());
    digest
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}
