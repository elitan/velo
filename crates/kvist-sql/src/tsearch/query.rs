//! `tsquery`: a boolean and phrase expression over lexemes.

use std::cmp::Ordering;
use std::fmt::{self, Write as _};

use serde::{Deserialize, Serialize};

use super::vector::{LexemeScanner, LexemeStyle, MAX_POSITION, write_quoted};
use super::{Config, analyze};
use crate::error::{SqlError, SqlResult};

/// Nesting allowed in a query, so that recursive evaluation cannot overflow the stack.
const MAX_DEPTH: usize = 256;
const MAX_DISTANCE: usize = 16384;

/// One lexeme to look for.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Term {
    pub word: String,
    /// Weights a position may have, as a bit per class (`D` is bit 0). Zero allows all.
    pub weights: u8,
    /// Whether lexemes starting with `word` match too.
    pub prefix: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Node {
    Term(Term),
    Not(Box<Node>),
    /// Two or more operands.
    And(Vec<Node>),
    /// Two or more operands.
    Or(Vec<Node>),
    /// `first <d1> n1 <d2> n2 ...`: each node a given distance after the match so far.
    Phrase(Box<Node>, Vec<(u16, Node)>),
}

/// A text search query. The empty query matches nothing.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(into = "String", try_from = "String")]
pub struct TsQuery {
    root: Option<Node>,
}

/// How the words of one operand are combined.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Join {
    And,
    Phrase,
}

/// A query being built: stop words stay in as `None` until their distances are accounted for.
type Draft = Option<Node>;

/// A subquery after stop words were removed, with the distance those words covered on each side.
struct Cleaned {
    node: Draft,
    left: usize,
    right: usize,
}

impl Cleaned {
    fn kept(node: Node) -> Self {
        Self {
            node: Some(node),
            left: 0,
            right: 0,
        }
    }

    fn removed() -> Self {
        Self {
            node: None,
            left: 0,
            right: 0,
        }
    }

    fn not(self) -> Self {
        Self {
            node: self.node.map(|n| Node::Not(Box::new(n))),
            ..self
        }
    }

    /// Joins two operands with `&`, `|` or, when `distance` is given, a phrase operator.
    fn join(self, other: Self, op: Op) -> SqlResult<Self> {
        let distance = match op {
            Op::Phrase(d) => Some(usize::from(d)),
            _ => None,
        };
        let (l, r) = (self, other);
        Ok(match (l.node, r.node, distance) {
            (None, None, Some(d)) => {
                let width = l.left + d + r.left;
                Self {
                    node: None,
                    left: width,
                    right: width,
                }
            }
            (None, None, None) => {
                let width = l.left.max(r.left);
                Self {
                    node: None,
                    left: width,
                    right: width,
                }
            }
            (None, node, Some(d)) => Self {
                node,
                left: l.left + d + r.left,
                right: r.right,
            },
            (None, node, None) => Self {
                node,
                left: r.left,
                right: r.right,
            },
            (node, None, Some(d)) => Self {
                node,
                left: l.left,
                right: l.right + d + r.right,
            },
            (node, None, None) => Self {
                node,
                left: l.left,
                right: l.right,
            },
            (Some(a), Some(b), Some(d)) => {
                let distance = d + l.right + r.left;
                if distance > MAX_DISTANCE {
                    return Err(distance_error());
                }
                Self {
                    node: Some(phrase(a, distance as u16, b)),
                    left: l.left,
                    right: r.right,
                }
            }
            (Some(a), Some(b), None) => Self::kept(match op {
                Op::Or => any_of(a, b),
                _ => all_of(a, b),
            }),
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Op {
    Or,
    And,
    Phrase(u16),
}

impl Op {
    fn precedence(self) -> u8 {
        match self {
            Self::Or => 1,
            Self::And => 2,
            Self::Phrase(_) => 3,
        }
    }
}

fn distance_error() -> SqlError {
    SqlError::Pg {
        code: "22023",
        message: format!(
            "distance in phrase operator must be an integer value between zero and {MAX_DISTANCE} inclusive"
        ),
    }
}

fn all_of(a: Node, b: Node) -> Node {
    let mut nodes = match a {
        Node::And(nodes) => nodes,
        node => vec![node],
    };
    match b {
        Node::And(more) => nodes.extend(more),
        node => nodes.push(node),
    }
    Node::And(nodes)
}

fn any_of(a: Node, b: Node) -> Node {
    let mut nodes = match a {
        Node::Or(nodes) => nodes,
        node => vec![node],
    };
    match b {
        Node::Or(more) => nodes.extend(more),
        node => nodes.push(node),
    }
    Node::Or(nodes)
}

fn phrase(a: Node, distance: u16, b: Node) -> Node {
    match a {
        Node::Phrase(first, mut rest) => {
            rest.push((distance, b));
            Node::Phrase(first, rest)
        }
        first => Node::Phrase(Box::new(first), vec![(distance, b)]),
    }
}

impl Node {
    fn depth(&self) -> usize {
        1 + match self {
            Self::Term(_) => 0,
            Self::Not(node) => node.depth(),
            Self::And(nodes) | Self::Or(nodes) => nodes.iter().map(Self::depth).max().unwrap_or(0),
            Self::Phrase(first, rest) => rest
                .iter()
                .map(|(_, node)| node.depth())
                .max()
                .unwrap_or(0)
                .max(first.depth()),
        }
    }

    fn collect_terms<'a>(&'a self, out: &mut Vec<&'a Term>) {
        match self {
            Self::Term(term) => out.push(term),
            Self::Not(node) => node.collect_terms(out),
            Self::And(nodes) | Self::Or(nodes) => {
                nodes.iter().for_each(|node| node.collect_terms(out));
            }
            Self::Phrase(first, rest) => {
                first.collect_terms(out);
                rest.iter().for_each(|(_, node)| node.collect_terms(out));
            }
        }
    }

    /// Number of lexemes and operators, counting `a & b & c` as three lexemes and two operators.
    fn count(&self) -> usize {
        match self {
            Self::Term(_) => 1,
            Self::Not(node) => 1 + node.count(),
            Self::And(nodes) | Self::Or(nodes) => {
                nodes.len() - 1 + nodes.iter().map(Self::count).sum::<usize>()
            }
            Self::Phrase(first, rest) => {
                rest.len() + first.count() + rest.iter().map(|(_, n)| n.count()).sum::<usize>()
            }
        }
    }

    fn precedence(&self) -> u8 {
        match self {
            Self::Or(_) => 1,
            Self::And(_) => 2,
            Self::Phrase(..) => 3,
            Self::Not(_) | Self::Term(_) => 4,
        }
    }

    fn write(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Term(term) => fmt::Display::fmt(term, f),
            Self::Not(node) => {
                f.write_char('!')?;
                node.write_inside(4, f)
            }
            Self::And(nodes) | Self::Or(nodes) => {
                let separator = if matches!(self, Self::And(_)) {
                    " & "
                } else {
                    " | "
                };
                for (i, node) in nodes.iter().enumerate() {
                    if i > 0 {
                        f.write_str(separator)?;
                    }
                    node.write_inside(self.precedence(), f)?;
                }
                Ok(())
            }
            Self::Phrase(first, rest) => {
                first.write_inside(3, f)?;
                for (distance, node) in rest {
                    match distance {
                        1 => f.write_str(" <-> ")?,
                        d => write!(f, " <{d}> ")?,
                    }
                    // Phrases group from the left, so one on the right keeps its parentheses.
                    node.write_inside(4, f)?;
                }
                Ok(())
            }
        }
    }

    /// Writes an operand of an operator with the given precedence.
    fn write_inside(&self, precedence: u8, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.precedence() < precedence {
            f.write_str("( ")?;
            self.write(f)?;
            f.write_str(" )")
        } else {
            self.write(f)
        }
    }

    /// Appends the wire form: each operator before its operands, the last operand first.
    fn encode_wire(&self, out: &mut Vec<u8>) {
        const AND: u8 = 2;
        const OR: u8 = 3;
        const PHRASE: u8 = 4;
        match self {
            Self::Term(term) => {
                out.extend_from_slice(&[1, term.weights, u8::from(term.prefix)]);
                out.extend_from_slice(term.word.as_bytes());
                out.push(0);
            }
            Self::Not(node) => {
                out.extend_from_slice(&[2, 1]);
                node.encode_wire(out);
            }
            Self::And(nodes) | Self::Or(nodes) => {
                let op = if matches!(self, Self::And(_)) {
                    AND
                } else {
                    OR
                };
                for node in nodes[1..].iter().rev() {
                    out.extend_from_slice(&[2, op]);
                    node.encode_wire(out);
                }
                nodes[0].encode_wire(out);
            }
            Self::Phrase(first, rest) => {
                for (distance, node) in rest.iter().rev() {
                    out.extend_from_slice(&[2, PHRASE]);
                    out.extend_from_slice(&distance.to_be_bytes());
                    node.encode_wire(out);
                }
                first.encode_wire(out);
            }
        }
    }
}

impl fmt::Display for Term {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write_quoted(f, &self.word)?;
        if self.prefix || self.weights != 0 {
            f.write_char(':')?;
        }
        if self.prefix {
            f.write_char('*')?;
        }
        for (bit, name) in [(3, 'A'), (2, 'B'), (1, 'C'), (0, 'D')] {
            if self.weights & (1 << bit) != 0 {
                f.write_char(name)?;
            }
        }
        Ok(())
    }
}

impl fmt::Display for TsQuery {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.root.as_ref().map_or(Ok(()), |root| root.write(f))
    }
}

impl From<TsQuery> for String {
    fn from(query: TsQuery) -> Self {
        query.to_string()
    }
}

impl TryFrom<String> for TsQuery {
    type Error = SqlError;

    fn try_from(text: String) -> SqlResult<Self> {
        Self::parse(&text)
    }
}

impl PartialOrd for TsQuery {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for TsQuery {
    fn cmp(&self, other: &Self) -> Ordering {
        self.node_count()
            .cmp(&other.node_count())
            .then_with(|| self.to_string().cmp(&other.to_string()))
    }
}

impl TsQuery {
    fn new(root: Draft) -> SqlResult<Self> {
        match &root {
            Some(node) if node.depth() > MAX_DEPTH => Err(too_deep()),
            _ => Ok(Self { root }),
        }
    }

    pub fn root(&self) -> Option<&Node> {
        self.root.as_ref()
    }

    pub fn node_count(&self) -> usize {
        self.root.as_ref().map_or(0, Node::count)
    }

    /// Every lexeme of the query, left to right.
    pub fn terms(&self) -> Vec<&Term> {
        let mut terms = Vec::new();
        if let Some(root) = &self.root {
            root.collect_terms(&mut terms);
        }
        terms
    }

    /// `text::tsquery`: operands are taken as they are.
    pub fn parse(input: &str) -> SqlResult<Self> {
        Parser::new(input, None).parse()
    }

    /// `to_tsquery`: operands are normalized like document text.
    pub fn from_operators(config: Config, input: &str) -> SqlResult<Self> {
        Parser::new(input, Some(config)).parse()
    }

    /// `plainto_tsquery`: every word must occur.
    pub fn plain(config: Config, text: &str) -> SqlResult<Self> {
        Self::new(operand(config, text, 0, false, Join::And)?.node)
    }

    /// `phraseto_tsquery`: the words must occur in this order.
    pub fn phrase(config: Config, text: &str) -> SqlResult<Self> {
        Self::new(operand(config, text, 0, false, Join::Phrase)?.node)
    }

    /// `websearch_to_tsquery`: quoted phrases, `or` and `-`; never a syntax error.
    pub fn web_search(config: Config, input: &str) -> SqlResult<Self> {
        let mut scanner = LexemeScanner::new(input);
        // `alternatives` holds what `or` separates, each a conjunction.
        let mut all: Option<Cleaned> = None;
        let mut any: Option<Cleaned> = None;
        let mut negations = 0;
        let mut after_operand = false;
        loop {
            scanner.skip_spaces();
            if after_operand && at_or_operator(scanner.rest()) {
                scanner.bump();
                scanner.bump();
                any = Some(join_optional(any, all.take(), Op::Or)?);
                after_operand = false;
                continue;
            }
            if matches!(scanner.peek(), Some('!' | '&' | '|' | '(' | ')' | '<')) {
                scanner.bump();
                continue;
            }
            after_operand = false;
            let mut value = match scanner.peek() {
                None => {
                    if negations > 0 {
                        // A trailing `-` negates nothing.
                        all = Some(join_optional(all, Some(Cleaned::removed()), Op::And)?);
                    }
                    break;
                }
                Some('-') => {
                    scanner.bump();
                    negations += 1;
                    if negations > MAX_DEPTH {
                        return Err(too_deep());
                    }
                    continue;
                }
                Some('"') => {
                    scanner.bump();
                    let mut quoted = String::new();
                    while let Some(c) = scanner.bump().filter(|&c| c != '"') {
                        quoted.push(c);
                    }
                    operand(config, &quoted, 0, false, Join::Phrase)?
                }
                Some(_) => match scanner.lexeme(LexemeStyle::WebSearch) {
                    Some(Some(word)) => operand(config, &word, 0, false, Join::Phrase)?,
                    _ => break,
                },
            };
            for _ in 0..std::mem::take(&mut negations) {
                value = value.not();
            }
            all = Some(join_optional(all, Some(value), Op::And)?);
            after_operand = true;
        }
        let result = join_optional(any, all, Op::Or)?;
        Self::new(result.node)
    }

    /// `a && b`, `a || b`: an empty side is ignored.
    pub fn and(self, other: Self) -> SqlResult<Self> {
        self.combine(other, all_of)
    }

    pub fn or(self, other: Self) -> SqlResult<Self> {
        self.combine(other, any_of)
    }

    /// `a <-> b`.
    pub fn followed_by(self, other: Self, distance: i64) -> SqlResult<Self> {
        let distance = u16::try_from(distance)
            .ok()
            .filter(|&d| usize::from(d) <= MAX_DISTANCE)
            .ok_or_else(distance_error)?;
        self.combine(other, |a, b| phrase(a, distance, b))
    }

    fn combine(self, other: Self, f: impl FnOnce(Node, Node) -> Node) -> SqlResult<Self> {
        Self::new(match (self.root, other.root) {
            (Some(a), Some(b)) => Some(f(a, b)),
            (a, b) => a.or(b),
        })
    }

    /// `!!a`.
    pub fn negate(self) -> SqlResult<Self> {
        Self::new(self.root.map(|node| Node::Not(Box::new(node))))
    }

    /// The binary form drivers expect.
    pub fn encode_wire(&self) -> Vec<u8> {
        let mut out = (self.node_count() as i32).to_be_bytes().to_vec();
        if let Some(root) = &self.root {
            root.encode_wire(&mut out);
        }
        out
    }
}

fn too_deep() -> SqlError {
    SqlError::Pg {
        code: "54001",
        message: "tsquery is nested too deeply".into(),
    }
}

fn join_optional(a: Option<Cleaned>, b: Option<Cleaned>, op: Op) -> SqlResult<Cleaned> {
    match (a, b) {
        (Some(a), Some(b)) => a.join(b, op),
        (a, b) => Ok(a.or(b).unwrap_or_else(Cleaned::removed)),
    }
}

/// Whether `rest` starts with the word `or` and has something after it.
fn at_or_operator(rest: &str) -> bool {
    let Some(after) = rest
        .get(..2)
        .filter(|w| w.eq_ignore_ascii_case("or"))
        .map(|_| &rest[2..])
    else {
        return false;
    };
    let ends_word = after
        .chars()
        .next()
        .is_some_and(|c| !matches!(c, '-' | '_') && !c.is_alphanumeric());
    // The character right after `or` does not count as an operand.
    ends_word && after.chars().skip(1).any(|c| !c.is_whitespace())
}

/// Normalizes the text of one operand, joining its words with `join`.
fn operand(
    config: Config,
    text: &str,
    weights: u8,
    prefix: bool,
    join: Join,
) -> SqlResult<Cleaned> {
    let op = match join {
        Join::And => Op::And,
        Join::Phrase => Op::Phrase(1),
    };
    let mut result: Option<Cleaned> = None;
    let mut last = 0;
    let mut error = None;
    analyze(config, text, &mut |position, word| {
        if error.is_some() {
            return;
        }
        // Stop words in between leave gaps in the positions.
        if let Some(cleaned) = result.as_mut().filter(|_| op != Op::And) {
            cleaned.right += position - last - 1;
        }
        last = position;
        let term = Cleaned::kept(Node::Term(Term {
            word,
            weights,
            prefix,
        }));
        match join_optional(result.take(), Some(term), op) {
            Ok(joined) => result = Some(joined),
            Err(e) => error = Some(e),
        }
    });
    match error {
        Some(e) => Err(e),
        None => Ok(result.unwrap_or_else(Cleaned::removed)),
    }
}

/// Parser of the operator syntax: `'fat' & ( cat:* | !rat:AB ) <-> dog`.
struct Parser<'a> {
    input: &'a str,
    scanner: LexemeScanner<'a>,
    config: Option<Config>,
}

impl<'a> Parser<'a> {
    fn new(input: &'a str, config: Option<Config>) -> Self {
        Self {
            input,
            scanner: LexemeScanner::new(input),
            config,
        }
    }

    fn syntax_error(&self) -> SqlError {
        SqlError::syntax(format!("syntax error in tsquery: \"{}\"", self.input))
    }

    fn parse(mut self) -> SqlResult<TsQuery> {
        self.scanner.skip_spaces();
        if self.scanner.peek().is_none() {
            return Ok(TsQuery::default());
        }
        let result = self.expression(0, 0)?;
        self.scanner.skip_spaces();
        if self.scanner.peek().is_some() {
            return Err(self.syntax_error());
        }
        TsQuery::new(result.node)
    }

    /// Parses operators that bind at least as tightly as `min`.
    fn expression(&mut self, min: u8, depth: usize) -> SqlResult<Cleaned> {
        let mut left = self.operand(depth)?;
        while let Some(op) = self.operator(min)? {
            let right = self.expression(op.precedence() + 1, depth)?;
            left = left.join(right, op)?;
        }
        Ok(left)
    }

    fn operand(&mut self, depth: usize) -> SqlResult<Cleaned> {
        if depth > MAX_DEPTH {
            return Err(too_deep());
        }
        self.scanner.skip_spaces();
        match self.scanner.peek() {
            None => Err(SqlError::syntax(format!(
                "no operand in tsquery: \"{}\"",
                self.input
            ))),
            Some('!') => {
                self.scanner.bump();
                Ok(self.operand(depth + 1)?.not())
            }
            Some('(') => {
                self.scanner.bump();
                let inner = self.expression(0, depth + 1)?;
                self.scanner.skip_spaces();
                if !self.scanner.eat(')') {
                    return Err(self.syntax_error());
                }
                Ok(inner)
            }
            Some(':') => Err(self.syntax_error()),
            Some(_) => {
                let word = self
                    .scanner
                    .lexeme(LexemeStyle::Query)
                    .flatten()
                    .ok_or_else(|| self.syntax_error())?;
                let (weights, prefix) = self.modifiers();
                match self.config {
                    Some(config) => operand(config, &word, weights, prefix, Join::Phrase),
                    None => {
                        if word.len() >= super::MAX_LEXEME_LEN {
                            return Err(SqlError::Pg {
                                code: "54000",
                                message: format!("word is too long in tsquery: \"{word}\""),
                            });
                        }
                        Ok(Cleaned::kept(Node::Term(Term {
                            word,
                            weights,
                            prefix,
                        })))
                    }
                }
            }
        }
    }

    /// Reads `:*AB` after a lexeme.
    fn modifiers(&mut self) -> (u8, bool) {
        let (mut weights, mut prefix) = (0, false);
        if self.scanner.eat(':') {
            loop {
                match self.scanner.peek() {
                    Some('a' | 'A') => weights |= 1 << 3,
                    Some('b' | 'B') => weights |= 1 << 2,
                    Some('c' | 'C') => weights |= 1 << 1,
                    Some('d' | 'D') => weights |= 1,
                    Some('*') => prefix = true,
                    _ => break,
                }
                self.scanner.bump();
            }
        }
        (weights, prefix)
    }

    /// Consumes the next operator if it binds at least as tightly as `min`.
    fn operator(&mut self, min: u8) -> SqlResult<Option<Op>> {
        self.scanner.skip_spaces();
        let before = LexemeScanner::new(self.scanner.rest());
        let op = match self.scanner.bump() {
            Some('&') => Op::And,
            Some('|') => Op::Or,
            Some('<') => {
                let distance = if self.scanner.eat('-') {
                    1
                } else {
                    self.scanner.number().ok_or_else(|| self.syntax_error())?
                };
                if !self.scanner.eat('>') {
                    return Err(self.syntax_error());
                }
                if distance > MAX_DISTANCE {
                    return Err(distance_error());
                }
                Op::Phrase(distance as u16)
            }
            None | Some(')') => {
                self.scanner = before;
                return Ok(None);
            }
            Some(_) => return Err(self.syntax_error()),
        };
        if op.precedence() < min {
            self.scanner = before;
            return Ok(None);
        }
        Ok(Some(op))
    }
}

const _: () = assert!(MAX_DISTANCE == MAX_POSITION as usize + 1);
