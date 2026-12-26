//! Query text and error messages without the values in them.
//!
//! Telemetry only ever sees text that went through this module: string and number literals become
//! `?`, so passwords, tokens and personal data never end up in query statistics or logs. It also
//! makes queries that differ only in their values count as the same one.

/// Longest query text that is kept, in bytes.
pub const MAX_QUERY_LEN: usize = 1_024;
const MAX_MESSAGE_LEN: usize = 300;
const CUT: &str = "…";
/// Start of the error for a `COPY` that the client gave up on.
pub const COPY_FAILED: &str = "COPY from stdin failed";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    /// Identifier or keyword.
    Word,
    QuotedIdent,
    /// A string of any kind. `closed` is false if the text ends inside of it.
    Str {
        closed: bool,
    },
    Number,
    /// `$1`
    Param,
    /// A single byte or character.
    Punct(u8),
}

#[derive(Clone, Copy)]
struct Tok<'a> {
    kind: Kind,
    text: &'a str,
    /// Whitespace or a comment comes before it.
    spaced: bool,
}

impl Tok<'_> {
    fn is(&self, word: &str) -> bool {
        self.kind == Kind::Word && self.text.eq_ignore_ascii_case(word)
    }

    fn is_value(&self) -> bool {
        matches!(self.kind, Kind::Str { .. } | Kind::Number | Kind::Param)
    }
}

/// Splits SQL the same way as `kvist_sql`'s lexer, but never fails and does not copy.
#[derive(Clone)]
struct Lexer<'a> {
    sql: &'a str,
    pos: usize,
}

impl<'a> Lexer<'a> {
    fn at(&self, i: usize) -> u8 {
        self.sql.as_bytes().get(i).copied().unwrap_or(0)
    }

    fn skip_blank(&mut self) {
        let bytes = self.sql.as_bytes();
        while self.pos < bytes.len() {
            match (bytes[self.pos], self.at(self.pos + 1)) {
                (b, _) if b.is_ascii_whitespace() => self.pos += 1,
                (b'-', b'-') => {
                    self.pos = (bytes[self.pos..].iter().position(|&b| b == b'\n'))
                        .map_or(bytes.len(), |n| self.pos + n);
                }
                (b'/', b'*') => {
                    self.pos += 2;
                    let mut depth = 1;
                    while self.pos < bytes.len() && depth > 0 {
                        match (bytes[self.pos], self.at(self.pos + 1)) {
                            (b'/', b'*') => (depth, self.pos) = (depth + 1, self.pos + 2),
                            (b'*', b'/') => (depth, self.pos) = (depth - 1, self.pos + 2),
                            _ => self.pos += 1,
                        }
                    }
                }
                _ => break,
            }
        }
    }

    /// Position after the closing quote of a string that starts before `i`.
    fn quoted_end(&self, mut i: usize, quote: u8, escapes: bool) -> Option<usize> {
        let bytes = self.sql.as_bytes();
        while i < bytes.len() {
            if escapes && bytes[i] == b'\\' {
                i += 2;
            } else if bytes[i] != quote {
                i += 1;
            } else if self.at(i + 1) == quote {
                i += 2;
            } else {
                return Some(i + 1);
            }
        }
        None
    }

    fn while_ascii(&self, mut i: usize, ok: impl Fn(u8) -> bool) -> usize {
        while i < self.sql.len() && ok(self.at(i)) {
            i += 1;
        }
        i
    }

    /// End of the opening `$tag$` that starts at the current position.
    fn dollar_tag(&self) -> Option<usize> {
        let end = self.while_ascii(self.pos + 1, |b| b.is_ascii_alphanumeric() || b == b'_');
        (self.at(end) == b'$' && !self.at(self.pos + 1).is_ascii_digit()).then_some(end + 1)
    }
}

impl<'a> Iterator for Lexer<'a> {
    type Item = Tok<'a>;

    fn next(&mut self) -> Option<Tok<'a>> {
        let before = self.pos;
        self.skip_blank();
        let start = self.pos;
        let len = self.sql.len();
        if start >= len {
            return None;
        }
        let b = self.at(start);
        let string = |end: Option<usize>| {
            let closed = end.is_some();
            (Kind::Str { closed }, end.unwrap_or(len))
        };
        let (kind, end) = match b {
            b'\'' => string(self.quoted_end(start + 1, b'\'', false)),
            b'e' | b'E' if self.at(start + 1) == b'\'' => {
                string(self.quoted_end(start + 2, b'\'', true))
            }
            b'"' => match self.quoted_end(start + 1, b'"', false) {
                Some(end) => (Kind::QuotedIdent, end),
                None => string(None),
            },
            b'$' => {
                if let Some(open) = self.dollar_tag() {
                    let tag = &self.sql[start..open];
                    string(self.sql[open..].find(tag).map(|n| open + n + tag.len()))
                } else if self.at(start + 1).is_ascii_digit() {
                    let end = self.while_ascii(start + 1, |b| b.is_ascii_digit());
                    (Kind::Param, end)
                } else {
                    // Can be a tag that only Postgres knows, such as `$é$`.
                    string(None)
                }
            }
            b'0'..=b'9' => {
                let mut end = self.while_ascii(start, |b| b.is_ascii_digit());
                if self.at(end) == b'.' && self.at(end + 1).is_ascii_digit() {
                    end = self.while_ascii(end + 1, |b| b.is_ascii_digit());
                }
                if matches!(self.at(end), b'e' | b'E') {
                    end += 1;
                    if matches!(self.at(end), b'+' | b'-') {
                        end += 1;
                    }
                    end = self.while_ascii(end, |b| b.is_ascii_digit());
                }
                // The rest of `0xDEADBEEF` or `1_000`.
                end = self.while_ascii(end, |b| b.is_ascii_alphanumeric() || b == b'_');
                (Kind::Number, end)
            }
            b'a'..=b'z' | b'A'..=b'Z' | b'_' => {
                let ident = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b == b'$';
                (Kind::Word, self.while_ascii(start, ident))
            }
            _ => match self.sql[start..].chars().next() {
                // Quotes from a text editor. This does not parse.
                Some('‘' | '’' | '“' | '”') => string(None),
                ch => (Kind::Punct(b), start + ch.map_or(1, char::len_utf8)),
            },
        };
        self.pos = end;
        Some(Tok {
            kind,
            text: &self.sql[start..end],
            spaced: start > before,
        })
    }
}

struct Out {
    text: String,
    /// Nothing is added after this.
    full: bool,
}

impl Out {
    fn push(&mut self, spaced: bool, text: &str) {
        if self.full {
            return;
        }
        if spaced && !self.text.is_empty() {
            self.text.push(' ');
        }
        self.text.push_str(text);
        if self.text.len() > MAX_QUERY_LEN {
            self.text.truncate(floor_char(&self.text, MAX_QUERY_LEN));
            self.cut();
        }
    }

    fn cut(&mut self) {
        if !self.full {
            self.text.push_str(CUT);
            self.full = true;
        }
    }
}

fn floor_char(s: &str, mut max: usize) -> usize {
    while !s.is_char_boundary(max) {
        max -= 1;
    }
    max
}

/// Skips `(1, $2, 'x')` after `IN` or `[1, 2]` after `ARRAY`. ORMs send these in every length.
fn skip_value_list(lexer: &mut Lexer<'_>) -> Option<&'static str> {
    let mut ahead = lexer.clone();
    let (close, collapsed) = match ahead.next()?.kind {
        Kind::Punct(b'(') => (b')', "(...)"),
        Kind::Punct(b'[') => (b']', "[...]"),
        _ => return None,
    };
    let mut values = 0;
    loop {
        let tok = ahead.next()?;
        match tok.kind {
            Kind::Punct(b) if b == close && values > 0 => break,
            Kind::Punct(b',' | b'-') => {}
            _ if tok.is_value() => values += 1,
            _ => return None,
        }
    }
    *lexer = ahead;
    Some(collapsed)
}

/// Skips the remaining `, (...), (...)` rows after the first row of `VALUES`.
fn skip_rows(lexer: &mut Lexer<'_>) -> bool {
    let mut skipped = false;
    loop {
        let mut ahead = lexer.clone();
        if !matches!(ahead.next(), Some(t) if t.kind == Kind::Punct(b',')) {
            return skipped;
        }
        let mut depth = 0;
        loop {
            match ahead.next().map(|t| t.kind) {
                Some(Kind::Punct(b'(')) => depth += 1,
                Some(Kind::Punct(b')')) if depth == 1 => break,
                Some(Kind::Punct(b')')) if depth > 1 => depth -= 1,
                Some(_) if depth > 0 => {}
                _ => return skipped,
            }
        }
        *lexer = ahead;
        skipped = true;
    }
}

/// Where in `SET name = value` the next token is.
#[derive(Clone, Copy)]
enum SetClause {
    None,
    Name,
    /// After the name, or a part of it.
    Value,
}

/// Normalizes the next statement of `lexer`, up to and including its `;`.
///
/// `strict` is for text that did not parse. Quotes may then be unbalanced, so that what looks
/// like SQL is really the inside of a string: nothing after the first quote is kept.
fn next_statement(lexer: &mut Lexer<'_>, strict: bool) -> Option<String> {
    let mut out = Out {
        text: String::new(),
        full: false,
    };
    let mut any = false;
    // Which word the statement starts with, for the forms that take values without quotes.
    let mut first = "";
    let mut second = "";
    let mut words = 0;
    let mut set = SetClause::None;
    let mut hide_rest = false;
    let mut hide_next = false;
    // Parentheses inside the first row of `VALUES`.
    let mut row_depth: Option<usize> = None;

    while let Some(tok) = lexer.next() {
        if tok.kind == Kind::Punct(b';') {
            if !any {
                continue;
            }
            return Some(out.text);
        }
        any = true;
        if hide_rest {
            continue;
        }
        if tok.kind == Kind::Word {
            words += 1;
            match words {
                1 => first = tok.text,
                2 => second = tok.text,
                _ => {}
            }
        }
        let first_is = |w: &str| first.eq_ignore_ascii_case(w);
        let second_is = |w: &str| second.eq_ignore_ascii_case(w);
        let on_role = second_is("role") || second_is("user") || second_is("group");

        if std::mem::take(&mut hide_next) && !tok.is("null") {
            out.push(tok.spaced, "?");
            if matches!(tok.kind, Kind::Str { closed: false }) || strict {
                out.cut();
            }
            continue;
        }
        // `SET name = value`, `SET name TO value`, `SET name value`: values can be plain words.
        match set {
            SetClause::Name if tok.is("local") || tok.is("session") => {}
            SetClause::Name if tok.is("transaction") || tok.is("characteristics") => {
                set = SetClause::None;
            }
            SetClause::Name => set = SetClause::Value,
            SetClause::Value if tok.kind == Kind::Punct(b'.') => set = SetClause::Name,
            SetClause::Value => {
                if tok.kind == Kind::Punct(b'=') || tok.is("to") {
                    out.push(tok.spaced, tok.text);
                }
                out.push(true, "?");
                hide_rest = true;
                continue;
            }
            SetClause::None if tok.is("set") => {
                let alters = on_role || second_is("database") || second_is("system");
                if words == 1 || (first_is("alter") && alters) {
                    set = SetClause::Name;
                }
            }
            SetClause::None => {}
        }
        if tok.is("password") && on_role && (first_is("create") || first_is("alter")) {
            out.push(tok.spaced, tok.text);
            hide_next = true;
            continue;
        }

        match tok.kind {
            Kind::Str { closed } => {
                if strict || !closed {
                    // `pw = hunter2'`, where the first quote is missing.
                    if !tok.spaced && !out.full && out.text.ends_with(char::is_alphanumeric) {
                        let word = out.text.rfind(char::is_whitespace).map_or(0, |at| at + 1);
                        out.text.truncate(word);
                    }
                    out.push(tok.spaced, "");
                    out.cut();
                } else {
                    out.push(tok.spaced, "?");
                }
            }
            Kind::QuotedIdent if strict => {
                out.push(tok.spaced, "");
                out.cut();
            }
            Kind::Number => out.push(tok.spaced, "?"),
            _ => out.push(tok.spaced, tok.text),
        }

        if (tok.is("in") || tok.is("array"))
            && !strict
            && let Some(list) = skip_value_list(lexer)
        {
            out.push(tok.is("in"), list);
        }
        match (tok.kind, row_depth) {
            (Kind::Word, _) if tok.is("values") => row_depth = Some(0),
            (Kind::Punct(b'('), Some(depth)) => row_depth = Some(depth + 1),
            (Kind::Punct(b')'), Some(1)) => {
                row_depth = None;
                if !strict && skip_rows(lexer) {
                    out.push(false, ", ...");
                }
            }
            (Kind::Punct(b')'), Some(depth)) => row_depth = Some(depth.saturating_sub(1)),
            (_, Some(0)) => row_depth = None,
            _ => {}
        }
    }
    any.then_some(out.text)
}

/// The text of a query without its values.
pub fn normalize(sql: &str) -> String {
    let mut lexer = Lexer { sql, pos: 0 };
    next_statement(&mut lexer, false).unwrap_or_default()
}

/// The first statement of a query that failed to parse, up to the first quote.
pub fn normalize_broken(sql: &str) -> String {
    let mut lexer = Lexer { sql, pos: 0 };
    let mut text = next_statement(&mut lexer, true).unwrap_or_default();
    if lexer.next().is_some() && !text.ends_with(CUT) {
        text.push_str(CUT);
    }
    text
}

/// One text for each of the first `max` statements in `sql` that end with a `;`.
pub fn normalize_all(sql: &str, max: usize) -> Vec<String> {
    let mut lexer = Lexer { sql, pos: 0 };
    std::iter::from_fn(|| next_statement(&mut lexer, false))
        .take(max)
        .collect()
}

/// SQL without its values, to keep in a log. Shortened if it is long.
pub fn redact_sql(sql: &str) -> String {
    const MAX_STATEMENTS: usize = 20;
    match kvist_sql::parse_sql(sql) {
        Ok(_) => {
            let texts = normalize_all(sql, MAX_STATEMENTS + 1);
            let mut out = Out {
                text: String::new(),
                full: false,
            };
            for (i, text) in texts.iter().enumerate() {
                out.push(false, if i > 0 { "; " } else { "" });
                if i == MAX_STATEMENTS {
                    out.cut();
                }
                out.push(false, text);
            }
            out.text
        }
        Err(_) => normalize_broken(sql),
    }
}

/// An error message without the values that some of them repeat.
pub fn redact_message(sqlstate: &str, message: &str) -> String {
    // `cannot convert {value} to integer` has no quotes.
    if let Some(rest) = message.strip_prefix("cannot convert ") {
        let ty = rest.rsplit_once(" to ").map_or(CUT, |(_, ty)| ty);
        return format!("cannot convert ? to {ty}");
    }
    // What follows is the client's own text.
    if message.starts_with(COPY_FAILED) {
        return COPY_FAILED.to_string();
    }
    let mut text = match &sqlstate[..sqlstate.len().min(2)] {
        // Bad input (`invalid input syntax for type integer: "abc"`), and syntax errors, which
        // show the unexpected token.
        "22" => redact_quoted(message, &['"', '\''], true),
        "42" if sqlstate == "42601" => redact_quoted(message, &['"', '\''], true),
        // `Key (email)=(a@b.c) already exists.`
        "23" => match message.find("=(") {
            Some(at) => format!("{}=(?){CUT}", &message[..at]),
            None => redact_quoted(message, &['\''], false),
        },
        // Names are in double quotes, and help to understand the error.
        _ => redact_quoted(message, &['\''], false),
    };
    if text.len() > MAX_MESSAGE_LEN {
        text.truncate(floor_char(&text, MAX_MESSAGE_LEN));
        text.push_str(CUT);
    }
    text
}

/// Replaces everything from the first to the last quote. Values can contain quotes themselves, so
/// pairs can't be told apart.
fn redact_quoted(message: &str, quotes: &[char], numbers: bool) -> String {
    let text = match (message.find(quotes), message.rfind(quotes)) {
        (Some(from), Some(to)) if from < to => {
            format!("{}\"?\"{}", &message[..from], &message[to + 1..])
        }
        (Some(from), _) => format!("{}{CUT}", &message[..from]),
        _ => message.to_string(),
    };
    if !numbers {
        return text;
    }
    let mut out = String::with_capacity(text.len());
    let mut in_word = false;
    for ch in text.chars() {
        if ch.is_ascii_digit() && !in_word {
            if !out.ends_with('?') {
                out.push('?');
            }
            continue;
        }
        // Keeps the digits of `int4`.
        in_word = ch.is_alphanumeric() || ch == '_';
        out.push(ch);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_become_placeholders() {
        let cases = [
            (
                "SELECT  *\n FROM t -- secret\n WHERE a = 'x''y' AND b=42",
                "SELECT * FROM t WHERE a = ? AND b=?",
            ),
            (
                "select 1.5e3, E'a\\'b', $$pw$$, $x$pw$x$, \"Col 1\"",
                "select ?, ?, ?, ?, \"Col 1\"",
            ),
            (
                "SELECT /* a /* nested */ 'pw' */ t1.c2 FROM t1",
                "SELECT t1.c2 FROM t1",
            ),
            (
                "SELECT * FROM t WHERE id = $1 LIMIT 10;",
                "SELECT * FROM t WHERE id = $1 LIMIT ?",
            ),
            ("SELECT -5, 'é'", "SELECT -?, ?"),
            (
                "SELECT 0xDEADBEEF, 1_234_567, 0b1011, 1.5_1",
                "SELECT ?, ?, ?, ?",
            ),
            (
                "SELECT X'DEAD', '\\xDEAD'::bytea, B'101'",
                "SELECT X?, ?::bytea, B?",
            ),
            (
                "SELECT '', '''', E'\\'pw', 'a\nb -- c /* '\n-- it's\n, $a$ $$ ' $b$ $a$ /* ' */ FROM t",
                "SELECT ?, ?, ?, ? , ? FROM t",
            ),
            ("", ""),
            (" ;; ", ""),
        ];
        for (sql, want) in cases {
            assert_eq!(normalize(sql), want, "{sql}");
        }
    }

    #[test]
    fn lists_of_any_length_look_the_same() {
        let a = normalize("SELECT * FROM t WHERE id IN (1, 2, 3)");
        assert_eq!(a, "SELECT * FROM t WHERE id IN (...)");
        assert_eq!(a, normalize("SELECT * FROM t WHERE id IN ($1)"));
        assert_eq!(normalize("SELECT ARRAY[1,2]"), "SELECT ARRAY[...]");
        assert_eq!(
            normalize("SELECT 1 WHERE a IN (SELECT 'x')"),
            "SELECT ? WHERE a IN (SELECT ?)"
        );
        assert_eq!(
            normalize("INSERT INTO t (a, b) VALUES (1, f('x')), (2, 'y'), (3, 'z') RETURNING a"),
            "INSERT INTO t (a, b) VALUES (?, f(?)), ... RETURNING a"
        );
    }

    #[test]
    fn passwords_and_settings_are_hidden_even_without_quotes() {
        for (sql, want) in [
            (
                "ALTER ROLE app WITH PASSWORD 'hunter2' LOGIN",
                "ALTER ROLE app WITH PASSWORD ? LOGIN",
            ),
            (
                "CREATE USER app PASSWORD hunter2",
                "CREATE USER app PASSWORD ?",
            ),
            (
                "ALTER ROLE app PASSWORD NULL",
                "ALTER ROLE app PASSWORD NULL",
            ),
            ("SET app.token = hunter2, x", "SET app.token = ?"),
            ("SET LOCAL app.token TO hunter2", "SET LOCAL app.token TO ?"),
            ("SET app.token hunter2", "SET app.token ?"),
            ("SET SESSION token 'hunter2'", "SET SESSION token ?"),
            (
                "SET TRANSACTION ISOLATION LEVEL SERIALIZABLE",
                "SET TRANSACTION ISOLATION LEVEL SERIALIZABLE",
            ),
            (
                "ALTER ROLE app SET app.token = hunter2",
                "ALTER ROLE app SET app.token = ?",
            ),
            (
                "UPDATE t SET password = $1, x = y",
                "UPDATE t SET password = $1, x = y",
            ),
            (
                "ALTER TABLE t RENAME TO password",
                "ALTER TABLE t RENAME TO password",
            ),
        ] {
            assert_eq!(normalize(sql), want, "{sql}");
        }
    }

    #[test]
    fn text_that_does_not_parse_ends_at_the_first_quote() {
        for sql in [
            "SELEC a FROM t WHERE pw = 'it\\'s hunter2' AND 1",
            "INSERT INTO t VALUES ('O'hunter2', 'x')",
            "SELECT $tag$ hunter2",
            "ALTER USER a PASSWORD hunter2 oops",
            "SELECT \"hunter2",
            "SELECT 1 WHERE pw=hunter2'",
            "SELECT 'hunter2",
            "SELECT $é$ hunter2 $é$",
            "SELECT * FROM t WHERE pw = ‘hunter2’",
        ] {
            let text = normalize_broken(sql);
            assert!(!text.contains("hunter2"), "{text}");
            assert!(text.ends_with(CUT), "{text}");
        }
        assert_eq!(normalize_broken("SELEC 1 FROM t"), "SELEC ? FROM t");
        assert_eq!(normalize_broken("SELEC 1; DROP TABLE t"), "SELEC ?…");
        assert!(!normalize("SELECT 'hunter2").contains("hunter2"));
    }

    #[test]
    fn scripts_are_split_into_statements() {
        assert_eq!(
            normalize_all("BEGIN; SELECT ';' ;; COMMIT", 3),
            ["BEGIN", "SELECT ?", "COMMIT"]
        );
        assert_eq!(normalize_all("SELECT 1 SELECT 2", 2), ["SELECT ? SELECT ?"]);
        assert!(normalize_all("", 1).is_empty());
    }

    #[test]
    fn redacted_scripts_say_if_something_is_missing() {
        let sql = "UPDATE \"t\" SET a = 'hunter2' WHERE b = 1; SET app.token = 'hunter2'";
        let text = redact_sql(sql);
        assert_eq!(
            text,
            "UPDATE \"t\" SET a = ? WHERE b = ?; SET app.token = ?"
        );
        let hidden = format!("{}DROP TABLE t", "SELECT 1;".repeat(20));
        assert!(redact_sql(&hidden).ends_with("SELECT ?; …"));
        assert!(!redact_sql(&"SELECT 1;".repeat(20)).contains(CUT));
        // Text that was cut off inside of a string.
        assert!(!redact_sql("UPDATE t SET a = 'hunter2").contains("hunter2"));
    }

    #[test]
    fn length_is_bounded() {
        let sql = format!("SELECT {} FROM t", "colé, ".repeat(10_000));
        let text = normalize(&sql);
        assert!(text.len() <= MAX_QUERY_LEN + CUT.len());
        assert!(text.ends_with(CUT));
        // The next statement is still found.
        assert_eq!(normalize_all(&format!("{sql}; COMMIT"), 2)[1], "COMMIT");
    }

    #[test]
    fn messages_keep_names_but_no_values() {
        for (code, message, want) in [
            (
                "42P01",
                "relation \"t\" does not exist",
                "relation \"t\" does not exist",
            ),
            (
                "22P02",
                "invalid input syntax for type int4: \"a\"b\"",
                "invalid input syntax for type int4: \"?\"",
            ),
            (
                "22003",
                "value 12345 is out of range",
                "value ? is out of range",
            ),
            (
                "42601",
                "expected ), found StringLit(\"pw\")",
                "expected ), found StringLit(\"?\")",
            ),
            ("42601", "unterminated \"pw", "unterminated …"),
            (
                "23505",
                "Key (email)=(a@b.c) already exists",
                "Key (email)=(?)…",
            ),
            (
                "23505",
                "duplicate key value violates unique constraint \"t_pkey\"",
                "duplicate key value violates unique constraint \"t_pkey\"",
            ),
            (
                "22P02",
                "cannot convert a to b to integer",
                "cannot convert ? to integer",
            ),
            (
                "57014",
                "COPY from stdin failed: parsing \"pw\"",
                "COPY from stdin failed",
            ),
            ("0A000", "no support for 'pw'", "no support for \"?\""),
        ] {
            assert_eq!(redact_message(code, message), want);
        }
        assert!(redact_message("XX000", &"é".repeat(1_000)).len() <= MAX_MESSAGE_LEN + CUT.len());
    }
}
