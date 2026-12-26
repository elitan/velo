//! Splits a function body into tokens that know where they are, so the SQL in between can be
//! taken out of the source as it is written.

use std::ops::Range;

use crate::error::{SqlError, SqlResult};

#[derive(Debug, Clone, PartialEq)]
pub(super) enum Tok {
    /// A keyword or unquoted name, in lowercase.
    Word(String),
    /// A name in double quotes, without them.
    Quoted(String),
    /// Any string constant: `'...'`, `E'...'` or `$tag$...$tag$`.
    Str,
    Number,
    /// `$1`
    Param(usize),
    /// `:=`
    Assign,
    /// `::`
    Cast,
    /// `..`
    DotDot,
    /// One of `,;()[].:`
    Punct(char),
    /// An operator like `+` or `<=`.
    Op,
    Eof,
}

#[derive(Debug, Clone)]
pub(super) struct Token {
    pub tok: Tok,
    pub span: Range<usize>,
}

/// The tokens of `src`. The last one is always [`Tok::Eof`]. Fails with the position of the problem.
pub(super) fn tokenize(src: &str) -> Result<Vec<Token>, (usize, SqlError)> {
    let mut lexer = Lexer { src, pos: 0 };
    let mut tokens = Vec::new();
    loop {
        let before = lexer.pos;
        lexer.skip_blanks().map_err(|e| (before, e))?;
        let start = lexer.pos;
        let tok = lexer.next().map_err(|e| (start, e))?;
        let done = tok == Tok::Eof;
        let span = start..lexer.pos;
        tokens.push(Token { tok, span });
        if done {
            return Ok(tokens);
        }
    }
}

struct Lexer<'a> {
    src: &'a str,
    pos: usize,
}

impl Lexer<'_> {
    fn at(&self, offset: usize) -> u8 {
        let byte = self.src.as_bytes().get(self.pos + offset);
        byte.copied().unwrap_or(0)
    }

    fn skip_while(&mut self, test: impl Fn(u8) -> bool) {
        let rest = &self.src.as_bytes()[self.pos..];
        self.pos += rest.iter().take_while(|b| test(**b)).count();
    }

    /// Skip white space and comments.
    fn skip_blanks(&mut self) -> SqlResult<()> {
        loop {
            match (self.at(0), self.at(1)) {
                (b' ' | b'\t' | b'\n' | b'\r' | b'\x0b' | b'\x0c', _) => self.pos += 1,
                (b'-', b'-') => self.skip_while(|b| b != b'\n'),
                (b'/', b'*') => self.skip_block_comment()?,
                _ => return Ok(()),
            }
        }
    }

    /// Comments can be nested.
    fn skip_block_comment(&mut self) -> SqlResult<()> {
        let mut depth = 0usize;
        loop {
            match (self.at(0), self.at(1)) {
                (b'/', b'*') => depth += 1,
                (b'*', b'/') => depth -= 1,
                _ if self.pos >= self.src.len() => {
                    return Err(SqlError::syntax("unterminated /* comment"));
                }
                _ => {
                    self.pos += 1;
                    continue;
                }
            }
            self.pos += 2;
            if depth == 0 {
                return Ok(());
            }
        }
    }

    fn next(&mut self) -> SqlResult<Tok> {
        let start = self.pos;
        Ok(match (self.at(0), self.at(1)) {
            _ if start >= self.src.len() => Tok::Eof,
            (b'\'', _) => self.string(false)?,
            (b'e' | b'E', b'\'') => {
                self.pos += 1;
                self.string(true)?
            }
            (b'"', _) => self.quoted_name()?,
            (b'$', _) => self.dollar()?,
            (b'0'..=b'9', _) | (b'.', b'0'..=b'9') => {
                self.number();
                Tok::Number
            }
            (b, _) if starts_name(b) => {
                self.skip_while(|b| starts_name(b) || b.is_ascii_digit() || b == b'$');
                Tok::Word(self.src[start..self.pos].to_ascii_lowercase())
            }
            (b':', b'=') => self.take(2, Tok::Assign),
            (b':', b':') => self.take(2, Tok::Cast),
            (b'.', b'.') => self.take(2, Tok::DotDot),
            (b @ (b',' | b';' | b'(' | b')' | b'[' | b']' | b'.' | b':'), _) => {
                self.take(1, Tok::Punct(b.into()))
            }
            (b, _) if is_operator(b) => {
                self.operator();
                Tok::Op
            }
            _ => {
                let c = self.src[start..].chars().next().unwrap_or_default();
                return Err(SqlError::syntax(format!("syntax error at or near \"{c}\"")));
            }
        })
    }

    fn take(&mut self, len: usize, tok: Tok) -> Tok {
        self.pos += len;
        tok
    }

    /// From the opening quote.
    fn string(&mut self, escapes: bool) -> SqlResult<Tok> {
        self.pos += 1;
        loop {
            match (self.at(0), self.at(1)) {
                _ if self.pos >= self.src.len() => {
                    return Err(SqlError::syntax("unterminated quoted string"));
                }
                (b'\'', b'\'') => self.pos += 2,
                (b'\'', _) => return Ok(self.take(1, Tok::Str)),
                (b'\\', _) if escapes => self.pos += 2,
                _ => self.pos += 1,
            }
        }
    }

    fn quoted_name(&mut self) -> SqlResult<Tok> {
        let start = self.pos + 1;
        self.pos = start;
        loop {
            match (self.at(0), self.at(1)) {
                _ if self.pos >= self.src.len() => {
                    return Err(SqlError::syntax("unterminated quoted identifier"));
                }
                (b'"', b'"') => self.pos += 2,
                (b'"', _) => break,
                _ => self.pos += 1,
            }
        }
        let name = self.src[start..self.pos].replace("\"\"", "\"");
        if name.is_empty() {
            return Err(SqlError::syntax("zero-length delimited identifier"));
        }
        Ok(self.take(1, Tok::Quoted(name)))
    }

    /// `$1`, `$$...$$` or `$tag$...$tag$`
    fn dollar(&mut self) -> SqlResult<Tok> {
        let start = self.pos;
        self.pos += 1;
        if self.at(0).is_ascii_digit() {
            self.skip_while(|b| b.is_ascii_digit());
            let number = self.src[start + 1..self.pos].parse().ok();
            let number = number.filter(|n| (1..=usize::from(u16::MAX)).contains(n));
            return match number {
                Some(n) => Ok(Tok::Param(n)),
                None => Err(no_parameter(&self.src[start + 1..self.pos])),
            };
        }
        self.skip_while(|b| starts_name(b) || b.is_ascii_digit());
        if self.at(0) != b'$' {
            return Err(SqlError::syntax("syntax error at or near \"$\""));
        }
        self.pos += 1;
        let quote = &self.src[start..self.pos];
        match self.src[self.pos..].find(quote) {
            Some(len) => self.pos += len + quote.len(),
            None => return Err(SqlError::syntax("unterminated dollar-quoted string")),
        }
        Ok(Tok::Str)
    }

    /// The exact syntax is checked by the parser of the expression. What matters here is that
    /// `1..10` is not a number.
    fn number(&mut self) {
        let start = self.pos;
        let is_hex = matches!(self.at(1), b'x' | b'X');
        let mut dot = false;
        loop {
            match (self.at(0), self.at(1)) {
                (b'.', next) if !dot && next != b'.' => dot = true,
                (b'+' | b'-', b'0'..=b'9')
                    if !is_hex && self.src[start..self.pos].ends_with(['e', 'E']) => {}
                (b'0'..=b'9' | b'a'..=b'z' | b'A'..=b'Z' | b'_', _) => {}
                _ => return,
            }
            self.pos += 1;
        }
    }

    /// As many operator characters as belong together. A comment ends the operator, and like in
    /// PostgreSQL `a=-1` is `a = -1`.
    fn operator(&mut self) {
        let start = self.pos;
        while is_operator(self.at(0))
            && !matches!((self.at(0), self.at(1)), (b'-', b'-') | (b'/', b'*'))
        {
            self.pos += 1;
        }
        let special = |b: u8| b"~!@#%^&|`?".contains(&b);
        while self.pos > start + 1 {
            let op = &self.src.as_bytes()[start..self.pos];
            if !matches!(op[op.len() - 1], b'+' | b'-') || op.iter().any(|b| special(*b)) {
                break;
            }
            self.pos -= 1;
        }
    }
}

pub(super) fn no_parameter(number: impl std::fmt::Display) -> SqlError {
    SqlError::Pg {
        code: "42P02",
        message: format!("there is no parameter ${number}"),
    }
}

fn starts_name(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_' || !b.is_ascii()
}

fn is_operator(b: u8) -> bool {
    b"+-*/<>=~!@#%^&|`?".contains(&b)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(src: &str) -> Vec<&str> {
        let tokens = tokenize(src).unwrap();
        let mut texts: Vec<_> = tokens.iter().map(|t| &src[t.span.clone()]).collect();
        assert_eq!(texts.pop(), Some(""));
        texts
    }

    #[test]
    fn strings_and_comments_are_skipped_as_a_whole() {
        assert_eq!(
            texts(r"a 'it''s ; -- x' E'\'; \\' $$ ' ; $x$ $$ $t$ $$ ; $t$ b"),
            [
                "a",
                "'it''s ; -- x'",
                r"E'\'; \\'",
                "$$ ' ; $x$ $$",
                "$t$ $$ ; $t$",
                "b"
            ]
        );
        assert_eq!(
            texts("a -- ' ; \n b /* 1 /* ; */ ' */ c /**/ d --"),
            ["a", "b", "c", "d"]
        );
        // Without the `E`, a backslash is just a character.
        assert_eq!(texts(r"'a\' b"), [r"'a\'", "b"]);
        for bad in [
            "'a", r"E'a\'", "$$ a $", "$x$ a $$", "/* /* */", "\"a", "\"\"",
        ] {
            assert!(tokenize(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn numbers_and_ranges() {
        assert_eq!(texts("1..10"), ["1", "..", "10"]);
        assert_eq!(texts("1.5..2."), ["1.5", "..", "2."]);
        assert_eq!(texts("a.b..c"), ["a", ".", "b", "..", "c"]);
        assert_eq!(
            texts("1e-5+.5 0x1e-5"),
            ["1e-5", "+", ".5", "0x1e", "-", "5"]
        );
        assert_eq!(texts("$1..$2"), ["$1", "..", "$2"]);
    }

    #[test]
    fn operators() {
        assert_eq!(texts("a:=-1"), ["a", ":=", "-", "1"]);
        assert_eq!(texts("a=-1"), ["a", "=", "-", "1"]);
        assert_eq!(texts("a::int->>'b'"), ["a", "::", "int", "->>", "'b'"]);
        assert_eq!(
            texts("<<l>>--x\nb<=c/*x*/"),
            ["<<", "l", ">>", "b", "<=", "c"]
        );
    }

    #[test]
    fn names() {
        let toks: Vec<_> = tokenize("Foo \"Foo\"\"x\" été a$1")
            .unwrap()
            .into_iter()
            .map(|t| t.tok)
            .collect();
        assert_eq!(
            toks,
            [
                Tok::Word("foo".into()),
                Tok::Quoted("Foo\"x".into()),
                Tok::Word("été".into()),
                Tok::Word("a$1".into()),
                Tok::Eof
            ]
        );
    }
}
