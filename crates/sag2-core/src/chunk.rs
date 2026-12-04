//! Sentence-preserving chunks, byte-exact with `chunking.py` (design §9 R12).
//!
//! Spans are **Python string indices**: code point offsets into `source`, not
//! UTF-8 byte offsets.  The reference slices `source[start:end]` and writes the
//! pairs straight into `chunks.spans` (`sag2.py:302`), and Gate A compares those
//! serialised pairs byte for byte, so the unit is part of the contract.
//!
//! `path` follows `chunking.py:67`: `None` **and the empty string** mean
//! `document.md`, because `Path(path) if path else Path("document.md")` treats
//! `""` as falsy.  The index path has its own default (`document.txt`,
//! `sag2.py:182`); callers there must pass it explicitly (design §9 R13).

use std::ops::Range;

use crate::unicode;

/// `chunking.py:6` `DEFAULT_CHUNK_CHARS`.
pub const DEFAULT_CHUNK_CHARS: usize = 2200;

/// `chunking.py:8-13` `CODE_SUFFIXES`, all 45 entries in reference order.
///
/// `tools/export_golden.py` re-parses this literal and refuses to export when
/// it drifts from `chunking.CODE_SUFFIXES`.
const CODE_SUFFIXES: [&str; 45] = [
    ".rs", ".py", ".js", ".jsx", ".ts", ".tsx", ".mjs", ".cjs", ".go", ".java", ".c", ".h", ".cpp",
    ".hpp", ".cc", ".cs", ".rb", ".php", ".swift", ".kt", ".kts", ".scala", ".sh", ".bash", ".zsh",
    ".ps1", ".sql", ".html", ".htm", ".css", ".scss", ".vue", ".svelte", ".r", ".lua", ".dart",
    ".json", ".jsonc", ".yaml", ".yml", ".toml", ".ini", ".cfg", ".conf", ".xml",
];

/// `chunking.py:14` `CLOSERS` (the characters that may follow a period).
const CLOSERS: [char; 8] = ['"', '\'', '”', '’', '）', ')', ']', '}'];

/// Whether `path` names a code or config file (`chunking.py:8-14`).
///
/// The predicate is [`CODE_SUFFIXES`] plus the four extension-less build
/// names, matched on the file name exactly as the chunker does.  The chunker
/// uses it to select its code splitting mode; the opt-in `explore` summary
/// reads it to drop `import`/`from`/`use`/`#include` lines, which are syntax
/// rather than content (`S7-10`).  An empty or pathless value is the
/// reference's `"document.md"` default.
pub fn is_code_path(path: &str) -> bool {
    let file = if path.is_empty() { "document.md" } else { path };
    let suffix = suffix_lower(file);
    CODE_SUFFIXES.contains(&suffix.as_str())
        || matches!(
            file_name(file),
            "Dockerfile" | "Containerfile" | "Makefile" | "CMakeLists.txt"
        )
}

/// One `chunk_document` result (`chunking.py:153-178`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chunk {
    /// The heading the chunk sits under (`""` when the document has none).
    pub heading: String,
    /// Code-point spans into the source text.
    pub spans: Vec<(usize, usize)>,
    /// `source_content(source, spans)`.
    pub content: String,
}

/// `len(text.encode("utf-16-le")) // 2` (`chunking.py:18-19`).
pub fn utf16_length(text: &str) -> usize {
    text.chars()
        .map(|character| if character as u32 >= 0x1_0000 { 2 } else { 1 })
        .sum()
}

/// `chunking.py:66`: a chunk target below this raises `ValueError`.
pub const MIN_CHUNK_CHARS: usize = 2;

/// Bounded-profile cap on line breaks and sentence/line boundaries
/// (`W/core/src/text.rs:17-18`, `:480-490`).
pub const MAX_INDEX_STRUCTURE_ITEMS: usize = 131_072;

/// Bounded-profile cap on one heading, in UTF-16 code units
/// (`W/core/src/text.rs:583-585`).
pub const MAX_INDEX_HEADING_UTF16: usize = 16 * 1024;

/// Bounded-profile hard-cut width in UTF-16 code units
/// (`W/core/src/text.rs:410-430`, `:445`: pieces of at most 64 Ki units).
pub const MAX_INDEX_UNIT_UTF16: usize = 64 * 1024;

/// A display formula up to this many UTF-16 code units stays one atom; a
/// larger one falls back to ordinary splitting (`W/core/src/text.rs:655-682`).
pub const MAX_FORMULA_ATOM_UTF16: usize = 256 * 1024;

/// The bounded profile's byte budget for the content of one document
/// (`W/core/src/store.rs:2392-2463` charges prepared structures against a
/// per-file permit; this is the single-file ceiling).
pub const MAX_INDEX_BUDGET_BYTES: usize = 64 * 1024 * 1024;

/// Opt-in chunking strategies.
///
/// The empty profile is the certified `chunking.py` layout, byte for byte.
/// Every bit changes chunk boundaries or content, so no bit is on by default
/// and a non-default profile is signed differently
/// (`sag2_index::signature_with`): an index built with one is never mistaken
/// for the reference layout.
///
/// The bits are independent: a caller may combine, for example,
/// `ChunkProfile::STRUCTURED.union(ChunkProfile::BOUNDED)`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ChunkProfile {
    bits: u8,
}

impl ChunkProfile {
    /// The certified `chunking.py` layout (no opt-in behaviour).
    pub const DEFAULT: Self = Self { bits: 0 };
    /// Pipe tables become row batches that repeat the header (S2-2).
    pub const TABLES: Self = Self { bits: 1 };
    /// Display formulas become atomic chunks (S2-7).
    pub const FORMULAS: Self = Self { bits: 2 };
    /// Oversized sentences/lines are hard-cut and structure caps are enforced
    /// (S2-3).
    pub const BOUNDED: Self = Self { bits: 4 };
    /// `data:` URIs, `<svg>` blocks and image targets/definitions are excluded
    /// while their original offsets are kept (S2-5).
    pub const RESOURCES: Self = Self { bits: 8 };
    /// Table and formula awareness (S2-2 + S2-7).
    pub const STRUCTURED: Self = Self {
        bits: Self::TABLES.bits | Self::FORMULAS.bits,
    };

    /// The union of two profiles.
    pub const fn union(self, other: Self) -> Self {
        Self {
            bits: self.bits | other.bits,
        }
    }

    /// Whether every bit of `other` is set in `self`.
    pub const fn contains(self, other: Self) -> bool {
        self.bits & other.bits == other.bits
    }

    /// Whether this is the certified default layout.
    pub const fn is_default(self) -> bool {
        self.bits == 0
    }
}

/// Why [`chunk_document`] refused its arguments.
///
/// The reference raises `ValueError` for the same input (`chunking.py:66`); the
/// port returns this error instead of panicking, so a caller that forwards a
/// command-line value reports it and exits rather than aborting the process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChunkError {
    /// The requested target is below [`MIN_CHUNK_CHARS`].
    TargetTooSmall {
        /// The target that was requested.
        target: usize,
    },
    /// The bounded profile refused input over one of its resource limits.
    ResourceLimit {
        /// Which limit was crossed.
        what: &'static str,
    },
}

impl std::fmt::Display for ChunkError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ChunkError::TargetTooSmall { target } => write!(
                formatter,
                "chunk target must be at least two characters (chunking.py:66), got {target}"
            ),
            ChunkError::ResourceLimit { what } => {
                write!(formatter, "index text exceeds the resource limit: {what}")
            }
        }
    }
}

impl std::error::Error for ChunkError {}

/// `chunking.py:53-60` `source_content`.
pub fn source_content(source: &str, spans: &[(usize, usize)]) -> String {
    let characters: Vec<char> = source.chars().collect();
    source_content_from(&characters, spans)
}

/// `chunking.py:63-178` `chunk_document`.
///
/// Fails with [`ChunkError::TargetTooSmall`] when `target < MIN_CHUNK_CHARS`,
/// the input the reference rejects with `ValueError` (`chunking.py:66`).  The
/// error is part of the design §2.5 contract: a target below two characters has
/// no valid grouping, so it is reported rather than clamped or panicked on.
pub fn chunk_document(
    source: &str,
    target: usize,
    path: Option<&str>,
) -> Result<Vec<Chunk>, ChunkError> {
    chunk_document_with(source, target, path, ChunkProfile::DEFAULT)
}

/// [`chunk_document`] under an opt-in [`ChunkProfile`].
///
/// [`ChunkProfile::DEFAULT`] produces the certified `chunking.py` chunks.
/// Every other profile changes at least one span or content, so the index
/// signature must carry the profile (`sag2_index::signature_with`).
pub fn chunk_document_with(
    source: &str,
    target: usize,
    path: Option<&str>,
    profile: ChunkProfile,
) -> Result<Vec<Chunk>, ChunkError> {
    if target < MIN_CHUNK_CHARS {
        return Err(ChunkError::TargetTooSmall { target });
    }
    let (characters, blocks) = split_blocks(source, path, profile)?;
    group_chunks(&characters, &blocks, target, profile)
}

/// `chunking.py:63-118`: the characters and the flushed blocks.
///
/// Split out of [`chunk_document`] so the equivalence test can hand the same
/// blocks to the old two-pass grouping without duplicating the Markdown pass.
///
/// Opt-in profiles extend the same line walk: pipe tables and display formulas
/// become their own [`Block`] kinds, and the embedded-resource profile splits
/// a block into the allowed ranges around payloads after it is built (so every
/// emitted offset still indexes the unfiltered document).
fn split_blocks(
    source: &str,
    path: Option<&str>,
    profile: ChunkProfile,
) -> Result<(Vec<char>, Vec<Block>), ChunkError> {
    let file = path
        .filter(|value| !value.is_empty())
        .unwrap_or("document.md");
    let suffix = suffix_lower(file);
    let markdown = suffix == ".md" || suffix == ".markdown";
    let resources = markdown || matches!(suffix.as_str(), ".html" | ".htm");
    let code = is_code_path(file);

    let characters: Vec<char> = source.chars().collect();
    let length = characters.len();
    let mut lines: Vec<(usize, usize)> = Vec::new();
    let mut start = 0_usize;
    let mut index = 0_usize;
    while index < length {
        if characters[index] == '\r' || characters[index] == '\n' {
            lines.push((start, index));
            if index + 1 < length && characters[index] == '\r' && characters[index + 1] == '\n' {
                index += 1;
            }
            start = index + 1;
        }
        index += 1;
    }
    lines.push((start, length));

    if profile.contains(ChunkProfile::BOUNDED)
        && lines.len().saturating_sub(1) > MAX_INDEX_STRUCTURE_ITEMS
    {
        return Err(ChunkError::ResourceLimit {
            what: "line breaks",
        });
    }

    let mut blocks: Vec<Block> = Vec::new();
    let mut headings: Vec<String> = Vec::new();
    let mut first: Option<usize> = None;
    let mut fence: Option<String> = None;
    let mut front = markdown && range_equals_stripped(&characters, lines[0].0, lines[0].1, "---");

    if !markdown {
        if !py_strip(source).is_empty() {
            blocks.push(Block {
                heading: String::new(),
                start: 0,
                end: length,
                code,
                kind: BlockKind::Text,
            });
        }
    } else {
        let specials =
            if profile.contains(ChunkProfile::TABLES) || profile.contains(ChunkProfile::FORMULAS) {
                special_blocks(&characters, &lines, profile)
            } else {
                Vec::new()
            };
        let mut remaining = specials.into_iter().peekable();
        let mut line_index = 0_usize;
        while line_index < lines.len() {
            if remaining.peek().map(Special::start_line) == Some(line_index) {
                let special = remaining.next().expect("peeked above");
                if line_index > 0 {
                    flush(
                        &characters,
                        &lines,
                        &mut blocks,
                        &headings,
                        &mut first,
                        line_index - 1,
                        false,
                    );
                }
                let heading = joined_heading(&headings);
                let next_line = special.end_line() + 1;
                match special {
                    Special::Table {
                        start,
                        end,
                        header,
                        rows,
                        ..
                    } => blocks.push(Block {
                        heading,
                        start,
                        end,
                        code: false,
                        kind: BlockKind::Table(TableBlock { header, rows }),
                    }),
                    Special::Formula { start, end, .. } => blocks.push(Block {
                        heading,
                        start,
                        end,
                        code: false,
                        kind: BlockKind::Atom,
                    }),
                }
                line_index = next_line;
                continue;
            }
            let (line_start, line_end) = lines[line_index];
            let line = &characters[line_start..line_end];
            if front {
                if line_index > 0
                    && (range_equals_stripped(&characters, line_start, line_end, "---")
                        || range_equals_stripped(&characters, line_start, line_end, "..."))
                {
                    front = false;
                }
                line_index += 1;
                continue;
            }
            if let Some(marker) = fence_match(line) {
                match &fence {
                    None => {
                        if line_index > 0 {
                            flush(
                                &characters,
                                &lines,
                                &mut blocks,
                                &headings,
                                &mut first,
                                line_index - 1,
                                false,
                            );
                        }
                        first = Some(line_index);
                        fence = Some(marker);
                    }
                    Some(open) => {
                        let open_char = open.chars().next().expect("fence marker");
                        let marker_char = marker.chars().next().expect("fence marker");
                        if open_char == marker_char
                            && marker.chars().count() >= open.chars().count()
                        {
                            fence = None;
                            flush(
                                &characters,
                                &lines,
                                &mut blocks,
                                &headings,
                                &mut first,
                                line_index,
                                true,
                            );
                        }
                    }
                }
                line_index += 1;
                continue;
            }
            if fence.is_some() {
                line_index += 1;
                continue;
            }
            if profile.contains(ChunkProfile::BOUNDED)
                && heading_exceeds_cap(&characters, line_start, line_end)
            {
                return Err(ChunkError::ResourceLimit { what: "heading" });
            }
            if let Some((level, heading)) = heading_match(line) {
                if line_index > 0 {
                    flush(
                        &characters,
                        &lines,
                        &mut blocks,
                        &headings,
                        &mut first,
                        line_index - 1,
                        false,
                    );
                }
                headings.resize(level, String::new());
                headings[level - 1] = heading;
            } else if is_blank(line) {
                if line_index > 0 {
                    flush(
                        &characters,
                        &lines,
                        &mut blocks,
                        &headings,
                        &mut first,
                        line_index - 1,
                        false,
                    );
                }
            } else if first.is_none() {
                first = Some(line_index);
            }
            line_index += 1;
        }
        flush(
            &characters,
            &lines,
            &mut blocks,
            &headings,
            &mut first,
            lines.len() - 1,
            fence.is_some(),
        );
    }

    if profile.contains(ChunkProfile::BOUNDED) && blocks.len() > MAX_INDEX_STRUCTURE_ITEMS {
        return Err(ChunkError::ResourceLimit {
            what: "structure items",
        });
    }
    if profile.contains(ChunkProfile::RESOURCES) && resources {
        let excluded = excluded_ranges(&characters);
        if !excluded.is_empty() {
            blocks = exclude_blocks(&characters, blocks, &excluded);
        }
    }

    Ok((characters, blocks))
}

/// One table or formula found by [`special_blocks`], as line indices and
/// character offsets into the original document.
enum Special {
    Table {
        start_line: usize,
        end_line: usize,
        start: usize,
        end: usize,
        /// The header line including its break, so `source_content_from`
        /// joins it to the first row with the existing newline instead of a
        /// synthetic paragraph gap.
        header: (usize, usize),
        rows: Vec<(usize, usize)>,
    },
    Formula {
        start_line: usize,
        end_line: usize,
        start: usize,
        end: usize,
    },
}

impl Special {
    fn start_line(&self) -> usize {
        match self {
            Special::Table { start_line, .. } | Special::Formula { start_line, .. } => *start_line,
        }
    }

    fn end_line(&self) -> usize {
        match self {
            Special::Table { end_line, .. } | Special::Formula { end_line, .. } => *end_line,
        }
    }
}

/// Find the opt-in atoms before the block walk: pipe tables (S2-2) and display
/// formulas (S2-7), skipping front matter and fenced code exactly like the
/// main walk.  A formula over [`MAX_FORMULA_ATOM_UTF16`] is consumed as
/// ordinary lines so it falls back to normal splitting.
fn special_blocks(
    characters: &[char],
    lines: &[(usize, usize)],
    profile: ChunkProfile,
) -> Vec<Special> {
    let mut specials = Vec::new();
    let mut front = range_equals_stripped(characters, lines[0].0, lines[0].1, "---");
    let mut fence: Option<String> = None;
    let mut index = 0_usize;
    while index < lines.len() {
        let (line_start, line_end) = lines[index];
        let line = &characters[line_start..line_end];
        if front {
            if index > 0
                && (range_equals_stripped(characters, line_start, line_end, "---")
                    || range_equals_stripped(characters, line_start, line_end, "..."))
            {
                front = false;
            }
            index += 1;
            continue;
        }
        if let Some(marker) = fence_match(line) {
            match &fence {
                None => fence = Some(marker),
                Some(open) => {
                    let open_char = open.chars().next().expect("fence marker");
                    let marker_char = marker.chars().next().expect("fence marker");
                    if open_char == marker_char && marker.chars().count() >= open.chars().count() {
                        fence = None;
                    }
                }
            }
            index += 1;
            continue;
        }
        if fence.is_some() {
            index += 1;
            continue;
        }
        if profile.contains(ChunkProfile::TABLES) {
            if let Some(table) = table_at(characters, lines, index) {
                specials.push(Special::Table {
                    start_line: index,
                    end_line: table.end_line,
                    start: line_start,
                    end: lines[table.end_line].1,
                    header: table.header,
                    rows: table.rows,
                });
                index = table.end_line + 1;
                continue;
            }
        }
        if profile.contains(ChunkProfile::FORMULAS) {
            if let Some((end_line, atom_start, atom_end)) = formula_at(characters, lines, index) {
                if utf16_len_range(characters, atom_start, atom_end) <= MAX_FORMULA_ATOM_UTF16 {
                    specials.push(Special::Formula {
                        start_line: index,
                        end_line,
                        start: atom_start,
                        end: atom_end,
                    });
                }
                index = end_line + 1;
                continue;
            }
        }
        index += 1;
    }
    specials
}

struct TableMatch {
    end_line: usize,
    header: (usize, usize),
    rows: Vec<(usize, usize)>,
}

/// A pipe table starting at `index`: header row, delimiter row, then contiguous
/// data rows.  Returns the last line, the header span (including the break
/// before the delimiter) and the data-row spans.
fn table_at(characters: &[char], lines: &[(usize, usize)], index: usize) -> Option<TableMatch> {
    if index + 1 >= lines.len() {
        return None;
    }
    if !is_pipe_row(characters, lines[index].0, lines[index].1)
        || !is_table_delimiter(characters, lines[index + 1].0, lines[index + 1].1)
    {
        return None;
    }
    let mut last = index + 1;
    let mut rows = Vec::new();
    let mut row = index + 2;
    while row < lines.len() && is_pipe_row(characters, lines[row].0, lines[row].1) {
        rows.push(lines[row]);
        last = row;
        row += 1;
    }
    if rows.is_empty() {
        return None;
    }
    // The header includes the line break up to the delimiter line's start.
    Some(TableMatch {
        end_line: last,
        header: (lines[index].0, lines[index + 1].0),
        rows,
    })
}

/// A display formula starting at `index`: `$$...$$`, `\[...\]` or a
/// `\begin{...}` environment (`W/core/src/text.rs` / `math.rs`).  Returns the
/// last line and the delimiter-to-line-end span.
fn formula_at(
    characters: &[char],
    lines: &[(usize, usize)],
    index: usize,
) -> Option<(usize, usize, usize)> {
    let (line_start, line_end) = lines[index];
    let mut start = line_start;
    while start < line_end && is_space(characters[start]) {
        start += 1;
    }
    if start == line_end {
        return None;
    }
    let (open_len, close): (usize, String) = if starts_with(characters, start, "$$") {
        (2, "$$".to_owned())
    } else if starts_with(characters, start, "\\[") {
        (2, "\\]".to_owned())
    } else if starts_with(characters, start, "\\begin{") {
        let env_start = start + "\\begin{".chars().count();
        let mut env_end = env_start;
        while env_end < characters.len() && characters[env_end] != '}' {
            env_end += 1;
        }
        if env_end >= characters.len() {
            return None;
        }
        let environment: String = characters[env_start..env_end].iter().collect();
        if !matches!(
            environment.as_str(),
            "equation" | "align" | "alignat" | "gather" | "multline"
        ) {
            return None;
        }
        (env_end + 1 - start, format!("\\end{{{environment}}}"))
    } else {
        return None;
    };
    let close_at = find(characters, start + open_len, &close)?;
    let mut last_line = index;
    while last_line + 1 < lines.len() && lines[last_line + 1].0 <= close_at {
        last_line += 1;
    }
    let end = lines[last_line].1;
    if close_at >= end {
        return None;
    }
    // The atom ends at the line end so prose sharing the closing line is not
    // dropped from the index; only the leading delimiter moves the start.
    Some((last_line, start, end))
}

/// `true` when the trimmed line starts and ends with `|` (a pipe-table row).
fn is_pipe_row(characters: &[char], start: usize, end: usize) -> bool {
    let (start, end) = trimmed_bounds(characters, start, end);
    end > start + 1 && characters[start] == '|' && characters[end - 1] == '|'
}

/// `| --- | :---: |` style delimiter row.
fn is_table_delimiter(characters: &[char], start: usize, end: usize) -> bool {
    let (start, end) = trimmed_bounds(characters, start, end);
    if end <= start + 1 || characters[start] != '|' || characters[end - 1] != '|' {
        return false;
    }
    let mut cells = 0_usize;
    let mut cell_start = start + 1;
    for index in start + 1..end {
        if characters[index] != '|' {
            continue;
        }
        if !is_delimiter_cell(characters, cell_start, index) {
            return false;
        }
        cells += 1;
        cell_start = index + 1;
    }
    cells > 0
}

fn is_delimiter_cell(characters: &[char], start: usize, end: usize) -> bool {
    let (start, end) = trimmed_bounds(characters, start, end);
    let mut dashes = 0_usize;
    for character in &characters[start..end] {
        match character {
            '-' => dashes += 1,
            ':' => {}
            _ => return false,
        }
    }
    dashes > 0
}

/// Trim spaces from a range, returning its code-point bounds.
fn trimmed_bounds(characters: &[char], start: usize, end: usize) -> (usize, usize) {
    let mut start = start;
    let mut end = end;
    while start < end && is_space(characters[start]) {
        start += 1;
    }
    while end > start && is_space(characters[end - 1]) {
        end -= 1;
    }
    (start, end)
}

/// `characters[at..]` starts with the ASCII/Unicode `text`.
fn starts_with(characters: &[char], at: usize, text: &str) -> bool {
    for (offset, expected) in text.chars().enumerate() {
        if characters.get(at + offset) != Some(&expected) {
            return false;
        }
    }
    true
}

/// The first index at or after `from` where `text` occurs.
fn find(characters: &[char], from: usize, text: &str) -> Option<usize> {
    let needle: Vec<char> = text.chars().collect();
    if needle.is_empty() {
        return Some(from);
    }
    let mut index = from;
    while index + needle.len() <= characters.len() {
        if characters[index..index + needle.len()] == needle[..] {
            return Some(index);
        }
        index += 1;
    }
    None
}

/// The `" / "`-joined non-empty heading path.
fn joined_heading(headings: &[String]) -> String {
    headings
        .iter()
        .filter(|heading| !heading.is_empty())
        .cloned()
        .collect::<Vec<_>>()
        .join(" / ")
}

/// Whether a line that starts like an ATX heading is over the bounded profile's
/// heading cap.  Checked before [`heading_match`], whose backtracking would
/// otherwise rescan a long line quadratically before the cap could reject it.
fn heading_exceeds_cap(characters: &[char], start: usize, end: usize) -> bool {
    let mut index = start;
    while index < end && index - start < 3 && is_space(characters[index]) {
        index += 1;
    }
    if index == start + 3 && index < end && is_space(characters[index]) {
        return false;
    }
    let hash_start = index;
    while index < end && characters[index] == '#' && index - hash_start < 6 {
        index += 1;
    }
    index > hash_start
        && index < end
        && is_space(characters[index])
        && utf16_len_range(characters, start, end) > MAX_INDEX_HEADING_UTF16
}

/// `chunking.py:120-178`: sentence grouping, the 80-token overlap pass and the
/// content assembly.
fn group_chunks(
    characters: &[char],
    blocks: &[Block],
    target: usize,
    profile: ChunkProfile,
) -> Result<Vec<Chunk>, ChunkError> {
    let overlap = if target >= 160 { 80 } else { 0 };
    let limit = target - if overlap > 0 { overlap + 2 } else { 0 };
    let bounded = profile.contains(ChunkProfile::BOUNDED);
    let mut budget = Budget::new(MAX_INDEX_BUDGET_BYTES);
    let mut structures = 0_usize;
    let mut chunks: Vec<Chunk> = Vec::new();
    let mut units: Vec<Vec<(usize, usize)>> = Vec::new();
    let mut chunk_length = 0_usize;
    for block in blocks {
        match &block.kind {
            BlockKind::Table(table) if profile.contains(ChunkProfile::TABLES) => {
                structures = charge_structures(structures, table.rows.len(), bounded)?;
                emit_table_chunks(
                    &mut chunks,
                    &mut units,
                    characters,
                    block,
                    table,
                    limit,
                    bounded,
                );
                // A table never merges with prose on either side.
                chunk_length = limit;
                continue;
            }
            BlockKind::Atom if profile.contains(ChunkProfile::FORMULAS) => {
                structures = charge_structures(structures, 1, bounded)?;
                chunks.push(Chunk {
                    heading: block.heading.clone(),
                    spans: vec![(block.start, block.end)],
                    content: String::new(),
                });
                units.push(Vec::new());
                chunk_length = limit;
                continue;
            }
            _ => {}
        }
        let mut sentences = sentence_ranges(characters, block.start, block.end, block.code);
        if bounded {
            sentences = split_oversized_units(characters, &sentences);
            structures = charge_structures(structures, sentences.len(), bounded)?;
        }
        // Group boundaries are sentence starts, so each group covers a whole
        // run of `sentences`; `size` is that run's UTF-16 length, accumulated
        // here instead of rescanning the group.
        let mut groups: Vec<Group> = Vec::new();
        let mut cursor = block.start;
        let mut first_sentence = 0_usize;
        let mut used = 0_usize;
        for (sentence_index, &(sentence_start, sentence_end)) in sentences.iter().enumerate() {
            let size = utf16_len_range(characters, sentence_start, sentence_end);
            if used > 0 && used + size > limit {
                groups.push(Group {
                    start: cursor,
                    end: sentence_start,
                    sentences: first_sentence..sentence_index,
                    size: used,
                });
                cursor = sentence_start;
                first_sentence = sentence_index;
                used = 0;
            }
            used += size;
        }
        if cursor < block.end {
            groups.push(Group {
                start: cursor,
                end: block.end,
                sentences: first_sentence..sentences.len(),
                size: used,
            });
        }
        for group in &groups {
            let extend = match chunks.last() {
                None => false,
                Some(last) => {
                    last.heading == block.heading && chunk_length + 2 + group.size <= limit
                }
            };
            let group_units = &sentences[group.sentences.clone()];
            if extend {
                let last = chunks.last_mut().expect("checked above");
                last.spans.push((group.start, group.end));
                units
                    .last_mut()
                    .expect("units parallel chunks")
                    .extend_from_slice(group_units);
                chunk_length += 2 + group.size;
            } else {
                chunks.push(Chunk {
                    heading: block.heading.clone(),
                    spans: vec![(group.start, group.end)],
                    content: String::new(),
                });
                units.push(group_units.to_vec());
                chunk_length = group.size;
            }
        }
    }

    for chunk_index in (1..chunks.len()).rev() {
        if overlap == 0
            || chunks[chunk_index - 1].heading != chunks[chunk_index].heading
            || units[chunk_index - 1].is_empty()
            || units[chunk_index].is_empty()
        {
            continue;
        }
        // The reference always prepends at least one sentence, which would
        // double a hard-cut 64 Ki piece.  Bounded mode drops the prefix when
        // either side already owns a unit over the body budget, so a piece
        // that cannot fit stays one bounded chunk.
        if bounded
            && units[chunk_index - 1]
                .iter()
                .chain(units[chunk_index].iter())
                .any(|&(start, end)| utf16_len_range(characters, start, end) > limit)
        {
            continue;
        }
        let mut prefix: Vec<(usize, usize)> = Vec::new();
        let mut used = 0_usize;
        for &(start, end) in units[chunk_index - 1].iter().rev() {
            let size = utf16_len_range(characters, start, end);
            if !prefix.is_empty() && used + size > overlap {
                break;
            }
            prefix.push((start, end));
            used += size;
            if used >= overlap {
                break;
            }
        }
        prefix.reverse();
        prefix.extend(chunks[chunk_index].spans.iter().copied());
        chunks[chunk_index].spans = prefix;
    }

    for chunk in &mut chunks {
        let mut merged: Vec<(usize, usize)> = Vec::new();
        for &(start, end) in &chunk.spans {
            match merged.last_mut() {
                Some(last) if start <= last.1 => {
                    last.1 = last.1.max(end);
                }
                _ => merged.push((start, end)),
            }
        }
        chunk.content = source_content_from(characters, &merged);
        chunk.spans = merged;
        if bounded {
            budget.charge(chunk.content.len())?;
        }
    }
    Ok(chunks)
}

/// Emit one chunk per row batch, each repeating the table header.
///
/// The header span includes its line break, so [`source_content_from`]
/// concatenates `header\nrows` without a synthetic paragraph gap.  The second
/// span is the batch's rows, which is the citation a reader highlights.
fn emit_table_chunks(
    chunks: &mut Vec<Chunk>,
    units: &mut Vec<Vec<(usize, usize)>>,
    characters: &[char],
    block: &Block,
    table: &TableBlock,
    limit: usize,
    bounded: bool,
) {
    let rows: Vec<(usize, usize)> = if bounded {
        table
            .rows
            .iter()
            .flat_map(|row| split_oversized_units(characters, &[*row]))
            .collect()
    } else {
        table.rows.clone()
    };
    let header_size = utf16_len_range(characters, table.header.0, table.header.1);
    let mut row_index = 0_usize;
    while row_index < rows.len() {
        let (first_start, mut batch_end) = rows[row_index];
        let mut size = header_size + utf16_len_range(characters, first_start, batch_end);
        row_index += 1;
        while row_index < rows.len() {
            let (row_start, row_end) = rows[row_index];
            let row_size = utf16_len_range(characters, row_start, row_end);
            if size + row_size > limit {
                break;
            }
            batch_end = row_end;
            size += row_size;
            row_index += 1;
        }
        chunks.push(Chunk {
            heading: block.heading.clone(),
            spans: vec![table.header, (first_start, batch_end)],
            content: String::new(),
        });
        units.push(Vec::new());
    }
}

/// Charge `add` structures against the bounded-profile cap.
fn charge_structures(count: usize, add: usize, bounded: bool) -> Result<usize, ChunkError> {
    if !bounded {
        return Ok(count);
    }
    let count = count.checked_add(add).ok_or(ChunkError::ResourceLimit {
        what: "structure items",
    })?;
    if count > MAX_INDEX_STRUCTURE_ITEMS {
        return Err(ChunkError::ResourceLimit {
            what: "sentence boundaries",
        });
    }
    Ok(count)
}

/// A byte budget for the content the bounded profile produces.
struct Budget {
    used: usize,
    limit: usize,
}

impl Budget {
    fn new(limit: usize) -> Self {
        Self { used: 0, limit }
    }

    fn charge(&mut self, bytes: usize) -> Result<(), ChunkError> {
        let what = "byte budget";
        self.used = self
            .used
            .checked_add(bytes)
            .ok_or(ChunkError::ResourceLimit { what })?;
        if self.used > self.limit {
            return Err(ChunkError::ResourceLimit { what });
        }
        Ok(())
    }
}

/// Hard-cut every unit longer than [`MAX_INDEX_UNIT_UTF16`] at its last
/// whitespace, so one minified line or blob cannot become an unbounded chunk.
/// A unit with no whitespace at the cap is cut at the cap.  A CRLF pair is
/// kept together.
fn split_oversized_units(characters: &[char], units: &[(usize, usize)]) -> Vec<(usize, usize)> {
    let mut result = Vec::with_capacity(units.len());
    for &(start, end) in units {
        if utf16_len_range(characters, start, end) <= MAX_INDEX_UNIT_UTF16 {
            result.push((start, end));
            continue;
        }
        let mut cursor = start;
        while cursor < end {
            let mut width = 0_usize;
            let mut piece_end = cursor;
            while piece_end < end {
                let unit = if characters[piece_end] as u32 >= 0x1_0000 {
                    2
                } else {
                    1
                };
                if width + unit > MAX_INDEX_UNIT_UTF16 {
                    break;
                }
                width += unit;
                piece_end += 1;
            }
            if piece_end >= end {
                result.push((cursor, end));
                break;
            }
            let mut cut = piece_end;
            let mut index = piece_end;
            let mut found = false;
            while index > cursor + 1 {
                index -= 1;
                if is_space(characters[index]) {
                    cut = index + 1;
                    found = true;
                    break;
                }
            }
            if !found {
                cut = piece_end;
            }
            if cut > cursor && cut < end && characters[cut - 1] == '\r' && characters[cut] == '\n' {
                cut -= 1;
            }
            if cut <= cursor {
                cut = piece_end;
            }
            result.push((cursor, cut));
            cursor = cut;
        }
    }
    result
}

/// One flushed Markdown block (`chunking.py:88-93`).
struct Block {
    heading: String,
    start: usize,
    end: usize,
    code: bool,
    kind: BlockKind,
}

/// How the opt-in profiles treat a block.
enum BlockKind {
    /// Ordinary prose or code: sentence grouping.
    Text,
    /// A display formula: one chunk, no overlap.
    Atom,
    /// A pipe table: header plus row batches.
    Table(TableBlock),
}

struct TableBlock {
    /// Header line including its break.
    header: (usize, usize),
    /// Data-row ranges, each excluding its break.
    rows: Vec<(usize, usize)>,
}

/// One emitted group of whole sentences (`chunking.py:126-140`).
///
/// `sentences` indexes the block's [`sentence_ranges`] output, so the group's
/// units are that sub-slice instead of a second scan of `start..end`; `size` is
/// the UTF-16 length of the same run, accumulated by the grouping loop.
struct Group {
    start: usize,
    end: usize,
    sentences: Range<usize>,
    size: usize,
}

/// `chunking.py:88-94` `flush`; `first` is cleared whether or not a block is
/// emitted, exactly like the reference.
fn flush(
    characters: &[char],
    lines: &[(usize, usize)],
    blocks: &mut Vec<Block>,
    headings: &[String],
    first: &mut Option<usize>,
    last: usize,
    code: bool,
) {
    let Some(first_index) = *first else {
        return;
    };
    let start = lines[first_index].0;
    let end = lines[last].1;
    if !is_blank(&characters[start..end]) {
        blocks.push(Block {
            heading: joined_heading(headings),
            start,
            end,
            code,
            kind: BlockKind::Text,
        });
    }
    *first = None;
}

/// The character ranges the embedded-resource profile removes: `data:` URIs,
/// `<svg>...</svg>` blocks, Markdown image destinations (keeping the alt text)
/// and reference definitions.
///
/// Ranges are half-open code-point offsets into `characters`; nothing is
/// deleted, so every span emitted after the exclusion still indexes the
/// unfiltered document.
fn excluded_ranges(characters: &[char]) -> Vec<(usize, usize)> {
    let length = characters.len();
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    let mut index = 0_usize;
    while index < length {
        if starts_with_ascii_case(characters, index, "data:")
            && (index == 0 || !characters[index - 1].is_ascii_alphanumeric())
        {
            let mut end = index + 5;
            while end < length && !is_resource_end(characters[end]) {
                end += 1;
            }
            ranges.push((index, end));
            index = end;
            continue;
        }
        if starts_with_ascii_case(characters, index, "<svg")
            && (index + 4 == length
                || is_space(characters[index + 4])
                || characters[index + 4] == '>')
        {
            let end = match find_ascii_case(characters, index + 4, "</svg>") {
                Some(at) => at + 6,
                None => line_end_at(characters, index),
            };
            ranges.push((index, end));
            index = end;
            continue;
        }
        if characters[index] == '!' && characters.get(index + 1) == Some(&'[') {
            if let Some(alt_end) = find_char(characters, index + 2, ']') {
                if characters.get(alt_end + 1) == Some(&'(') {
                    if let Some(target_end) = find_char(characters, alt_end + 2, ')') {
                        // Keep `![alt]`; drop the destination parentheses.
                        ranges.push((alt_end + 1, target_end + 1));
                        index = target_end + 1;
                        continue;
                    }
                } else if characters.get(alt_end + 1) == Some(&'[') {
                    if let Some(label_end) = find_char(characters, alt_end + 2, ']') {
                        ranges.push((alt_end + 1, label_end + 1));
                        index = label_end + 1;
                        continue;
                    }
                }
            }
        }
        if is_line_start(characters, index) {
            if let Some(end) = reference_definition_end(characters, index) {
                ranges.push((index, end));
                index = end;
                continue;
            }
        }
        index += 1;
    }
    ranges.sort_unstable();
    let mut merged: Vec<(usize, usize)> = Vec::new();
    for (start, end) in ranges {
        if end <= start {
            continue;
        }
        match merged.last_mut() {
            Some(last) if start <= last.1 => last.1 = last.1.max(end),
            _ => merged.push((start, end)),
        }
    }
    merged
}

/// Replace each block that overlaps an excluded range with the allowed text
/// segments around it.  A table or formula that contains a payload is no
/// longer an atom; its lines become ordinary text segments.
fn exclude_blocks(
    characters: &[char],
    blocks: Vec<Block>,
    excluded: &[(usize, usize)],
) -> Vec<Block> {
    let mut result = Vec::with_capacity(blocks.len());
    for block in blocks {
        if !range_overlaps(block.start, block.end, excluded) {
            result.push(block);
            continue;
        }
        for (start, end) in allowed_segments(block.start, block.end, excluded) {
            if end <= start || is_blank(&characters[start..end]) {
                continue;
            }
            result.push(Block {
                heading: block.heading.clone(),
                start,
                end,
                code: block.code,
                kind: BlockKind::Text,
            });
        }
    }
    result
}

/// The complement of `excluded` inside `[start, end)`.
fn allowed_segments(start: usize, end: usize, excluded: &[(usize, usize)]) -> Vec<(usize, usize)> {
    let mut segments = Vec::new();
    let mut cursor = start;
    for &(excluded_start, excluded_end) in excluded {
        if excluded_end <= cursor {
            continue;
        }
        if excluded_start >= end {
            break;
        }
        if excluded_start > cursor {
            segments.push((cursor, excluded_start.min(end)));
        }
        cursor = cursor.max(excluded_end);
        if cursor >= end {
            break;
        }
    }
    if cursor < end {
        segments.push((cursor, end));
    }
    segments
}

fn range_overlaps(start: usize, end: usize, excluded: &[(usize, usize)]) -> bool {
    excluded
        .iter()
        .any(|&(excluded_start, excluded_end)| excluded_start < end && excluded_end > start)
}

/// A `data:` URI ends at whitespace or a delimiter, whichever comes first.
fn is_resource_end(character: char) -> bool {
    is_space(character) || matches!(character, ')' | '"' | '\'' | '>' | ']' | '}' | '<')
}

fn starts_with_ascii_case(characters: &[char], at: usize, text: &str) -> bool {
    for (offset, expected) in text.chars().enumerate() {
        let Some(&actual) = characters.get(at + offset) else {
            return false;
        };
        if !actual.eq_ignore_ascii_case(&expected) {
            return false;
        }
    }
    true
}

fn find_ascii_case(characters: &[char], from: usize, text: &str) -> Option<usize> {
    let mut index = from;
    while index < characters.len() {
        if starts_with_ascii_case(characters, index, text) {
            return Some(index);
        }
        index += 1;
    }
    None
}

fn find_char(characters: &[char], from: usize, wanted: char) -> Option<usize> {
    let mut index = from;
    while index < characters.len() {
        if characters[index] == wanted {
            return Some(index);
        }
        index += 1;
    }
    None
}

fn line_end_at(characters: &[char], from: usize) -> usize {
    let mut end = from;
    while end < characters.len() && characters[end] != '\n' && characters[end] != '\r' {
        end += 1;
    }
    end
}

fn is_line_start(characters: &[char], index: usize) -> bool {
    index == 0 || matches!(characters[index - 1], '\n' | '\r')
}

/// A `[label]: target` reference definition runs to its line end.
fn reference_definition_end(characters: &[char], index: usize) -> Option<usize> {
    let mut cursor = index;
    let mut spaces = 0_usize;
    while cursor < characters.len() && spaces < 3 && matches!(characters[cursor], ' ' | '\t') {
        cursor += 1;
        spaces += 1;
    }
    if characters.get(cursor) != Some(&'[') {
        return None;
    }
    let mut close = cursor + 1;
    while close < characters.len() && !matches!(characters[close], ']' | '\n' | '\r') {
        close += 1;
    }
    if characters.get(close) != Some(&']') || characters.get(close + 1) != Some(&':') {
        return None;
    }
    Some(line_end_at(characters, close + 2))
}

/// `chunking.py:22-51` `sentence_ranges`.
fn sentence_ranges(
    characters: &[char],
    start: usize,
    end: usize,
    code: bool,
) -> Vec<(usize, usize)> {
    let mut cursor = start;
    let mut position = start;
    let mut result = Vec::new();
    while position < end {
        let character = characters[position];
        let boundary = if code {
            character == '\n'
        } else {
            matches!(character, '。' | '！' | '？' | '!' | '?')
                || (character == '.'
                    && (position + 1 == end
                        || is_space(characters[position + 1])
                        || CLOSERS.contains(&characters[position + 1])))
        };
        position += 1;
        if !boundary {
            continue;
        }
        if !code {
            while position < end
                && (is_space(characters[position])
                    || matches!(characters[position], '。' | '！' | '？' | '!' | '?')
                    || CLOSERS.contains(&characters[position]))
            {
                position += 1;
            }
        }
        result.push((cursor, position));
        cursor = position;
    }
    if cursor < end {
        result.push((cursor, end));
    }
    result
}

/// `chunking.py:29-44` boundary predicate folded into [`sentence_ranges`].
fn is_space(character: char) -> bool {
    unicode::is_space(character)
}

/// `str.strip()` with no arguments.
fn py_strip(text: &str) -> &str {
    text.trim_matches(is_space)
}

/// `utf16_length` over `characters[start..end]`, without materialising the
/// slice as a `String` (P-3).
fn utf16_len_range(characters: &[char], start: usize, end: usize) -> usize {
    characters[start..end]
        .iter()
        .map(|character| if *character as u32 >= 0x1_0000 { 2 } else { 1 })
        .sum()
}

/// `py_strip(range).is_empty()`: every character of the range is space.
fn is_blank(characters: &[char]) -> bool {
    characters.iter().all(|character| is_space(*character))
}

/// `py_strip(characters[start..end]) == text`, without materialising the range.
fn range_equals_stripped(characters: &[char], start: usize, end: usize, text: &str) -> bool {
    let mut start = start;
    let mut end = end;
    while start < end && is_space(characters[start]) {
        start += 1;
    }
    while end > start && is_space(characters[end - 1]) {
        end -= 1;
    }
    characters[start..end].iter().copied().eq(text.chars())
}

/// Whether the span needs the `"\n\n"` gap before it (`chunking.py:56-57`).
fn needs_gap(filled: bool, ends_with_newline: bool, part: &[char]) -> bool {
    filled && !ends_with_newline && part.first() != Some(&'\n')
}

/// `chunking.py:53-60` `source_content` over an already-collected character
/// vector.
///
/// This is the slicing unit both the build and the contentless read path use:
/// spans are code-point offsets into `characters`, so a caller that keeps one
/// document's vector for several chunks slices it instead of re-collecting it.
///
/// The buffer is sized to the exact UTF-8 length of the content before it is
/// filled.  Filling it directly with [`String::extend`] over-reserves:
/// `Extend<char>` pre-reserves the *character* count, so one multibyte
/// character makes its push loop double the capacity, and a chunk's content
/// stays alive until the build's insert loop ends — one slack buffer per
/// document stays resident.
pub fn source_content_from(characters: &[char], spans: &[(usize, usize)]) -> String {
    let mut capacity = 0_usize;
    let mut filled = false;
    let mut ends_with_newline = false;
    for &(start, end) in spans {
        let part = &characters[start..end];
        if needs_gap(filled, ends_with_newline, part) {
            capacity += 2;
            ends_with_newline = true;
        }
        capacity += part
            .iter()
            .map(|character| character.len_utf8())
            .sum::<usize>();
        if let Some(&last) = part.last() {
            filled = true;
            ends_with_newline = last == '\n';
        }
    }
    let mut result = String::with_capacity(capacity);
    for &(start, end) in spans {
        let part = &characters[start..end];
        if needs_gap(!result.is_empty(), result.ends_with('\n'), part) {
            result.push_str("\n\n");
        }
        result.extend(part.iter());
    }
    debug_assert_eq!(result.capacity(), capacity, "content buffer sized exactly");
    result
}

/// The 1-based `(line, column)` of a code-point `offset` in `characters`.
///
/// `characters` is the document text the chunk spans index (the same
/// [`Vec<char>`] [`source_content_from`] slices), so a span's start is a valid
/// offset and the result is the citation an editor can open: line 1 and column
/// 1 are the first code point.  The column counts **code points**, not UTF-8
/// bytes or UTF-16 units, matching the span contract.
///
/// A line break is `'\n'`; the code point at the offset belongs to the line it
/// starts on, so an offset pointing at `'\n'` reports the end of that line and
/// an offset just past it reports column 1 of the next.  A `'\r\n'` sequence is
/// therefore one visual break (the column resets at the `'\n'`), and a lone
/// `'\r'` is an ordinary code point.
///
/// A malformed offset past the end is clamped to `characters.len()`: the
/// result is the position one past the last code point (`(1, 1)` for empty
/// input) instead of a panic.  Real spans are always in range — the read path
/// refuses one that is not — so the clamp only keeps a hand-built citation from
/// aborting the CLI.
pub fn line_column(characters: &[char], offset: usize) -> (usize, usize) {
    let offset = offset.min(characters.len());
    let mut line = 1;
    let mut column = 1;
    for character in &characters[..offset] {
        if *character == '\n' {
            line += 1;
            column = 1;
        } else {
            column += 1;
        }
    }
    (line, column)
}

/// The final path component, as `PurePath.name` on Linux.
///
/// `Path` drops trailing separators and skips empty and `.` segments, so
/// `PurePath("x.md/").name` is `"x.md"`, not `""`: a trailing separator is not
/// a component and does not hide the one before it.  `PurePath("/").name` is
/// `""`, `PurePath(".md/").name` is `.md` (no suffix, as for `.md`), and
/// `PurePath("x.md/ ").name` is `" "` (the space is a component).
fn file_name(path: &str) -> &str {
    path.split('/')
        .rfind(|part| !part.is_empty() && *part != ".")
        .unwrap_or("")
}

/// `PurePath.suffix.lower()` on Linux.
fn suffix_lower(path: &str) -> String {
    let name = file_name(path);
    let length = name.chars().count();
    let Some(dot) = name.rfind('.') else {
        return String::new();
    };
    let dot_chars = name[..dot].chars().count();
    if dot_chars == 0 || dot_chars + 1 == length {
        return String::new();
    }
    name[dot..].to_lowercase()
}

/// `FENCE = re.compile(r"^\s{0,3}(`{3,}|~{3,})")` (`chunking.py:15`).
fn fence_match(characters: &[char]) -> Option<String> {
    let mut index = 0_usize;
    while index < characters.len() && index < 3 && is_space(characters[index]) {
        index += 1;
    }
    if index == 3 && index < characters.len() && is_space(characters[index]) {
        return None;
    }
    let marker = characters.get(index)?;
    if *marker != '`' && *marker != '~' {
        return None;
    }
    let mut end = index;
    while end < characters.len() && characters[end] == *marker {
        end += 1;
    }
    if end - index < 3 {
        return None;
    }
    Some(characters[index..end].iter().collect())
}

/// `HEADING = re.compile(r"^\s{0,3}(#{1,6})\s+(.+?)\s*#*\s*$")`
/// (`chunking.py:14`), including the regex engine's backtracking order.
fn heading_match(characters: &[char]) -> Option<(usize, String)> {
    let mut index = 0_usize;
    while index < characters.len() && index < 3 && is_space(characters[index]) {
        index += 1;
    }
    if index == 3 && index < characters.len() && is_space(characters[index]) {
        return None;
    }
    let hash_start = index;
    while index < characters.len() && characters[index] == '#' && index - hash_start < 6 {
        index += 1;
    }
    let level = index - hash_start;
    if level == 0 || index >= characters.len() || !is_space(characters[index]) {
        return None;
    }
    let rest = &characters[index..];
    let mut whitespace = 0_usize;
    while whitespace < rest.len() && is_space(rest[whitespace]) {
        whitespace += 1;
    }
    // `\s+` is greedy; the lazy group starts as late as possible and backs off
    // one whitespace at a time until `(.+?)\s*#*\s*$` can match.
    for start in (1..=whitespace).rev() {
        for length in 1..=(rest.len() - start) {
            if suffix_matches(&rest[start + length..]) {
                return Some((
                    level,
                    rest[start..start + length].iter().collect::<String>(),
                ));
            }
        }
    }
    None
}

/// Membership in `\s*#*\s*$`.
fn suffix_matches(characters: &[char]) -> bool {
    let mut index = 0_usize;
    while index < characters.len() && is_space(characters[index]) {
        index += 1;
    }
    while index < characters.len() && characters[index] == '#' {
        index += 1;
    }
    while index < characters.len() && is_space(characters[index]) {
        index += 1;
    }
    index == characters.len()
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;
    use std::time::Instant;

    use super::*;

    #[test]
    fn utf16_length_counts_surrogate_pairs() {
        assert_eq!(utf16_length(""), 0);
        assert_eq!(utf16_length("abc"), 3);
        assert_eq!(utf16_length("😀"), 2);
        assert_eq!(utf16_length("a😀𠀀"), 5);
    }

    #[test]
    fn source_content_joins_non_newline_spans_with_two_newlines() {
        assert_eq!(source_content("abcdef", &[(0, 2), (4, 6)]), "ab\n\nef");
        assert_eq!(source_content("ab\ncdef", &[(0, 3), (3, 7)]), "ab\ncdef");
        assert_eq!(source_content("\nabc", &[(0, 1), (1, 4)]), "\nabc");
    }

    #[test]
    fn path_default_is_document_md_not_document_txt() {
        let source = "# heading\nbody";
        let markdown = chunk_document(source, 512, None).expect("a valid target");
        let plain = chunk_document(source, 512, Some("document.txt")).expect("a valid target");
        assert_eq!(markdown.len(), 1);
        assert_eq!(markdown[0].heading, "heading");
        assert_eq!(plain.len(), 1);
        assert_eq!(plain[0].heading, "");
        assert_eq!(plain[0].content, source);
    }

    #[test]
    fn empty_path_falls_back_to_document_md() {
        // `chunking.py:67` is `Path(path) if path else Path("document.md")`, so
        // an empty string takes the markdown branch rather than the plain-text
        // one: the headings are parsed.
        let source = "# heading\nbody";
        let empty = chunk_document(source, 512, Some("")).expect("a valid target");
        let absent = chunk_document(source, 512, None).expect("a valid target");
        assert_eq!(empty, absent);
        assert_eq!(empty[0].heading, "heading");
        assert_eq!(empty[0].content, "body");
    }

    #[test]
    fn trailing_separator_normalizes_like_pure_path() {
        // `chunking.py:67` resolves the suffix through `Path(path)`, and
        // `PurePath` drops trailing separators and skips `.` segments:
        // `PurePath("x.md/").name == "x.md"` → suffix `.md` → Markdown.
        let source = "# heading\n\nbody text.";
        let markdown = chunk_document(source, 512, None).expect("a valid target");
        for path in ["x.md/", "./x.md/", "x.md///", "x.md/.", "a//x.md/"] {
            assert_eq!(
                chunk_document(source, 512, Some(path)).expect("a valid target"),
                markdown,
                "{path}"
            );
        }
        // A trailing separator alone has no suffix, and the last component of
        // `.md/`/`.markdown//`/`/` is a dot-file name or nothing at all.
        for path in [".md/", ".markdown//", "/", "//", "./", "x.md/ ", "a/.md/"] {
            let chunks = chunk_document(source, 512, Some(path)).expect("a valid target");
            assert_eq!(chunks[0].heading, "", "{path}");
            assert_eq!(chunks[0].content, source, "{path}");
        }
    }

    #[test]
    fn long_sentence_and_overlap_keep_the_heading() {
        let first = "完整条件".repeat(100) + "。";
        let long = "超长句子".repeat(150) + "。";
        let last = "只有满足上述条件才能发布。".to_owned();
        let source = format!("# 发布指南\n## 生产环境\n{first}{long}{last}");
        let chunks = chunk_document(&source, 512, None).expect("a valid target");
        let contents: Vec<&str> = chunks.iter().map(|chunk| chunk.content.as_str()).collect();
        assert_eq!(
            contents,
            [
                first.as_str(),
                &format!("{first}{long}"),
                &format!("{long}{last}")
            ]
        );
        assert!(chunks
            .iter()
            .all(|chunk| chunk.heading == "发布指南 / 生产环境"));
    }

    #[test]
    fn chunk_length_counts_returned_text_not_the_gap() {
        let source = format!("# A\nfirst.\n{}second.", "\n".repeat(10000));
        let chunks = chunk_document(&source, 2200, Some("guide.md")).expect("a valid target");
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].content, "first.\n\nsecond.");
        assert_eq!(utf16_length(&chunks[0].content), 15);
        assert_eq!(chunks[0].spans, vec![(4, 10), (10011, 10018)]);
    }

    /// The exact default output this fixture produced before the opt-in
    /// profiles existed.  The opt-in profiles must not move a default span or
    /// content byte: this is the chunk-level Gate D3 guard.
    #[test]
    fn default_profile_keeps_the_pre_change_fixture() {
        let source = "# Guide\nIntro sentence. Second sentence.\n\n| Name | Value |\n| --- | --- |\n| alpha | 1 |\n| beta | 2 |\n\n$$ y = f(x) $$ (1)\n\n![alt text](data:image/png;base64,AAAA)\n\nTail sentence.\n";
        let expected = vec![
            Chunk {
                heading: "Guide".to_owned(),
                spans: vec![(8, 40)],
                content: "Intro sentence. Second sentence.".to_owned(),
            },
            Chunk {
                heading: "Guide".to_owned(),
                spans: vec![(8, 40), (42, 99), (101, 119)],
                content: "Intro sentence. Second sentence.\n\n| Name | Value |\n| --- | --- |\n| alpha | 1 |\n| beta | 2 |\n\n$$ y = f(x) $$ (1)".to_owned(),
            },
            Chunk {
                heading: "Guide".to_owned(),
                spans: vec![(42, 99), (101, 119), (121, 160), (162, 176)],
                content: "| Name | Value |\n| --- | --- |\n| alpha | 1 |\n| beta | 2 |\n\n$$ y = f(x) $$ (1)\n\n![alt text](data:image/png;base64,AAAA)\n\nTail sentence.".to_owned(),
            },
        ];
        assert_eq!(
            chunk_document(source, 160, Some("guide.md")).expect("a valid target"),
            expected
        );
        assert_eq!(
            chunk_document_with(source, 160, Some("guide.md"), ChunkProfile::DEFAULT)
                .expect("a valid target"),
            expected
        );
    }

    #[test]
    fn table_profile_repeats_the_header_for_each_row_batch() {
        let source = "# Guide\nIntro.\n\n| Name | Value |\n| --- | --- |\n| alpha | 1 |\n| beta | 2 |\n| gamma | 3 |\n\nTail.\n";
        let chunks = chunk_document_with(source, 40, Some("guide.md"), ChunkProfile::TABLES)
            .expect("a valid target");
        let characters: Vec<char> = source.chars().collect();
        let rows = ["| alpha | 1 |", "| beta | 2 |", "| gamma | 3 |"];
        assert_eq!(chunks.len(), 5, "{chunks:?}");
        assert_eq!(chunks[0].content, "Intro.");
        assert_eq!(chunks[4].content, "Tail.");
        for (chunk, row) in chunks[1..4].iter().zip(rows) {
            assert_eq!(chunk.heading, "Guide");
            assert_eq!(chunk.content, format!("| Name | Value |\n{row}"));
            assert_eq!(chunk.spans.len(), 2, "header plus one row group");
            let header: String = characters[chunk.spans[0].0..chunk.spans[0].1]
                .iter()
                .collect();
            let cited: String = characters[chunk.spans[1].0..chunk.spans[1].1]
                .iter()
                .collect();
            assert_eq!(header, "| Name | Value |\n");
            assert_eq!(cited, row, "the citation covers exactly the cited row");
        }
    }

    #[test]
    fn table_profile_keeps_a_small_table_in_one_batch() {
        let source = "# G\n\n| A | B |\n| --- | --- |\n| 1 | 2 |\n| 3 | 4 |\n";
        let chunks = chunk_document_with(source, 2200, Some("guide.md"), ChunkProfile::TABLES)
            .expect("a valid target");
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].spans.len(), 2, "header plus both rows");
        assert_eq!(
            chunks[0].content, "| A | B |\n| 1 | 2 |\n| 3 | 4 |",
            "the delimiter row is not indexed"
        );
    }

    #[test]
    fn formula_profile_keeps_a_display_formula_as_one_atom() {
        let source = "# Math\nbefore.\n\n$$ y = f(x) $$ (1)\n\nafter.\n";
        let chunks = chunk_document_with(source, 20, Some("guide.md"), ChunkProfile::FORMULAS)
            .expect("a valid target");
        assert_eq!(chunks.len(), 3, "{chunks:?}");
        assert_eq!(chunks[0].content, "before.");
        assert_eq!(chunks[1].heading, "Math");
        assert_eq!(chunks[1].content, "$$ y = f(x) $$ (1)");
        assert_eq!(chunks[1].spans.len(), 1, "an atom gets no overlap prefix");
        assert_eq!(chunks[2].content, "after.");
    }

    #[test]
    fn formula_profile_recognises_environment_blocks() {
        let source = "# Math\n\\begin{align}\na &= b\n\\end{align}\n\ntail.\n";
        let chunks = chunk_document_with(source, 20, Some("guide.md"), ChunkProfile::FORMULAS)
            .expect("a valid target");
        assert_eq!(chunks.len(), 2, "{chunks:?}");
        assert_eq!(chunks[0].content, "\\begin{align}\na &= b\n\\end{align}");
        assert_eq!(chunks[1].content, "tail.");
    }

    #[test]
    fn an_oversized_formula_falls_back_to_regular_splitting() {
        // Longer than `MAX_FORMULA_ATOM_UTF16`, so it is not one atom; normal
        // sentence grouping produces several chunks instead.
        let body = "x. ".repeat(100_000);
        let source = format!("# Math\n$$\n{body}\n$$\n");
        let chunks = chunk_document_with(&source, 2200, Some("guide.md"), ChunkProfile::FORMULAS)
            .expect("a valid target");
        assert!(chunks.len() > 1, "{:?}", chunks.len());
    }

    #[test]
    fn bounded_profile_splits_an_oversized_unit_at_whitespace() {
        let source = format!("# H\n{}", "word ".repeat(40_000));
        let chunks = chunk_document_with(&source, 2200, Some("guide.md"), ChunkProfile::BOUNDED)
            .expect("a valid target");
        assert!(chunks.len() >= 4, "{} chunks", chunks.len());
        for chunk in &chunks {
            assert!(
                utf16_length(&chunk.content) <= MAX_INDEX_UNIT_UTF16,
                "piece is {} units",
                utf16_length(&chunk.content)
            );
        }
        let default = chunk_document(&source, 2200, Some("guide.md")).expect("a valid target");
        assert_eq!(default.len(), 1);
        assert!(utf16_length(&default[0].content) > MAX_INDEX_UNIT_UTF16);
    }

    #[test]
    fn bounded_profile_rejects_too_many_line_breaks() {
        let source = "\n".repeat(MAX_INDEX_STRUCTURE_ITEMS + 1);
        assert_eq!(
            chunk_document_with(&source, 2200, Some("guide.md"), ChunkProfile::BOUNDED),
            Err(ChunkError::ResourceLimit {
                what: "line breaks"
            })
        );
    }

    #[test]
    fn bounded_profile_rejects_an_oversized_heading() {
        let source = format!("# {}\nbody.", "x".repeat(MAX_INDEX_HEADING_UTF16 + 1));
        assert_eq!(
            chunk_document_with(&source, 2200, Some("guide.md"), ChunkProfile::BOUNDED),
            Err(ChunkError::ResourceLimit { what: "heading" })
        );
    }

    #[test]
    fn bounded_budget_and_structure_charges_are_checked() {
        let mut budget = Budget::new(10);
        budget.charge(6).expect("inside the budget");
        assert_eq!(
            budget.charge(5),
            Err(ChunkError::ResourceLimit {
                what: "byte budget"
            })
        );
        assert_eq!(
            charge_structures(MAX_INDEX_STRUCTURE_ITEMS, 1, true),
            Err(ChunkError::ResourceLimit {
                what: "sentence boundaries"
            })
        );
        assert_eq!(
            charge_structures(usize::MAX, 1, true),
            Err(ChunkError::ResourceLimit {
                what: "structure items"
            })
        );
        assert!(charge_structures(MAX_INDEX_STRUCTURE_ITEMS, 1, false).is_ok());
    }

    #[test]
    fn resource_profile_excludes_data_uris_and_svg_blocks() {
        let source = "# R\nalt text ![diagram](data:image/png;base64,AAAA) tail.\n\n<svg width=\"1\"><path d=\"M0\"/></svg>\n\nAfter.\n";
        let chunks = chunk_document_with(source, 512, Some("guide.md"), ChunkProfile::RESOURCES)
            .expect("a valid target");
        let characters: Vec<char> = source.chars().collect();
        for chunk in &chunks {
            assert!(!chunk.content.contains("data:image"), "{chunk:?}");
            assert!(!chunk.content.contains("<svg"), "{chunk:?}");
            assert!(!chunk.content.contains("base64"), "{chunk:?}");
            assert_eq!(
                source_content_from(&characters, &chunk.spans),
                chunk.content,
                "spans must still index the unfiltered text"
            );
        }
        assert!(
            chunks
                .iter()
                .any(|chunk| chunk.content.contains("![diagram]")),
            "the alt text stays: {chunks:?}"
        );
        assert!(chunks.iter().any(|chunk| chunk.content.contains("After.")));

        let default = chunk_document(source, 512, Some("guide.md")).expect("a valid target");
        assert!(default
            .iter()
            .any(|chunk| chunk.content.contains("data:image")));
    }

    #[test]
    fn resource_profile_excludes_image_targets_and_definitions() {
        let source = "# G\n![alt](pic.png)\n\n![ref][id]\n\n[id]: target \"title\"\n";
        let chunks = chunk_document_with(source, 512, Some("guide.md"), ChunkProfile::RESOURCES)
            .expect("a valid target");
        for chunk in &chunks {
            assert!(!chunk.content.contains("pic.png"), "{chunk:?}");
            assert!(!chunk.content.contains("target"), "{chunk:?}");
        }
        assert!(chunks.iter().any(|chunk| chunk.content.contains("![alt]")));
        assert!(chunks.iter().any(|chunk| chunk.content.contains("![ref]")));
    }

    #[test]
    fn resource_profile_leaves_plain_files_and_other_profiles_alone() {
        let source = "![alt](pic.png)";
        let plain = chunk_document_with(source, 512, Some("note.txt"), ChunkProfile::RESOURCES)
            .expect("a valid target");
        assert_eq!(plain[0].content, source, "only markdown/html is filtered");
        let default = chunk_document(source, 512, Some("guide.md")).expect("a valid target");
        assert_eq!(default[0].content, source);

        // A word that merely ends in `data:` is not a URI scheme.
        let prose = "metadata: not a resource";
        let chunks = chunk_document_with(prose, 512, Some("guide.md"), ChunkProfile::RESOURCES)
            .expect("a valid target");
        assert_eq!(chunks[0].content, prose);
    }

    #[test]
    fn target_below_two_is_the_reference_value_error() {
        // `chunking.py:66` raises ValueError; the port reports it, and neither
        // target has a valid grouping.
        assert_eq!(
            chunk_document("body", 1, None),
            Err(ChunkError::TargetTooSmall { target: 1 })
        );
        assert_eq!(
            chunk_document("body", 0, Some("a.md")),
            Err(ChunkError::TargetTooSmall { target: 0 })
        );
        // Two is the smallest accepted target: the reference only rejects `< 2`.
        assert!(chunk_document("body", MIN_CHUNK_CHARS, None).is_ok());
    }

    /// The pre-#H1 two-pass assembly, copied verbatim from `chunk_document` at
    /// `0335b93`.
    ///
    /// Every group is rescanned with `sentence_ranges` just to obtain its
    /// overlap units.  This is the oracle the current grouping is compared
    /// against; it must keep describing the *old* algorithm, not the new one.
    fn chunk_document_two_pass(source: &str, target: usize, path: Option<&str>) -> Vec<Chunk> {
        assert!(
            target >= 2,
            "chunk target must be at least two characters (chunking.py:66)"
        );
        let (characters, blocks) = split_blocks(source, path, ChunkProfile::DEFAULT)
            .expect("the default profile is unbounded");
        let overlap = if target >= 160 { 80 } else { 0 };
        let limit = target - if overlap > 0 { overlap + 2 } else { 0 };
        let mut chunks: Vec<Chunk> = Vec::new();
        let mut units: Vec<Vec<(usize, usize)>> = Vec::new();
        let mut chunk_length = 0_usize;
        for block in &blocks {
            let sentences = sentence_ranges(&characters, block.start, block.end, block.code);
            let mut groups: Vec<(usize, usize)> = Vec::new();
            let mut cursor = block.start;
            let mut used = 0_usize;
            for &(sentence_start, sentence_end) in &sentences {
                let size = utf16_len_range(&characters, sentence_start, sentence_end);
                if used > 0 && used + size > limit {
                    groups.push((cursor, sentence_start));
                    cursor = sentence_start;
                    used = 0;
                }
                used += size;
            }
            if cursor < block.end {
                groups.push((cursor, block.end));
            }
            for &(group_start, group_end) in &groups {
                let size = utf16_len_range(&characters, group_start, group_end);
                let group_units = sentence_ranges(&characters, group_start, group_end, block.code);
                let extend = match chunks.last() {
                    None => false,
                    Some(last) => last.heading == block.heading && chunk_length + 2 + size <= limit,
                };
                if extend {
                    let last = chunks.last_mut().expect("checked above");
                    last.spans.push((group_start, group_end));
                    units
                        .last_mut()
                        .expect("units parallel chunks")
                        .extend(group_units);
                    chunk_length += 2 + size;
                } else {
                    chunks.push(Chunk {
                        heading: block.heading.clone(),
                        spans: vec![(group_start, group_end)],
                        content: String::new(),
                    });
                    units.push(group_units);
                    chunk_length = size;
                }
            }
        }

        for chunk_index in (1..chunks.len()).rev() {
            if overlap == 0 || chunks[chunk_index - 1].heading != chunks[chunk_index].heading {
                continue;
            }
            let mut prefix: Vec<(usize, usize)> = Vec::new();
            let mut used = 0_usize;
            for &(start, end) in units[chunk_index - 1].iter().rev() {
                let size = utf16_len_range(&characters, start, end);
                if !prefix.is_empty() && used + size > overlap {
                    break;
                }
                prefix.push((start, end));
                used += size;
                if used >= overlap {
                    break;
                }
            }
            prefix.reverse();
            prefix.extend(chunks[chunk_index].spans.iter().copied());
            chunks[chunk_index].spans = prefix;
        }

        for chunk in &mut chunks {
            let mut merged: Vec<(usize, usize)> = Vec::new();
            for &(start, end) in &chunk.spans {
                match merged.last_mut() {
                    Some(last) if start <= last.1 => {
                        last.1 = last.1.max(end);
                    }
                    _ => merged.push((start, end)),
                }
            }
            chunk.content = source_content_from(&characters, &merged);
            chunk.spans = merged;
        }
        chunks
    }

    /// Compares `chunk_document` with the oracle field by field; returns the
    /// chunk count so a caller can prove the corpus is not vacuous.
    fn assert_matches_two_pass(source: &str, target: usize, path: Option<&str>) -> usize {
        let expected = chunk_document_two_pass(source, target, path);
        let actual = chunk_document(source, target, path).expect("a valid target");
        let head: String = source.chars().take(120).collect();
        let label = format!("path {path:?}, target {target}, source {head:?}");
        assert_eq!(actual.len(), expected.len(), "chunk count: {label}");
        for (index, (expected, actual)) in expected.iter().zip(&actual).enumerate() {
            assert_eq!(
                actual.heading, expected.heading,
                "chunk {index} heading: {label}"
            );
            assert_eq!(actual.spans, expected.spans, "chunk {index} spans: {label}");
            assert_eq!(
                actual.content, expected.content,
                "chunk {index} content: {label}"
            );
        }
        actual.len()
    }

    /// A deterministic xorshift, so the generated corpus is reproducible
    /// without a dependency.
    struct Rng(u64);

    impl Rng {
        fn next_u64(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }

        fn below(&mut self, bound: usize) -> usize {
            (self.next_u64() % bound as u64) as usize
        }
    }

    /// Markdown-shaped text: headings, fences, blank lines, CRLF, CJK, emoji
    /// and both terminal-punctuation styles.
    fn generated_document(rng: &mut Rng) -> String {
        const TOKENS: &[&str] = &[
            "word",
            "text",
            "。",
            ".",
            "!",
            "？",
            "?",
            " ",
            "  ",
            "\t",
            "\"",
            ")",
            "]",
            "}",
            "'",
            "—",
            "中文",
            "检索索引",
            "这是没有空格的句子",
            "😀",
            "𠀀",
            "3.14",
            "a.b",
            "end.",
        ];
        let mut document = String::new();
        for _ in 0..rng.below(80) {
            match rng.below(14) {
                0 => document.push_str("# "),
                1 => document.push_str("## "),
                2 => document.push_str("```"),
                3 => document.push_str("~~~"),
                4 => document.push_str("---"),
                _ => {}
            }
            for _ in 0..rng.below(30) {
                document.push_str(TOKENS[rng.below(TOKENS.len())]);
                if rng.below(4) != 0 {
                    document.push(' ');
                }
            }
            document.push_str(if rng.below(8) == 0 { "\r\n" } else { "\n" });
        }
        document
    }

    #[test]
    fn grouping_matches_the_two_pass_oracle_on_generated_text() {
        let mut multi = 0_usize;
        for seed in [1_u64, 7, 42, 0x5eed_1234, 0xdead_beef] {
            let mut rng = Rng(seed | 1);
            for _ in 0..40 {
                let source = generated_document(&mut rng);
                for (target, path) in [
                    (512, None),
                    (2200, None),
                    (512, Some("notes.txt")),
                    (300, Some("module.py")),
                    (161, Some("guide.markdown")),
                    (2, None),
                ] {
                    if assert_matches_two_pass(&source, target, path) > 1 {
                        multi += 1;
                    }
                }
            }
        }
        assert!(
            multi > 0,
            "generated corpus produced only single-chunk documents"
        );
    }

    #[test]
    fn grouping_matches_the_two_pass_oracle_on_adversarial_text() {
        let cases: [(&str, String); 19] = [
            ("empty", String::new()),
            ("blank lines", "\n\n\n\t\n".to_owned()),
            ("spaces only", "   \t  ".to_owned()),
            ("empty blocks", "# A\n\n\n\nbody\n\n\n".to_owned()),
            (
                "fenced code",
                "intro.\n```rust\nfn main() { let x = 1.0; }\nlet y = 2.0;\n```\ntail.\n"
                    .to_owned(),
            ),
            ("unterminated fence", "intro.\n```\nstill code\n".to_owned()),
            (
                "front matter",
                "---\ntitle: x\n---\n# A\nbody.\n".to_owned(),
            ),
            ("cjk no spaces", "这是没有空格的句子。".repeat(200)),
            (
                "cjk without terminal punctuation",
                "这是没有结尾标点的句子".repeat(200),
            ),
            (
                "no terminal punctuation",
                "no terminal punctuation here ".repeat(200),
            ),
            ("over long sentence", format!("# H\n{}", "x".repeat(20_000))),
            (
                "closers",
                "He said \"stop.\" Then (go.) [x.] {y.} 'z.'\n".repeat(40),
            ),
            ("periods inside words", "a.b.c 3.14 etc.al ".repeat(100)),
            (
                "crlf",
                "line one.\r\nline two.\r\n\r\n# H\r\nbody.\r\n".repeat(30),
            ),
            ("lone cr", "a.\rb.\rc.".to_owned()),
            ("surrogate pairs", "😀𠀀 text. ".repeat(500)),
            ("heading only", "# only heading".to_owned()),
            ("trailing newlines", format!("body.{}", "\n".repeat(50))),
            ("dots at end", "one. two. three.".repeat(100)),
        ];
        let mut multi = 0_usize;
        for (_name, source) in &cases {
            for target in [2, 160, 161, 512, 2200, 10_000] {
                for path in [
                    None,
                    Some("document.txt"),
                    Some("module.py"),
                    Some("Makefile"),
                    Some("note.markdown"),
                ] {
                    if assert_matches_two_pass(source, target, path) > 1 {
                        multi += 1;
                    }
                }
            }
        }
        assert!(multi > 0, "no adversarial case produced several chunks");
    }

    #[test]
    fn grouping_matches_the_two_pass_oracle_on_existing_fixtures() {
        let cases: [(&str, &str); 4] = [
            ("heading", "# heading\nbody"),
            (
                "anchor",
                "Anchor birthplace depicts Alice Paul. Alice Paul. Bob Smith.",
            ),
            (
                "guide",
                "# 发布指南\n## 生产环境\n完整条件。超长句子。只有满足上述条件才能发布。",
            ),
            ("short sentences", "# A\nfirst.\n\nsecond."),
        ];
        let mut multi = 0_usize;
        for (_, source) in cases {
            for target in [2, 64, 160, 512, 2200] {
                for path in [None, Some("document.txt"), Some("module.py")] {
                    if assert_matches_two_pass(source, target, path) > 1 {
                        multi += 1;
                    }
                }
            }
        }
        assert!(multi > 0, "fixtures produced only single-chunk documents");

        // The bench corpus is the repository's prose fixture set; it is absent
        // when the crate is built outside the repository checkout.  The inline
        // fixtures above are asserted either way, so a missing corpus only
        // narrows the comparison set.
        let corpus = Path::new(env!("CARGO_MANIFEST_DIR")).join("../sag2-bench/fixtures/corpus");
        let entries = match fs::read_dir(&corpus) {
            Ok(entries) => entries,
            Err(error) => {
                println!("bench corpus not compared: {corpus:?} is unavailable ({error})");
                return;
            }
        };
        let mut files: Vec<_> = entries
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.path())
            .filter(|path| path.extension().is_some_and(|extension| extension == "txt"))
            .collect();
        files.sort();
        assert!(!files.is_empty(), "corpus has no .txt fixtures");
        let mut corpus_multi = 0_usize;
        let mut joined = String::new();
        for path in &files {
            let source = fs::read_to_string(path).expect("corpus fixture is UTF-8");
            for target in [64, 160, 512, 2200] {
                for chunk_path in [
                    None,
                    Some("document.txt"),
                    Some("module.py"),
                    Some("Makefile"),
                ] {
                    if assert_matches_two_pass(&source, target, chunk_path) > 1 {
                        corpus_multi += 1;
                    }
                }
            }
            joined.push_str(&source);
            joined.push_str("\n\n");
        }
        // The whole corpus as one document: many blocks, many groups and a
        // populated overlap pass.
        for target in [160, 512, 2200, 10_000] {
            for chunk_path in [None, Some("document.txt"), Some("module.py")] {
                if assert_matches_two_pass(&joined, target, chunk_path) > 1 {
                    corpus_multi += 1;
                }
            }
        }
        assert!(
            corpus_multi > 0,
            "bench corpus produced only single-chunk documents"
        );
    }

    /// `line_column` is 1-based on both axes and counts code points; the
    /// offset names the code point the citation starts at, and a past-end
    /// offset clamps to the end position instead of panicking.
    #[test]
    fn line_column_reports_code_point_lines_and_columns() {
        // Indices: a0 b1 \n2 c3 d4 \r5 \n6 e7 f8, length 9.
        let characters: Vec<char> = "ab\ncd\r\nef".chars().collect();
        assert_eq!(line_column(&characters, 0), (1, 1), "the first code point");
        assert_eq!(line_column(&characters, 1), (1, 2), "second column");
        assert_eq!(
            line_column(&characters, 2),
            (1, 3),
            "the newline ends its own line"
        );
        assert_eq!(
            line_column(&characters, 3),
            (2, 1),
            "just past a newline starts the next line"
        );
        assert_eq!(line_column(&characters, 4), (2, 2));
        assert_eq!(
            line_column(&characters, 5),
            (2, 3),
            "the carriage return is an ordinary code point on its line"
        );
        assert_eq!(
            line_column(&characters, 6),
            (2, 4),
            "CRLF resets at the newline, so it is one visual break"
        );
        assert_eq!(
            line_column(&characters, 7),
            (3, 1),
            "the line after a CRLF starts at column 1"
        );
        assert_eq!(line_column(&characters, 8), (3, 2));
        assert_eq!(
            line_column(&characters, characters.len()),
            (3, 3),
            "the end position is one past the last code point"
        );
        assert_eq!(
            line_column(&characters, 100),
            (3, 3),
            "a past-end offset clamps to the end position"
        );
        assert_eq!(line_column(&[], 0), (1, 1), "empty input");
        assert_eq!(line_column(&[], 9), (1, 1), "empty input clamps too");

        // Columns are code points: a CJK line and a surrogate pair each count
        // once, never by their UTF-8 byte length or UTF-16 width.
        let wide: Vec<char> = "中文\n😀x".chars().collect();
        assert_eq!(line_column(&wide, 2), (1, 3), "two code points, not bytes");
        assert_eq!(line_column(&wide, 3), (2, 1), "after the newline");
        assert_eq!(
            line_column(&wide, 5),
            (2, 3),
            "the emoji is one column, not two UTF-16 units"
        );
    }

    /// Old vs new grouping over a chunk-heavy corpus: 2,000 short blocks, one
    /// group each, so the two-pass rescan pays a fresh boundary scan per group.
    ///
    /// Not an assertion.  `cargo test -p sag2-core --release -- --ignored \
    /// --nocapture chunk_grouping_timing`
    #[test]
    #[ignore = "measurement, not a check"]
    fn chunk_grouping_timing() {
        let block = format!("# H\n{}", "One short sentence here. ".repeat(4));
        let source = block.repeat(2_000);
        let target = 512;
        let path = Some("guide.md");
        let rounds = 20_u32;

        let _ = chunk_document(&source, target, path).expect("a valid target");
        let _ = chunk_document_two_pass(&source, target, path);

        let start = Instant::now();
        let mut chunks = 0_usize;
        for _ in 0..rounds {
            chunks += chunk_document(&source, target, path)
                .expect("a valid target")
                .len();
        }
        let new = start.elapsed();
        let start = Instant::now();
        let mut oracle_chunks = 0_usize;
        for _ in 0..rounds {
            oracle_chunks += chunk_document_two_pass(&source, target, path).len();
        }
        let old = start.elapsed();

        assert_eq!(chunks, oracle_chunks);
        assert_eq!(chunks % rounds as usize, 0);
        let per_round = |elapsed: std::time::Duration| elapsed.as_secs_f64() / rounds as f64;
        println!(
            "chunk_document: {:.3} ms/round; two-pass oracle: {:.3} ms/round; \
             speedup {:.2}x; {} chunks/round; {} chars",
            per_round(new) * 1e3,
            per_round(old) * 1e3,
            per_round(old) / per_round(new),
            chunks / rounds as usize,
            source.chars().count(),
        );
    }
}
