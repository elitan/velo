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
    Colon,
    Caret,           // ^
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
    Similar,         // <%
    SimilarBy,       // %>
    StrictSimilar,   // <<%
    StrictSimilarBy, // %>>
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
            while depth > 0 {
                if i + 1 >= len {
                    return Err(SqlError::syntax("unterminated /* comment"));
                }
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
                        'x' | 'u' | 'U' | '0'..='7' => {
                            let (value, width) = code_escape(&bytes[i..])?;
                            i += width;
                            push_code(&mut s, value, &mut i, bytes)?;
                            continue;
                        }
                        'b' => s.push('\u{8}'),
                        'f' => s.push('\u{c}'),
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
            let tag_len = (bytes[i + 1..].iter())
                .take_while(|b| is_ident_start(**b) || b.is_ascii_digit())
                .count();
            let is_tag = !bytes.get(i + 1).is_some_and(u8::is_ascii_digit);
            if is_tag && bytes.get(i + 1 + tag_len) == Some(&b'$') {
                let delimiter = &input[i..i + tag_len + 2];
                let start = i + delimiter.len();
                let end = input[start..]
                    .find(delimiter)
                    .ok_or_else(|| SqlError::syntax(format!("unterminated {delimiter} string")))?;
                tokens.push(Token::StringLit(input[start..start + end].to_string()));
                i = start + end + delimiter.len();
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
        if b.is_ascii_digit() || (b == b'.' && bytes.get(i + 1).is_some_and(u8::is_ascii_digit)) {
            tokens.push(number(input, &mut i)?);
            continue;
        }

        // Identifiers / keywords
        if is_ident_start(b) {
            let start = i;
            while i < len && (is_ident_start(bytes[i]) || matches!(bytes[i], b'0'..=b'9' | b'$')) {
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

        if let Some((b'<', b'<', b'%')) = three {
            tokens.push(Token::StrictSimilar);
            i += 3;
            continue;
        }
        if let Some((b'%', b'>', b'>')) = three {
            tokens.push(Token::StrictSimilarBy);
            i += 3;
            continue;
        }

        match two {
            Some((b'<', b'%')) => {
                tokens.push(Token::Similar);
                i += 2;
                continue;
            }
            Some((b'%', b'>')) => {
                tokens.push(Token::SimilarBy);
                i += 2;
                continue;
            }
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
            b':' => Token::Colon,
            b'^' => Token::Caret,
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

fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_' || !b.is_ascii()
}

/// A number: `12`, `1_000`, `0x1F`, `0o17`, `0b101`, `1.5`, `.5`, `5.`, `1e10`.
fn number(input: &str, i: &mut usize) -> SqlResult<Token> {
    let bytes = input.as_bytes();
    let start = *i;
    let digits = |i: &mut usize, radix: u32| {
        while let Some(b) = bytes.get(*i) {
            let is_digit = |b: u8| char::from(b).is_digit(radix);
            let next_is_digit = bytes.get(*i + 1).copied().is_some_and(is_digit);
            if !(is_digit(*b) || (*b == b'_' && *i > start && next_is_digit)) {
                break;
            }
            *i += 1;
        }
    };
    let radix = match (bytes[start], bytes.get(start + 1)) {
        (b'0', Some(b'x' | b'X')) => 16,
        (b'0', Some(b'o' | b'O')) => 8,
        (b'0', Some(b'b' | b'B')) => 2,
        _ => 10,
    };
    let mut is_int = true;
    if radix == 10 {
        digits(i, 10);
        // `1..2` is not a number followed by another one.
        if bytes.get(*i) == Some(&b'.') && bytes.get(*i + 1) != Some(&b'.') {
            is_int = false;
            *i += 1;
            digits(i, 10);
        }
        if matches!(bytes.get(*i), Some(b'e' | b'E')) {
            is_int = false;
            *i += 1;
            if matches!(bytes.get(*i), Some(b'+' | b'-')) {
                *i += 1;
            }
            digits(i, 10);
        }
    } else {
        *i += 2;
        digits(i, radix);
    }
    let text = &input[start..*i];
    let ends_badly = bytes.get(*i).is_some_and(|b| is_ident_start(*b));
    if ends_badly
        || (radix != 10 && *i == start + 2)
        || text.ends_with(['e', 'E', '+', '-']) && radix == 10
    {
        return Err(SqlError::syntax(format!(
            "trailing junk after numeric literal at or near \"{text}\""
        )));
    }
    let text = text.replace('_', "");
    let value = match radix {
        10 if !is_int => None,
        10 => text.parse::<i64>().ok(),
        _ => match i64::from_str_radix(&text[2..], radix) {
            Ok(n) => Some(n),
            Err(_) => return Err(SqlError::out_of_range("bigint")),
        },
    };
    Ok(value.map_or(Token::NumericLit(text), Token::IntLit))
}

/// The value of `x41`, `u00e5`, `U0001f600` or `101` in `E'\...'`, and how long it is.
fn code_escape(bytes: &[u8]) -> SqlResult<(u32, usize)> {
    let (skip, max, exact, radix) = match bytes[0] {
        b'x' => (1, 2, false, 16),
        b'u' => (1, 4, true, 16),
        b'U' => (1, 8, true, 16),
        _ => (0, 3, false, 8),
    };
    let len = (bytes[skip..].iter().take(max))
        .take_while(|b| char::from(**b).is_digit(radix))
        .count();
    let digits = std::str::from_utf8(&bytes[skip..skip + len]).unwrap_or_default();
    if exact && len < max {
        return Err(SqlError::Pg {
            code: "22025",
            message: "invalid Unicode escape".into(),
        });
    }
    // `\x` without digits is just an `x`.
    let value = match len {
        0 => u32::from(bytes[0]),
        _ => u32::from_str_radix(digits, radix).unwrap_or(0),
    };
    Ok((value, skip + len))
}

/// Append the character with this code. The bytes of a character may come one by one, and the
/// halves of a surrogate pair as well.
fn push_code(s: &mut String, code: u32, i: &mut usize, input: &[u8]) -> SqlResult<()> {
    let invalid = || SqlError::Pg {
        code: "22021",
        message: "invalid byte sequence for encoding \"UTF8\" in an escape string".into(),
    };
    let next = |i: &mut usize| -> SqlResult<u32> {
        if input.get(*i) != Some(&b'\\') || *i + 1 >= input.len() {
            return Err(invalid());
        }
        let (value, width) = code_escape(&input[*i + 1..])?;
        *i += 1 + width;
        Ok(value)
    };
    let of_bytes = !matches!(
        input[..*i]
            .iter()
            .rposition(|b| *b == b'\\')
            .and_then(|p| input.get(p + 1)),
        Some(b'u' | b'U')
    );
    let ch = if of_bytes && code >= 0x80 {
        let len = match code {
            0xc2..=0xdf => 2,
            0xe0..=0xef => 3,
            0xf0..=0xf4 => 4,
            _ => return Err(invalid()),
        };
        let mut buf = vec![code as u8];
        while buf.len() < len {
            buf.push(next(i)? as u8);
        }
        s.push_str(std::str::from_utf8(&buf).map_err(|_| invalid())?);
        return Ok(());
    } else if (0xd800..0xdc00).contains(&code) {
        let low = next(i)?;
        if !(0xdc00..0xe000).contains(&low) {
            return Err(invalid());
        }
        char::from_u32(0x10000 + ((code - 0xd800) << 10) + (low - 0xdc00))
    } else {
        char::from_u32(code)
    };
    match ch {
        Some('\0') | None => Err(invalid()),
        Some(ch) => {
            s.push(ch);
            Ok(())
        }
    }
}
