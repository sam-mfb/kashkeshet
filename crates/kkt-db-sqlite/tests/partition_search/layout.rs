//! What each page of a database file holds, for one FTS5 index: which of
//! its `_data` rows are on the page, and, for the rows that hold posting
//! lists, the partitions of the terms whose postings they hold.
//!
//! It reads the file in SQLite's documented format (the table b-tree of
//! `<index>_data`, with overflow chains) and FTS5's leaf format, as
//! `fts5_index.c` describes it: a 4-byte header (the offset of the first
//! rowid, the offset of the page index), terms with prefix compression
//! (the first term on each leaf whole), and a page index of term offsets.

use std::collections::{BTreeMap, BTreeSet};

use rusqlite::{Connection, OptionalExtension};

/// What a page of the file holds, as far as one FTS5 index is concerned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Page {
    /// Part of a posting list: a segment leaf or a doclist index, or an
    /// overflow page of one. The partitions whose terms' postings it holds.
    Postings(BTreeSet<String>),
    /// Shared index structure: the structure and averages records, the
    /// tombstone pages, and the `_data` b-tree's interior pages.
    Shared,
}

/// The pages of `index`'s `_data` table, by page number. Pages not listed
/// hold none of it: other tables, the `_idx` b-tree, the schema. `partition_of` names a term's partition, from the
/// token after FTS5's index byte, or `None` for a term with no partition.
pub fn pages(
    conn: &Connection,
    file: &[u8],
    index: &str,
    partition_of: &dyn Fn(&[u8]) -> Option<String>,
) -> BTreeMap<u32, Page> {
    let root: Option<u32> = conn
        .query_row(
            "SELECT rootpage FROM sqlite_schema WHERE name = ?1",
            [format!("{index}_data")],
            |r| r.get(0),
        )
        .optional()
        .expect("look for the _data table");
    let Some(root) = root else {
        // No such index in this file: none of its pages.
        return BTreeMap::new();
    };
    let db = File::new(file);
    let mut rows_on: BTreeMap<u32, Vec<i64>> = BTreeMap::new();
    let mut interior = BTreeSet::new();
    db.walk(root, &mut rows_on, &mut interior);

    let blocks = blocks(conn, index);
    let owners = owners(&blocks, partition_of);

    let mut out = BTreeMap::new();
    for page in interior {
        out.insert(page, Page::Shared);
    }
    for (page, rowids) in rows_on {
        let mut parts = BTreeSet::new();
        let mut postings = false;
        for id in rowids {
            if let Some(p) = owners.get(&id) {
                postings = true;
                parts.extend(p.iter().cloned());
            }
        }
        out.insert(
            page,
            if postings {
                Page::Postings(parts)
            } else {
                Page::Shared
            },
        );
    }
    out
}

/// Every term on every leaf of `index`, as the decoder reads them, without
/// FTS5's index byte: a check of the decoder against `fts5vocab`.
pub fn terms(conn: &Connection, index: &str) -> BTreeSet<String> {
    blocks(conn, index)
        .iter()
        .filter(|(id, _)| matches!(block(**id), Block::Leaf { .. }))
        .flat_map(|(_, data)| Leaf::decode(data).terms)
        .map(|t| String::from_utf8(t[1..].to_vec()).expect("a term is text"))
        .collect()
}

/// Every row of `index`'s `_data` table.
fn blocks(conn: &Connection, index: &str) -> BTreeMap<i64, Vec<u8>> {
    let mut stmt = conn
        .prepare(&format!("SELECT id, block FROM \"{index}_data\""))
        .expect("read _data");
    stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .expect("query _data")
        .map(|r| r.expect("a _data row"))
        .collect()
}

/// What an FTS5 `_data` rowid names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Block {
    Leaf {
        segment: i64,
        page: i64,
    },
    DoclistIndex {
        segment: i64,
        page: i64,
    },
    /// The structure and averages records, and tombstone pages.
    Shared,
}

fn block(rowid: i64) -> Block {
    // fts5_dri: segid << 37 | dlidx << 36 | height << 31 | pgno.
    let segment = rowid >> 37;
    let dlidx = (rowid >> 36) & 1;
    let page = rowid & 0x7fff_ffff;
    if segment == 0 || segment >= 1 << 16 {
        Block::Shared
    } else if dlidx == 1 {
        Block::DoclistIndex { segment, page }
    } else {
        Block::Leaf { segment, page }
    }
}

/// For every posting row (leaf or doclist index), the partitions of the
/// terms whose postings it holds.
fn owners(
    blocks: &BTreeMap<i64, Vec<u8>>,
    partition_of: &dyn Fn(&[u8]) -> Option<String>,
) -> BTreeMap<i64, BTreeSet<String>> {
    let part = |term: &[u8]| partition_of(&term[1..]).unwrap_or_else(|| "(none)".to_owned());
    let mut leaves: BTreeMap<i64, BTreeMap<i64, (i64, &[u8])>> = BTreeMap::new();
    let mut dlidx = Vec::new();
    for (&id, data) in blocks {
        match block(id) {
            Block::Leaf { segment, page } => {
                leaves.entry(segment).or_default().insert(page, (id, data));
            }
            Block::DoclistIndex { segment, page } => dlidx.push((id, segment, page)),
            Block::Shared => {}
        }
    }
    let mut out = BTreeMap::new();
    // The last term starting on each leaf, which owns a doclist index there.
    let mut last_term: BTreeMap<(i64, i64), Vec<u8>> = BTreeMap::new();
    for (segment, pages) in &leaves {
        let mut carried: Option<Vec<u8>> = None;
        for (&page, &(id, data)) in pages {
            let leaf = Leaf::decode(data);
            let mut parts = BTreeSet::new();
            let first = leaf.term_offsets.first().copied().unwrap_or(leaf.size);
            if first > 4 {
                // Bytes before the first term continue the last leaf's doclist.
                let term = carried.as_ref().expect("a doclist continued from a term");
                parts.insert(part(term));
            }
            for term in &leaf.terms {
                parts.insert(part(term));
            }
            if let Some(t) = leaf.terms.last() {
                last_term.insert((*segment, page), t.clone());
                carried = Some(t.clone());
            }
            out.insert(id, parts);
        }
    }
    for (id, segment, page) in dlidx {
        let term = last_term
            .get(&(segment, page))
            .expect("a doclist index's leaf starts a term");
        out.insert(id, BTreeSet::from([part(term)]));
    }
    out
}

/// A leaf's terms, in full, in order.
struct Leaf {
    /// Where the page index starts: the end of the terms and doclists.
    size: usize,
    term_offsets: Vec<usize>,
    terms: Vec<Vec<u8>>,
}

impl Leaf {
    fn decode(a: &[u8]) -> Leaf {
        let size = usize::from(u16::from_be_bytes([a[2], a[3]]));
        let mut offsets = Vec::new();
        let mut at = size;
        let mut off = 0;
        while at < a.len() {
            let (delta, n) = varint(&a[at..]);
            at += n;
            off += usize::try_from(delta).expect("offset");
            offsets.push(off);
        }
        let mut terms: Vec<Vec<u8>> = Vec::new();
        for (i, &o) in offsets.iter().enumerate() {
            let mut at = o;
            let keep = if i == 0 {
                0
            } else {
                let (k, n) = varint(&a[at..]);
                at += n;
                usize::try_from(k).expect("prefix")
            };
            let (new, n) = varint(&a[at..]);
            at += n;
            let new = usize::try_from(new).expect("suffix");
            let mut term = terms.last().map(|t| t[..keep].to_vec()).unwrap_or_default();
            term.extend_from_slice(&a[at..at + new]);
            terms.push(term);
        }
        Leaf {
            size,
            term_offsets: offsets,
            terms,
        }
    }
}

/// SQLite's variable-length integer.
fn varint(a: &[u8]) -> (u64, usize) {
    let mut v: u64 = 0;
    for (i, &b) in a.iter().enumerate().take(9) {
        if i == 8 {
            return ((v << 8) | u64::from(b), 9);
        }
        v = (v << 7) | u64::from(b & 0x7f);
        if b & 0x80 == 0 {
            return (v, i + 1);
        }
    }
    panic!("varint runs past the buffer")
}

/// A database file's bytes, read as SQLite's file format.
struct File<'a> {
    bytes: &'a [u8],
    page_size: usize,
    usable: usize,
}

impl<'a> File<'a> {
    fn new(bytes: &'a [u8]) -> File<'a> {
        let raw = usize::from(u16::from_be_bytes([bytes[16], bytes[17]]));
        let page_size = if raw == 1 { 65536 } else { raw };
        let usable = page_size - usize::from(bytes[20]);
        File {
            bytes,
            page_size,
            usable,
        }
    }

    fn page(&self, n: u32) -> &'a [u8] {
        let start = (n as usize - 1) * self.page_size;
        &self.bytes[start..start + self.page_size]
    }

    /// Walks a table b-tree, noting each row's pages (its leaf and its
    /// overflow pages) and the interior pages.
    fn walk(&self, n: u32, rows_on: &mut BTreeMap<u32, Vec<i64>>, interior: &mut BTreeSet<u32>) {
        let p = self.page(n);
        let h = if n == 1 { 100 } else { 0 };
        let cells = usize::from(u16::from_be_bytes([p[h + 3], p[h + 4]]));
        match p[h] {
            0x05 => {
                interior.insert(n);
                for i in 0..cells {
                    let c = cell_at(p, h + 12 + 2 * i);
                    self.walk(be32(&p[c..]), rows_on, interior);
                }
                self.walk(be32(&p[h + 8..]), rows_on, interior);
            }
            0x0d => {
                for i in 0..cells {
                    let mut c = cell_at(p, h + 8 + 2 * i);
                    let (size, k) = varint(&p[c..]);
                    c += k;
                    let (rowid, k) = varint(&p[c..]);
                    c += k;
                    let rowid = rowid as i64;
                    rows_on.entry(n).or_default().push(rowid);
                    let size = usize::try_from(size).expect("payload size");
                    let local = self.local(size);
                    if size > local {
                        let mut next = be32(&p[c + local..]);
                        while next != 0 {
                            rows_on.entry(next).or_default().push(rowid);
                            next = be32(self.page(next));
                        }
                    }
                }
            }
            other => panic!("page {n} is not a table b-tree page: {other:#x}"),
        }
    }

    /// How much of a table leaf cell's payload is on the leaf itself.
    fn local(&self, p: usize) -> usize {
        let u = self.usable;
        let x = u - 35;
        if p <= x {
            return p;
        }
        let m = ((u - 12) * 32 / 255) - 23;
        let k = m + ((p - m) % (u - 4));
        if k <= x { k } else { m }
    }
}

fn cell_at(p: &[u8], at: usize) -> usize {
    usize::from(u16::from_be_bytes([p[at], p[at + 1]]))
}

fn be32(a: &[u8]) -> u32 {
    u32::from_be_bytes([a[0], a[1], a[2], a[3]])
}
