//! Query-side tokenisation follows the profile the index was opened with, and
//! that profile normalises before the certified tokenizer.
//!
//! `Sag2ZhV1` stays byte-identical: it never normalises and its expressions are
//! the pinned ones.  A multilingual profile folds case, accents and
//! orthographic variants, so a query reaches the tokens the build stored.

use sag2_core::analysis::normalize::normalize;
use sag2_core::{match_query, match_query_with, nfd, Language, Profile, QueryMode};
use sag2_index::{
    open_readonly, CorpusIndex, Document, IndexOptions, OpenError, QueryOptions, RebuildPolicy,
    Seed,
};

const GERMAN: Profile = Profile::Multilingual {
    language: Language::De,
};

const QUERY: &str = "harbour town guide";

fn corpus() -> [Document<'static>; 2] {
    [
        Document {
            title: "Straße",
            text: "Die Straße ist alt und ruhig.",
            path: None,
            idx: sag2_index::DocumentIdx::Absent,
        },
        Document {
            title: "Guide",
            text: "The harbour town guide describes the old street.",
            path: None,
            idx: sag2_index::DocumentIdx::Absent,
        },
    ]
}

fn build(profile: Profile) -> (tempfile::TempDir, CorpusIndex) {
    build_documents(profile, &corpus())
}

fn build_documents(
    profile: Profile,
    documents: &[Document<'_>],
) -> (tempfile::TempDir, CorpusIndex) {
    let directory = tempfile::tempdir().expect("temp dir");
    let path = directory.path().join("index.sqlite");
    let (index, _) = CorpusIndex::open(
        &path,
        documents,
        "fixture",
        IndexOptions {
            chunk_chars: 2200,
            index_workers: 1,
            source_dir: None,
            profile,
            chunk_profile: Default::default(),
            dictionary_dir: None,
            incremental: false,
            rebuild: RebuildPolicy::Always,
            force: false,
        },
    )
    .expect("build");
    (directory, index)
}

#[test]
fn queries_use_the_index_profile_pipeline() {
    let (_directory, index) = build(GERMAN);
    assert_eq!(index.profile(), GERMAN);

    for mode in [QueryMode::Lexical, QueryMode::Phrase3] {
        assert_eq!(
            index.match_query_with(mode, QUERY).expect("expression"),
            match_query_with(mode, GERMAN, QUERY).expect("expression"),
            "{mode:?}"
        );
    }
    // `match_query` stays the reference expression even on another profile's
    // index, so the default path cannot move.
    assert_eq!(
        index.match_query(QUERY).expect("expression"),
        match_query(QUERY)
    );

    let expression = index
        .match_query_with(QueryMode::Phrase3, QUERY)
        .expect("expression");
    assert!(
        !index
            .retrieve(&expression, &Default::default(), 5, None)
            .expect("retrieve")
            .is_empty(),
        "the index answers the expression its own pipeline built"
    );
}

#[test]
fn a_multilingual_index_matches_case_and_orthography_variants() {
    let (directory, index) = build(GERMAN);

    // The build stored `strasse` for the `ß` title; both spellings reach it.
    // `Straße` carries the code-point prefix L2b keeps for a German word run,
    // the two ASCII spellings are one term each.
    for (query, expected) in [
        (
            "Straße",
            "\"s\" OR \"t\" OR \"r\" OR \"ß\" OR \"e\" OR \"strasse\"",
        ),
        ("STRASSE", "\"strasse\""),
        ("strasse", "\"strasse\""),
    ] {
        let expression = index.match_query(query).expect("expression");
        assert_eq!(expression, expected, "{query:?}");
        let hits = index
            .retrieve(&expression, &Default::default(), 5, None)
            .expect("retrieve");
        assert!(
            hits.iter().any(|hit| hit.title == "Straße"),
            "{query:?} must reach the `Straße` document"
        );
    }

    // The reference profile does not fold, and cannot read this index.
    let signature = index.signature().to_owned();
    let path = directory.path().join("index.sqlite");
    drop(index);
    let error = open_readonly(
        &path,
        &signature,
        Profile::Sag2ZhV1,
        QueryOptions::default(),
    )
    .expect_err("the reference profile must refuse the index");
    match error {
        OpenError::AnalysisMismatch { index, expected } => {
            assert_eq!(index.as_deref(), Some("multilingual-v1-de"));
            assert_eq!(expected, Profile::Sag2ZhV1);
        }
        other => panic!("unexpected error: {other}"),
    }
}

#[test]
fn a_read_only_open_carries_the_index_profile() {
    let (directory, index) = build(GERMAN);
    let signature = index.signature().to_owned();
    let path = directory.path().join("index.sqlite");
    drop(index);

    let reopened = open_readonly(&path, &signature, GERMAN, QueryOptions::default()).expect("open");
    assert_eq!(reopened.profile(), GERMAN);
    assert_eq!(
        reopened.match_query("STRASSE").expect("expression"),
        "\"strasse\""
    );
}

#[test]
fn expansion_terms_follow_the_index_profile() {
    // Same corpus, two profiles: the result is a function of the index's
    // pipeline, not of a hard-coded reference tokenizer.  The seed and query
    // are chosen without foldable characters, so the two agree here; the
    // assertion fails as soon as a site falls back to `tokenize`.
    let seeds = [Seed {
        document_id: 1,
        jev_score: 1.0,
        content: "The harbour town guide.".to_owned(),
    }];
    let (_reference_directory, reference) = build(Profile::Sag2ZhV1);
    let (_multilingual_directory, multilingual) = build(GERMAN);
    assert_eq!(
        multilingual
            .expansion_terms(QUERY, &seeds, 10)
            .expect("multilingual expansion"),
        reference
            .expansion_terms(QUERY, &seeds, 10)
            .expect("reference expansion")
    );
}

/// The L1 win the French profile relies on instead of a fold.
///
/// The multilingual word run stores the whole word next to its code points
/// (`b i b l i o t h è q u e bibliothèque`), and FTS5 `unicode61` removes
/// diacritics by default, so the body token `bibliothèque` is also indexed as
/// `bibliotheque`.  A query typed without accents therefore reaches it.  This
/// is why French has no fold: stripping the marks would only merge homographs
/// (`cote`/`côté`/`côte`) for recall that L1 already banked.
#[test]
fn a_word_token_is_what_makes_the_diacritic_free_query_match() {
    const FRENCH: Profile = Profile::Multilingual {
        language: Language::Fr,
    };
    let documents = [
        Document {
            title: "Bibliothèque",
            text: "La bibliothèque est ouverte ce matin.",
            path: None,
            idx: sag2_index::DocumentIdx::Absent,
        },
        Document {
            title: "Port",
            text: "Le port ouvre tôt le matin.",
            path: None,
            idx: sag2_index::DocumentIdx::Absent,
        },
    ];
    let (_directory, index) = build_documents(FRENCH, &documents);

    for query in ["bibliotheque", "bibliothèque"] {
        let expression = index
            .match_query_with(QueryMode::Lexical, query)
            .expect("expression");
        let hits = index
            .retrieve(&expression, &Default::default(), 10, None)
            .expect("retrieve");
        assert!(
            hits.iter().any(|hit| hit.title == "Bibliothèque"),
            "{query:?} must reach the accented document through {expression:?}"
        );
    }
}

/// The German fold's reason to exist, and why one spelling is not enough: the
/// realistic ASCII spellings of `Müller` are the transliteration `mueller` and
/// the deaccented `muller`.  FTS5 `unicode61` removes the umlaut (`müller`
/// indexes as `muller`) but cannot bridge it to `mueller`; the fold adds the
/// transliteration, and the word run emits the deaccented spelling from the
/// pre-fold text so the fold cannot cost it.
///
/// The document title is deliberately not the umlaut word: the title-alias
/// repair must not be what makes `muller` match.
#[test]
fn both_german_ascii_spellings_reach_the_umlaut_document() {
    let documents = [
        Document {
            title: "Profil",
            text: "Müller arbeitet am Bahnhof.",
            path: None,
            idx: sag2_index::DocumentIdx::Absent,
        },
        Document {
            title: "Hafen",
            text: "Der Hafen öffnet früh am Morgen.",
            path: None,
            idx: sag2_index::DocumentIdx::Absent,
        },
    ];
    let (_directory, index) = build_documents(GERMAN, &documents);

    for query in ["Müller", "mueller", "MUELLER", "muller"] {
        let expression = index
            .match_query_with(QueryMode::Lexical, query)
            .expect("expression");
        let hits = index
            .retrieve(&expression, &Default::default(), 10, None)
            .expect("retrieve");
        assert!(
            hits.iter().any(|hit| hit.title == "Profil"),
            "{query:?} must reach the `Müller` document through {expression:?}"
        );
    }

    // The accented query carries both spellings; the ASCII inputs are already
    // one term, so the emission stays off the expression budget.
    let accented = index
        .match_query_with(QueryMode::Lexical, "Müller")
        .expect("expression");
    assert!(accented.contains("\"mueller\""), "{accented}");
    assert!(accented.contains("\"muller\""), "{accented}");
    assert_eq!(
        index
            .match_query_with(QueryMode::Lexical, "muller")
            .expect("expression"),
        "\"muller\""
    );
}

/// Vietnamese: the tone marks are lexical identity, so the profile stores them
/// (`ma`, `má`, `mà`, `mả`, `mã`, `mạ` stay six terms instead of collapsing into
/// one), and a diacritic-free query still reaches the document because FTS5
/// `unicode61` removes the diacritics from the stored word a second time.
#[test]
fn vietnamese_keeps_its_diacritics_and_answers_a_diacritic_free_query() {
    const VIETNAMESE: Profile = Profile::Multilingual {
        language: Language::Vi,
    };
    let documents = [
        Document {
            title: "Trường",
            text: "Trường đại học ở Hà Nội mở cửa sớm.",
            path: None,
            idx: sag2_index::DocumentIdx::Absent,
        },
        Document {
            title: "Cảng",
            text: "Bến cảng mở cửa sớm vào buổi sáng.",
            path: None,
            idx: sag2_index::DocumentIdx::Absent,
        },
    ];
    let (_directory, index) = build_documents(VIETNAMESE, &documents);

    // The index stores the diacritics, not a stripped spelling.
    assert_eq!(normalize(Language::Vi, "trường"), "trường");
    let expression = index
        .match_query_with(QueryMode::Lexical, "trường")
        .expect("expression");
    assert!(expression.contains("\"trường\""), "{expression}");

    // The accented query reaches the stored token; the ASCII one reaches the
    // diacritic-free term FTS5 derives from it.
    for query in ["trường đại học", "truong dai hoc"] {
        let expression = index
            .match_query_with(QueryMode::Lexical, query)
            .expect("expression");
        let hits = index
            .retrieve(&expression, &Default::default(), 10, None)
            .expect("retrieve");
        assert!(
            hits.iter().any(|hit| hit.title == "Trường"),
            "{query:?} must reach the document through {expression:?}"
        );
    }

    // The same document stored decomposed answers the composed query: the fold
    // composes NFD input via NFKC, so the two spellings are one token stream and
    // the marks the fold used to strip are not what makes them agree.
    let decomposed = nfd("Trường đại học ở Hà Nội mở cửa sớm.");
    let documents = [Document {
        title: "Trường",
        text: &decomposed,
        path: None,
        idx: sag2_index::DocumentIdx::Absent,
    }];
    let (_directory, index) = build_documents(VIETNAMESE, &documents);
    let expression = index
        .match_query_with(QueryMode::Lexical, "trường đại học")
        .expect("expression");
    let hits = index
        .retrieve(&expression, &Default::default(), 10, None)
        .expect("retrieve");
    assert!(
        hits.iter().any(|hit| hit.title == "Trường"),
        "the NFC query must reach the NFD document through {expression:?}"
    );
}
