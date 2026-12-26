//! `pg_trgm`: similarity of texts by the sets of three characters that they share.
//!
//! Follows PostgreSQL's `trgm_op.c` step by step, so that the scores are the same to the last bit.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use crate::ast::{BinaryOp, Expr};
use crate::error::{SqlError, SqlResult};
use crate::eval::count_volatile_call;
use crate::executor::for_each_child;
use crate::interrupt::Interrupt;
use crate::multimodal::TrigramSearch;
use crate::types::{DataType, Value};

/// Three characters as `pg_trgm` stores them: their bytes, or a hash if they are not all ASCII.
pub type Trigram = [u8; 3];

/// How similar two texts have to be for the operators.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Limits {
    /// For `%`
    pub similarity: f64,
    /// For `<%` and `%>`
    pub word: f64,
    /// For `<<%` and `%>>`
    pub strict_word: f64,
}

pub(crate) const SIMILARITY_THRESHOLD: &str = "pg_trgm.similarity_threshold";
pub(crate) const WORD_THRESHOLD: &str = "pg_trgm.word_similarity_threshold";
pub(crate) const STRICT_WORD_THRESHOLD: &str = "pg_trgm.strict_word_similarity_threshold";

const DEFAULT_LIMITS: Limits = Limits {
    similarity: 0.3,
    word: 0.6,
    strict_word: 0.5,
};

thread_local! {
    /// The limits in the settings of the session that runs a statement on this thread.
    static LIMITS: Cell<Limits> = const { Cell::new(DEFAULT_LIMITS) };
    /// What stops that statement.
    static INTERRUPT: RefCell<Option<Arc<Interrupt>>> = const { RefCell::new(None) };
}

/// Restores what the statement that ran before on this thread uses.
pub(crate) struct SessionGuard(Limits, Option<Arc<Interrupt>>);

impl Drop for SessionGuard {
    fn drop(&mut self) {
        LIMITS.set(self.0);
        INTERRUPT.replace(self.1.take());
    }
}

pub(crate) fn use_session(limits: Limits, interrupt: Arc<Interrupt>) -> SessionGuard {
    SessionGuard(LIMITS.replace(limits), INTERRUPT.replace(Some(interrupt)))
}

/// Fails if the statement has to stop.
fn check_interrupt() -> SqlResult<()> {
    INTERRUPT.with_borrow(|i| i.as_ref().map_or(Ok(()), |i| i.check()))
}

/// Does the result of an expression depend on the limits? Its types must be resolved.
pub(crate) fn uses_limits(expr: &Expr) -> bool {
    use BinaryOp::*;
    let mut found = match expr {
        Expr::Binary { op, .. } => matches!(
            op,
            Similar | WordSimilar | HasSimilarWord | StrictWordSimilar | HasStrictSimilarWord
        ),
        Expr::Function { name, .. } => ["show_limit", "set_limit"]
            .iter()
            .any(|f| name.eq_ignore_ascii_case(f)),
        _ => false,
    };
    for_each_child(expr, &mut |e| found = found || uses_limits(e));
    found
}

impl Limits {
    /// `setting` gives the value of a setting that was set.
    pub(crate) fn from_settings<'a>(setting: impl Fn(&str) -> Option<&'a str>) -> Self {
        let get = |name, default| {
            // Checked when it was set.
            setting(name).map_or(default, |v| parse_threshold(name, v).unwrap_or(default))
        };
        Self {
            similarity: get(SIMILARITY_THRESHOLD, DEFAULT_LIMITS.similarity),
            word: get(WORD_THRESHOLD, DEFAULT_LIMITS.word),
            strict_word: get(STRICT_WORD_THRESHOLD, DEFAULT_LIMITS.strict_word),
        }
    }
}

pub(crate) fn is_threshold(setting: &str) -> bool {
    matches!(
        setting,
        SIMILARITY_THRESHOLD | WORD_THRESHOLD | STRICT_WORD_THRESHOLD
    )
}

/// The value of one of the settings above.
pub(crate) fn parse_threshold(name: &str, value: &str) -> SqlResult<f64> {
    let value = value.trim().trim_matches('\'').trim();
    let invalid = |message| SqlError::Pg {
        code: "22023",
        message,
    };
    let number = (value.parse::<f64>().ok())
        .filter(|n| !n.is_nan())
        .ok_or_else(|| {
            invalid(format!(
                "invalid value for parameter \"{name}\": \"{value}\""
            ))
        })?;
    if (0.0..=1.0).contains(&number) {
        return Ok(number);
    }
    Err(invalid(format!(
        "{number} is outside the valid range for parameter \"{name}\" (0 .. 1)"
    )))
}

/// `set_limit(real)`. Returns the value of the setting, which the caller has to keep.
pub(crate) fn set_limit(limit: f64) -> SqlResult<String> {
    count_volatile_call();
    // PostgreSQL passes it on with six digits.
    let text = format!("{:.6}", limit as f32);
    let text = match text.contains('.') {
        true => text.trim_end_matches('0').trim_end_matches('.').to_string(),
        false => text,
    };
    let similarity = parse_threshold(SIMILARITY_THRESHOLD, &text)?;
    LIMITS.set(Limits {
        similarity,
        ..LIMITS.get()
    });
    Ok(text)
}

/// `show_limit()`
pub(crate) fn show_limit() -> Value {
    count_volatile_call();
    real(LIMITS.get().similarity as f32)
}

fn real(value: f32) -> Value {
    Value::Float64(f64::from(value))
}

// ---- Trigrams of a text ----

/// The lower case of a character, which is always one character here.
fn lower(c: char) -> char {
    match c.is_ascii() {
        true => c.to_ascii_lowercase(),
        false => c.to_lowercase().next().unwrap_or(c),
    }
}

/// The checksum that PostgreSQL hashes trigrams with. It mixes two ways to compute a CRC-32.
fn legacy_crc32(bytes: &[u8]) -> u32 {
    let entry = |index: u32| {
        (0..8).fold(index, |c, _| match c & 1 {
            1 => (c >> 1) ^ 0xedb8_8320,
            _ => c >> 1,
        })
    };
    !(bytes.iter()).fold(u32::MAX, |crc, b| {
        entry((crc >> 24) ^ u32::from(*b)) ^ (crc << 8)
    })
}

fn compact(chars: &[char]) -> Trigram {
    if let [a, b, c] = chars
        && chars.iter().all(char::is_ascii)
    {
        return [*a as u8, *b as u8, *c as u8];
    }
    let text: String = chars.iter().collect();
    let [a, b, c, _] = legacy_crc32(text.as_bytes()).to_le_bytes();
    [a, b, c]
}

/// PostgreSQL compares the bytes as signed numbers.
fn signed(t: &Trigram) -> [i8; 3] {
    t.map(|b| b as i8)
}

/// Calls `f` with the padded characters of every word: `"  word "`.
fn for_each_word(text: &str, mut f: impl FnMut(&[char])) {
    let mut word = Vec::new();
    // The end of the text ends a word as well.
    for c in text.chars().chain(std::iter::once(' ')) {
        if c.is_alphanumeric() {
            if word.is_empty() {
                word.extend([' ', ' ']);
            }
            word.push(lower(c));
        } else if !word.is_empty() {
            word.push(' ');
            f(&word);
            word.clear();
        }
    }
}

/// All trigrams in the order of the text.
fn ordered_trigrams(text: &str) -> Vec<Trigram> {
    let mut out = Vec::with_capacity(text.len() + 2);
    for_each_word(text, |word| out.extend(word.windows(3).map(compact)));
    out
}

/// The set of trigrams of a text, sorted like in PostgreSQL.
pub fn trigrams(text: &str) -> Vec<Trigram> {
    let mut all = ordered_trigrams(text);
    all.sort_unstable_by_key(signed);
    all.dedup();
    all
}

/// Text for a trigram in `show_trgm`.
fn trigram_text(t: &Trigram) -> String {
    if t.iter().all(|b| b.is_ascii_alphanumeric() || *b == b' ') {
        t.iter().map(|b| char::from(*b)).collect()
    } else {
        format!("0x{:02x}{:02x}{:02x}", t[0], t[1], t[2])
    }
}

/// The trigrams that every text has which matches a `LIKE` or `ILIKE` pattern.
pub fn pattern_trigrams(pattern: &str, ignore_case: bool) -> Vec<Trigram> {
    #[derive(PartialEq, Clone, Copy)]
    enum Part {
        Word(char),
        /// The end of the pattern, or a character that is not part of a word.
        Separator,
        /// Could be anything.
        Unknown,
    }
    // The lower case of these is more than one character, or depends on those around them.
    let is_irregular = |c| matches!(c, 'Σ' | 'σ' | 'ς' | 'İ' | '\u{307}');
    let mut parts = Vec::with_capacity(pattern.len() + 1);
    let mut chars = pattern.chars();
    while let Some(c) = chars.next() {
        let c = match c {
            '%' | '_' => {
                parts.push(Part::Unknown);
                continue;
            }
            '\\' => match chars.next() {
                Some(c) => c,
                // An error, which only shows when the pattern is compared with a text.
                None => return Vec::new(),
            },
            c => c,
        };
        parts.push(if ignore_case && is_irregular(c) {
            Part::Unknown
        } else if c.is_alphanumeric() {
            Part::Word(lower(c))
        } else {
            Part::Separator
        });
    }
    parts.push(Part::Separator);

    let mut out = Vec::new();
    let mut before = Part::Separator;
    let mut word = Vec::new();
    for part in parts {
        if let Part::Word(c) = part {
            if word.is_empty() && before == Part::Separator {
                word.extend([' ', ' ']);
            }
            word.push(c);
        } else {
            if !word.is_empty() && part == Part::Separator {
                word.push(' ');
            }
            out.extend(word.windows(3).map(compact));
            word.clear();
        }
        before = part;
    }
    out.sort_unstable();
    out.dedup();
    out
}

// ---- Similarity ----

/// Share of trigrams that two sets have in common, out of all of them.
fn share(common: usize, left: usize, right: usize) -> f32 {
    common as f32 / (left + right - common) as f32
}

pub fn similarity(a: &str, b: &str) -> f32 {
    let (a, b) = (trigrams(a), trigrams(b));
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    let (mut i, mut j, mut common) = (0, 0, 0);
    while let (Some(x), Some(y)) = (a.get(i), b.get(j)) {
        let order = signed(x).cmp(&signed(y));
        i += usize::from(order.is_le());
        j += usize::from(order.is_ge());
        common += usize::from(order.is_eq());
    }
    share(common, a.len(), b.len())
}

/// The greatest similarity between `needle` and any part of `text`. A strict one only looks at
/// parts that start and end with a word.
///
/// Finds the same parts as `iterate_word_similarity` in PostgreSQL, but steps over trigrams that
/// repeat, which would take quadratic time in a text like `aaaa...`.
pub fn word_similarity(needle: &str, text: &str, strict: bool) -> SqlResult<f32> {
    /// Trigrams to look at between two looks at the clock.
    const CHECK_EVERY: usize = 1 << 20;

    let needles: HashSet<Trigram> = ordered_trigrams(needle).into_iter().collect();
    // A number for each different trigram of the text, and whether it is in `needle`.
    let mut numbers = HashMap::new();
    let mut wanted = Vec::new();
    let mut ids: Vec<usize> = Vec::new();
    // Where words start, and for each trigram whether it ends one.
    let mut starts = Vec::new();
    let mut ends = Vec::new();
    for_each_word(text, |word| {
        starts.push(ids.len());
        for t in word.windows(3).map(compact) {
            ids.push(*numbers.entry(t).or_insert_with(|| {
                wanted.push(needles.contains(&t));
                wanted.len() - 1
            }));
            ends.push(false);
        }
        if let Some(end) = ends.last_mut() {
            *end = true;
        }
    });

    // The part that ends at the current position: where it starts, the last position of each
    // different trigram in it, and how many of those are in `needle`.
    let mut start = strict.then_some(0);
    let mut last = BTreeSet::new();
    let mut last_of: Vec<Option<usize>> = vec![None; wanted.len()];
    let mut common = 0;
    let mut best = 0f32;
    let mut work = 0;
    for (i, &id) in ids.iter().enumerate() {
        if start.is_none() && !wanted[id] {
            continue;
        }
        start.get_or_insert(i);
        match last_of[id].replace(i) {
            Some(before) => {
                last.remove(&before);
            }
            None => common += usize::from(wanted[id]),
        }
        last.insert(i);
        if !(if strict { ends[i] } else { wanted[id] }) {
            continue;
        }
        work += last.len();
        if work >= CHECK_EVERY {
            work = 0;
            check_interrupt()?;
        }
        let mut score = share(common, needles.len(), last.len());
        // A part that starts later may be more similar. Only leaving out the last of a trigram
        // makes a difference.
        let mut new_start = None;
        let (mut rest, mut rest_common) = (last.len(), common);
        let mut positions = last.iter().peekable();
        while let Some(&at) = positions.next() {
            rest -= 1;
            rest_common -= usize::from(wanted[ids[at]]);
            let next = match strict {
                false => at + 1,
                true => {
                    let word = starts.partition_point(|s| *s <= at);
                    starts.get(word).copied().unwrap_or(ids.len())
                }
            };
            if next > i {
                break;
            }
            if positions.peek().is_some_and(|p| **p < next) {
                continue;
            }
            let shorter = share(rest_common, needles.len(), rest);
            if shorter > score {
                score = shorter;
                new_start = Some((next, rest_common));
            }
        }
        best = best.max(score);
        if let Some((at, rest_common)) = new_start {
            let kept = last.split_off(&at);
            for gone in std::mem::replace(&mut last, kept) {
                last_of[ids[gone]] = None;
            }
            common = rest_common;
        }
    }
    Ok(best)
}

// ---- Functions and operators ----

/// The result type of a function of `pg_trgm`, or `None` when `name` is not one.
pub fn result_type(name: &str) -> Option<DataType> {
    Some(match name {
        "show_trgm" => DataType::Array(Box::new(DataType::Text)),
        "similarity"
        | "similarity_dist"
        | "word_similarity"
        | "strict_word_similarity"
        | "set_limit"
        | "show_limit" => DataType::Float4,
        _ => return None,
    })
}

/// Calls a function of `pg_trgm`. `set_limit` needs the session, so it is not one of them.
pub(crate) fn call(name: &str, args: &[Value]) -> SqlResult<Value> {
    Ok(match (name, args) {
        ("show_limit", []) => show_limit(),
        ("show_trgm", [Value::Text(text)]) => {
            let all = trigrams(text);
            Value::Array(all.iter().map(|t| Value::Text(trigram_text(t))).collect())
        }
        ("similarity", [Value::Text(a), Value::Text(b)]) => real(similarity(a, b)),
        ("similarity_dist", [Value::Text(a), Value::Text(b)]) => real(1.0 - similarity(a, b)),
        ("word_similarity", [Value::Text(a), Value::Text(b)]) => {
            real(word_similarity(a, b, false)?)
        }
        ("strict_word_similarity", [Value::Text(a), Value::Text(b)]) => {
            real(word_similarity(a, b, true)?)
        }
        ("show_trgm", [Value::Null])
        | ("similarity" | "similarity_dist", [_, _])
        | ("word_similarity" | "strict_word_similarity", [_, _])
            if args.iter().any(Value::is_null) =>
        {
            Value::Null
        }
        _ => return Err(crate::extensions::undefined_function(name, args)),
    })
}

/// How similar the operands of an operator have to be.
pub(crate) fn threshold(op: BinaryOp) -> Option<f64> {
    let limits = LIMITS.get();
    match op {
        BinaryOp::Similar | BinaryOp::Mod => Some(limits.similarity),
        BinaryOp::WordSimilar | BinaryOp::HasSimilarWord => Some(limits.word),
        BinaryOp::StrictWordSimilar | BinaryOp::HasStrictSimilarWord => Some(limits.strict_word),
        _ => None,
    }
}

/// Whether two texts are as similar as the operator wants. `None` for other operators.
pub(crate) fn is_similar(op: BinaryOp, a: &str, b: &str) -> SqlResult<Option<bool>> {
    let Some(limit) = threshold(op) else {
        return Ok(None);
    };
    let score = match op {
        BinaryOp::WordSimilar => word_similarity(a, b, false)?,
        BinaryOp::HasSimilarWord => word_similarity(b, a, false)?,
        BinaryOp::StrictWordSimilar => word_similarity(a, b, true)?,
        BinaryOp::HasStrictSimilarWord => word_similarity(b, a, true)?,
        _ => similarity(a, b),
    };
    Ok(Some(f64::from(score) >= limit))
}

/// What the texts have in common for which `text op query` is true, or `query op text` for the
/// operators that have the text on the right. `None` if it can be any text.
pub(crate) fn index_search(op: BinaryOp, query: &str) -> Option<TrigramSearch> {
    if matches!(op, BinaryOp::Like | BinaryOp::ILike) {
        let all = pattern_trigrams(query, op == BinaryOp::ILike);
        return (!all.is_empty()).then_some(TrigramSearch::All(all));
    }
    let limit = threshold(op)?;
    let all = trigrams(query);
    // The score is not more than the share of the query's trigrams that a text has.
    let is_enough = |n: &usize| f64::from(*n as f32 / all.len() as f32) >= limit;
    // Nothing is similar to a text without trigrams.
    let needed = (0..=all.len()).find(is_enough).unwrap_or(usize::MAX);
    (limit > 0.0).then_some(TrigramSearch::Some(all, needed))
}

fn looks_like_vector(text: &str) -> bool {
    text.trim_start().starts_with('[')
}

/// `text <-> text`. Two strings that both look like a vector are one.
pub(crate) fn text_distance(a: &str, b: &str) -> Option<Value> {
    (!(looks_like_vector(a) && looks_like_vector(b))).then(|| real(1.0 - similarity(a, b)))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Whatever matches a pattern has all trigrams of it, or an index would miss it.
    #[test]
    fn matching_texts_have_the_trigrams_of_the_pattern() {
        let pieces = [
            "a", "B", "c", " ", "-", "é", "É", "İ", "i", "\u{307}", "Σ", "ς", "σ", "7", "日",
        ];
        let mut seed = 7u64;
        let mut below = |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % n as u64) as usize
        };
        let mut hits = 0;
        for _ in 0..60_000 {
            let text: Vec<&str> = (0..1 + below(7)).map(|_| pieces[below(15)]).collect();
            let from = below(text.len());
            let to = from + 1 + below(text.len() - from);
            // A part of the text, with some characters replaced.
            let mut pattern: String = if from > 0 { "%".into() } else { String::new() };
            for piece in &text[from..to] {
                match below(8) {
                    0 => pattern.push('_'),
                    1 => pattern.push('%'),
                    2 => pattern.push_str(&piece.to_uppercase()),
                    3 => pattern.push_str(&format!("\\{piece}")),
                    _ => pattern.push_str(piece),
                }
            }
            if to < text.len() {
                pattern.push('%');
            }
            let text = text.concat();
            let has = trigrams(&text);
            for ignore_case in [false, true] {
                if crate::eval::sql_like(&text, &pattern, ignore_case).unwrap() {
                    hits += 1;
                    for t in pattern_trigrams(&pattern, ignore_case) {
                        assert!(has.contains(&t), "{text:?} like {pattern:?}: {t:?}");
                    }
                }
            }
        }
        assert!(hits > 20_000, "only {hits} patterns matched");
    }

    #[test]
    fn patterns_only_pad_words_whose_ends_are_known() {
        let texts = |p: &str| -> Vec<String> {
            pattern_trigrams(p, false)
                .iter()
                .map(trigram_text)
                .collect()
        };
        assert_eq!(texts("%abc%"), ["abc"]);
        assert_eq!(texts("abc%"), ["  a", " ab", "abc"]);
        assert_eq!(texts("%Abc"), ["abc", "bc "]);
        assert_eq!(texts("%x ab%"), ["  a", " ab"]);
        assert!(texts("%ab%").is_empty());
        assert!(texts("a_b%c").contains(&"  a".to_string()));
        assert!(texts("abc\\").is_empty());
    }
}
