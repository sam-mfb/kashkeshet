//! The spike's data: two orgs' messages over one shared vocabulary, and
//! the two index designs it compares.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use rusqlite::{Connection, OpenFlags, params};

pub const MAIN: &str = "org_main";
pub const OTHER: &str = "org_other";

/// How many messages the caller's org holds, and how many the other org
/// holds when it is crowded.
pub const OWN_MESSAGES: usize = 400;
pub const CROWD: usize = 10_000;

/// The words both orgs use.
const SHARED_WORDS: usize = 300;

/// One message: its org, its key (the FTS5 rowid) and its words, as
/// kkt-db hands them to a backend.
#[derive(Debug, Clone)]
pub struct Message {
    pub org: &'static str,
    pub rowid: i64,
    pub words: Vec<String>,
}

/// A small deterministic generator, so every run builds the same files.
struct Draw(u64);

impl Draw {
    fn next(&mut self) -> u64 {
        // xorshift64*
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn below(&mut self, n: usize) -> usize {
        usize::try_from(self.next() % n as u64).expect("small")
    }
}

/// A word of the shared vocabulary; low numbers are common.
pub fn shared(n: usize) -> String {
    format!("common{n}")
}

/// `org`'s messages, `count` of them, with keys from `key(i)`. Each has
/// six shared words, skewed so low-numbered words are frequent, and one in
/// five has a word only its org uses (`only<org>`).
fn messages(
    org: &'static str,
    count: usize,
    seed: u64,
    key: impl Fn(usize) -> i64,
) -> Vec<Message> {
    let mut draw = Draw(seed);
    (0..count)
        .map(|i| {
            let mut words: Vec<String> = (0..6)
                .map(|_| {
                    let a = draw.below(SHARED_WORDS);
                    let b = draw.below(SHARED_WORDS);
                    shared(a * b / SHARED_WORDS)
                })
                .collect();
            if draw.below(5) == 0 {
                words.push(own_word(org));
            }
            Message {
                org,
                rowid: key(i),
                words,
            }
        })
        .collect()
}

/// The word only `org`'s messages use.
pub fn own_word(org: &str) -> String {
    format!("only{}", org.trim_start_matches("org_"))
}

/// The caller's org's messages: key `(i + 1) * 100`, the same in every
/// scenario, so their hits can be compared across scenarios.
pub fn own(org: &'static str) -> Vec<Message> {
    let seed = if org == MAIN { 7 } else { 11 };
    messages(org, OWN_MESSAGES, seed, |i| (i as i64 + 1) * 100)
}

/// The other org's messages, interleaved with `own` in key order: keys
/// between the caller's, never equal to one.
pub fn crowd(org: &'static str, count: usize) -> Vec<Message> {
    let per_gap = count.div_ceil(OWN_MESSAGES + 1);
    let seed = if org == MAIN { 13 } else { 17 };
    messages(org, count, seed, |i| {
        let gap = i / per_gap;
        let within = i % per_gap;
        (gap as i64) * 100 + 1 + within as i64
    })
}

/// Every message of both lists, in key order: the order they are posted.
pub fn posted(a: &[Message], b: &[Message]) -> Vec<Message> {
    let mut all: Vec<Message> = a.iter().chain(b).cloned().collect();
    all.sort_by_key(|m| m.rowid);
    all
}

/// The two designs the spike compares.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Design {
    /// One contentless FTS5 index, as kkt-db-sqlite makes today, with every
    /// word and term prefixed by its partition (the plan's design).
    SharedPrefixed,
    /// One contentless FTS5 index per partition, with words as today.
    IndexPerPartition,
}

/// The FTS5 table kkt-db-sqlite makes for a search index (`ddl::add_search`).
fn create_index(conn: &Connection, name: &str) {
    conn.execute_batch(&format!(
        "CREATE VIRTUAL TABLE IF NOT EXISTS \"{name}\" USING fts5(words, tokenize = 'ascii', content = '', contentless_delete = 1)"
    ))
    .expect("create the search index");
}

/// The shared design's one index.
pub const SHARED_INDEX: &str = "search_messages";

/// A partition encoded as one `ascii` token's start: `p<hex of id>z`.
pub fn prefix(org: &str) -> String {
    let hex: String = org.bytes().map(|b| format!("{b:02x}")).collect();
    format!("p{hex}z")
}

/// A word under its partition.
pub fn prefixed(org: &str, word: &str) -> String {
    format!("{}{word}", prefix(org))
}

/// The partition a token names, if it starts with one.
pub fn partition_of(token: &[u8]) -> Option<String> {
    let rest = token.strip_prefix(b"p")?;
    let end = rest.iter().position(|&b| b == b'z')?;
    let hex = &rest[..end];
    if hex.len() % 2 != 0 || !hex.iter().all(u8::is_ascii_hexdigit) {
        return None;
    }
    let bytes: Option<Vec<u8>> = hex
        .chunks(2)
        .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok())
        .collect();
    String::from_utf8(bytes?).ok()
}

/// The per-partition design's index for `org`.
pub fn partition_index(org: &str) -> String {
    format!("search_messages_{}", prefix(org))
}

/// The FTS5 query for `terms` (each a phrase of words) in `org`: kkt-db-
/// sqlite's `match_query`, with every word under the partition in the
/// shared design.
pub fn match_in(design: Design, org: &str, terms: &[Vec<String>]) -> String {
    terms
        .iter()
        .map(|words| {
            let words: Vec<String> = words
                .iter()
                .map(|w| match design {
                    Design::SharedPrefixed => prefixed(org, w),
                    Design::IndexPerPartition => w.clone(),
                })
                .collect();
            format!("\"{}\"", words.join(" "))
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// The index a search in `org` reads.
pub fn index_for(design: Design, org: &str) -> String {
    match design {
        Design::SharedPrefixed => SHARED_INDEX.to_owned(),
        Design::IndexPerPartition => partition_index(org),
    }
}

/// Builds a database file at `path` holding `messages`, each inserted in a
/// transaction of its own, as kkt posts them, so FTS5 makes and merges
/// segments as it would in use.
pub fn build(path: &Path, design: Design, messages: &[Message]) {
    let conn = Connection::open(path).expect("open the file to build");
    conn.execute_batch("PRAGMA journal_mode = DELETE; PRAGMA synchronous = OFF;")
        .expect("pragmas");
    // `IF NOT EXISTS` makes this safe on a file that has the index already.
    let mut made = BTreeSet::new();
    for m in messages {
        let index = index_for(design, m.org);
        if made.insert(index.clone()) {
            create_index(&conn, &index);
        }
        let text = match design {
            Design::SharedPrefixed => m
                .words
                .iter()
                .map(|w| prefixed(m.org, w))
                .collect::<Vec<_>>()
                .join(" "),
            Design::IndexPerPartition => m.words.join(" "),
        };
        conn.execute(
            &format!("INSERT INTO \"{index}\"(rowid, words) VALUES (?1, ?2)"),
            params![m.rowid, text],
        )
        .expect("index a message");
    }
}

/// Adds `messages` to an existing file, each in its own transaction.
pub fn append(path: &Path, design: Design, messages: &[Message]) {
    build(path, design, messages);
}

/// Removes `rowids` of `org` from the index, each in its own transaction.
pub fn delete(path: &Path, design: Design, org: &str, rowids: &[i64]) {
    let conn = Connection::open(path).expect("open the file");
    conn.execute_batch("PRAGMA synchronous = OFF;")
        .expect("pragmas");
    let index = index_for(design, org);
    for id in rowids {
        conn.execute(&format!("DELETE FROM \"{index}\" WHERE rowid = ?1"), [id])
            .expect("delete a message");
    }
}

/// Merges every segment of every index into one (FTS5's `optimize`).
pub fn optimize(path: &Path, design: Design, orgs: &[&str]) {
    let conn = Connection::open(path).expect("open the file");
    let indexes: BTreeSet<String> = orgs.iter().map(|o| index_for(design, o)).collect();
    for index in indexes {
        conn.execute(
            &format!("INSERT INTO \"{index}\"(\"{index}\") VALUES ('optimize')"),
            [],
        )
        .expect("optimize");
    }
}

/// What one search did.
#[derive(Debug, Clone)]
pub struct Searched {
    pub hits: BTreeSet<i64>,
    pub vm_steps: i32,
}

/// Searches `terms` as `org` on a fresh read-only connection through
/// `vfs`, so its page cache starts empty. A partition with no index of its
/// own (per-partition design) has no hits and reads nothing.
pub fn search(
    path: &Path,
    vfs: &str,
    design: Design,
    org: &str,
    terms: &[Vec<String>],
) -> Searched {
    let conn = Connection::open_with_flags_and_vfs(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        vfs,
    )
    .expect("open read-only");
    let index = index_for(design, org);
    let exists: bool = conn
        .query_row(
            "SELECT count(*) > 0 FROM sqlite_schema WHERE name = ?1",
            [&index],
            |r| r.get(0),
        )
        .expect("look for the index");
    if !exists {
        return Searched {
            hits: BTreeSet::new(),
            vm_steps: 0,
        };
    }
    let mut stmt = conn
        .prepare(&format!(
            "SELECT rowid FROM \"{index}\" WHERE \"{index}\" MATCH ?1"
        ))
        .expect("prepare the search");
    let hits = stmt
        .query_map([match_in(design, org, terms)], |r| r.get(0))
        .expect("search")
        .map(|r| r.expect("a hit"))
        .collect();
    let vm_steps = stmt.get_status(rusqlite::StatementStatus::VmStep);
    Searched { hits, vm_steps }
}

/// The messages whose words hold every term as a phrase, by the corpus.
pub fn expected(messages: &[Message], org: &str, terms: &[Vec<String>]) -> BTreeSet<i64> {
    messages
        .iter()
        .filter(|m| m.org == org)
        .filter(|m| {
            terms.iter().all(|phrase| {
                m.words
                    .windows(phrase.len())
                    .any(|w| w == phrase.as_slice())
            })
        })
        .map(|m| m.rowid)
        .collect()
}

/// Every (term, rowid) FTS5's `fts5vocab` instance table lists for `index`.
pub fn instances(path: &Path, index: &str) -> BTreeSet<(String, i64)> {
    let conn = Connection::open(path).expect("open the file");
    conn.execute_batch(&format!(
        "CREATE VIRTUAL TABLE temp.vocab USING fts5vocab(main, \"{index}\", instance)"
    ))
    .expect("the vocab table");
    let mut stmt = conn
        .prepare("SELECT term, doc FROM temp.vocab")
        .expect("read the vocab table");
    stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .expect("query vocab")
        .map(|r| r.expect("an instance"))
        .collect()
}

/// The partition each key belongs to, by the corpus.
pub fn owners(messages: &[Message]) -> BTreeMap<i64, &'static str> {
    messages.iter().map(|m| (m.rowid, m.org)).collect()
}
