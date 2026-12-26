//! Cut an SQL script into statements, `psql` commands and `COPY` data, the way `psql` does it. Reads
//! line by line, so a dump may be larger than the memory.

use std::io::BufRead;

/// Kvist takes messages up to 16 MiB.
const MAX_STATEMENT: usize = (16 << 20) - 1024;

#[derive(Debug, PartialEq)]
pub(super) enum Item {
    /// Without the semicolon and the comments before it.
    Statement(String),
    /// A line that starts with a backslash.
    Meta(String),
}

/// What is wrong with the script, and on which line.
#[derive(Debug, PartialEq)]
pub(super) struct ScriptError {
    pub line: u64,
    pub message: String,
}

/// What the text at the current position is a part of.
#[derive(Debug, PartialEq)]
enum Inside {
    Sql,
    /// `'...'`, where a backslash escapes in `E'...'`.
    Text {
        escapes: bool,
    },
    /// `"..."`
    Name,
    /// `$tag$...$tag$`, with the tag and both dollars.
    Dollar(Vec<u8>),
    /// `/* ... */`, which nests.
    Comment(u32),
}

impl Inside {
    fn what(&self) -> &'static str {
        match self {
            Self::Sql => "bracket",
            Self::Text { .. } => "quoted text",
            Self::Name => "quoted name",
            Self::Dollar(_) => "dollar-quoted text",
            Self::Comment(_) => "comment",
        }
    }
}

pub(super) struct Splitter<R> {
    input: R,
    /// The current line, with its end.
    line: Vec<u8>,
    at: usize,
    /// Number of the current line, from 1.
    pub line_number: u64,
    /// Between the comments that `pg_dump` writes at the start and the end.
    in_dump: bool,
}

fn in_word(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$' || b >= 0x80
}

/// The `$tag$` that `text` starts with.
fn dollar_tag(text: &[u8]) -> Option<&[u8]> {
    let end = 1 + text.get(1..)?.iter().position(|b| *b == b'$')?;
    let tag = &text[1..end];
    let valid = !tag.first().is_some_and(u8::is_ascii_digit) && tag.iter().all(|b| in_word(*b));
    valid.then(|| &text[..=end])
}

/// Counts the blocks in the body of a function that is not quoted: `BEGIN ATOMIC ...; END`.
#[derive(Default)]
struct Blocks {
    words: u32,
    is_create: bool,
    is_routine: bool,
    open: u32,
}

impl Blocks {
    fn word(&mut self, word: &[u8]) {
        let is = |w: &str| word.eq_ignore_ascii_case(w.as_bytes());
        self.words += 1;
        match self.words {
            1 => self.is_create = is("create"),
            2..=4 if self.is_create && (is("function") || is("procedure")) => {
                self.is_routine = true;
            }
            _ if !self.is_routine => {}
            _ if is("begin") || (is("case") && self.open > 0) => self.open += 1,
            _ if is("end") => self.open = self.open.saturating_sub(1),
            _ => {}
        }
    }
}

impl<R: BufRead> Splitter<R> {
    pub fn new(input: R) -> Self {
        Self {
            input,
            line: Vec::new(),
            at: 0,
            line_number: 0,
            in_dump: false,
        }
    }

    fn error(&self, line: u64, message: impl Into<String>) -> ScriptError {
        ScriptError {
            line,
            message: message.into(),
        }
    }

    /// Go to the next line. Returns whether there is one.
    fn next_line(&mut self) -> Result<bool, ScriptError> {
        self.line.clear();
        self.at = 0;
        let read = self.input.read_until(b'\n', &mut self.line);
        let read = read.map_err(|e| self.error(self.line_number + 1, format!("cannot read: {e}")));
        if read? == 0 {
            return Ok(false);
        }
        self.line_number += 1;
        if self.line_number == 1 && self.line.starts_with(b"\xEF\xBB\xBF") {
            self.at = 3;
        }
        if self.line_number == 1 && self.line.starts_with(b"PGDMP") {
            let message = "this dump is not plain SQL; make it without --format, or convert it \
                           with `pg_restore --file=dump.sql`";
            return Err(self.error(1, message));
        }
        Ok(true)
    }

    /// Whether the script starts as the output of `pg_dump`, but does not end like it.
    pub fn is_cut_off(&self) -> bool {
        self.in_dump
    }

    /// The next statement or command, and the line it starts on.
    pub fn next(&mut self) -> Result<Option<(u64, Item)>, ScriptError> {
        let mut text: Vec<u8> = Vec::new();
        let mut start = 0;
        let mut inside = Inside::Sql;
        // Where the string or comment starts that has to end, and the outermost bracket.
        let (mut opened, mut bracket) = (0, 0);
        let mut brackets = 0u32;
        let mut blocks = Blocks::default();
        loop {
            if self.at >= self.line.len() && !self.next_line()? {
                if inside != Inside::Sql || brackets > 0 {
                    let what = inside.what();
                    let line = if inside == Inside::Sql {
                        bracket
                    } else {
                        opened
                    };
                    let message = format!("this {what} has no end; is the file complete?");
                    return Err(self.error(line, message));
                }
                if text.trim_ascii().is_empty() {
                    return Ok(None);
                }
                return self.statement(start, text).map(Some);
            }
            let from = self.at;
            let rest = &self.line[from..];
            let next = rest.get(1).copied();
            // How many bytes belong together, and whether they are more than space or a comment.
            let (mut len, mut is_code) = (1, true);
            match &mut inside {
                Inside::Sql => match rest[0] {
                    b if b.is_ascii_whitespace() => is_code = false,
                    b'-' if next == Some(b'-') => {
                        (len, is_code) = (rest.len(), false);
                        match rest.trim_ascii_end() {
                            b"-- PostgreSQL database dump" => self.in_dump = true,
                            b"-- PostgreSQL database dump complete" => self.in_dump = false,
                            _ => {}
                        }
                    }
                    b'/' if next == Some(b'*') => {
                        (len, is_code) = (2, false);
                        (inside, opened) = (Inside::Comment(1), self.line_number);
                    }
                    b'\'' => {
                        (inside, opened) = (Inside::Text { escapes: false }, self.line_number);
                    }
                    b'"' => (inside, opened) = (Inside::Name, self.line_number),
                    b'$' if dollar_tag(rest).is_some() => {
                        let tag = dollar_tag(rest).unwrap_or_default().to_vec();
                        len = tag.len();
                        (inside, opened) = (Inside::Dollar(tag), self.line_number);
                    }
                    b'\\' if text.is_empty() => {
                        let command = String::from_utf8_lossy(rest).trim_end().to_string();
                        self.at = self.line.len();
                        return Ok(Some((self.line_number, Item::Meta(command))));
                    }
                    b'\\' => {
                        let message = "a psql command in the middle of a statement";
                        return Err(self.error(self.line_number, message));
                    }
                    b'(' | b'[' => {
                        if brackets == 0 {
                            bracket = self.line_number;
                        }
                        brackets += 1;
                    }
                    b')' | b']' => brackets = brackets.saturating_sub(1),
                    b';' if brackets == 0 && blocks.open == 0 => {
                        self.at += 1;
                        if text.is_empty() {
                            continue;
                        }
                        return self.statement(start, text).map(Some);
                    }
                    b if in_word(b) => {
                        len = rest.iter().take_while(|b| in_word(**b)).count();
                        let word = &rest[..len];
                        if word.eq_ignore_ascii_case(b"e") && rest.get(len) == Some(&b'\'') {
                            len += 1;
                            (inside, opened) = (Inside::Text { escapes: true }, self.line_number);
                        } else if brackets == 0 {
                            blocks.word(word);
                        }
                    }
                    _ => {}
                },
                Inside::Text { escapes } => match rest[0] {
                    b'\\' if *escapes => len = 2.min(rest.len()),
                    b'\'' if next == Some(b'\'') => len = 2,
                    b'\'' => inside = Inside::Sql,
                    _ => {
                        let plain = |b: &&u8| **b != b'\'' && **b != b'\\';
                        len = rest.iter().take_while(plain).count().max(1);
                    }
                },
                Inside::Name => {
                    if rest[0] == b'"' {
                        inside = Inside::Sql;
                    }
                }
                Inside::Dollar(tag) => {
                    if rest.starts_with(tag) {
                        len = tag.len();
                        inside = Inside::Sql;
                    } else {
                        let others = rest[1..].iter().take_while(|b| **b != b'$');
                        len = 1 + others.count();
                    }
                }
                Inside::Comment(depth) => {
                    is_code = false;
                    if rest.starts_with(b"/*") {
                        (*depth, len) = (*depth + 1, 2);
                    } else if rest.starts_with(b"*/") {
                        (*depth, len) = (*depth - 1, 2);
                        if *depth == 0 {
                            inside = Inside::Sql;
                        }
                    }
                }
            }
            if text.is_empty() && is_code {
                start = self.line_number;
            }
            if is_code || !text.is_empty() {
                text.extend_from_slice(&self.line[from..from + len]);
            }
            self.at = from + len;
            if text.len() > MAX_STATEMENT {
                let message = "this statement is longer than the 16 MiB that Kvist takes";
                return Err(self.error(start, message));
            }
        }
    }

    fn statement(&self, start: u64, mut text: Vec<u8>) -> Result<(u64, Item), ScriptError> {
        text.truncate(text.trim_ascii_end().len());
        if let Some(at) = text.iter().position(|b| *b == 0) {
            let line = start + text[..at].iter().filter(|b| **b == b'\n').count() as u64;
            return Err(self.error(line, "there is a zero byte here; is this an SQL file?"));
        }
        match String::from_utf8(text) {
            Ok(sql) => Ok((start, Item::Statement(sql))),
            Err(e) => {
                let valid = &e.as_bytes()[..e.utf8_error().valid_up_to()];
                let line = start + valid.iter().filter(|b| **b == b'\n').count() as u64;
                Err(self.error(line, NOT_UTF8))
            }
        }
    }

    /// Call this after a `COPY ... FROM stdin` statement, before reading its data.
    pub fn begin_copy(&mut self) -> Result<(), ScriptError> {
        let rest = self.line[self.at.min(self.line.len())..].trim_ascii();
        if !rest.is_empty() && !rest.starts_with(b"--") {
            return Err(self.error(
                self.line_number,
                "the data of a COPY must start on the next line",
            ));
        }
        self.at = self.line.len();
        Ok(())
    }

    /// Add the next line of `COPY` data to `data`. Returns `false` at the `\.` that ends the data.
    pub fn copy_line(&mut self, data: &mut Vec<u8>) -> Result<bool, ScriptError> {
        if !self.next_line()? {
            let message = "the COPY data has no \\. at the end; is the file complete?";
            return Err(self.error(self.line_number, message));
        }
        self.at = self.line.len();
        if matches!(&self.line[..], b"\\.\n" | b"\\.\r\n" | b"\\.") {
            return Ok(false);
        }
        data.extend_from_slice(&self.line);
        Ok(true)
    }
}

pub(super) const NOT_UTF8: &str =
    "this is not UTF-8 text; make the dump with `pg_dump --encoding=UTF8`";

#[cfg(test)]
mod tests {
    use super::*;

    fn items(script: &str) -> Vec<(u64, Item)> {
        let mut splitter = Splitter::new(script.as_bytes());
        let mut found = Vec::new();
        while let Some(item) = splitter.next().unwrap() {
            found.push(item);
        }
        found
    }

    /// The statements in `script`, which has no commands.
    fn split(script: &str) -> Vec<String> {
        let statement = |(_, item)| match item {
            Item::Statement(sql) => sql,
            Item::Meta(command) => panic!("{command}"),
        };
        items(script).into_iter().map(statement).collect()
    }

    fn error(script: &str) -> ScriptError {
        let mut splitter = Splitter::new(script.as_bytes());
        loop {
            match splitter.next() {
                Ok(Some(_)) => {}
                Ok(None) => panic!("no error in {script:?}"),
                Err(e) => return e,
            }
        }
    }

    #[test]
    fn semicolons_in_quotes_and_comments_do_not_split() {
        // Each of these is one statement.
        for sql in [
            "SELECT 'a;b', 'it''s;', ''",
            "SELECT 'back\\', 1",
            "SELECT E'it\\'s;', e'\\\\', E'a''\\';'",
            "SELECT 'a\n;\nb'",
            "SELECT \"a;\"\"b\", \"it's\"",
            "SELECT $$a;'b$$, $$$$",
            "SELECT $fn$ a; $$ ; $f$ $fn $fn$",
            "SELECT $a$ x $$a$",
            "SELECT $ä$;$ä$",
            "SELECT a$b$c, 1 AS a$$b",
            "SELECT $1, $2",
            "SELECT 1 /* a; /* b; */ ' ; */ + 1",
            "SELECT 1 -- it's; $$\n + 1",
            "SELECT 1 - -1, 2 / 3, 4 * 5",
            "CREATE RULE r AS ON INSERT TO t DO ALSO (SELECT 1; SELECT 2)",
            "CREATE FUNCTION f() RETURNS int LANGUAGE sql\nBEGIN ATOMIC\n SELECT CASE WHEN true \
             THEN 1 END;\n SELECT 2;\nEND",
            "CREATE OR REPLACE FUNCTION f() RETURNS trigger LANGUAGE plpgsql AS $$\nBEGIN\n  \
             NEW.a := 'x;';\n  RETURN NEW;\nEND;\n$$",
        ] {
            assert_eq!(split(&format!("{sql};SELECT 9")), [sql, "SELECT 9"]);
            assert_eq!(split(&format!("{sql}\n;\n")), [sql]);
            assert_eq!(split(sql), [sql], "without a semicolon");
        }
        assert_eq!(split("BEGIN; SELECT 1; END;"), ["BEGIN", "SELECT 1", "END"]);
        assert_eq!(split(";; ; -- x\n/* ; */;"), [""; 0]);
        assert_eq!(split("\u{feff}SELECT 1;"), ["SELECT 1"]);
    }

    #[test]
    fn lines_are_where_the_code_starts() {
        let script = "--\n-- Name: x; Type: TABLE\n--\n\n/* a\n b */ CREATE TABLE x (\r\n a int\r\n);\
                      \n\\restrict abc\nSELECT 1; SELECT\n2;\n  \\connect db; x\n";
        let sql = |s: &str| Item::Statement(s.into());
        let meta = |s: &str| Item::Meta(s.into());
        assert_eq!(
            items(script),
            [
                (6, sql("CREATE TABLE x (\r\n a int\r\n)")),
                (9, meta("\\restrict abc")),
                (10, sql("SELECT 1")),
                (10, sql("SELECT\n2")),
                (12, meta("\\connect db; x")),
            ]
        );
    }

    #[test]
    fn reports_where_a_broken_script_is_broken() {
        for (script, line, message) in [
            ("SELECT 1;\nSELECT\n 'abc;\n\n", 3, "quoted text"),
            ("\nSELECT \"abc;\n", 2, "quoted name"),
            ("SELECT 1;\n$x$ a $$;", 2, "dollar-quoted text"),
            ("SELECT 1;\n\n/* a /* b */", 3, "comment"),
            ("CREATE TABLE a (\n b int", 1, "bracket"),
            ("SELECT 1\n\\gexec\n", 2, "psql command"),
        ] {
            let e = error(script);
            assert_eq!(e.line, line, "{script:?}");
            assert!(e.message.contains(message), "{}", e.message);
        }
        let mut latin1 = Splitter::new(&b"SELECT 1;\nSELECT\n'\xe5';"[..]);
        latin1.next().unwrap();
        assert_eq!(latin1.next().unwrap_err().line, 3);
        assert_eq!(error("SELECT 1;\nSELECT\n'\0'").line, 3);
        assert!(error("PGDMP\u{1}\0").message.contains("pg_restore"));
        let long = format!("SELECT 1;\nSELECT '{}';", "x".repeat(MAX_STATEMENT));
        assert_eq!(error(&long).line, 2);
    }

    #[test]
    fn copy_data_is_not_sql() {
        let script = "COPY t FROM stdin; -- data\n1\tit's; $$\n\\.x\n\\\\.\n\n\\.\nSELECT 1;\n\
                      COPY t FROM stdin;\r\na\r\n\\.\r\nCOPY t FROM stdin;\nb\n";
        let mut splitter = Splitter::new(script.as_bytes());
        let mut copied = Vec::new();
        splitter.next().unwrap();
        splitter.begin_copy().unwrap();
        while splitter.copy_line(&mut copied).unwrap() {}
        assert_eq!(copied, b"1\tit's; $$\n\\.x\n\\\\.\n\n");
        let select = Item::Statement("SELECT 1".into());
        assert_eq!(splitter.next().unwrap(), Some((7, select)));
        splitter.next().unwrap();
        splitter.begin_copy().unwrap();
        copied.clear();
        while splitter.copy_line(&mut copied).unwrap() {}
        assert_eq!(copied, b"a\r\n");
        assert_eq!(splitter.next().unwrap().unwrap().0, 11);
        splitter.begin_copy().unwrap();
        assert!(splitter.copy_line(&mut copied).unwrap());
        let e = splitter.copy_line(&mut copied).unwrap_err();
        assert_eq!(e.line, 12);

        let mut same_line = Splitter::new(&b"COPY t FROM stdin; SELECT 1;"[..]);
        same_line.next().unwrap();
        assert!(same_line.begin_copy().is_err());
    }
}
