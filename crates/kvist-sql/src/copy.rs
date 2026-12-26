//! The text and CSV formats of `COPY`, as PostgreSQL reads and writes them.

use std::borrow::Cow;
use std::ops::Range;

use crate::ast::{CopyFormat, CopyHeader, CsvFormat};
use crate::error::{SqlError, SqlResult};

/// Longest record that `COPY ... FROM` accepts.
const MAX_RECORD_BYTES: usize = 16 * 1024 * 1024;

fn bad_format(message: impl Into<String>) -> SqlError {
    SqlError::Pg {
        code: "22P04",
        message: message.into(),
    }
}

/// How lines end. All lines have to end like the first one.
#[derive(Clone, Copy, PartialEq, Eq)]
enum LineEnd {
    Newline,
    Return,
    ReturnNewline,
}

/// One line of the input, or several if a CSV value has line breaks.
#[derive(Debug, Clone)]
pub struct Record {
    /// Number of its last line, from 1. As in PostgreSQL, line breaks in the values of the first
    /// record only count if they are carriage returns.
    pub line: u64,
    /// Without the end of the line.
    bytes: Range<usize>,
}

/// A value of a record.
#[derive(Debug, PartialEq, Eq)]
pub enum Field<'a> {
    Null,
    Default,
    Text(Cow<'a, str>),
}

/// Splits what a client sends into records, however it is cut into messages.
pub struct CopyReader {
    format: CopyFormat,
    /// Input from the first record that was not taken yet.
    buf: Vec<u8>,
    /// Complete records at the start of `buf`.
    records: Vec<Record>,
    /// Where in `buf` the first incomplete record starts, and how far it was looked at.
    start: usize,
    scanned: usize,
    /// State of the CSV scan at `scanned`.
    in_quote: bool,
    after_escape: bool,
    line_end: Option<LineEnd>,
    /// Lines before the incomplete record, and those inside it.
    lines: u64,
    inner_lines: u64,
    header: CopyHeader,
    /// The input has ended, or its rest means nothing.
    ended: bool,
}

/// What the scan needs to see more input for.
struct NeedMore;

impl CopyReader {
    pub fn new(format: CopyFormat) -> Self {
        Self {
            header: format.header,
            format,
            buf: Vec::new(),
            records: Vec::new(),
            start: 0,
            scanned: 0,
            in_quote: false,
            after_escape: false,
            line_end: None,
            lines: 0,
            inner_lines: 0,
            ended: false,
        }
    }

    pub fn format(&self) -> &CopyFormat {
        &self.format
    }

    /// Bytes of the complete records.
    pub fn ready_bytes(&self) -> usize {
        self.start
    }

    /// Add a part of the input.
    pub fn push(&mut self, data: &[u8]) -> SqlResult<()> {
        if self.ended {
            return Ok(());
        }
        self.buf.extend_from_slice(data);
        self.scan(false)?;
        if self.buf.len() - self.start > MAX_RECORD_BYTES {
            return Err(SqlError::Pg {
                code: "54000",
                message: format!(
                    "COPY from stdin line exceeds maximum length of {MAX_RECORD_BYTES} bytes"
                ),
            });
        }
        Ok(())
    }

    /// There is no more input.
    pub fn finish(&mut self) -> SqlResult<()> {
        if self.ended {
            return Ok(());
        }
        self.scan(true)?;
        if !self.ended && self.start < self.buf.len() {
            self.take_record(self.buf.len(), self.buf.len());
        }
        self.ended = true;
        if self.header == CopyHeader::Match && self.records.is_empty() {
            // An empty line can't match either, which gives the right error.
            self.take_record(self.start, self.start);
        }
        Ok(())
    }

    /// The complete records, and what their positions refer to.
    pub fn records(&self) -> (&[Record], &[u8]) {
        (&self.records, &self.buf)
    }

    /// Forget the complete records.
    pub fn clear(&mut self) {
        self.records.clear();
        self.buf.drain(..self.start);
        self.scanned -= self.start;
        self.start = 0;
    }

    /// If the input starts with a header, take it once it is complete. Returns its record.
    pub fn take_header(&mut self) -> Option<(CopyHeader, Record)> {
        if self.header == CopyHeader::None || self.records.is_empty() {
            return None;
        }
        let kind = std::mem::take(&mut self.header);
        Some((kind, self.records.remove(0)))
    }

    fn place(&self) -> String {
        format!("line {}", self.lines + self.inner_lines + 1)
    }

    /// The record from `start` to `end` is complete. The next one starts at `next`.
    fn take_record(&mut self, end: usize, next: usize) {
        self.lines += 1 + self.inner_lines;
        self.records.push(Record {
            line: self.lines,
            bytes: self.start..end,
        });
        self.inner_lines = 0;
        self.start = next;
        self.scanned = next;
        self.in_quote = false;
        self.after_escape = false;
    }

    fn scan(&mut self, at_end: bool) -> SqlResult<()> {
        while !self.ended && self.scanned < self.buf.len() {
            let step = match self.format.csv.clone() {
                Some(csv) => self.scan_csv(&csv, at_end)?,
                None => self.scan_text(at_end)?,
            };
            if let Err(NeedMore) = step {
                break;
            }
        }
        Ok(())
    }

    fn scan_text(&mut self, at_end: bool) -> SqlResult<Result<(), NeedMore>> {
        let special = |b: &u8| matches!(b, b'\n' | b'\r' | b'\\');
        let Some(skip) = self.buf[self.scanned..].iter().position(special) else {
            self.scanned = self.buf.len();
            return Ok(Ok(()));
        };
        self.scanned += skip;
        if self.buf[self.scanned] != b'\\' {
            return self.end_line(at_end);
        }
        match self.buf.get(self.scanned + 1) {
            None if at_end => self.scanned += 1,
            None => return Ok(Err(NeedMore)),
            Some(b'.') => return self.end_marker(at_end),
            // Whatever comes after a backslash is part of the value, even the end of a line.
            Some(_) => self.scanned += 2,
        }
        Ok(Ok(()))
    }

    fn scan_csv(&mut self, csv: &CsvFormat, at_end: bool) -> SqlResult<Result<(), NeedMore>> {
        // If they are the same, a pair of them opens and closes the quotes without any effect.
        let escape = (csv.escape != csv.quote).then_some(csv.escape);
        while self.scanned < self.buf.len() {
            let c = self.buf[self.scanned];
            if self.in_quote && Some(c) == escape {
                self.after_escape = !self.after_escape;
            }
            if c == csv.quote && !self.after_escape {
                self.in_quote = !self.in_quote;
            }
            if Some(c) != escape {
                self.after_escape = false;
            }
            if self.in_quote {
                let newline = match self.line_end {
                    Some(LineEnd::Newline) => b'\n',
                    _ => b'\r',
                };
                self.inner_lines += u64::from(c == newline);
            } else if matches!(c, b'\n' | b'\r') {
                return self.end_line(at_end);
            }
            self.scanned += 1;
        }
        Ok(Ok(()))
    }

    /// `scanned` is at the end of a line.
    fn end_line(&mut self, at_end: bool) -> SqlResult<Result<(), NeedMore>> {
        let end = self.scanned;
        let next = self.buf.get(end + 1);
        let (found, len) = match (self.buf[end], next) {
            (b'\n', _) => (LineEnd::Newline, 1),
            (_, Some(b'\n')) if self.line_end != Some(LineEnd::Return) => {
                (LineEnd::ReturnNewline, 2)
            }
            (_, None) if !at_end => return Ok(Err(NeedMore)),
            _ => (LineEnd::Return, 1),
        };
        if self.line_end.is_some_and(|expected| expected != found) {
            let is_csv = self.format.csv.is_some();
            let kind = if is_csv { "unquoted" } else { "literal" };
            let (name, code) = match found {
                LineEnd::Newline => ("newline", "\\n"),
                _ => ("carriage return", "\\r"),
            };
            let hint = match is_csv {
                true => format!("Use quoted CSV field to represent {name}."),
                false => format!("Use \"{code}\" to represent {name}."),
            };
            return Err(bad_format(format!("{kind} {name} found in data"))
                .with_hint(hint)
                .in_context(|c| *c = Some(self.place())));
        }
        self.line_end = Some(found);
        self.take_record(end, end + len);
        Ok(Ok(()))
    }

    /// `scanned` is at a `\.`, the end of the data in old versions of the protocol.
    fn end_marker(&mut self, at_end: bool) -> SqlResult<Result<(), NeedMore>> {
        let rest = &self.buf[self.scanned + 2..];
        let is_whole = match self.line_end {
            Some(LineEnd::Newline) => rest.first().map(|&b| b == b'\n'),
            Some(LineEnd::Return) => rest.first().map(|&b| b == b'\r'),
            Some(LineEnd::ReturnNewline) => match rest {
                [b'\r', b'\n', ..] => Some(true),
                [] | [b'\r'] => None,
                _ => Some(false),
            },
            None => rest.first().map(|b| matches!(b, b'\n' | b'\r')),
        };
        match is_whole {
            None if !at_end => return Ok(Err(NeedMore)),
            Some(false) => {
                return Err(bad_format("end-of-copy marker is not alone on its line")
                    .in_context(|c| *c = Some(self.place())));
            }
            _ if self.scanned > self.start => {
                return Err(bad_format("end-of-copy marker is not alone on its line")
                    .in_context(|c| *c = Some(self.place())));
            }
            _ => {}
        }
        self.ended = true;
        Ok(Ok(()))
    }
}

impl Record {
    pub fn bytes<'a>(&self, buf: &'a [u8]) -> &'a [u8] {
        &buf[self.bytes.clone()]
    }

    /// Split into values.
    pub fn fields<'a>(&self, buf: &'a [u8], format: &CopyFormat) -> SqlResult<Vec<Field<'a>>> {
        let bytes = self.bytes(buf);
        match &format.csv {
            Some(csv) => csv_fields(bytes, format, csv),
            None => text_fields(bytes, format),
        }
    }
}

fn utf8(bytes: &[u8]) -> SqlResult<&str> {
    if bytes.contains(&0) {
        return Err(SqlError::Pg {
            code: "22021",
            message: "invalid byte sequence for encoding \"UTF8\": 0x00".into(),
        });
    }
    std::str::from_utf8(bytes).map_err(|e| {
        let bad = &bytes[e.valid_up_to()..];
        let len = e.error_len().unwrap_or(bad.len()).min(4);
        let hex: Vec<String> = bad[..len].iter().map(|b| format!("0x{b:02x}")).collect();
        SqlError::Pg {
            code: "22021",
            message: format!(
                "invalid byte sequence for encoding \"UTF8\": {}",
                hex.join(" ")
            ),
        }
    })
}

fn owned(bytes: Vec<u8>) -> SqlResult<Cow<'static, str>> {
    utf8(&bytes)?;
    Ok(Cow::Owned(String::from_utf8(bytes).unwrap_or_default()))
}

/// The value of an unquoted field that is `raw` in the input.
fn marker<'a>(raw: &[u8], format: &CopyFormat) -> Option<Field<'a>> {
    if raw == format.null.as_bytes() {
        return Some(Field::Null);
    }
    let default = format.default.as_deref()?;
    (raw == default.as_bytes()).then_some(Field::Default)
}

fn text_fields<'a>(line: &'a [u8], format: &CopyFormat) -> SqlResult<Vec<Field<'a>>> {
    let mut out = Vec::new();
    let mut start = 0;
    loop {
        let mut end = start;
        let mut has_escapes = false;
        while end < line.len() && line[end] != format.delimiter {
            let is_escape = line[end] == b'\\';
            has_escapes |= is_escape;
            end += 1 + usize::from(is_escape && end + 1 < line.len());
        }
        let raw = &line[start..end];
        out.push(match marker(raw, format) {
            Some(field) => field,
            None if has_escapes => Field::Text(owned(unescape(raw))?),
            None => Field::Text(Cow::Borrowed(utf8(raw)?)),
        });
        if end == line.len() {
            return Ok(out);
        }
        start = end + 1;
    }
}

fn unescape(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(raw.len());
    let mut rest = raw;
    while let [c, tail @ ..] = rest {
        rest = tail;
        if *c != b'\\' {
            out.push(*c);
            continue;
        }
        let [code, tail @ ..] = rest else {
            break;
        };
        rest = tail;
        // Up to `max` digits of a number.
        let number = |rest: &mut &[u8], radix: u32, max: usize, first: u32| {
            let mut n = first;
            for _ in 0..max {
                let digit = rest.first().and_then(|&b| char::from(b).to_digit(radix));
                let Some(digit) = digit else { break };
                n = n * radix + digit;
                *rest = &rest[1..];
            }
            n as u8
        };
        out.push(match code {
            b'b' => 8,
            b'f' => 12,
            b'n' => b'\n',
            b'r' => b'\r',
            b't' => b'\t',
            b'v' => 11,
            b'0'..=b'7' => number(&mut rest, 8, 2, u32::from(code - b'0')),
            b'x' if rest.first().is_some_and(u8::is_ascii_hexdigit) => number(&mut rest, 16, 2, 0),
            other => *other,
        });
    }
    out
}

fn csv_fields<'a>(
    line: &'a [u8],
    format: &CopyFormat,
    csv: &CsvFormat,
) -> SqlResult<Vec<Field<'a>>> {
    let mut out = Vec::new();
    let mut start = 0;
    loop {
        // Without quotes, the value is just this part of the line.
        let special = |&b: &u8| b == format.delimiter || b == csv.quote;
        let len = line[start..].iter().position(special);
        let mut at = len.map_or(line.len(), |len| start + len);
        if at == line.len() || line[at] == format.delimiter {
            let raw = &line[start..at];
            out.push(match marker(raw, format) {
                Some(field) => field,
                None => Field::Text(Cow::Borrowed(utf8(raw)?)),
            });
        } else {
            let mut value = line[start..at].to_vec();
            let mut in_quote = false;
            while at < line.len() && (in_quote || line[at] != format.delimiter) {
                let c = line[at];
                at += 1;
                let next = line.get(at).copied();
                if in_quote
                    && c == csv.escape
                    && (next == Some(csv.escape) || next == Some(csv.quote))
                {
                    value.extend(next);
                    at += 1;
                } else if c == csv.quote {
                    in_quote = !in_quote;
                } else {
                    value.push(c);
                }
            }
            if in_quote {
                return Err(bad_format("unterminated CSV quoted field"));
            }
            out.push(Field::Text(owned(value)?));
        }
        if at == line.len() {
            return Ok(out);
        }
        start = at + 1;
    }
}

/// Writes one line. `None` is NULL.
pub fn write_record<'a>(
    out: &mut Vec<u8>,
    format: &CopyFormat,
    fields: impl ExactSizeIterator<Item = Option<Cow<'a, [u8]>>>,
    must_quote: impl Fn(usize) -> bool,
) {
    let is_single = fields.len() == 1;
    for (i, field) in fields.enumerate() {
        if i > 0 {
            out.push(format.delimiter);
        }
        let Some(field) = field else {
            out.extend_from_slice(format.null.as_bytes());
            continue;
        };
        let Some(csv) = &format.csv else {
            escape_text(out, &field, format.delimiter);
            continue;
        };
        let special =
            |&b: &u8| b == format.delimiter || b == csv.quote || matches!(b, b'\n' | b'\r');
        let quoted = must_quote(i)
            || *field == *format.null.as_bytes()
            // Old clients take this for the end.
            || (is_single && *field == *b"\\.")
            || field.iter().any(special);
        if !quoted {
            out.extend_from_slice(&field);
            continue;
        }
        out.push(csv.quote);
        for &b in &*field {
            if b == csv.quote || b == csv.escape {
                out.push(csv.escape);
            }
            out.push(b);
        }
        out.push(csv.quote);
    }
    out.push(b'\n');
}

fn escape_text(out: &mut Vec<u8>, value: &[u8], delimiter: u8) {
    for &b in value {
        let code = match b {
            8 => b'b',
            12 => b'f',
            b'\n' => b'n',
            b'\r' => b'r',
            b'\t' => b't',
            11 => b'v',
            b if b == b'\\' || b == delimiter => b,
            b => {
                out.push(b);
                continue;
            }
        };
        out.extend_from_slice(&[b'\\', code]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ast::{ColumnChoice, Statement};

    fn format(options: &str) -> CopyFormat {
        match crate::parse_one(&format!("COPY t FROM STDIN {options}")).unwrap() {
            Statement::CopyFromStdin { format, .. } => format,
            other => panic!("{other:?}"),
        }
    }

    /// The records of `data` when it comes in parts of `size` bytes.
    fn read(options: &str, data: &[u8], size: usize) -> SqlResult<Vec<(u64, Vec<Option<String>>)>> {
        let mut reader = CopyReader::new(format(options));
        let mut out = Vec::new();
        let mut take = |reader: &mut CopyReader| -> SqlResult<()> {
            reader.take_header();
            let (records, buf) = reader.records();
            for r in records {
                let fields = r.fields(buf, reader.format())?;
                let fields = fields.into_iter().map(|f| match f {
                    Field::Text(s) => Some(s.into_owned()),
                    _ => None,
                });
                out.push((r.line, fields.collect()));
            }
            reader.clear();
            Ok(())
        };
        for part in data.chunks(size) {
            reader.push(part)?;
            take(&mut reader)?;
        }
        reader.finish()?;
        take(&mut reader)?;
        Ok(out)
    }

    #[test]
    fn splitting_into_messages_changes_nothing() {
        let cases: &[(&str, &[u8])] = &[
            ("", b"a\tb\\\nc\td\\t\n\\N\t\\\\N\tx\n\\.\nrest\n"),
            ("", b"a\r\nb\r\n\\.\r\n"),
            ("CSV", b"a,\"b\nc\",\"\"\"q\"\"\"\r,\"\"\r"),
            ("CSV HEADER", b"h\r\n\"x\r\ny\"\r\n\r\nlast"),
            ("CSV ESCAPE '\\'", b"\"a\\\"b\\\\\",c\n\"\\\\\"\n"),
        ];
        for (options, data) in cases {
            let whole = read(options, data, data.len()).unwrap();
            for size in 1..data.len() {
                assert_eq!(
                    read(options, data, size).unwrap(),
                    whole,
                    "{options} {size}"
                );
            }
        }
    }

    #[test]
    fn output_can_be_read_back() {
        let values = [
            None,
            Some(""),
            Some("\\N"),
            Some("\\."),
            Some("a,b\"c'd\te\\f"),
            Some("x\r\ny\nz\r"),
            Some("ångström 🦀"),
            Some("NULL"),
        ];
        for options in [
            "",
            "DELIMITER ',' NULL 'NULL'",
            "CSV",
            "CSV QUOTE '''' ESCAPE '\\'",
        ] {
            let format = format(options);
            let mut out = Vec::new();
            for v in values {
                let fields = [v, Some("end")].map(|v| v.map(|s| Cow::Borrowed(s.as_bytes())));
                write_record(&mut out, &format, fields.into_iter(), |_| false);
            }
            let back = read(options, &out, 3).unwrap();
            let back: Vec<_> = back.iter().map(|(_, r)| r[0].as_deref()).collect();
            // Text that looks like NULL can only be told apart in CSV.
            let null = (format.csv.is_none() && format.null == "NULL").then_some("NULL");
            let expected = values.map(|v| v.filter(|_| v != null));
            assert_eq!(back, expected, "{options}");
        }
        assert!(ColumnChoice::All.includes("x"));
    }

    #[test]
    fn mixed_line_ends_and_open_quotes_fail() {
        for (options, data, message) in [
            ("", "a\nb\r\n", "literal carriage return found in data"),
            ("", "a\r\nb\n", "literal newline found in data"),
            ("CSV", "a\nb\r\n", "unquoted carriage return found in data"),
            ("CSV", "\"a\n", "unterminated CSV quoted field"),
            ("", "a\\.\n", "end-of-copy marker is not alone on its line"),
        ] {
            let e = read(options, data.as_bytes(), 1).unwrap_err();
            assert_eq!((e.sqlstate(), e.to_string().as_str()), ("22P04", message));
        }
    }
}
