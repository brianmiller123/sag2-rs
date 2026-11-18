//! The `recall` subcommand: qrels TSV -> R@k / MRR@k per language.
//!
//! Relevance is keyed by the build-order `document_id` (`--match docid`, the
//! default) or by the exact `Hit.title` (`--match title`).  `Hit` carries no
//! path, so a qrels file is only valid for the corpus build order it was made
//! against; reordering the corpus invalidates it.
//!
//! Scoring runs once per qrels row with [`RankJudge`](crate::query::RankJudge),
//! the deterministic zero-token measurement stub, so the numbers measure the
//! search loop's ordering rather than a relevance model.  Both ranked lists
//! `search` returns are scored: `fused` (the DPP-reordered candidate list) and
//! `baseline` (hop-0 BM25 before any judge).
//!
//! Consecutive repeats of one document are collapsed before scoring: several
//! chunks of a document can occupy adjacent ranks, and leaving them in would
//! shift the rank at which a document is first seen.  The collapse is
//! deliberately *consecutive-only*; a document that reappears after another
//! document is a new position in the search loop's order.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::PathBuf;

use sag2::{open_existing, search, Candidate, IndexOptions, Profile, QueryMode, SearchOptions};

use crate::metrics::{
    collapse_consecutive, mrr_at, parse_qrels, recall_at, Match, QrelRow, Relevant,
};
use crate::query::RankJudge;
use crate::{set_once, value, Failure, Format};

/// The `recall` usage text.
const RECALL_USAGE: &str = "sag2-bench recall --index <path> --qrels <tsv> [options]\n\n\
--qrels rows are `qid<TAB>query<TAB>docid[,docid...][<TAB>lang]`.  Relevance is\n\
keyed by document_id, which is the corpus build-order position (not a path):\n\
reordering the corpus invalidates a qrels file.  With --match title the third\n\
column holds one or more exact Hit titles separated by `|` (commas may appear\n\
in a title).  `#` comments and blank lines are skipped.\n\n\
The judge is RankJudge, a deterministic measurement stub: it scores candidate i\n\
of n as 1.0 - i / n and makes no model call, so its RoundUsage is empty.  R@k\n\
and MRR under it measure the search loop's ordering, not relevance.\n\n\
options:\n  \
--index <path>       existing index (from `build --keep`)\n  \
--qrels <tsv>        qrels file (required)\n  \
--k <list>           comma-separated cutoffs (default 1,2,5,10)\n  \
--query-mode <mode>  lexical (default) or phrase3\n  \
--max-hops <n>       expansion rounds, 0..=2 (default 0; hop 0 keeps the\n                       metric independent of expansion)\n  \
--profile <id>       validation profile (default sag2-zh-v1)\n  \
--match <mode>       docid (default) or title\n  \
--format <tsv|md>    report layout (default tsv)\n\n\
Each row is scored once (no repeats).  Consecutive repeats of the same document\n\
are collapsed before scoring.  Per language group (rows without a language use\n\
`-`) the report prints R@k for every requested k and MRR@k for the largest k,\n\
once for the fused candidate list and once for the hop-0 baseline, followed by\n\
a total row.  Above --max-hops 0 the expansion stage adds candidates outside a\n\
hand-made qrels file, so R@k/MRR are only comparable across runs with the same\n\
--max-hops; the default 0 avoids that coupling.";

/// A parsed `recall` command line.
#[derive(Debug)]
struct Config {
    index: PathBuf,
    qrels: PathBuf,
    ks: Vec<usize>,
    profile: Profile,
    query_mode: QueryMode,
    max_hops: u8,
    mode: Match,
    format: Format,
}

/// The outcome of parsing `recall` arguments.
#[derive(Debug)]
enum Parsed {
    /// `--help` was given.
    Help,
    /// Run with this configuration.
    Recall(Config),
}

/// A document key, before it is turned into a metric rank.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Key {
    /// `--match docid`
    Doc(i64),
    /// `--match title`
    Title(String),
}

/// The accumulated metric sums of one language group.
#[derive(Debug, Clone)]
struct Tally {
    n: usize,
    fused_recall: Vec<f64>,
    baseline_recall: Vec<f64>,
    fused_mrr: f64,
    baseline_mrr: f64,
}

impl Tally {
    fn new(cutoffs: usize) -> Tally {
        Tally {
            n: 0,
            fused_recall: vec![0.0; cutoffs],
            baseline_recall: vec![0.0; cutoffs],
            fused_mrr: 0.0,
            baseline_mrr: 0.0,
        }
    }

    fn add(&mut self, fused: &[f64], baseline: &[f64], fused_mrr: f64, baseline_mrr: f64) {
        self.n += 1;
        for (sum, value) in self.fused_recall.iter_mut().zip(fused) {
            *sum += value;
        }
        for (sum, value) in self.baseline_recall.iter_mut().zip(baseline) {
            *sum += value;
        }
        self.fused_mrr += fused_mrr;
        self.baseline_mrr += baseline_mrr;
    }

    fn fused_recall_mean(&self) -> Vec<f64> {
        mean(&self.fused_recall, self.n)
    }

    fn baseline_recall_mean(&self) -> Vec<f64> {
        mean(&self.baseline_recall, self.n)
    }

    fn fused_mrr_mean(&self) -> f64 {
        mean(&[self.fused_mrr], self.n)[0]
    }

    fn baseline_mrr_mean(&self) -> f64 {
        mean(&[self.baseline_mrr], self.n)[0]
    }
}

fn mean(sums: &[f64], n: usize) -> Vec<f64> {
    if n == 0 {
        return vec![0.0; sums.len()];
    }
    sums.iter().map(|sum| sum / n as f64).collect()
}

/// Run the `recall` subcommand.
pub(crate) fn run(args: &[String]) -> Result<(), Failure> {
    match parse(args).map_err(Failure::Usage)? {
        Parsed::Help => {
            println!("{RECALL_USAGE}");
            Ok(())
        }
        Parsed::Recall(config) => execute(&config).map_err(Failure::Runtime),
    }
}

fn parse(args: &[String]) -> Result<Parsed, String> {
    let defaults = SearchOptions::default();
    let profile_default = IndexOptions::default().profile;
    let mut index: Option<PathBuf> = None;
    let mut qrels: Option<PathBuf> = None;
    let mut ks: Option<Vec<usize>> = None;
    let mut profile: Option<Profile> = None;
    let mut query_mode: Option<QueryMode> = None;
    let mut max_hops: Option<u8> = None;
    let mut mode: Option<Match> = None;
    let mut format: Option<Format> = None;
    let mut position = 0;
    while position < args.len() {
        match args[position].as_str() {
            "-h" | "--help" => return Ok(Parsed::Help),
            "--index" => {
                let path = PathBuf::from(value(args, &mut position, "--index", RECALL_USAGE)?);
                set_once(&mut index, "--index", RECALL_USAGE, path)?;
            }
            "--qrels" => {
                let path = PathBuf::from(value(args, &mut position, "--qrels", RECALL_USAGE)?);
                set_once(&mut qrels, "--qrels", RECALL_USAGE, path)?;
            }
            "--k" => {
                let text = value(args, &mut position, "--k", RECALL_USAGE)?;
                let parsed = parse_ks(text)?;
                set_once(&mut ks, "--k", RECALL_USAGE, parsed)?;
            }
            "--profile" => {
                let text = value(args, &mut position, "--profile", RECALL_USAGE)?;
                let parsed = text
                    .parse::<Profile>()
                    .map_err(|error| format!("--profile: {error}"))?;
                set_once(&mut profile, "--profile", RECALL_USAGE, parsed)?;
            }
            "--query-mode" => {
                let text = value(args, &mut position, "--query-mode", RECALL_USAGE)?;
                let parsed = parse_query_mode(text)?;
                set_once(&mut query_mode, "--query-mode", RECALL_USAGE, parsed)?;
            }
            "--max-hops" => {
                let text = value(args, &mut position, "--max-hops", RECALL_USAGE)?;
                let parsed: u8 = text
                    .parse()
                    .map_err(|_| format!("--max-hops: {text:?} is not an integer"))?;
                if parsed > 2 {
                    return Err("--max-hops must be 0, 1 or 2".to_owned());
                }
                set_once(&mut max_hops, "--max-hops", RECALL_USAGE, parsed)?;
            }
            "--match" => {
                let text = value(args, &mut position, "--match", RECALL_USAGE)?;
                let parsed = match text {
                    "docid" => Match::DocId,
                    "title" => Match::Title,
                    other => {
                        return Err(format!(
                            "--match: {other:?} is neither \"docid\" nor \"title\""
                        ))
                    }
                };
                set_once(&mut mode, "--match", RECALL_USAGE, parsed)?;
            }
            "--format" => {
                let text = value(args, &mut position, "--format", RECALL_USAGE)?;
                let parsed = match text {
                    "tsv" => Format::Tsv,
                    "md" => Format::Md,
                    other => {
                        return Err(format!("--format: {other:?} is neither \"tsv\" nor \"md\""))
                    }
                };
                set_once(&mut format, "--format", RECALL_USAGE, parsed)?;
            }
            flag => return Err(format!("unknown argument {flag}\n{RECALL_USAGE}")),
        }
        position += 1;
    }
    let index = index.ok_or_else(|| format!("--index is required\n{RECALL_USAGE}"))?;
    let qrels = qrels.ok_or_else(|| format!("--qrels is required\n{RECALL_USAGE}"))?;
    Ok(Parsed::Recall(Config {
        index,
        qrels,
        ks: ks.unwrap_or_else(|| vec![1, 2, 5, 10]),
        profile: profile.unwrap_or(profile_default),
        query_mode: query_mode.unwrap_or(defaults.query_mode),
        // A metric harness scores hop 0 by default: expansion draws terms from
        // every seed word and adds candidates outside a hand-made qrels file,
        // which makes R@k/MRR depend on the expansion, not on the ranking.
        max_hops: max_hops.unwrap_or(0),
        mode: mode.unwrap_or(Match::DocId),
        format: format.unwrap_or(Format::Tsv),
    }))
}

/// Parse a comma-separated list of positive cutoffs into ascending order.
fn parse_ks(text: &str) -> Result<Vec<usize>, String> {
    let mut ks = Vec::new();
    for part in text.split(',') {
        let part = part.trim();
        let k: usize = part
            .parse()
            .map_err(|_| format!("--k: {part:?} is not a positive integer"))?;
        if k == 0 {
            return Err("--k values must be at least 1".to_owned());
        }
        ks.push(k);
    }
    if ks.is_empty() {
        return Err("--k needs at least one cutoff".to_owned());
    }
    ks.sort_unstable();
    ks.dedup();
    Ok(ks)
}

fn parse_query_mode(text: &str) -> Result<QueryMode, String> {
    match text {
        "lexical" => Ok(QueryMode::Lexical),
        "phrase3" => Ok(QueryMode::Phrase3),
        other => Err(format!(
            "--query-mode: {other:?} is neither \"lexical\" nor \"phrase3\""
        )),
    }
}

fn execute(config: &Config) -> Result<(), String> {
    let text = fs::read_to_string(&config.qrels)
        .map_err(|error| format!("cannot read qrels file {}: {error}", config.qrels.display()))?;
    let rows = parse_qrels(&text, config.mode)
        .map_err(|error| format!("{}: {error}", config.qrels.display()))?;
    let index = open_existing(&config.index, config.profile)
        .map_err(|error| format!("cannot open {}: {error}", config.index.display()))?;
    let options = SearchOptions {
        query_mode: config.query_mode,
        max_hops: config.max_hops,
        ..SearchOptions::default()
    };
    let judge = RankJudge;
    let largest = *config
        .ks
        .last()
        .expect("parse_ks guarantees at least one cutoff");

    let mut groups: BTreeMap<String, Tally> = BTreeMap::new();
    let mut total = Tally::new(config.ks.len());
    for row in &rows {
        let result = search(&index, &judge, &row.query, &options)
            .map_err(|error| format!("query {} ({}): {error}", row.qid, row.query))?;
        let space = RankSpace::new(&row.relevant);
        let fused = space.ranks(&result.candidates, config.mode);
        let baseline = space.ranks(&result.baseline, config.mode);
        let fused_recall: Vec<f64> = config
            .ks
            .iter()
            .map(|k| recall_at(&fused, &space.relevant, *k))
            .collect();
        let baseline_recall: Vec<f64> = config
            .ks
            .iter()
            .map(|k| recall_at(&baseline, &space.relevant, *k))
            .collect();
        let fused_mrr = mrr_at(&fused, &space.relevant, largest);
        let baseline_mrr = mrr_at(&baseline, &space.relevant, largest);
        groups
            .entry(row.lang.clone())
            .or_insert_with(|| Tally::new(config.ks.len()))
            .add(&fused_recall, &baseline_recall, fused_mrr, baseline_mrr);
        total.add(&fused_recall, &baseline_recall, fused_mrr, baseline_mrr);
    }

    print_report(config, &rows, &groups, &total);
    Ok(())
}

/// The metric rank space of one qrels row.
///
/// Under `--match title` the relevant set is the title indices `0..len` and a
/// candidate ranks at its title's index.  Both are derived from this one
/// sorted title vector, so the relevant set and the candidate mapping cannot
/// drift apart: a refactor that reordered the titles would move both or
/// neither.
struct RankSpace<'a> {
    /// The titles in `BTreeSet` order; empty under `--match docid`.
    titles: Vec<&'a str>,
    /// The relevant ranks: document ids, or `0..titles.len()`.
    relevant: BTreeSet<i64>,
}

impl<'a> RankSpace<'a> {
    fn new(relevant: &'a Relevant) -> RankSpace<'a> {
        let titles: Vec<&str> = match relevant {
            Relevant::Titles(titles) => titles.iter().map(String::as_str).collect(),
            Relevant::DocIds(_) => Vec::new(),
        };
        let relevant = match relevant {
            Relevant::DocIds(ids) => ids.clone(),
            Relevant::Titles(_) => (0..titles.len() as i64).collect(),
        };
        RankSpace { titles, relevant }
    }

    /// Collapse adjacent repeats and map the surviving candidates to ranks.
    fn ranks(&self, candidates: &[Candidate], mode: Match) -> Vec<i64> {
        let keys: Vec<Key> = candidates
            .iter()
            .map(|candidate| match mode {
                Match::DocId => Key::Doc(candidate.hit.document_id),
                Match::Title => Key::Title(candidate.hit.title.clone()),
            })
            .collect();
        collapse_consecutive(keys)
            .into_iter()
            .map(|key| match (mode, key) {
                (Match::DocId, Key::Doc(id)) => id,
                (Match::Title, Key::Title(title)) => self.title_rank(&title),
                _ => i64::MIN,
            })
            .collect()
    }

    /// The index of `title` in the relevant space, or `i64::MIN` when absent.
    fn title_rank(&self, title: &str) -> i64 {
        self.titles
            .binary_search(&title)
            .map_or(i64::MIN, |position| position as i64)
    }
}

fn print_report(
    config: &Config,
    rows: &[QrelRow],
    groups: &BTreeMap<String, Tally>,
    total: &Tally,
) {
    let largest = config.ks.last().copied().unwrap_or(0);
    match config.format {
        Format::Tsv => {
            println!("# sag2-bench recall");
            println!("# index: {}", config.index.display());
            println!("# qrels: {}", config.qrels.display());
            println!("# queries: {}", rows.len());
            println!("# profile: {}", config.profile);
            println!("# query_mode: {}", query_mode_label(config.query_mode));
            println!("# max_hops: {}", config.max_hops);
            println!("# match: {}", config.mode.label());
            println!(
                "# k: {}",
                config
                    .ks
                    .iter()
                    .map(usize::to_string)
                    .collect::<Vec<_>>()
                    .join(",")
            );
            println!("# judge: {}", crate::query::JUDGE_NOTE);
            println!(
                "# dedup: consecutive repeats of the same document are collapsed before scoring"
            );
            print_tsv_header(&config.ks, largest);
            for (lang, tally) in groups {
                print_tsv_row(lang, tally);
            }
            print_tsv_row("total", total);
        }
        Format::Md => {
            println!("# sag2-bench recall");
            println!();
            println!("- index: {}", config.index.display());
            println!("- qrels: {}", config.qrels.display());
            println!("- queries: {}", rows.len());
            println!("- profile: {}", config.profile);
            println!("- query_mode: {}", query_mode_label(config.query_mode));
            println!("- max_hops: {}", config.max_hops);
            println!("- match: {}", config.mode.label());
            println!(
                "- k: {}",
                config
                    .ks
                    .iter()
                    .map(usize::to_string)
                    .collect::<Vec<_>>()
                    .join(",")
            );
            println!("- judge: {}", crate::query::JUDGE_NOTE);
            println!("- dedup: consecutive repeats of the same document are collapsed");
            for (lang, tally) in groups {
                println!();
                println!("## {lang}");
                print_md_table(tally, &config.ks, largest);
            }
            println!();
            println!("## total");
            print_md_table(total, &config.ks, largest);
        }
    }
}

fn print_tsv_header(ks: &[usize], largest: usize) {
    print!("scope\tranked\tn");
    for k in ks {
        print!("\tR@{k}");
    }
    println!("\tMRR@{largest}");
}

fn print_tsv_row(scope: &str, tally: &Tally) {
    for (kind, recall, mrr) in [
        ("fused", tally.fused_recall_mean(), tally.fused_mrr_mean()),
        (
            "baseline",
            tally.baseline_recall_mean(),
            tally.baseline_mrr_mean(),
        ),
    ] {
        print!("{scope}\t{kind}\t{}", tally.n);
        for value in recall {
            print!("\t{value:.6}");
        }
        println!("\t{mrr:.6}");
    }
}

fn print_md_table(tally: &Tally, ks: &[usize], largest: usize) {
    print!("| ranked | n");
    for k in ks {
        print!(" | R@{k}");
    }
    println!(" | MRR@{largest} |");
    print!("|---|---:");
    for _ in ks {
        print!("|---:");
    }
    println!("|---:|");
    for (kind, recall, mrr) in [
        ("fused", tally.fused_recall_mean(), tally.fused_mrr_mean()),
        (
            "baseline",
            tally.baseline_recall_mean(),
            tally.baseline_mrr_mean(),
        ),
    ] {
        print!("| {kind} | {}", tally.n);
        for value in recall {
            print!(" | {value:.6}");
        }
        println!(" | {mrr:.6} |");
    }
}

fn query_mode_label(mode: QueryMode) -> &'static str {
    match mode {
        QueryMode::Lexical => "lexical",
        QueryMode::Phrase3 => "phrase3",
    }
}

#[cfg(test)]
mod tests {
    use super::{parse, parse_ks, Parsed, RankSpace};
    use crate::metrics::{Match, Relevant};
    use sag2::{Candidate, Hit};
    use std::collections::BTreeSet;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|argument| (*argument).to_owned()).collect()
    }

    fn candidate(document_id: i64, title: &str) -> Candidate {
        Candidate {
            hit: Hit {
                id: document_id * 10,
                document_id,
                title: title.to_owned(),
                heading: String::new(),
                content: String::new(),
                full_doc: None,
                spans: Vec::new(),
                characters: 0,
                source_id: String::new(),
                score: 0.0,
            },
            hop: 0,
            fusion_score: 0.0,
            jev_score: 0.0,
            jev_model: None,
            previous_jev_score: None,
        }
    }

    #[test]
    fn k_list_is_sorted_and_deduplicated() {
        assert_eq!(parse_ks("5,1,3,1").expect("cutoffs"), vec![1, 3, 5]);
        assert!(parse_ks("0").is_err());
        assert!(parse_ks("x").is_err());
    }

    #[test]
    fn recall_defaults_to_docid_and_the_standard_cutoffs() {
        let Parsed::Recall(config) =
            parse(&args(&["--index", "i", "--qrels", "q"])).expect("parsed")
        else {
            panic!("expected a recall configuration");
        };
        assert_eq!(config.ks, vec![1, 2, 5, 10]);
        assert_eq!(config.mode, Match::DocId);
        // The metric harness defaults to hop 0: expansion would add candidates
        // outside the qrels and make the value expansion-dependent.
        assert_eq!(config.max_hops, 0);
    }

    #[test]
    fn consecutive_repeat_collapse_precedes_title_ranks() {
        let candidates = [
            candidate(4, "a"),
            candidate(4, "a"),
            candidate(9, "b"),
            candidate(4, "a"),
        ];
        let relevant = Relevant::Titles(
            ["a".to_owned(), "b".to_owned()]
                .into_iter()
                .collect::<BTreeSet<_>>(),
        );
        let space = RankSpace::new(&relevant);
        // The relevant set and the title indices come from one title vector.
        assert_eq!(space.relevant, [0, 1].into_iter().collect::<BTreeSet<_>>());
        // Keys collapse to [a, b, a] -> the repeated title is a new position.
        assert_eq!(space.ranks(&candidates, Match::Title), [0, 1, 0]);
        // Doc-id mode keeps document ids; relevance is decided by the set.
        let ids = Relevant::DocIds([4].into_iter().collect());
        let space = RankSpace::new(&ids);
        assert_eq!(space.relevant, [4].into_iter().collect::<BTreeSet<_>>());
        assert_eq!(space.ranks(&candidates, Match::DocId), [4, 9, 4]);
    }
}
