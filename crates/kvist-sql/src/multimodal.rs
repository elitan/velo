//! Multi-modal CoW storage engines sharing the exact same 4KB versioned pages:
//! 1. Binary JSONB operators (`->`, `->>`, `@>`) + **CoW GIN inverted path index** (`\x06gin/...`)
//! 2. **BM25 Full-Text Search** inverted index (`\x04fts/...`)
//! 3. **SIMD Binary HNSW** approximate nearest-neighbor Vector Search (`\x05vec/...`, ARM NEON / unrolled SIMD)
//!
//! Because every GIN posting list, BM25 term, and HNSW edge lives in `kvist-store`,
//! all JSONB, BM25, and HNSW indexes branch, time-travel, and diff in <2 µs!

mod hnsw;

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use kvist_store::page::MAX_KEY_LEN;
use kvist_store::wal::KvOp;
use kvist_store::{WriteBatch, next_prefix};
use serde::{Deserialize, Serialize};

pub use hnsw::*;

use crate::ast::BinaryOp;
use crate::catalog::{KvView, PREFIX_FTS, split_db_namespace};
use crate::error::{SqlError, SqlResult};
use crate::format::{cmp_jsonb, whole_number};
use crate::trgm::{self, Trigram};
use crate::tsearch::{self, TsQuery, TsVector};
use crate::types::Value;

pub const PREFIX_GIN: u8 = 0x06;

// ============================================================================
// 1. JSONB Operators & CoW GIN Inverted Path Index
// ============================================================================

pub fn jsonb_get(val: &serde_json::Value, key: &Value) -> Option<serde_json::Value> {
    match (val, key) {
        (serde_json::Value::Object(map), Value::Text(k)) => map.get(k).cloned(),
        (serde_json::Value::Array(arr), Value::Int64(idx)) => {
            let len = arr.len() as i64;
            let i = if *idx < 0 { len + *idx } else { *idx };
            if i >= 0 && (i as usize) < arr.len() {
                Some(arr[i as usize].clone())
            } else {
                None
            }
        }
        _ => None,
    }
}

/// `haystack @> needle`. An array also contains a bare scalar, but only at the top level.
pub fn jsonb_contains(haystack: &serde_json::Value, needle: &serde_json::Value) -> bool {
    match (haystack, needle) {
        (serde_json::Value::Array(h), n) if !n.is_array() && !n.is_object() => {
            h.iter().any(|hv| cmp_jsonb(hv, n).is_eq())
        }
        _ => contains_nested(haystack, needle),
    }
}

fn contains_nested(haystack: &serde_json::Value, needle: &serde_json::Value) -> bool {
    match (haystack, needle) {
        (serde_json::Value::Object(h), serde_json::Value::Object(n)) => n
            .iter()
            .all(|(k, nv)| h.get(k).is_some_and(|hv| contains_nested(hv, nv))),
        (serde_json::Value::Array(h), serde_json::Value::Array(n)) => n
            .iter()
            .all(|nv| h.iter().any(|hv| contains_nested(hv, nv))),
        _ => cmp_jsonb(haystack, needle).is_eq(),
    }
}

/// The tokens that older versions used for the same value: they told `1.0` from `1`.
fn old_gin_tokens(token: &str) -> Vec<String> {
    let Some((path, value)) = token.rsplit_once('=') else {
        return Vec::new();
    };
    let Ok(whole) = value.parse::<i128>() else {
        return Vec::new();
    };
    if whole == 0 {
        return vec![format!("{path}=0.0"), format!("{path}=-0.0")];
    }
    // Several integers can have the same float, but only one of them equals it.
    let float = serde_json::Value::from(whole as f64);
    let same = |n: &serde_json::Number| whole_number(n).is_some_and(|n| n.to_string() == value);
    match &float {
        serde_json::Value::Number(n) if same(n) => vec![format!("{path}={float}")],
        _ => Vec::new(),
    }
}

/// Extract leaf `(path, value)` tokens from a JSONB value for CoW GIN indexing.
pub fn extract_gin_tokens(val: &serde_json::Value, prefix: &str, out: &mut Vec<String>) {
    match val {
        serde_json::Value::Object(map) => {
            for (k, v) in map {
                let p = if prefix.is_empty() {
                    k.clone()
                } else {
                    format!("{prefix}.{k}")
                };
                extract_gin_tokens(v, &p, out);
            }
        }
        serde_json::Value::Array(arr) => {
            for v in arr {
                let p = if prefix.is_empty() {
                    "[]".into()
                } else {
                    format!("{prefix}[]")
                };
                extract_gin_tokens(v, &p, out);
            }
        }
        // `1.0` equals `1`, so both need the same token.
        serde_json::Value::Number(n) => {
            let n = whole_number(n).unwrap_or_else(|| n.clone());
            out.push(format!("{prefix}={n}"));
        }
        primitive => {
            out.push(format!("{prefix}={primitive}"));
        }
    }
}

pub fn gin_index_prefix(table_id: u32, index_id: u32) -> Vec<u8> {
    let mut k = Vec::with_capacity(9);
    k.push(PREFIX_GIN);
    k.extend_from_slice(&table_id.to_be_bytes());
    k.extend_from_slice(&index_id.to_be_bytes());
    k
}

fn gin_token_prefix(table_id: u32, index_id: u32, token: &str) -> Vec<u8> {
    let mut k = Vec::with_capacity(10 + token.len());
    k.push(PREFIX_GIN);
    k.extend_from_slice(&table_id.to_be_bytes());
    k.extend_from_slice(&index_id.to_be_bytes());
    k.extend_from_slice(token.as_bytes());
    k.push(0x00);
    k
}

fn gin_posting_key(table_id: u32, index_id: u32, token: &str, row_key: &[u8]) -> Vec<u8> {
    let mut k = gin_token_prefix(table_id, index_id, token);
    k.extend_from_slice(row_key);
    k
}

pub fn gin_insert_doc(
    batch: &mut WriteBatch,
    table_id: u32,
    index_id: u32,
    row_key: &[u8],
    doc: &serde_json::Value,
) {
    let mut tokens = Vec::new();
    extract_gin_tokens(doc, "", &mut tokens);
    let indexed: BTreeSet<&str> = tokens.iter().map(|t| indexed_part(t)).collect();
    for tok in indexed {
        batch.put(
            gin_posting_key(table_id, index_id, tok, row_key),
            Vec::new(),
        );
    }
}

pub fn gin_delete_doc(
    batch: &mut WriteBatch,
    table_id: u32,
    index_id: u32,
    row_key: &[u8],
    old_doc: &serde_json::Value,
) {
    let mut tokens = Vec::new();
    extract_gin_tokens(old_doc, "", &mut tokens);
    let indexed: BTreeSet<String> = tokens.iter().flat_map(|t| stored_gin_tokens(t)).collect();
    for tok in indexed {
        let key = gin_posting_key(table_id, index_id, &tok, row_key);
        // Longer keys were never stored.
        if key.len() <= MAX_KEY_LEN {
            batch.delete(key);
        }
    }
}

/// Every form that a token can have in an index: this version cuts long ones off.
fn stored_gin_tokens(token: &str) -> Vec<String> {
    let mut out = vec![indexed_part(token).to_string()];
    let old = std::iter::once(token.to_string()).chain(old_gin_tokens(token));
    out.extend(old.filter(|t| *t != out[0]).collect::<Vec<_>>());
    out
}

/// Accelerated GIN index lookup for `meta @> needle`: intersects posting lists for all leaf paths!
pub fn gin_search_contains<V: KvView + ?Sized>(
    view: &V,
    table_id: u32,
    index_id: u32,
    needle: &serde_json::Value,
) -> SqlResult<Option<Vec<Vec<u8>>>> {
    let mut tokens = Vec::new();
    extract_gin_tokens(needle, "", &mut tokens);
    tokens.sort();
    tokens.dedup();
    // A bare scalar can also be an item of an array, which has another token.
    if tokens.is_empty() || !(needle.is_array() || needle.is_object()) {
        return Ok(None);
    }

    let mut intersection: Option<HashSet<Vec<u8>>> = None;
    for tok in tokens {
        let mut set = HashSet::new();
        for tok in stored_gin_tokens(&tok) {
            let pref = gin_token_prefix(table_id, index_id, &tok);
            if pref.len() > MAX_KEY_LEN {
                continue;
            }
            let keys = view.kv_scan_prefix(&pref)?.into_iter().map(|(k, _)| k);
            set.extend(
                keys.filter_map(|k| Some(k[pref.len()..].to_vec()).filter(|k| !k.is_empty())),
            );
        }
        intersection = Some(match intersection {
            None => set,
            Some(prev) => prev.intersection(&set).cloned().collect(),
        });
        if intersection.as_ref().is_some_and(|s| s.is_empty()) {
            return Ok(Some(Vec::new()));
        }
    }
    let mut out: Vec<Vec<u8>> = intersection.unwrap_or_default().into_iter().collect();
    out.sort();
    Ok(Some(out))
}

/// Longest part of a word or JSON token that index keys hold. Those that only differ after it share
/// postings.
const MAX_INDEXED_WORD: usize = 512;

fn indexed_part(word: &str) -> &str {
    &word[..word.floor_char_boundary(MAX_INDEXED_WORD)]
}

pub fn gin_insert_lexemes(
    batch: &mut WriteBatch,
    table_id: u32,
    index_id: u32,
    row_key: &[u8],
    vector: &TsVector,
) {
    for lexeme in vector.lexemes() {
        let word = indexed_part(&lexeme.word);
        batch.put(
            gin_posting_key(table_id, index_id, word, row_key),
            Vec::new(),
        );
    }
}

pub fn gin_delete_lexemes(
    batch: &mut WriteBatch,
    table_id: u32,
    index_id: u32,
    row_key: &[u8],
    vector: &TsVector,
) {
    for lexeme in vector.lexemes() {
        let word = indexed_part(&lexeme.word);
        batch.delete(gin_posting_key(table_id, index_id, word, row_key));
    }
}

/// Keys of all rows that may match a text search query, in order. Positions and weights are not
/// indexed, so the rows must be checked again. `None` means that any row may match.
pub fn gin_search_tsquery<V: KvView + ?Sized>(
    view: &V,
    table_id: u32,
    index_id: u32,
    query: &TsQuery,
) -> SqlResult<Option<Vec<Vec<u8>>>> {
    let Some(root) = query.root() else {
        return Ok(Some(Vec::new()));
    };
    let prefix = gin_index_prefix(table_id, index_id);
    let candidates = tsquery_candidates(view, &prefix, root)?;
    Ok(candidates.map(|keys| keys.into_iter().collect()))
}

fn tsquery_candidates<V: KvView + ?Sized>(
    view: &V,
    index_prefix: &[u8],
    node: &tsearch::Node,
) -> SqlResult<Option<BTreeSet<Vec<u8>>>> {
    let all_of = |nodes: &mut dyn Iterator<Item = &tsearch::Node>| -> SqlResult<_> {
        let mut found: Option<BTreeSet<Vec<u8>>> = None;
        for node in nodes {
            if let Some(keys) = tsquery_candidates(view, index_prefix, node)? {
                found = Some(match found {
                    None => keys,
                    Some(found) => found.intersection(&keys).cloned().collect(),
                });
                if found.as_ref().is_some_and(BTreeSet::is_empty) {
                    break;
                }
            }
        }
        Ok(found)
    };
    match node {
        tsearch::Node::Term(term) => {
            let mut prefix = [index_prefix, indexed_part(&term.word).as_bytes()].concat();
            if !term.prefix {
                prefix.push(0x00);
            }
            // The row key follows the zero byte that ends the word.
            let row_key = |key: &[u8]| {
                let word = &key[index_prefix.len()..];
                let end = word.iter().position(|b| *b == 0x00)?;
                Some(word[end + 1..].to_vec())
            };
            let postings = view.kv_scan_prefix(&prefix)?;
            Ok(Some(
                postings
                    .iter()
                    .filter_map(|(key, _)| row_key(key))
                    .collect(),
            ))
        }
        tsearch::Node::Not(_) => Ok(None),
        tsearch::Node::And(nodes) => all_of(&mut nodes.iter()),
        tsearch::Node::Phrase(first, rest) => {
            // `!a <-> b` still needs `b`.
            all_of(&mut std::iter::once(&**first).chain(rest.iter().map(|(_, node)| node)))
        }
        tsearch::Node::Or(nodes) => {
            let mut found = BTreeSet::new();
            for node in nodes {
                match tsquery_candidates(view, index_prefix, node)? {
                    Some(keys) => found.extend(keys),
                    None => return Ok(None),
                }
            }
            Ok(Some(found))
        }
    }
}

/// What rows need to have in a trigram index to match a condition.
pub enum TrigramSearch {
    All(Vec<Trigram>),
    /// At least this many of them, and more than none.
    Some(Vec<Trigram>, usize),
}

/// Comes before the row key for a trigram of the column or expression at `position`. No word and
/// no JSON token starts with this byte, so a GIN index can hold all of them.
fn trigram_prefix(table_id: u32, index_id: u32, position: u8, trigram: Trigram) -> Vec<u8> {
    let mut k = gin_index_prefix(table_id, index_id);
    k.extend_from_slice(&[0xff, position]);
    k.extend_from_slice(&trigram);
    k
}

/// The index entries for the trigrams of a text.
pub fn trigram_keys(
    table_id: u32,
    index_id: u32,
    position: u8,
    row_key: &[u8],
    text: &str,
) -> impl Iterator<Item = Vec<u8>> {
    trgm::trigrams(text).into_iter().map(move |t| {
        let mut k = trigram_prefix(table_id, index_id, position, t);
        k.extend_from_slice(row_key);
        k
    })
}

/// Keys of all rows that may match, in order. They must be checked again.
pub fn gin_search_trigrams<V: KvView + ?Sized>(
    view: &V,
    table_id: u32,
    index_id: u32,
    position: u8,
    search: &TrigramSearch,
) -> SqlResult<Vec<Vec<u8>>> {
    /// Reading the rows is then cheaper than looking up more trigrams.
    const FEW_ROWS: usize = 16;

    let rows_with = |t: Trigram| -> SqlResult<Vec<Vec<u8>>> {
        let prefix = trigram_prefix(table_id, index_id, position, t);
        let entries = view.kv_scan_prefix(&prefix)?;
        Ok((entries.iter())
            .map(|(k, _)| k[prefix.len()..].to_vec())
            .collect())
    };
    match search {
        TrigramSearch::All(trigrams) => {
            let mut found: Option<Vec<Vec<u8>>> = None;
            for t in trigrams {
                if found.as_ref().is_some_and(|f| f.len() <= FEW_ROWS) {
                    break;
                }
                let rows = rows_with(*t)?;
                found = Some(match found {
                    None => rows,
                    // Both are sorted.
                    Some(mut found) => {
                        found.retain(|k| rows.binary_search(k).is_ok());
                        found
                    }
                });
            }
            Ok(found.unwrap_or_default())
        }
        TrigramSearch::Some(trigrams, needed) => {
            let mut counts: BTreeMap<Vec<u8>, usize> = BTreeMap::new();
            for t in trigrams {
                for row in rows_with(*t)? {
                    *counts.entry(row).or_default() += 1;
                }
            }
            counts.retain(|_, n| *n >= *needed);
            Ok(counts.into_keys().collect())
        }
    }
}

// ============================================================================
// 2. CoW BM25 Full-Text Search Inverted Index
// ============================================================================

pub fn tokenize_fts(text: &str) -> Vec<String> {
    let mut terms = Vec::new();
    let mut cur = String::new();
    for ch in text.chars() {
        if ch.is_alphanumeric() {
            for lc in ch.to_lowercase() {
                cur.push(lc);
            }
        } else if !cur.is_empty() {
            if cur.len() >= 2 {
                terms.push(std::mem::take(&mut cur));
            } else {
                cur.clear();
            }
        }
    }
    if cur.len() >= 2 {
        terms.push(cur);
    }
    terms
}

fn fts_posting_key(table_id: u32, index_id: u32, term: &str, row_key: &[u8]) -> Vec<u8> {
    let mut k = Vec::with_capacity(10 + term.len() + row_key.len());
    k.push(PREFIX_FTS);
    k.extend_from_slice(&table_id.to_be_bytes());
    k.extend_from_slice(&index_id.to_be_bytes());
    k.push(b'P');
    k.extend_from_slice(term.as_bytes());
    k.push(0x00);
    k.extend_from_slice(row_key);
    k
}

fn fts_term_prefix(table_id: u32, index_id: u32, term: &str) -> Vec<u8> {
    let mut k = Vec::with_capacity(10 + term.len());
    k.push(PREFIX_FTS);
    k.extend_from_slice(&table_id.to_be_bytes());
    k.extend_from_slice(&index_id.to_be_bytes());
    k.push(b'P');
    k.extend_from_slice(term.as_bytes());
    k.push(0x00);
    k
}

fn fts_doclen_key(table_id: u32, index_id: u32, row_key: &[u8]) -> Vec<u8> {
    let mut k = Vec::with_capacity(10 + row_key.len());
    k.push(PREFIX_FTS);
    k.extend_from_slice(&table_id.to_be_bytes());
    k.extend_from_slice(&index_id.to_be_bytes());
    k.push(b'D');
    k.extend_from_slice(row_key);
    k
}

pub fn fts_index_prefix(table_id: u32, index_id: u32) -> Vec<u8> {
    let mut k = Vec::with_capacity(9);
    k.push(PREFIX_FTS);
    k.extend_from_slice(&table_id.to_be_bytes());
    k.extend_from_slice(&index_id.to_be_bytes());
    k
}

/// Corpus totals BM25 needs. Kept in one entry per index, which every commit brings up to date.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FtsStats {
    pub docs: u64,
    pub total_len: u64,
}

impl FtsStats {
    fn encode(self) -> Vec<u8> {
        [self.docs.to_le_bytes(), self.total_len.to_le_bytes()].concat()
    }

    fn decode(raw: &[u8]) -> SqlResult<Self> {
        let ([docs, total_len], []) = raw.as_chunks::<8>() else {
            return Err(SqlError::internal("corrupt full-text index totals"));
        };
        Ok(Self {
            docs: u64::from_le_bytes(*docs),
            total_len: u64::from_le_bytes(*total_len),
        })
    }

    /// Reads the totals of the index whose keys start with `index_prefix`.
    fn load<V: KvView + ?Sized>(view: &V, index_prefix: &[u8]) -> SqlResult<Self> {
        if let Some(raw) = view.kv_get(&[index_prefix, b"S"].concat())? {
            return Self::decode(&raw);
        }
        // Empty, or written before totals were kept. The next change to the index adds them.
        let mut stats = Self::default();
        for (_, raw) in view.kv_scan_prefix(&[index_prefix, b"D"].concat())? {
            stats.docs += 1;
            stats.total_len += doc_len(&raw)?;
        }
        Ok(stats)
    }
}

/// Totals of a BM25 index.
pub fn fts_stats<V: KvView + ?Sized>(
    view: &V,
    table_id: u32,
    index_id: u32,
) -> SqlResult<FtsStats> {
    FtsStats::load(view, &fts_index_prefix(table_id, index_id))
}

fn doc_len(raw: &[u8]) -> SqlResult<u64> {
    let raw = (raw.first_chunk())
        .ok_or_else(|| SqlError::internal("corrupt full-text document length"))?;
    Ok(u64::from(u32::from_le_bytes(*raw)))
}

/// The index a full-text key belongs to, as a key prefix, and the kind of entry it is. Keys
/// include the database prefix.
fn split_fts_key(key: &[u8]) -> Option<(&[u8], u8)> {
    let (database, rest) = split_db_namespace(key);
    let kind = *rest.get(9)?;
    (rest[0] == PREFIX_FTS).then(|| (&key[..database.len() + 9], kind))
}

/// The prefix of the document lengths that the totals in `key` sum up, if `key` holds totals.
pub(crate) fn fts_docs_of_totals(key: &[u8]) -> Option<Vec<u8>> {
    match split_fts_key(key)? {
        (index, b'S') if key.len() == index.len() + 1 => Some([index, b"D"].concat()),
        _ => None,
    }
}

/// The totals in `key`, after `changes` to the document lengths of the index.
pub(crate) fn add_fts_changes<'a, V: KvView + ?Sized>(
    view: &V,
    key: &[u8],
    changes: impl Iterator<Item = (&'a Vec<u8>, &'a Option<Vec<u8>>)>,
) -> SqlResult<Option<Vec<u8>>> {
    let mut changes = changes.peekable();
    if changes.peek().is_none() {
        return view.kv_get(key);
    }
    let mut stats = FtsStats::load(view, &key[..key.len() - 1])?;
    // Nothing to look up while an index is being filled for the first time.
    let was_empty = stats == FtsStats::default();
    for (doc, new) in changes {
        let old = if was_empty { None } else { view.kv_get(doc)? };
        if let Some(old) = old {
            stats.docs = stats.docs.saturating_sub(1);
            stats.total_len = stats.total_len.saturating_sub(doc_len(&old)?);
        }
        if let Some(new) = new {
            stats.docs += 1;
            stats.total_len += doc_len(new)?;
        }
    }
    Ok((stats.docs > 0).then(|| stats.encode()))
}

/// Brings the totals of every BM25 index that `ops` changes up to date, starting from what `view`
/// holds. The keys in both include the database prefix.
///
/// The totals follow from the document lengths in `ops`, so writers that commit one after the
/// other all count, and nothing has to be undone after a rollback.
pub(crate) fn update_fts_stats<V: KvView + ?Sized>(view: &V, ops: &mut Vec<KvOp>) -> SqlResult<()> {
    // The changed document lengths of each index, by the key of its totals.
    let mut indexes: BTreeMap<Vec<u8>, BTreeMap<_, _>> = BTreeMap::new();
    for op in ops.iter() {
        let (key, value) = match op {
            KvOp::Put { key, value } => (key, Some(value)),
            KvOp::Delete { key } => (key, None),
        };
        if let Some((index, b'D')) = split_fts_key(key) {
            let totals = [index, b"S"].concat();
            let docs = indexes.entry(totals).or_default();
            docs.insert(key.clone(), value.cloned());
        }
    }
    ops.retain(|op| match op {
        KvOp::Put { key, .. } | KvOp::Delete { key } => fts_docs_of_totals(key).is_none(),
    });
    for (key, docs) in indexes {
        ops.push(match add_fts_changes(view, &key, docs.iter())? {
            Some(value) => KvOp::Put { key, value },
            None => KvOp::Delete { key },
        });
    }
    Ok(())
}

/// How often each term occurs in `text`, and the number of terms.
fn count_terms(text: &str) -> (HashMap<String, u32>, u32) {
    let mut counts: HashMap<String, u32> = HashMap::new();
    let mut len = 0;
    for mut term in tokenize_fts(text) {
        term.truncate(indexed_part(&term).len());
        *counts.entry(term).or_insert(0) += 1;
        len += 1;
    }
    (counts, len)
}

pub fn fts_insert_doc(
    batch: &mut WriteBatch,
    table_id: u32,
    index_id: u32,
    row_key: &[u8],
    text: &str,
) {
    let (counts, len) = count_terms(text);
    batch.put(
        fts_doclen_key(table_id, index_id, row_key),
        len.to_le_bytes().to_vec(),
    );
    for (term, count) in counts {
        batch.put(
            fts_posting_key(table_id, index_id, &term, row_key),
            count.to_le_bytes().to_vec(),
        );
    }
}

pub fn fts_delete_doc(
    batch: &mut WriteBatch,
    table_id: u32,
    index_id: u32,
    row_key: &[u8],
    old_text: &str,
) {
    batch.delete(fts_doclen_key(table_id, index_id, row_key));
    for term in count_terms(old_text).0.keys() {
        batch.delete(fts_posting_key(table_id, index_id, term, row_key));
    }
}

/// The `limit` best matches for `query`, best first. Reads the postings of its terms and the
/// lengths of the documents in them, whatever the size of the index.
pub fn fts_bm25_search<V: KvView + ?Sized>(
    view: &V,
    table_id: u32,
    index_id: u32,
    query: &str,
    limit: usize,
) -> SqlResult<Vec<(Vec<u8>, f64)>> {
    const K1: f64 = 1.5;
    const B: f64 = 0.75;

    let terms: BTreeSet<String> = count_terms(query).0.into_keys().collect();
    if terms.is_empty() {
        return Ok(Vec::new());
    }
    let mut postings = Vec::new();
    for term in terms {
        let prefix = fts_term_prefix(table_id, index_id, &term);
        let entries = view.kv_scan_prefix(&prefix)?;
        if !entries.is_empty() {
            postings.push((prefix.len(), entries));
        }
    }
    if postings.is_empty() {
        return Ok(Vec::new());
    }
    let stats = fts_stats(view, table_id, index_id)?;
    let docs = stats.docs as f64;
    let avg_len = (stats.total_len as f64 / docs.max(1.0)).max(1.0);

    // Length and score of each document. The length is `None` for a leftover posting.
    let mut scores: BTreeMap<Vec<u8>, (Option<f64>, f64)> = BTreeMap::new();
    for (prefix_len, entries) in postings {
        let df = (entries.len() as f64).min(docs);
        let idf = ((docs - df + 0.5) / (df + 0.5) + 1.0).ln();
        for (key, count) in entries {
            let row_key = &key[prefix_len..];
            if !scores.contains_key(row_key) {
                let raw = view.kv_get(&fts_doclen_key(table_id, index_id, row_key))?;
                let len = raw.map(|raw| doc_len(&raw)).transpose()?;
                scores.insert(row_key.to_vec(), (len.map(|len| len as f64), 0.0));
            }
            if let Some((Some(len), score)) = scores.get_mut(row_key) {
                let tf = doc_len(&count)? as f64;
                *score += idf * (tf * (K1 + 1.0)) / (tf + K1 * (1.0 - B + B * (*len / avg_len)));
            }
        }
    }
    let mut ranked: Vec<(Vec<u8>, f64)> = (scores.into_iter())
        .filter_map(|(key, (len, score))| len.map(|_| (key, score)))
        .collect();
    // Stable, so equal scores stay in row key order.
    ranked.sort_by(|a, b| b.1.total_cmp(&a.1));
    ranked.truncate(limit);
    Ok(ranked)
}

pub fn inline_bm25_score(doc: &str, query: &str) -> f64 {
    let q_terms: HashSet<String> = tokenize_fts(query).into_iter().collect();
    if q_terms.is_empty() {
        return 0.0;
    }
    let d_tokens = tokenize_fts(doc);
    if d_tokens.is_empty() {
        return 0.0;
    }
    let dl = d_tokens.len() as f64;
    let avgdl = 20.0f64;
    let k1 = 1.5;
    let b = 0.75;
    let mut tf_map: HashMap<String, f64> = HashMap::new();
    for t in d_tokens {
        *tf_map.entry(t).or_insert(0.0) += 1.0;
    }
    let mut score = 0.0;
    for qt in q_terms {
        if let Some(&tf) = tf_map.get(&qt) {
            score += (tf * (k1 + 1.0)) / (tf + k1 * (1.0 - b + b * (dl / avgdl)));
        }
    }
    score
}

// ============================================================================
// 3. SIMD Binary CoW HNSW Vector Index (ARM NEON / 4-way unrolled SIMD!)
// ============================================================================

/// How vectors are compared. An HNSW index is built for one of these and can only answer queries
/// that use the same.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum VectorMetric {
    /// Euclidean distance, `<->`.
    #[default]
    L2,
    /// One minus the cosine of the angle, `<=>`.
    Cosine,
    /// Negative inner product, `<#>`.
    InnerProduct,
}

impl VectorMetric {
    pub fn from_operator(op: BinaryOp) -> Option<Self> {
        match op {
            BinaryOp::VecL2 => Some(Self::L2),
            BinaryOp::VecCosine => Some(Self::Cosine),
            BinaryOp::VecIp => Some(Self::InnerProduct),
            _ => None,
        }
    }

    /// The metric of a pgvector operator class.
    pub fn from_operator_class(name: &str) -> SqlResult<Self> {
        match name.to_ascii_lowercase().as_str() {
            "vector_l2_ops" => Ok(Self::L2),
            "vector_cosine_ops" => Ok(Self::Cosine),
            "vector_ip_ops" => Ok(Self::InnerProduct),
            _ => Err(SqlError::Pg {
                code: "42704",
                message: format!(
                    "operator class \"{name}\" does not exist for access method \"hnsw\""
                ),
            }),
        }
    }

    pub fn operator_class(self) -> &'static str {
        match self {
            Self::L2 => "vector_l2_ops",
            Self::Cosine => "vector_cosine_ops",
            Self::InnerProduct => "vector_ip_ops",
        }
    }

    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    fn tag(self) -> u8 {
        self as u8
    }

    fn from_tag(tag: u8) -> Option<Self> {
        [Self::L2, Self::Cosine, Self::InnerProduct]
            .into_iter()
            .find(|m| m.tag() == tag)
    }
}

#[inline]
pub fn vector_distance(a: &[f32], b: &[f32], metric: VectorMetric) -> SqlResult<f64> {
    if a.len() != b.len() {
        return Err(SqlError::invalid_value(format!(
            "vector dimension mismatch: {} vs {}",
            a.len(),
            b.len()
        )));
    }
    Ok(match metric {
        VectorMetric::L2 => {
            let sum = simd_l2_sq(a, b);
            let sum = if is_exact(sum) { sum } else { l2_sq(a, b) };
            sum.sqrt()
        }
        VectorMetric::Cosine => {
            let (dot, na, nb) = simd_cosine_parts(a, b);
            if dot.is_finite() && is_exact(na) && is_exact(nb) {
                cosine_dist(dot, na, nb)
            } else {
                cosine_dist(dot_product(a, b), dot_product(a, a), dot_product(b, b))
            }
        }
        VectorMetric::InnerProduct => {
            let sum = simd_dot(a, b);
            0.0 - if is_exact(sum) {
                sum
            } else {
                dot_product(a, b)
            }
        }
    })
}

/// The fast sums use 32-bit floats, which overflow or lose small numbers long before the result
/// does.
fn is_exact(sum: f64) -> bool {
    (1e-30..f64::INFINITY).contains(&sum.abs())
}

fn dot_product(a: &[f32], b: &[f32]) -> f64 {
    a.iter()
        .zip(b)
        .map(|(&x, &y)| f64::from(x) * f64::from(y))
        .sum()
}

fn l2_sq(a: &[f32], b: &[f32]) -> f64 {
    let square = |(&x, &y): (&f32, &f32)| (f64::from(x) - f64::from(y)).powi(2);
    a.iter().zip(b).map(square).sum()
}

/// Rounding must not make the distance of two vectors negative, or that of equal ones more than 0.
fn cosine_dist(dot: f64, na: f64, nb: f64) -> f64 {
    let denom = (na * nb).sqrt();
    if denom == 0.0 {
        1.0
    } else {
        1.0 - (dot / denom).clamp(-1.0, 1.0)
    }
}

#[cfg(target_arch = "aarch64")]
#[inline]
fn simd_dot(a: &[f32], b: &[f32]) -> f64 {
    use std::arch::aarch64::*;
    let chunks = a.len() / 4;
    // SAFETY: `chunks * 4 <= a.len()`, and the caller checked that `a` and `b` are equally long.
    let mut sum = unsafe {
        let mut acc = vdupq_n_f32(0.0);
        for i in 0..chunks {
            let va = vld1q_f32(a.as_ptr().add(i * 4));
            let vb = vld1q_f32(b.as_ptr().add(i * 4));
            acc = vfmaq_f32(acc, va, vb);
        }
        f64::from(vaddvq_f32(acc))
    };
    for i in (chunks * 4)..a.len() {
        sum += f64::from(a[i]) * f64::from(b[i]);
    }
    sum
}

#[cfg(not(target_arch = "aarch64"))]
#[inline]
fn simd_dot(a: &[f32], b: &[f32]) -> f64 {
    dot_product(a, b)
}

#[cfg(target_arch = "aarch64")]
#[inline]
fn simd_l2_sq(a: &[f32], b: &[f32]) -> f64 {
    use std::arch::aarch64::*;
    let len = a.len();
    let chunks = len / 4;
    let mut sum = 0.0f64;
    // SAFETY: `chunks * 4 <= len`, slices `a` and `b` have equal length `len`.
    unsafe {
        let mut acc = vdupq_n_f32(0.0);
        let pa = a.as_ptr();
        let pb = b.as_ptr();
        for i in 0..chunks {
            let va = vld1q_f32(pa.add(i * 4));
            let vb = vld1q_f32(pb.add(i * 4));
            let diff = vsubq_f32(va, vb);
            acc = vfmaq_f32(acc, diff, diff);
        }
        sum += vaddvq_f32(acc) as f64;
    }
    for i in (chunks * 4)..len {
        let d = (a[i] - b[i]) as f64;
        sum += d * d;
    }
    sum
}

#[cfg(not(target_arch = "aarch64"))]
#[inline]
fn simd_l2_sq(a: &[f32], b: &[f32]) -> f64 {
    let mut s0 = 0.0f32;
    let mut s1 = 0.0f32;
    let mut s2 = 0.0f32;
    let mut s3 = 0.0f32;
    let (ca, ra) = a.as_chunks::<4>();
    let (cb, rb) = b.as_chunks::<4>();
    for (x, y) in ca.iter().zip(cb.iter()) {
        let d0 = x[0] - y[0];
        let d1 = x[1] - y[1];
        let d2 = x[2] - y[2];
        let d3 = x[3] - y[3];
        s0 += d0 * d0;
        s1 += d1 * d1;
        s2 += d2 * d2;
        s3 += d3 * d3;
    }
    let mut sum = (s0 + s1 + s2 + s3) as f64;
    for (&x, &y) in ra.iter().zip(rb.iter()) {
        let d = (x - y) as f64;
        sum += d * d;
    }
    sum
}

#[cfg(target_arch = "aarch64")]
#[inline]
fn simd_cosine_parts(a: &[f32], b: &[f32]) -> (f64, f64, f64) {
    use std::arch::aarch64::*;
    let len = a.len();
    let chunks = len / 4;
    let (mut dot, mut na, mut nb) = (0.0f64, 0.0f64, 0.0f64);
    unsafe {
        let mut vdot = vdupq_n_f32(0.0);
        let mut vna = vdupq_n_f32(0.0);
        let mut vnb = vdupq_n_f32(0.0);
        let pa = a.as_ptr();
        let pb = b.as_ptr();
        for i in 0..chunks {
            let va = vld1q_f32(pa.add(i * 4));
            let vb = vld1q_f32(pb.add(i * 4));
            vdot = vfmaq_f32(vdot, va, vb);
            vna = vfmaq_f32(vna, va, va);
            vnb = vfmaq_f32(vnb, vb, vb);
        }
        dot += vaddvq_f32(vdot) as f64;
        na += vaddvq_f32(vna) as f64;
        nb += vaddvq_f32(vnb) as f64;
    }
    for i in (chunks * 4)..len {
        let xf = a[i] as f64;
        let yf = b[i] as f64;
        dot += xf * yf;
        na += xf * xf;
        nb += yf * yf;
    }
    (dot, na, nb)
}

#[cfg(not(target_arch = "aarch64"))]
#[inline]
fn simd_cosine_parts(a: &[f32], b: &[f32]) -> (f64, f64, f64) {
    let (mut dot, mut na, mut nb) = (0.0f64, 0.0f64, 0.0f64);
    for (&x, &y) in a.iter().zip(b.iter()) {
        let xf = x as f64;
        let yf = y as f64;
        dot += xf * yf;
        na += xf * xf;
        nb += yf * yf;
    }
    (dot, na, nb)
}

/// A view with the operations of an unfinished batch on top.
struct BatchOverlayView<'a, V: KvView + ?Sized> {
    base: &'a V,
    batch: &'a WriteBatch,
}

impl<V: KvView + ?Sized> KvView for BatchOverlayView<'_, V> {
    fn kv_get(&self, key: &[u8]) -> SqlResult<Option<Vec<u8>>> {
        if self.batch.has_lookup_index() {
            if let Some(entry) = self.batch.get_indexed(key) {
                return Ok(entry.map(|v| v.to_vec()));
            }
            return self.base.kv_get(key);
        }
        // Fallback when lookup index is not active
        for op in self.batch.ops().iter().rev() {
            match op {
                KvOp::Put { key: k, value: v } if k.as_slice() == key => {
                    return Ok(Some(v.clone()));
                }
                KvOp::Delete { key: k } if k.as_slice() == key => {
                    return Ok(None);
                }
                _ => {}
            }
        }
        self.base.kv_get(key)
    }

    fn kv_scan_prefix(&self, prefix: &[u8]) -> SqlResult<Vec<(Vec<u8>, Vec<u8>)>> {
        let end = next_prefix(prefix);
        self.overlay(
            self.base.kv_scan_prefix(prefix)?,
            Some(prefix),
            end.as_deref(),
        )
    }

    fn kv_range(
        &self,
        start: Option<&[u8]>,
        end: Option<&[u8]>,
    ) -> SqlResult<Vec<(Vec<u8>, Vec<u8>)>> {
        self.overlay(self.base.kv_range(start, end)?, start, end)
    }

    fn kv_rough_size(&self, start: Option<&[u8]>, end: Option<&[u8]>) -> SqlResult<u64> {
        self.base.kv_rough_size(start, end)
    }
}

impl<V: KvView + ?Sized> BatchOverlayView<'_, V> {
    /// Applies the batch to entries that were read from below it.
    fn overlay(
        &self,
        below: Vec<(Vec<u8>, Vec<u8>)>,
        start: Option<&[u8]>,
        end: Option<&[u8]>,
    ) -> SqlResult<Vec<(Vec<u8>, Vec<u8>)>> {
        let mut ops = (self.batch.ops().iter())
            .map(|op| match op {
                KvOp::Put { key, value } => (key, Some(value)),
                KvOp::Delete { key } => (key, None),
            })
            .filter(|(key, _)| {
                start.is_none_or(|s| key.as_slice() >= s) && end.is_none_or(|e| key.as_slice() < e)
            })
            .peekable();
        if ops.peek().is_none() {
            return Ok(below);
        }
        let mut merged: BTreeMap<Vec<u8>, Vec<u8>> = below.into_iter().collect();
        for (key, value) in ops {
            match value {
                Some(value) => merged.insert(key.clone(), value.clone()),
                None => merged.remove(key),
            };
        }
        Ok(merged.into_iter().collect())
    }
}

// ============================================================================
// 4. Hybrid AI Search: Reciprocal Rank Fusion (BM25 Full-Text + SIMD HNSW Vector!)
// ============================================================================

/// Compute Reciprocal Rank Fusion (`1 / (k + rank_a) + 1 / (k + rank_b)`) combining
/// BM25 Full-Text Search and ARM NEON SIMD HNSW Vector Search over the exact same CoW snapshot!
#[allow(clippy::too_many_arguments)]
pub fn hybrid_search_rrf<V: KvView + ?Sized>(
    view: &V,
    table_id: u32,
    fts_index_id: u32,
    vec_index_id: u32,
    text_query: &str,
    query_vec: &[f32],
    metric: VectorMetric,
    limit: usize,
    rrf_k: f64,
) -> SqlResult<Vec<(Vec<u8>, f64)>> {
    let fetch = (limit * 4).max(32);
    let fts_hits = fts_bm25_search(view, table_id, fts_index_id, text_query, fetch)?;
    let vec_hits = hnsw_search(view, table_id, vec_index_id, query_vec, fetch, metric)?;

    let mut scores: HashMap<Vec<u8>, f64> = HashMap::new();
    for (rank, (rk, _)) in fts_hits.into_iter().enumerate() {
        *scores.entry(rk).or_insert(0.0) += 1.0 / (rrf_k + (rank + 1) as f64);
    }
    for (rank, (rk, _)) in vec_hits.into_iter().enumerate() {
        *scores.entry(rk).or_insert(0.0) += 1.0 / (rrf_k + (rank + 1) as f64);
    }

    let mut ranked: Vec<(Vec<u8>, f64)> = scores.into_iter().collect();
    ranked.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(Ordering::Equal));
    ranked.truncate(limit);
    Ok(ranked)
}

#[cfg(test)]
mod tests {
    use super::*;
    use kvist_store::{KvistStore, SimIo, StoreConfig, SystemClock};
    use std::sync::Arc;

    /// Older versions kept `1.0` and `1` apart, and their indexes are still in use.
    #[test]
    fn gin_entries_of_older_versions_are_found_and_deleted() {
        let store = KvistStore::open_with_io(
            Arc::new(SimIo::new()),
            Arc::new(SimIo::new()),
            Arc::new(SystemClock),
            StoreConfig::default(),
        )
        .unwrap();
        let mut batch = WriteBatch::new("main");
        for (token, row) in [("n=10.0", b"old"), ("n=0.0", b"nil"), ("n=-0.0", b"neg")] {
            batch.put(gin_posting_key(1, 2, token, row), Vec::new());
        }
        let doc = serde_json::json!({"n": 10});
        gin_insert_doc(&mut batch, 1, 2, b"new", &doc);
        store.commit(batch).unwrap();
        let find = |doc: serde_json::Value| {
            let view = store.read_branch("main").unwrap();
            gin_search_contains(&view, 1, 2, &doc).unwrap().unwrap()
        };
        assert_eq!(find(doc), [b"new", b"old"]);
        assert_eq!(find(serde_json::json!({"n": 0.0})), [b"neg", b"nil"]);

        let mut batch = WriteBatch::new("main");
        gin_delete_doc(&mut batch, 1, 2, b"old", &serde_json::json!({"n": 10.0}));
        gin_delete_doc(&mut batch, 1, 2, b"neg", &serde_json::json!({"n": -0.0}));
        store.commit(batch).unwrap();
        assert_eq!(find(serde_json::json!({"n": 10.0})), [b"new"]);
        assert_eq!(find(serde_json::json!({"n": 0})), [b"nil"]);

        // Large whole numbers kept their form, and long tokens their full length.
        let long = "x".repeat(900);
        let docs = [
            (
                "n=1000000000000000.0".into(),
                serde_json::json!({"n": 1e15}),
            ),
            (
                format!("n={}", serde_json::json!(1e16)),
                serde_json::json!({"n": 1e16}),
            ),
            (format!("n=\"{long}\""), serde_json::json!({"n": long})),
        ];
        for (token, doc) in docs {
            let mut batch = WriteBatch::new("main");
            batch.put(gin_posting_key(1, 2, &token, b"old"), Vec::new());
            gin_insert_doc(&mut batch, 1, 2, b"new", &doc);
            store.commit(batch).unwrap();
            assert_eq!(find(doc.clone()), [b"new", b"old"], "{token}");
            for row in [b"old", b"new"] {
                let mut batch = WriteBatch::new("main");
                gin_delete_doc(&mut batch, 1, 2, row, &doc);
                store.commit(batch).unwrap();
            }
            assert!(find(doc).is_empty(), "{token}");
        }
        let left = store.read_branch("main").unwrap();
        let left = left.kv_scan_prefix(&gin_index_prefix(1, 2)).unwrap();
        assert_eq!(left.len(), 2, "the rows nil and new from before");
    }
}
