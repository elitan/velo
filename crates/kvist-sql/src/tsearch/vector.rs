//! `tsvector`: a sorted list of distinct lexemes with their positions in the document.

use std::fmt::{self, Write as _};

use serde::{Deserialize, Serialize};

use super::MAX_LEXEME_LEN;
use crate::error::{SqlError, SqlResult};

/// Largest position a lexeme can have. Later ones are recorded as this one.
pub(super) const MAX_POSITION: u16 = 16383;
const MAX_POSITIONS_PER_LEXEME: usize = 255;

/// A weight class: `D` (0, the default) to `A` (3).
pub type Weight = u8;

/// A place a lexeme occurs at, with its weight in the top two bits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Position(u16);

impl Position {
    pub fn new(at: usize, weight: Weight) -> Self {
        let at = at.min(MAX_POSITION as usize) as u16;
        Self(at | (u16::from(weight) << 14))
    }

    pub fn at(self) -> u16 {
        self.0 & MAX_POSITION
    }

    pub fn weight(self) -> Weight {
        (self.0 >> 14) as Weight
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Lexeme {
    pub word: String,
    /// Ascending; empty when the lexeme has no position information.
    pub positions: Vec<Position>,
}

/// Lexemes in ascending byte order, without duplicates.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(into = "String", try_from = "String")]
pub struct TsVector {
    lexemes: Vec<Lexeme>,
}

impl PartialOrd for TsVector {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for TsVector {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.lexemes
            .len()
            .cmp(&other.lexemes.len())
            .then_with(|| self.lexemes.cmp(&other.lexemes))
    }
}

impl From<TsVector> for String {
    fn from(vector: TsVector) -> Self {
        vector.to_string()
    }
}

impl TryFrom<String> for TsVector {
    type Error = SqlError;

    fn try_from(text: String) -> SqlResult<Self> {
        Self::parse(&text)
    }
}

/// Sorts positions, keeps the heaviest weight of each and applies PostgreSQL's limits.
fn normalize_positions(positions: &mut Vec<Position>) {
    positions.sort_unstable_by_key(|p| (p.at(), std::cmp::Reverse(p.weight())));
    positions.dedup_by_key(|p| p.at());
    positions.truncate(MAX_POSITIONS_PER_LEXEME);
}

impl TsVector {
    /// Builds a vector from lexemes in any order, merging repeated ones.
    pub fn from_lexemes(mut lexemes: Vec<Lexeme>) -> Self {
        // A stable sort keeps the positions of a repeated lexeme in document order.
        lexemes.sort_by(|a, b| a.word.cmp(&b.word));
        let mut merged: Vec<Lexeme> = Vec::with_capacity(lexemes.len());
        for lexeme in lexemes {
            match merged.last_mut() {
                Some(last) if last.word == lexeme.word => {
                    last.positions.extend(lexeme.positions);
                }
                _ => merged.push(lexeme),
            }
        }
        for lexeme in &mut merged {
            normalize_positions(&mut lexeme.positions);
        }
        Self { lexemes: merged }
    }

    pub fn lexemes(&self) -> &[Lexeme] {
        &self.lexemes
    }

    pub fn len(&self) -> usize {
        self.lexemes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.lexemes.is_empty()
    }

    /// Document length as ranking sees it: lexemes without positions count once.
    pub(super) fn word_count(&self) -> usize {
        self.lexemes.iter().map(|l| l.positions.len().max(1)).sum()
    }

    /// The lexemes equal to `word`, or starting with it when `prefix` is set.
    pub fn find(&self, word: &str, prefix: bool) -> &[Lexeme] {
        let from = self.lexemes.partition_point(|l| l.word.as_str() < word);
        let matches = |l: &Lexeme| {
            if prefix {
                l.word.starts_with(word)
            } else {
                l.word == word
            }
        };
        let rest = &self.lexemes[from..];
        let n = if prefix {
            rest.partition_point(matches)
        } else {
            usize::from(rest.first().is_some_and(matches))
        };
        &rest[..n]
    }

    /// Parses the text form, e.g. `'fat':2A 'rat':3,7`.
    pub fn parse(input: &str) -> SqlResult<Self> {
        let syntax_error = || SqlError::syntax(format!("syntax error in tsvector: \"{input}\""));
        let mut scanner = LexemeScanner::new(input);
        let mut lexemes = Vec::new();
        loop {
            scanner.skip_spaces();
            let Some(word) = scanner
                .lexeme(LexemeStyle::Vector)
                .ok_or_else(syntax_error)?
            else {
                break;
            };
            if word.len() >= MAX_LEXEME_LEN {
                return Err(SqlError::Pg {
                    code: "54000",
                    message: format!(
                        "word is too long ({} bytes, max {} bytes)",
                        word.len(),
                        MAX_LEXEME_LEN - 1
                    ),
                });
            }
            let mut positions = Vec::new();
            if scanner.eat(':') {
                loop {
                    let at = scanner.number().ok_or_else(syntax_error)?;
                    if at == 0 {
                        return Err(SqlError::syntax(format!(
                            "wrong position info in tsvector: \"{input}\""
                        )));
                    }
                    let weight = match scanner.peek() {
                        Some('a' | 'A' | '*') => Some(3),
                        Some('b' | 'B') => Some(2),
                        Some('c' | 'C') => Some(1),
                        Some('d' | 'D') => Some(0),
                        _ => None,
                    };
                    if weight.is_some() {
                        scanner.bump();
                    }
                    positions.push(Position::new(at, weight.unwrap_or(0)));
                    if !scanner.eat(',') {
                        break;
                    }
                }
                if scanner.peek().is_some_and(|c| !c.is_whitespace()) {
                    return Err(syntax_error());
                }
            }
            lexemes.push(Lexeme { word, positions });
        }
        Ok(Self::from_lexemes(lexemes))
    }

    /// Removes positions and weights.
    pub fn strip(mut self) -> Self {
        for lexeme in &mut self.lexemes {
            lexeme.positions = Vec::new();
        }
        self
    }

    pub fn set_weight(mut self, weight: Weight) -> Self {
        for position in self.lexemes.iter_mut().flat_map(|l| &mut l.positions) {
            *position = Position::new(position.at() as usize, weight);
        }
        self
    }

    /// `self || other`: the positions of `other` continue after the last one of `self`.
    pub fn concat(mut self, other: &Self) -> Self {
        let offset = self
            .lexemes
            .iter()
            .filter_map(|l| l.positions.last())
            .map(|p| p.at() as usize)
            .max()
            .unwrap_or(0);
        self.lexemes.extend(other.lexemes.iter().map(|l| {
            Lexeme {
                word: l.word.clone(),
                positions: l
                    .positions
                    .iter()
                    .map(|p| Position::new(p.at() as usize + offset, p.weight()))
                    .collect(),
            }
        }));
        Self::from_lexemes(self.lexemes)
    }

    /// Appends the row encoding of this vector.
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&(self.lexemes.len() as u32).to_le_bytes());
        for lexeme in &self.lexemes {
            out.extend_from_slice(&(lexeme.word.len() as u16).to_le_bytes());
            out.extend_from_slice(lexeme.word.as_bytes());
            out.push(lexeme.positions.len() as u8);
            for position in &lexeme.positions {
                out.extend_from_slice(&position.0.to_le_bytes());
            }
        }
    }

    /// The binary form drivers expect.
    pub fn encode_wire(&self) -> Vec<u8> {
        let mut out = (self.lexemes.len() as i32).to_be_bytes().to_vec();
        for lexeme in &self.lexemes {
            out.extend_from_slice(lexeme.word.as_bytes());
            out.push(0);
            out.extend_from_slice(&(lexeme.positions.len() as u16).to_be_bytes());
            for position in &lexeme.positions {
                out.extend_from_slice(&position.0.to_be_bytes());
            }
        }
        out
    }

    /// Reads what [`Self::encode`] wrote. `None` means the bytes are damaged.
    pub fn decode(mut bytes: &[u8]) -> Option<Self> {
        fn take<'a>(bytes: &mut &'a [u8], n: usize) -> Option<&'a [u8]> {
            let (head, tail) = bytes.split_at_checked(n)?;
            *bytes = tail;
            Some(head)
        }
        let count = u32::from_le_bytes(take(&mut bytes, 4)?.try_into().ok()?) as usize;
        let mut lexemes = Vec::with_capacity(count.min(bytes.len()));
        for _ in 0..count {
            let len = u16::from_le_bytes(take(&mut bytes, 2)?.try_into().ok()?) as usize;
            let word = std::str::from_utf8(take(&mut bytes, len)?)
                .ok()?
                .to_string();
            let count = take(&mut bytes, 1)?[0] as usize;
            let positions = take(&mut bytes, count * 2)?
                .as_chunks::<2>()
                .0
                .iter()
                .map(|b| Position(u16::from_le_bytes([b[0], b[1]])))
                .collect();
            lexemes.push(Lexeme { word, positions });
        }
        bytes.is_empty().then_some(Self { lexemes })
    }
}

/// Writes a quoted lexeme, doubling quotes and backslashes.
pub(super) fn write_quoted(out: &mut impl fmt::Write, word: &str) -> fmt::Result {
    out.write_char('\'')?;
    for c in word.chars() {
        if matches!(c, '\'' | '\\') {
            out.write_char(c)?;
        }
        out.write_char(c)?;
    }
    out.write_char('\'')
}

impl fmt::Display for TsVector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, lexeme) in self.lexemes.iter().enumerate() {
            if i > 0 {
                f.write_char(' ')?;
            }
            write_quoted(f, &lexeme.word)?;
            for (i, position) in lexeme.positions.iter().enumerate() {
                f.write_char(if i == 0 { ':' } else { ',' })?;
                write!(f, "{}", position.at())?;
                match position.weight() {
                    3 => f.write_char('A')?,
                    2 => f.write_char('B')?,
                    1 => f.write_char('C')?,
                    _ => {}
                }
            }
        }
        Ok(())
    }
}

/// Which characters end an unquoted lexeme, and whether quotes and escapes are special.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum LexemeStyle {
    Vector,
    Query,
    WebSearch,
}

/// Reads lexemes from the text forms of `tsvector` and `tsquery`.
pub(super) struct LexemeScanner<'a> {
    rest: std::str::Chars<'a>,
}

impl<'a> LexemeScanner<'a> {
    pub fn new(input: &'a str) -> Self {
        Self {
            rest: input.chars(),
        }
    }

    pub fn rest(&self) -> &'a str {
        self.rest.as_str()
    }

    pub fn peek(&self) -> Option<char> {
        self.rest.clone().next()
    }

    pub fn bump(&mut self) -> Option<char> {
        self.rest.next()
    }

    pub fn eat(&mut self, want: char) -> bool {
        let found = self.peek() == Some(want);
        if found {
            self.bump();
        }
        found
    }

    pub fn skip_spaces(&mut self) {
        while self.peek().is_some_and(char::is_whitespace) {
            self.bump();
        }
    }

    /// Unsigned digits; numbers too large to hold saturate.
    pub fn number(&mut self) -> Option<usize> {
        let mut value = None;
        while let Some(digit) = self.peek().and_then(|c| c.to_digit(10)) {
            self.bump();
            value = Some(
                value
                    .unwrap_or(0usize)
                    .saturating_mul(10)
                    .saturating_add(digit as usize),
            );
        }
        value
    }

    /// The lexeme at the current position. `Some(None)` is the end of the input, `None` a syntax
    /// error.
    #[allow(clippy::option_option)]
    pub fn lexeme(&mut self, style: LexemeStyle) -> Option<Option<String>> {
        if self.peek().is_none() {
            return Some(None);
        }
        let mut word = String::new();
        if style != LexemeStyle::WebSearch && self.eat('\'') {
            loop {
                match self.bump()? {
                    '\'' if !self.eat('\'') => break,
                    '\'' => word.push('\''),
                    '\\' => word.push(self.bump()?),
                    c => word.push(c),
                }
            }
            return (!word.is_empty()).then_some(Some(word));
        }
        while let Some(c) = self.peek() {
            let ends = match c {
                c if c.is_whitespace() => true,
                // A leading colon is part of the lexeme.
                ':' => !word.is_empty(),
                '"' => style == LexemeStyle::WebSearch,
                '!' | '&' | '|' | '(' | ')' | '<' => style != LexemeStyle::Vector,
                _ => false,
            };
            if ends {
                break;
            }
            self.bump();
            if c == '\\' && style != LexemeStyle::WebSearch {
                word.push(self.bump()?);
            } else {
                word.push(c);
            }
        }
        (!word.is_empty()).then_some(Some(word))
    }
}
