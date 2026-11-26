//! Every code suffix and code file name reaches the code branch of
//! `chunk_document`.
//!
//! The gate goldens chunk `.md`, `.txt`, `.toml` and `.py` documents only, so
//! no gate shows that the other 43 suffixes are grouped as code.

use sag2_core::{chunk_document, Chunk, DEFAULT_CHUNK_CHARS};

/// `SAG-Benchmark/sag2/scripts/chunking.py:8-13` `CODE_SUFFIXES`, transcribed
/// in the reference's order.
const CODE_SUFFIXES: [&str; 45] = [
    ".rs", ".py", ".js", ".jsx", ".ts", ".tsx", ".mjs", ".cjs", ".go", ".java", ".c", ".h", ".cpp",
    ".hpp", ".cc", ".cs", ".rb", ".php", ".swift", ".kt", ".kts", ".scala", ".sh", ".bash", ".zsh",
    ".ps1", ".sql", ".html", ".htm", ".css", ".scss", ".vue", ".svelte", ".r", ".lua", ".dart",
    ".json", ".jsonc", ".yaml", ".yml", ".toml", ".ini", ".cfg", ".conf", ".xml",
];

/// The file names the code branch accepts without a code suffix.
const CODE_FILE_NAMES: [&str; 4] = ["Dockerfile", "Containerfile", "Makefile", "CMakeLists.txt"];

/// Code-shaped text: line breaks and no sentence punctuation. The code branch
/// ends a sentence at every line break; the plain-text branch finds none.
const CODE_LINES: &str = concat!(
    "fn mount(root: &Path, scope: &Scope) -> Layout {\n",
    "    let base = root.join(scope.name.as_str());\n",
    "    let pages = base.join(PAGES);\n",
    "    let assets = base.join(ASSETS);\n",
    "    Layout { base, pages, assets }\n",
    "}\n",
);

fn chunks(source: &str, path: &str) -> Vec<Chunk> {
    chunk_document(source, DEFAULT_CHUNK_CHARS, Some(path))
        .expect("DEFAULT_CHUNK_CHARS is above MIN_CHUNK_CHARS")
}

#[test]
fn every_code_suffix_groups_the_source_as_code() {
    // Long enough to need more than one chunk on the code branch.
    let source = CODE_LINES.repeat(12);
    let code = chunks(&source, "module.rs");

    // Precondition: the two branches must disagree on this source, otherwise
    // the table below could not tell a suffix that reached the code branch
    // from one that fell through to plain text.
    let plain = chunks(&source, "notes.txt");
    assert_ne!(code, plain, "both branches group this source alike");

    let strays: Vec<String> = CODE_SUFFIXES
        .iter()
        .map(|suffix| format!("module{suffix}"))
        .chain(CODE_FILE_NAMES.iter().map(|name| (*name).to_owned()))
        .filter(|path| chunks(&source, path) != code)
        .collect();
    assert!(strays.is_empty(), "not grouped as code: {strays:?}");
}
