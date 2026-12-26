use crate::error::{SqlError, SqlResult};

#[derive(Debug, Clone, PartialEq)]
pub enum Token {
    // Identifiers & literals
    Ident(String),
    QuotedIdent(String),
    StringLit(String),
    IntLit(i64),
    FloatLit(f64),
    NumericLit(String),
    Param(usize), // $1, $2, ...

    // Punctuation & operators
    LParen,
    RParen,
    LBracket,
    RBracket,
    Comma,
    Semi,
    Dot,
    At,              // @
    DoubleColon,     // ::
    Arrow,           // ->
    DoubleArrow,     // ->>
    HashArrow,       // #>
    HashDoubleArrow, // #>>
    AtGt,            // @>
    LtAt,            // <@
    AmpAmp,          // &&
    Question,        // ?
    QuestionPipe,    // ?|
    QuestionAmp,     // ?&
    VecL2,           // <->
    VecCosine,       // <=>
    VecIp,           // <#>
    AtAt,            // @@
    BangBang,        // !!
    Concat,          // ||
    Plus,
    Minus,
    Star,
    Slash,
    Percent,
    Amp,  // &
    Pipe, // |
    Eq,
    Neq, // != or <>
    Lt,
    Lte,
    Gt,
    Gte,
    Tilde,         // ~
    TildeStar,     // ~*
    BangTilde,     // !~
    BangTildeStar, // !~*
    Eof,
}

pub fn tokenize(input: &str) -> SqlResult<Vec<Token>> {
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut tokens = Vec::new();

    while i < len {
        let b = bytes[i];
        // Whitespace
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        // Line comment --
        if b == b'-' && i + 1 < len && bytes[i + 1] == b'-' {
            i += 2;
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        // Block comment /* ... */
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
            i += 2;
            let mut depth = 1usize;
            while i + 1 < len && depth > 0 {
                if bytes[i] == b'/' && bytes[i + 1] == b'*' {
                    depth += 1;
                    i += 2;
                } else if bytes[i] == b'*' && bytes[i + 1] == b'/' {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            continue;
        }

        // Single-quoted string literal (and Postgres E'...' escape string)
        if b == b'\'' || ((b == b'E' || b == b'e') && i + 1 < len && bytes[i + 1] == b'\'') {
            let escape_mode = b != b'\'';
            if escape_mode {
                i += 1;
            }
            i += 1; // skip opening '
            let mut s = String::new();
            let mut closed = false;
            while i < len {
                let ch = input[i..].chars().next().unwrap();
                let ch_len = ch.len_utf8();
                if ch == '\'' {
                    if i + 1 < len && bytes[i + 1] == b'\'' {
                        s.push('\'');
                        i += 2;
                        continue;
                    }
                    i += 1;
                    closed = true;
                    break;
                }
                if escape_mode && ch == '\\' && i + 1 < len {
                    i += 1;
                    let esc = input[i..].chars().next().unwrap();
                    match esc {
                        'n' => s.push('\n'),
                        'r' => s.push('\r'),
                        't' => s.push('\t'),
                        '\\' => s.push('\\'),
                        '\'' => s.push('\''),
                        other => s.push(other),
                    }
                    i += esc.len_utf8();
                    continue;
                }
                s.push(ch);
                i += ch_len;
            }
            if !closed {
                return Err(SqlError::syntax("unterminated quoted string"));
            }
            tokens.push(Token::StringLit(s));
            continue;
        }

        // Double-quoted identifier
        if b == b'"' {
            i += 1;
            let mut s = String::new();
            let mut closed = false;
            while i < len {
                let ch = input[i..].chars().next().unwrap();
                let ch_len = ch.len_utf8();
                if ch == '"' {
                    if i + 1 < len && bytes[i + 1] == b'"' {
                        s.push('"');
                        i += 2;
                        continue;
                    }
                    i += 1;
                    closed = true;
                    break;
                }
                s.push(ch);
                i += ch_len;
            }
            if !closed {
                return Err(SqlError::syntax("unterminated quoted identifier"));
            }
            tokens.push(Token::QuotedIdent(s));
            continue;
        }

        // Positional parameter $1, $2... or dollar-quoted string $$...$$
        if b == b'$' {
            if i + 1 < len && bytes[i + 1] == b'$' {
                i += 2;
                let start = i;
                let mut found = None;
                while i + 1 < len {
                    if bytes[i] == b'$' && bytes[i + 1] == b'$' {
                        found = Some(i);
                        i += 2;
                        break;
                    }
                    i += 1;
                }
                let end = found.ok_or_else(|| SqlError::syntax("unterminated $$ string"))?;
                tokens.push(Token::StringLit(input[start..end].to_string()));
                continue;
            }
            i += 1;
            let start = i;
            while i < len && bytes[i].is_ascii_digit() {
                i += 1;
            }
            if start == i {
                return Err(SqlError::syntax("expected parameter number after '$'"));
            }
            let n: usize = input[start..i]
                .parse()
                .map_err(|_| SqlError::syntax("invalid parameter number"))?;
            if n == 0 {
                return Err(SqlError::syntax("parameter numbers start at $1"));
            }
            // The wire protocol counts parameters with 16 bits.
            if n > usize::from(u16::MAX) {
                return Err(SqlError::syntax(format!("there is no parameter ${n}")));
            }
            tokens.push(Token::Param(n));
            continue;
        }

        // Numbers
        if b.is_ascii_digit() {
            let start = i;
            let mut is_float = false;
            while i < len && bytes[i].is_ascii_digit() {
                i += 1;
            }
            if i < len && bytes[i] == b'.' && i + 1 < len && bytes[i + 1].is_ascii_digit() {
                is_float = true;
                i += 1;
                while i < len && bytes[i].is_ascii_digit() {
                    i += 1;
                }
            }
            if i < len && (bytes[i] == b'e' || bytes[i] == b'E') {
                is_float = true;
                i += 1;
                if i < len && (bytes[i] == b'+' || bytes[i] == b'-') {
                    i += 1;
                }
                while i < len && bytes[i].is_ascii_digit() {
                    i += 1;
                }
            }
            let slice = &input[start..i];
            if is_float {
                tokens.push(Token::NumericLit(slice.to_string()));
            } else if let Ok(v) = slice.parse::<i64>() {
                tokens.push(Token::IntLit(v));
            } else {
                tokens.push(Token::NumericLit(slice.to_string()));
            }
            continue;
        }

        // Escape string literal E'...' / e'...'
        if (b == b'E' || b == b'e') && i + 1 < len && bytes[i + 1] == b'\'' {
            i += 2;
            let mut s = String::new();
            while i < len {
                if bytes[i] == b'\\' && i + 1 < len {
                    i += 1;
                    match bytes[i] {
                        b'n' => s.push('\n'),
                        b'r' => s.push('\r'),
                        b't' => s.push('\t'),
                        b'\\' => s.push('\\'),
                        b'\'' => s.push('\''),
                        other => s.push(other as char),
                    }
                    i += 1;
                } else if bytes[i] == b'\'' {
                    if i + 1 < len && bytes[i + 1] == b'\'' {
                        s.push('\'');
                        i += 2;
                    } else {
                        i += 1;
                        break;
                    }
                } else {
                    let ch = input[i..].chars().next().unwrap();
                    s.push(ch);
                    i += ch.len_utf8();
                }
            }
            tokens.push(Token::StringLit(s));
            continue;
        }

        // Identifiers / keywords
        if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            while i < len
                && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'$')
            {
                i += 1;
            }
            tokens.push(Token::Ident(input[start..i].to_string()));
            continue;
        }

        // Multi-char operators
        let two = if i + 1 < len {
            Some((b, bytes[i + 1]))
        } else {
            None
        };
        let three = if i + 2 < len {
            Some((b, bytes[i + 1], bytes[i + 2]))
        } else {
            None
        };

        if let Some((b'-', b'>', b'>')) = three {
            tokens.push(Token::DoubleArrow);
            i += 3;
            continue;
        }
        if let Some((b'#', b'>', b'>')) = three {
            tokens.push(Token::HashDoubleArrow);
            i += 3;
            continue;
        }
        if let Some((b'<', b'-', b'>')) = three {
            tokens.push(Token::VecL2);
            i += 3;
            continue;
        }
        if let Some((b'!', b'~', b'*')) = three {
            tokens.push(Token::BangTildeStar);
            i += 3;
            continue;
        }
        if let Some((b'<', b'=', b'>')) = three {
            tokens.push(Token::VecCosine);
            i += 3;
            continue;
        }
        if let Some((b'<', b'#', b'>')) = three {
            tokens.push(Token::VecIp);
            i += 3;
            continue;
        }

        match two {
            Some((b'~', b'*')) => {
                tokens.push(Token::TildeStar);
                i += 2;
                continue;
            }
            Some((b'!', b'~')) => {
                tokens.push(Token::BangTilde);
                i += 2;
                continue;
            }
            Some((b':', b':')) => {
                tokens.push(Token::DoubleColon);
                i += 2;
                continue;
            }
            Some((b'-', b'>')) => {
                tokens.push(Token::Arrow);
                i += 2;
                continue;
            }
            Some((b'@', b'>')) => {
                tokens.push(Token::AtGt);
                i += 2;
                continue;
            }
            Some((b'@', b'@')) => {
                tokens.push(Token::AtAt);
                i += 2;
                continue;
            }
            Some((b'!', b'!')) => {
                tokens.push(Token::BangBang);
                i += 2;
                continue;
            }
            Some((b'<', b'@')) => {
                tokens.push(Token::LtAt);
                i += 2;
                continue;
            }
            Some((b'&', b'&')) => {
                tokens.push(Token::AmpAmp);
                i += 2;
                continue;
            }
            Some((b'#', b'>')) => {
                tokens.push(Token::HashArrow);
                i += 2;
                continue;
            }
            Some((b'?', b'|')) => {
                tokens.push(Token::QuestionPipe);
                i += 2;
                continue;
            }
            Some((b'?', b'&')) => {
                tokens.push(Token::QuestionAmp);
                i += 2;
                continue;
            }
            Some((b'|', b'|')) => {
                tokens.push(Token::Concat);
                i += 2;
                continue;
            }
            Some((b'!', b'=')) | Some((b'<', b'>')) => {
                tokens.push(Token::Neq);
                i += 2;
                continue;
            }
            Some((b'<', b'=')) => {
                tokens.push(Token::Lte);
                i += 2;
                continue;
            }
            Some((b'>', b'=')) => {
                tokens.push(Token::Gte);
                i += 2;
                continue;
            }
            _ => {}
        }

        // Single-char punctuation & operators
        let tok = match b {
            b'(' => Token::LParen,
            b')' => Token::RParen,
            b'[' => Token::LBracket,
            b']' => Token::RBracket,
            b',' => Token::Comma,
            b';' => Token::Semi,
            b'.' => Token::Dot,
            b'@' => Token::At,
            b'+' => Token::Plus,
            b'-' => Token::Minus,
            b'*' => Token::Star,
            b'/' => Token::Slash,
            b'%' => Token::Percent,
            b'=' => Token::Eq,
            b'<' => Token::Lt,
            b'>' => Token::Gt,
            b'~' => Token::Tilde,
            b'?' => Token::Question,
            b'&' => Token::Amp,
            b'|' => Token::Pipe,
            other => {
                return Err(SqlError::syntax(format!(
                    "unexpected character '{}'",
                    other as char
                )));
            }
        };
        tokens.push(tok);
        i += 1;
    }

    tokens.push(Token::Eof);
    Ok(tokens)
}
