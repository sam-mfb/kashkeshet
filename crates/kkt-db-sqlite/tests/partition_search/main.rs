//! Spike 2 of the kkt-pro plan (2.2, "Search limited to the org"): can a
//! search in one org be shown to read only that org's posting lists?
//!
//! The plan's pass conditions, each tested here:
//! 1. the `MATCH` expression names only tokens with the caller's prefix;
//! 2. every prefixed token's posting list holds only its partition's rows
//!    (FTS5's `fts5vocab` instance table);
//! 3. with two orgs that share many words, a search returns the same hits
//!    whether the other org holds nothing or ten thousand messages;
//! 4. a trace of the pages read shows no other org's posting pages read.
//!
//! The `MATCH` statement's virtual-machine step count is printed as a
//! regression signal only.
//!
//! Two designs are run through the same checks: the plan's, one FTS5 index
//! with every word prefixed by its partition, and one FTS5 index per
//! partition. Run with `--nocapture` to see the table of what each search
//! read.

mod corpus;
mod layout;
mod trace;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use corpus::{CROWD, Design, MAIN, OTHER};
use layout::Page;

/// One search's terms: phrases, each of one or more words.
fn queries(caller: &'static str, other: &str) -> Vec<(String, Vec<Vec<String>>)> {
    let one = |w: String| vec![vec![w]];
    vec![
        ("most common word".into(), one(corpus::shared(0))),
        ("common word".into(), one(corpus::shared(3))),
        ("mid word".into(), one(corpus::shared(60))),
        ("rare word".into(), one(corpus::shared(150))),
        ("caller's own word".into(), one(corpus::own_word(caller))),
        ("other org's own word".into(), one(corpus::own_word(other))),
        ("word nobody has".into(), one("absentword".into())),
        (
            "two words".into(),
            vec![vec![corpus::shared(2)], vec![corpus::shared(5)]],
        ),
        (
            "phrase".into(),
            vec![corpus::own(caller)[0].words[..2].to_vec()],
        ),
    ]
}

/// The shapes the crowded index is checked in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Variant {
    /// As posted, one message per transaction, with FTS5's automerge.
    AsPosted,
    /// Merged into one segment per index (`optimize`).
    Optimized,
    /// A quarter of the other org's messages deleted, leaving tombstones.
    WithDeletes,
    /// Merged, then the other org posts while the caller's org is quiet:
    /// the new segments hold only the other org's words.
    OtherPostsLast,
}

const VARIANTS: [Variant; 4] = [
    Variant::AsPosted,
    Variant::Optimized,
    Variant::WithDeletes,
    Variant::OtherPostsLast,
];

/// How many messages the other org posts last, in `OtherPostsLast`.
const LATE: usize = 40;

/// What one search read, by kind of page.
#[derive(Debug, Default, Clone)]
struct Reads {
    /// Posting pages holding only the caller's postings.
    own: usize,
    /// Posting pages holding the caller's postings and another org's.
    mixed: usize,
    /// Posting pages holding only other orgs' postings.
    foreign: usize,
    /// Shared index structure: structure record, tombstones, b-tree interiors.
    shared: usize,
    /// Everything else (the schema, `_idx`, `_config`, other tables).
    other: usize,
}

impl Reads {
    /// Pages holding any other org's postings: the plan's condition 4
    /// allows none.
    fn others_postings(&self) -> usize {
        self.mixed + self.foreign
    }
}

/// One search, in the quiet file and in the crowded one.
struct Row {
    caller: &'static str,
    variant: Variant,
    query: String,
    expected: BTreeSet<i64>,
    quiet: corpus::Searched,
    crowded: corpus::Searched,
    /// Posting pages the search read in the quiet file.
    quiet_postings: usize,
    reads: Reads,
}

/// Builds the files for `design` and runs every search in them.
fn study(design: Design, dir: &Path) -> Vec<Row> {
    trace::register();
    let mut rows = Vec::new();
    for (caller, other) in [(MAIN, OTHER), (OTHER, MAIN)] {
        let own = corpus::own(caller);
        let crowd = corpus::crowd(other, CROWD);
        let quiet = dir.join(format!("{caller}-quiet.db"));
        corpus::build(&quiet, design, &own);
        let quiet_pages = attribution(&quiet, design);
        let posted = corpus::posted(&own, &crowd);
        let base = dir.join(format!("{caller}-crowded.db"));
        corpus::build(&base, design, &posted);
        for variant in VARIANTS {
            let crowded = variant_file(design, &base, variant, other, &crowd);
            let pages = attribution(&crowded, design);
            let page_size = page_size(&crowded);
            for (query, terms) in queries(caller, other) {
                let expected = corpus::expected(&own, caller, &terms);
                let (q, quiet_read) = trace::pages_read(page_size, || {
                    corpus::search(&quiet, trace::VFS_NAME, design, caller, &terms)
                });
                let quiet_reads = classify(&quiet_read, &quiet_pages, caller);
                let (c, read) = trace::pages_read(page_size, || {
                    corpus::search(&crowded, trace::VFS_NAME, design, caller, &terms)
                });
                rows.push(Row {
                    caller,
                    variant,
                    query,
                    expected,
                    quiet: q,
                    crowded: c,
                    quiet_postings: quiet_reads.own,
                    reads: classify(&read, &pages, caller),
                });
            }
        }
    }
    print(design, &rows);
    rows
}

fn variant_file(
    design: Design,
    base: &Path,
    variant: Variant,
    other: &'static str,
    crowd: &[corpus::Message],
) -> PathBuf {
    let path = base.with_extension(format!("{variant:?}.db"));
    std::fs::copy(base, &path).expect("copy the crowded file");
    match variant {
        Variant::AsPosted => {}
        Variant::Optimized => corpus::optimize(&path, design, &[MAIN, OTHER]),
        Variant::WithDeletes => {
            let gone: Vec<i64> = crowd.iter().step_by(4).map(|m| m.rowid).collect();
            corpus::delete(&path, design, other, &gone);
        }
        Variant::OtherPostsLast => {
            corpus::optimize(&path, design, &[MAIN, OTHER]);
            corpus::append(&path, design, &late(other));
        }
    }
    path
}

/// What the other org posts last, in `OtherPostsLast`: keys after every
/// other message.
fn late(other: &'static str) -> Vec<corpus::Message> {
    corpus::crowd(other, LATE)
        .into_iter()
        .enumerate()
        .map(|(i, mut m)| {
            m.rowid = 1_000_000 + i as i64;
            m
        })
        .collect()
}

fn page_size(path: &Path) -> i64 {
    let bytes = std::fs::read(path).expect("read the file");
    match u16::from_be_bytes([bytes[16], bytes[17]]) {
        1 => 65536,
        n => i64::from(n),
    }
}

/// What every page of the file holds, for every search index in it.
fn attribution(path: &Path, design: Design) -> BTreeMap<u32, Page> {
    let conn = rusqlite::Connection::open(path).expect("open the file");
    let file = std::fs::read(path).expect("read the file");
    let mut out = BTreeMap::new();
    match design {
        Design::SharedPrefixed => {
            out.extend(layout::pages(
                &conn,
                &file,
                corpus::SHARED_INDEX,
                &corpus::partition_of,
            ));
        }
        Design::IndexPerPartition => {
            for org in [MAIN, OTHER] {
                let owner = org.to_owned();
                out.extend(layout::pages(
                    &conn,
                    &file,
                    &corpus::partition_index(org),
                    &move |_| Some(owner.clone()),
                ));
            }
        }
    }
    out
}

fn classify(read: &BTreeSet<u32>, pages: &BTreeMap<u32, Page>, caller: &str) -> Reads {
    let mut r = Reads::default();
    for page in read {
        match pages.get(page) {
            Some(Page::Postings(parts)) => {
                let has_own = parts.contains(caller);
                let has_other = parts.iter().any(|p| p != caller);
                match (has_own, has_other) {
                    (true, false) => r.own += 1,
                    (true, true) => r.mixed += 1,
                    (false, _) => r.foreign += 1,
                }
            }
            Some(Page::Shared) => r.shared += 1,
            None => r.other += 1,
        }
    }
    r
}

fn print(design: Design, rows: &[Row]) {
    eprintln!("\n{design:?}: pages read by each search in the crowded file");
    eprintln!(
        "(own/mixed/foreign: posting pages holding the caller's postings only, both, \
         or only another org's; quiet: the caller's posting pages read with the other org empty)"
    );
    eprintln!(
        "{:<10} {:<15} {:<22} {:>5} {:>5} {:>4} {:>5} {:>7} {:>6} {:>5} {:>9} {:>9}",
        "caller",
        "variant",
        "query",
        "hits",
        "quiet",
        "own",
        "mixed",
        "foreign",
        "shared",
        "other",
        "vm quiet",
        "vm crowd"
    );
    for r in rows {
        eprintln!(
            "{:<10} {:<15} {:<22} {:>5} {:>5} {:>4} {:>5} {:>7} {:>6} {:>5} {:>9} {:>9}",
            r.caller,
            format!("{:?}", r.variant),
            r.query,
            r.crowded.hits.len(),
            r.quiet_postings,
            r.reads.own,
            r.reads.mixed,
            r.reads.foreign,
            r.reads.shared,
            r.reads.other,
            r.quiet.vm_steps,
            r.crowded.vm_steps,
        );
    }
}

/// Condition 3, for any design: the hits are the corpus's, crowded or not.
fn assert_same_hits(rows: &[Row]) {
    for r in rows {
        // The trace sees the search: it read some of the caller's postings.
        assert!(
            r.reads.own + r.reads.mixed > 0,
            "{} {:?} {}: no posting page traced",
            r.caller,
            r.variant,
            r.query
        );
        assert_eq!(
            r.quiet.hits, r.expected,
            "{} {:?} {}: quiet hits",
            r.caller, r.variant, r.query
        );
        assert_eq!(
            r.crowded.hits, r.expected,
            "{} {:?} {}: crowded hits",
            r.caller, r.variant, r.query
        );
    }
}

/// Condition 1: the `MATCH` expression names only the caller's tokens,
/// whatever the words, and a word never reads as another partition.
#[test]
fn match_names_only_the_callers_tokens() {
    let tricky = [
        "hello",
        "z",
        "p",
        "pz",
        "p6f72675f6f74686572z",
        &corpus::prefixed(OTHER, "hello"),
        "0",
        "ünïcødé",
        "日本語",
    ];
    for caller in [MAIN, OTHER] {
        let terms: Vec<Vec<String>> = vec![
            tricky.iter().map(|w| (*w).to_owned()).collect(),
            vec!["single".to_owned()],
        ];
        let query = corpus::match_in(Design::SharedPrefixed, caller, &terms);
        // The query is quoted phrases of space-separated tokens; the
        // `ascii` tokenizer splits only at ASCII non-alphanumerics, and
        // words hold none.
        let tokens: Vec<&str> = query
            .split('"')
            .skip(1)
            .step_by(2)
            .flat_map(str::split_whitespace)
            .collect();
        assert_eq!(tokens.len(), tricky.len() + 1);
        for t in tokens {
            assert!(t.starts_with(&corpus::prefix(caller)), "{t} in {query}");
            assert_eq!(
                corpus::partition_of(t.as_bytes()).as_deref(),
                Some(caller),
                "{t}"
            );
            assert!(
                t.bytes()
                    .all(|b| !b.is_ascii() || b.is_ascii_alphanumeric()),
                "{t} is one ascii token"
            );
        }
    }
}

/// Every file the searches ran on, quiet and crowded, named for its caller
/// and shape, with the messages it should index: those posted, less the
/// deleted ones, plus the late ones.
fn searched_files(dir: &Path) -> Vec<(String, PathBuf, Vec<corpus::Message>)> {
    let mut out = Vec::new();
    for (caller, other) in [(MAIN, OTHER), (OTHER, MAIN)] {
        out.push((
            format!("{caller} quiet"),
            dir.join(format!("{caller}-quiet.db")),
            corpus::own(caller),
        ));
        let crowd = corpus::crowd(other, CROWD);
        for variant in VARIANTS {
            let mut messages = corpus::posted(&corpus::own(caller), &crowd);
            match variant {
                Variant::AsPosted | Variant::Optimized => {}
                Variant::WithDeletes => {
                    let gone: BTreeSet<i64> = crowd.iter().step_by(4).map(|m| m.rowid).collect();
                    messages.retain(|m| !gone.contains(&m.rowid));
                }
                Variant::OtherPostsLast => messages.extend(late(other)),
            }
            let path = dir
                .join(format!("{caller}-crowded.db"))
                .with_extension(format!("{variant:?}.db"));
            out.push((format!("{caller} {variant:?}"), path, messages));
        }
    }
    out
}

/// The plan's design: one FTS5 index, words prefixed by partition.
///
/// Conditions 1 to 3 hold. Condition 4 does not. FTS5 looks a term up in
/// every segment of the index, and in each it loads the leaf where the
/// term would sort before it can tell whether the term is there
/// (`fts5SegIterSeekInit`, `fts5LeafSeek`). Partition prefixes keep each
/// org's terms together within a segment, but a leaf at the edge of the
/// caller's terms holds another org's too, and a segment written while the
/// caller's org was quiet holds only other orgs' terms, yet is read all
/// the same. This test pins that evidence: if it ever stops holding, the
/// plan's design should be tried again.
#[test]
fn shared_prefixed_index() {
    let dir = kkt_scratch::Dir::new("spike2-shared");
    let rows = study(Design::SharedPrefixed, &dir);
    assert_same_hits(&rows);

    // Condition 2, in every file the searches ran on: each token's posting
    // list holds exactly the rows of its partition that have the word.
    for (file, path, messages) in searched_files(&dir) {
        let found = corpus::instances(&path, corpus::SHARED_INDEX);
        let wanted: BTreeSet<(String, i64)> = messages
            .iter()
            .flat_map(|m| {
                m.words
                    .iter()
                    .map(|w| (corpus::prefixed(m.org, w), m.rowid))
            })
            .collect();
        assert_eq!(found, wanted, "{file}: the index's postings");

        // The page decoder reads exactly the terms FTS5 lists, so the
        // pages it gives each partition can be trusted.
        let conn = rusqlite::Connection::open(&path).expect("open the file");
        let listed: BTreeSet<String> = found.iter().map(|(t, _)| t.clone()).collect();
        assert_eq!(
            layout::terms(&conn, corpus::SHARED_INDEX),
            listed,
            "{file}: decoded terms"
        );
    }

    // Condition 4 fails: searches read pages holding the other org's
    // postings, and where the other org posted last, pages holding only
    // its postings.
    let failing = rows
        .iter()
        .filter(|r| r.reads.others_postings() > 0)
        .count();
    eprintln!(
        "shared index: {failing} of {} searches read pages holding the other org's postings",
        rows.len()
    );
    for r in rows.iter().filter(|r| r.variant != Variant::Optimized) {
        assert!(
            r.reads.others_postings() > 0,
            "{} {:?} {}: read none of the other org's posting pages",
            r.caller,
            r.variant,
            r.query
        );
    }
    for r in rows.iter().filter(|r| r.variant == Variant::OtherPostsLast) {
        assert!(
            r.reads.foreign > 0,
            "{} {}: read no page holding only the other org's postings",
            r.caller,
            r.query
        );
    }
}

/// The alternative: one FTS5 index per partition. Every condition holds:
/// the search names only the caller's index, whose posting lists hold only
/// its rows, and no page of another org's index is read.
#[test]
fn index_per_partition() {
    let dir = kkt_scratch::Dir::new("spike2-per-partition");
    let rows = study(Design::IndexPerPartition, &dir);
    assert_same_hits(&rows);
    for r in &rows {
        assert_eq!(
            (r.reads.foreign, r.reads.mixed),
            (0, 0),
            "{} {:?} {}: another org's posting pages read",
            r.caller,
            r.variant,
            r.query
        );
    }
    // Condition 2, in every file the searches ran on: each org's index
    // holds exactly that org's rows that have each word, and nothing else.
    // A file has an index for each org with messages in it, and no other.
    for (file, path, messages) in searched_files(&dir) {
        let orgs: BTreeSet<&str> = messages.iter().map(|m| m.org).collect();
        let conn = rusqlite::Connection::open(&path).expect("open the file");
        let indexes: BTreeSet<String> = conn
            .prepare("SELECT name FROM sqlite_schema WHERE sql LIKE 'CREATE VIRTUAL TABLE%'")
            .expect("list the indexes")
            .query_map([], |r| r.get(0))
            .expect("query the schema")
            .map(|r| r.expect("an index name"))
            .collect();
        let wanted_indexes: BTreeSet<String> =
            orgs.iter().map(|o| corpus::partition_index(o)).collect();
        assert_eq!(indexes, wanted_indexes, "{file}: the indexes");
        for org in orgs {
            let found = corpus::instances(&path, &corpus::partition_index(org));
            let wanted: BTreeSet<(String, i64)> = messages
                .iter()
                .filter(|m| m.org == org)
                .flat_map(|m| m.words.iter().map(|w| (w.clone(), m.rowid)))
                .collect();
            assert_eq!(found, wanted, "{file}: {org}'s index");
        }
    }
}
