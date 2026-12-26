//! Evaluates a `tsquery`, following PostgreSQL's `TS_execute` and `TS_phrase_execute`.

use std::borrow::Cow;

use super::query::{Node, Term};
use super::vector::TsVector;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Found {
    No,
    Yes,
    /// Cannot be told, because the lexeme has no positions.
    Maybe,
}

/// Where the lexemes of a query are looked up.
pub(super) trait Lookup {
    fn find(&self, term: &Term) -> Found;

    /// Like [`Self::find`], but `Yes` comes with ascending, non-empty positions.
    fn positions(&self, term: &Term) -> (Found, Cow<'_, [u16]>);
}

pub(super) struct VectorLookup<'a>(pub &'a TsVector);

impl Lookup for VectorLookup<'_> {
    fn find(&self, term: &Term) -> Found {
        let found = self.0.find(&term.word, term.prefix).iter().any(|lexeme| {
            term.weights == 0
                || lexeme.positions.is_empty()
                || lexeme
                    .positions
                    .iter()
                    .any(|p| term.weights & (1 << p.weight()) != 0)
        });
        if found { Found::Yes } else { Found::No }
    }

    fn positions(&self, term: &Term) -> (Found, Cow<'_, [u16]>) {
        let lexemes = self.0.find(&term.word, term.prefix);
        if lexemes.iter().any(|l| l.positions.is_empty()) {
            return (Found::Maybe, Cow::default());
        }
        let mut positions: Vec<u16> = lexemes
            .iter()
            .flat_map(|l| &l.positions)
            .filter(|p| term.weights == 0 || term.weights & (1 << p.weight()) != 0)
            .map(|p| p.at())
            .collect();
        if lexemes.len() > 1 {
            positions.sort_unstable();
            positions.dedup();
        }
        let found = if positions.is_empty() {
            Found::No
        } else {
            Found::Yes
        };
        (found, Cow::Owned(positions))
    }
}

/// Whether the query matches. An undecided result counts as a match only outside phrases.
pub(super) fn matches(node: &Node, lookup: &impl Lookup) -> bool {
    match node {
        Node::Term(term) => lookup.find(term) != Found::No,
        Node::Not(node) => !matches(node, lookup),
        Node::And(nodes) => nodes.iter().all(|node| matches(node, lookup)),
        Node::Or(nodes) => nodes.iter().any(|node| matches(node, lookup)),
        Node::Phrase(..) => phrase_match(node, lookup).0 == Found::Yes,
    }
}

/// Where a phrase operand matches.
#[derive(Default)]
struct Places<'a> {
    /// Positions of the last lexeme of each match, ascending.
    at: Cow<'a, [u16]>,
    /// Whether `at` lists the places that do *not* match instead.
    negate: bool,
    /// Distance from the first to the last lexeme of a match.
    width: u32,
}

/// Which positions [`merge`] keeps.
#[derive(Clone, Copy)]
struct Keep {
    both: bool,
    left_only: bool,
    right_only: bool,
}

/// Merges two position lists after shifting each by an offset.
fn merge(l: &[u16], l_offset: u32, r: &[u16], r_offset: u32, keep: Keep) -> Vec<u16> {
    let mut out = Vec::new();
    let (mut i, mut j) = (0, 0);
    while i < l.len() || j < r.len() {
        let a = l.get(i).map_or(u32::MAX, |&p| u32::from(p) + l_offset);
        let b = r.get(j).map_or(u32::MAX, |&p| u32::from(p) + r_offset);
        let (position, wanted) = match a.cmp(&b) {
            std::cmp::Ordering::Less => (a, keep.left_only),
            std::cmp::Ordering::Greater => (b, keep.right_only),
            std::cmp::Ordering::Equal => (a, keep.both),
        };
        i += usize::from(a <= b);
        j += usize::from(b <= a);
        if wanted {
            // Positions past this end cannot line up with anything that follows.
            out.push(u16::try_from(position).unwrap_or(u16::MAX));
        }
    }
    out
}

fn phrase_match<'a>(node: &'a Node, lookup: &'a impl Lookup) -> (Found, Places<'a>) {
    match node {
        Node::Term(term) => {
            let (found, at) = lookup.positions(term);
            (
                found,
                Places {
                    at,
                    ..Places::default()
                },
            )
        }
        Node::Not(node) => {
            let (found, mut places) = phrase_match(node, lookup);
            match found {
                // "Matches nowhere" becomes "matches everywhere".
                Found::No => (
                    Found::Yes,
                    Places {
                        at: Cow::default(),
                        negate: true,
                        width: places.width,
                    },
                ),
                Found::Yes if places.at.is_empty() => {
                    places.negate = false;
                    (Found::No, places)
                }
                Found::Yes => {
                    places.negate = !places.negate;
                    (Found::Yes, places)
                }
                Found::Maybe => (Found::Maybe, places),
            }
        }
        Node::And(nodes) => join_all(nodes.iter().map(|n| (Join::And, n)), lookup),
        Node::Or(nodes) => join_all(nodes.iter().map(|n| (Join::Or, n)), lookup),
        Node::Phrase(first, rest) => {
            let first = std::iter::once((Join::And, first.as_ref()));
            let rest = rest
                .iter()
                .map(|(d, node)| (Join::Phrase(u32::from(*d)), node));
            join_all(first.chain(rest), lookup)
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Join {
    And,
    Or,
    Phrase(u32),
}

/// Folds operands from the left. The first one's operator is not used.
fn join_all<'a>(
    mut nodes: impl Iterator<Item = (Join, &'a Node)>,
    lookup: &'a impl Lookup,
) -> (Found, Places<'a>) {
    let Some((_, first)) = nodes.next() else {
        return (Found::No, Places::default());
    };
    let mut left = phrase_match(first, lookup);
    for (join, node) in nodes {
        if left.0 == Found::No && join != Join::Or {
            return (Found::No, Places::default());
        }
        left = combine(left, phrase_match(node, lookup), join);
    }
    left
}

fn combine<'a>(
    (l_found, mut l): (Found, Places<'a>),
    (r_found, mut r): (Found, Places<'a>),
    join: Join,
) -> (Found, Places<'a>) {
    let none = [l_found, r_found]
        .iter()
        .filter(|f| **f == Found::No)
        .count();
    if none == 2 || (none == 1 && join != Join::Or) {
        return (Found::No, Places::default());
    }
    if l_found == Found::Maybe || r_found == Found::Maybe {
        return (Found::Maybe, Places::default());
    }
    if l_found == Found::No {
        l = Places::default();
    }
    if r_found == Found::No {
        r = Places::default();
    }
    let (width, l_offset, r_offset) = match join {
        Join::Phrase(distance) => (distance + l.width + r.width, distance + r.width, 0),
        Join::And | Join::Or => {
            let width = l.width.max(r.width);
            (width, width - l.width, width - r.width)
        }
    };
    // Work on the listed positions, which for a negated side are the ones that do not match.
    let (both, left_only, right_only, negate) = match (join == Join::Or, l.negate, r.negate) {
        (false, false, false) => (true, false, false, false),
        (false, true, false) => (false, false, true, false),
        (false, false, true) => (false, true, false, false),
        (false, true, true) | (true, false, false) => (true, true, true, l.negate),
        (true, true, true) => (true, false, false, true),
        (true, true, false) => (false, true, false, true),
        (true, false, true) => (false, false, true, true),
    };
    let keep = Keep {
        both,
        left_only,
        right_only,
    };
    let at = merge(&l.at, l_offset, &r.at, r_offset, keep);
    let found = if at.is_empty() && !negate {
        Found::No
    } else {
        Found::Yes
    };
    (
        found,
        Places {
            at: Cow::Owned(at),
            negate,
            width,
        },
    )
}
