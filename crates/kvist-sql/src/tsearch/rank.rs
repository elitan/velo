//! `ts_rank` and `ts_rank_cd`, with PostgreSQL's formulas and rounding.

use std::borrow::Cow;
use std::collections::HashMap;

use super::execute::{self, Found, Lookup};
use super::query::{Node, Term, TsQuery};
use super::vector::{Lexeme, MAX_POSITION, Position, TsVector};
use crate::error::{SqlError, SqlResult};

/// How much each weight class counts, `D` first.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Weights([f32; 4]);

impl Default for Weights {
    fn default() -> Self {
        Self([0.1, 0.2, 0.4, 1.0])
    }
}

impl Weights {
    /// Reads the array argument of the ranking functions. Negative entries mean the default.
    pub fn new(values: &[Option<f64>]) -> SqlResult<Self> {
        let invalid = |message: &str| {
            Err(SqlError::Pg {
                code: "22023",
                message: message.into(),
            })
        };
        if values.len() < 4 {
            return Err(SqlError::Pg {
                code: "2202E",
                message: "array of weight is too short".into(),
            });
        }
        let mut weights = Self::default();
        for (weight, value) in weights.0.iter_mut().zip(values) {
            match value {
                None => {
                    return Err(SqlError::Pg {
                        code: "22004",
                        message: "array of weight must not contain nulls".into(),
                    });
                }
                Some(v) if *v >= 0.0 => *weight = *v as f32,
                Some(_) => {}
            }
            if *weight > 1.0 {
                return invalid("weight out of range");
            }
        }
        Ok(weights)
    }

    fn of(&self, position: Position) -> f32 {
        self.0[usize::from(position.weight())]
    }
}

const NORM_LOG_LENGTH: i64 = 1;
const NORM_LENGTH: i64 = 2;
const NORM_EXTENT_DISTANCE: i64 = 4;
const NORM_UNIQUE: i64 = 8;
const NORM_LOG_UNIQUE: i64 = 16;
const NORM_SELF_PLUS_ONE: i64 = 32;

fn word_distance(distance: u16) -> f32 {
    if distance > 100 {
        return 1e-30;
    }
    (1.0 / (1.005 + 0.05 * (f64::from(distance) / 1.5 - 2.0).exp())) as f32
}

/// The distinct words of a query, in byte order. Of `a & a:*`, PostgreSQL keeps the last.
fn distinct_terms(query: &TsQuery) -> Vec<&Term> {
    let mut terms = query.terms();
    terms.reverse();
    terms.sort_by(|a, b| a.word.cmp(&b.word));
    terms.dedup_by(|a, b| a.word == b.word);
    terms
}

/// The positions of a lexeme, or a stand-in far from all others when it has none.
fn positions_of(lexeme: &Lexeme) -> (&[Position], bool) {
    static UNKNOWN: std::sync::LazyLock<[Position; 1]> =
        std::sync::LazyLock::new(|| [Position::new(MAX_POSITION.into(), 0)]);
    if lexeme.positions.is_empty() {
        (UNKNOWN.as_slice(), true)
    } else {
        (&lexeme.positions, false)
    }
}

fn rank_and(weights: &Weights, vector: &TsVector, query: &TsQuery) -> f32 {
    let terms = distinct_terms(query);
    if terms.len() < 2 {
        return rank_or(weights, vector, query);
    }
    let mut result = -1.0f32;
    let mut seen: Vec<Option<(&[Position], bool)>> = Vec::with_capacity(terms.len());
    for term in &terms {
        let mut current = None;
        for lexeme in vector.find(&term.word, term.prefix) {
            let (positions, unknown) = positions_of(lexeme);
            current = Some((positions, unknown));
            for &(other_positions, other_unknown) in seen.iter().flatten() {
                for &p in positions {
                    for &q in other_positions {
                        let mut distance = p.at().abs_diff(q.at());
                        if distance == 0 {
                            if !unknown && !other_unknown {
                                continue;
                            }
                            distance = MAX_POSITION + 1;
                        }
                        let product = weights.of(p) * weights.of(q) * word_distance(distance);
                        let current = f64::from(product).sqrt() as f32;
                        result = if result < 0.0 {
                            current
                        } else {
                            (1.0 - (1.0 - f64::from(result)) * (1.0 - f64::from(current))) as f32
                        };
                    }
                }
            }
        }
        seen.push(current);
    }
    result
}

fn rank_or(weights: &Weights, vector: &TsVector, query: &TsQuery) -> f32 {
    let terms = distinct_terms(query);
    let mut result = 0.0f32;
    for term in &terms {
        for lexeme in vector.find(&term.word, term.prefix) {
            let (mut sum, mut best, mut best_at) = (0.0f32, -1.0f32, 0usize);
            for (i, &position) in positions_of(lexeme).0.iter().enumerate() {
                let weight = weights.of(position);
                sum += weight / ((i + 1) * (i + 1)) as f32;
                if weight > best {
                    best = weight;
                    best_at = i;
                }
            }
            let square = ((best_at + 1) * (best_at + 1)) as f32;
            let score = f64::from(best + sum - best / square) / 1.64493406685;
            result = (f64::from(result) + score) as f32;
        }
    }
    if !terms.is_empty() {
        result /= terms.len() as f32;
    }
    result
}

/// `ts_rank`: scores by how often, and for `&` how close together, the lexemes occur.
pub fn rank(weights: &Weights, vector: &TsVector, query: &TsQuery, normalization: i64) -> f32 {
    let Some(root) = query.root().filter(|_| !vector.is_empty()) else {
        return 0.0;
    };
    let mut result = match root {
        Node::And(_) | Node::Phrase(..) => rank_and(weights, vector, query),
        _ => rank_or(weights, vector, query),
    };
    if result < 0.0 {
        result = 1e-20;
    }
    let has = |flag: i64| normalization & flag != 0;
    let words = vector.word_count();
    let unique = vector.len();
    if has(NORM_LOG_LENGTH) {
        result = (f64::from(result) / (((words + 1) as f64).ln() / 2f64.ln())) as f32;
    }
    if has(NORM_LENGTH) {
        result /= words as f32;
    }
    if has(NORM_UNIQUE) {
        result /= unique as f32;
    }
    if has(NORM_LOG_UNIQUE) {
        result = (f64::from(result) / (((unique + 1) as f64).ln() / 2f64.ln())) as f32;
    }
    if has(NORM_SELF_PLUS_ONE) {
        result /= result + 1.0;
    }
    result
}

/// An occurrence of a query lexeme in the document, with the query terms it satisfies.
struct Occurrence {
    position: Position,
    terms: Vec<usize>,
}

/// The occurrences seen so far while looking for a cover, per query term.
struct Window<'a> {
    /// The index of each term in `positions`.
    terms: &'a HashMap<&'a Term, usize>,
    positions: Vec<Vec<u16>>,
    /// Whether occurrences are added from the end of the document.
    backwards: bool,
}

impl Window<'_> {
    fn add(&mut self, occurrence: &Occurrence) {
        let at = occurrence.position.at();
        for &term in &occurrence.terms {
            if self.positions[term].last() != Some(&at) {
                self.positions[term].push(at);
            }
        }
    }

    fn clear(&mut self, backwards: bool) {
        self.positions.iter_mut().for_each(Vec::clear);
        self.backwards = backwards;
    }

    fn of(&self, term: &Term) -> &[u16] {
        self.terms
            .get(term)
            .map_or(&[], |&i| self.positions[i].as_slice())
    }
}

impl Lookup for Window<'_> {
    fn find(&self, term: &Term) -> Found {
        if self.of(term).is_empty() {
            Found::No
        } else {
            Found::Yes
        }
    }

    fn positions(&self, term: &Term) -> (Found, Cow<'_, [u16]>) {
        let positions = self.of(term);
        let positions = if self.backwards {
            Cow::Owned(positions.iter().rev().copied().collect())
        } else {
            Cow::Borrowed(positions)
        };
        (self.find(term), positions)
    }
}

fn occurrences(vector: &TsVector, terms: &HashMap<&Term, usize>) -> Vec<Occurrence> {
    let mut found: Vec<(Position, &str, usize)> = Vec::new();
    for (term, &i) in terms {
        for lexeme in vector.find(&term.word, term.prefix) {
            for &position in &lexeme.positions {
                if term.weights == 0 || term.weights & (1 << position.weight()) != 0 {
                    found.push((position, &lexeme.word, i));
                }
            }
        }
    }
    found.sort_unstable_by_key(|&(p, word, term)| (p.at(), p.weight(), word, term));
    let mut out: Vec<Occurrence> = Vec::with_capacity(found.len());
    let mut last = None;
    for (position, word, term) in found {
        match out.last_mut() {
            Some(occurrence) if last == Some((position, word)) => occurrence.terms.push(term),
            _ => out.push(Occurrence {
                position,
                terms: vec![term],
            }),
        }
        last = Some((position, word));
    }
    out
}

/// `ts_rank_cd`: scores by the density of the shortest passages that satisfy the query.
pub fn rank_cover_density(
    weights: &Weights,
    vector: &TsVector,
    query: &TsQuery,
    normalization: i64,
) -> f32 {
    let Some(root) = query.root() else {
        return 0.0;
    };
    let mut terms: HashMap<&Term, usize> = HashMap::new();
    for term in query.terms() {
        let next = terms.len();
        terms.entry(term).or_insert(next);
    }
    let doc = occurrences(vector, &terms);
    if doc.is_empty() {
        return 0.0;
    }
    let mut window = Window {
        terms: &terms,
        positions: vec![Vec::new(); terms.len()],
        backwards: false,
    };
    let (mut score, mut distance_sum, mut last_center, mut extents) = (0.0f64, 0.0f64, 0.0f64, 0);
    let mut from = 0;
    while from < doc.len() {
        window.clear(false);
        let Some(end) = (from..doc.len()).find(|&i| {
            window.add(&doc[i]);
            execute::matches(root, &window)
        }) else {
            break;
        };
        window.clear(true);
        let Some(begin) = (from..=end).rev().find(|&i| {
            window.add(&doc[i]);
            execute::matches(root, &window)
        }) else {
            from += 1;
            continue;
        };
        from = begin + 1;
        let first = f64::from(doc[begin].position.at());
        let last = f64::from(doc[end].position.at());
        let inverse_sum: f64 = doc[begin..=end]
            .iter()
            .map(|o| 1.0 / f64::from(weights.of(o.position)))
            .sum();
        let span = end - begin;
        let mut noise = (last - first) as i64 - span as i64;
        if noise < 0 {
            // Positions stop counting at a limit, so assume half of the passage is noise.
            noise = (span / 2) as i64;
        }
        score += (span + 1) as f64 / inverse_sum / (1 + noise) as f64;
        let center = (first + last) / 2.0;
        if extents > 0 && center > last_center {
            distance_sum += 1.0 / (center - last_center);
        }
        last_center = center;
        extents += 1;
    }
    let has = |flag: i64| normalization & flag != 0;
    let words = vector.word_count();
    let unique = vector.len();
    if has(NORM_LOG_LENGTH) {
        score /= ((words + 1) as f64).ln();
    }
    if has(NORM_LENGTH) {
        score /= words as f64;
    }
    if has(NORM_EXTENT_DISTANCE) && extents > 0 && distance_sum > 0.0 {
        score /= f64::from(extents) / distance_sum;
    }
    if has(NORM_UNIQUE) {
        score /= unique as f64;
    }
    if has(NORM_LOG_UNIQUE) {
        score /= ((unique + 1) as f64).ln() / 2f64.ln();
    }
    if has(NORM_SELF_PLUS_ONE) {
        score /= score + 1.0;
    }
    score as f32
}
