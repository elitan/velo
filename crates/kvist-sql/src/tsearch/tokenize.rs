//! Splits text into tokens the way PostgreSQL's `default` text search parser does.

/// One indexable token. Tags, entities, protocols and separators are never reported.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Token {
    pub text: String,
    /// Whether the token is a plain word, which the `english` configuration stems and filters.
    pub is_word: bool,
}

/// How a hyphenated or plain word is spelled.
#[derive(Clone, Copy, PartialEq, Eq)]
enum WordKind {
    /// Letters only.
    Letters,
    /// Letters and digits.
    Mixed,
}

/// What comes next in a path.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PathPart {
    /// Something after a `/`.
    First,
    /// Something after a `~`.
    Home,
    /// Something after `..`.
    Parent,
    /// The rest of a file name.
    Name,
}

struct Tokenizer<'a> {
    c: &'a [char],
    out: Vec<Token>,
    /// Hosts, e-mail addresses, paths and comment ends were already searched for up to these positions
    /// without success, so later starts inside the same run need not search again.
    no_host_before: usize,
    no_email_before: usize,
    no_path_before: usize,
    no_comment_end: bool,
    /// Whether a `<script>` or `<style>` element's content is being skipped.
    ignoring: bool,
    /// Whether the previous character was a separator. `~` and `.` only start a path otherwise.
    in_space: bool,
}

/// Every token of `text`, in order.
pub fn tokenize(text: &str) -> Vec<Token> {
    let chars: Vec<char> = text.chars().collect();
    let mut t = Tokenizer {
        c: &chars,
        out: Vec::new(),
        no_host_before: 0,
        no_email_before: 0,
        no_path_before: 0,
        no_comment_end: false,
        ignoring: false,
        in_space: false,
    };
    let mut i = 0;
    while i < chars.len() {
        let next = t.step(i);
        t.in_space = next.is_none();
        i = next.unwrap_or(i + 1);
    }
    t.out
}

fn is_combining_mark(c: char) -> bool {
    matches!(c as u32,
        0x0300..=0x036F | 0x0483..=0x0489 | 0x0591..=0x05BD | 0x05BF | 0x05C1 | 0x05C2 | 0x05C4
        | 0x05C5 | 0x05C7 | 0x0610..=0x061A | 0x064B..=0x065F | 0x0670 | 0x06D6..=0x06DC
        | 0x06DF..=0x06E4 | 0x06E7 | 0x06E8 | 0x06EA..=0x06ED | 0x0900..=0x0902 | 0x093C
        | 0x0941..=0x0948 | 0x094D | 0x0E31 | 0x0E34..=0x0E3A | 0x0E47..=0x0E4E
        | 0x1AB0..=0x1AFF | 0x1DC0..=0x1DFF | 0x200B..=0x200F | 0x20D0..=0x20FF
        | 0x3099 | 0x309A | 0xFE00..=0xFE0F | 0xFE20..=0xFE2F)
}

/// A letter, or a mark that belongs to the letter before it.
fn is_letter(c: char) -> bool {
    c.is_alphabetic() || (!c.is_ascii() && is_combining_mark(c))
}

fn is_word_char(c: char) -> bool {
    c.is_ascii_digit() || is_letter(c)
}

fn is_file_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

fn is_url_path_char(c: char) -> bool {
    ('\u{21}'..='\u{7e}').contains(&c)
        && !matches!(c, '"' | '<' | '>' | '\\' | '^' | '`' | '{' | '|' | '}')
}

impl Tokenizer<'_> {
    fn at(&self, i: usize) -> Option<char> {
        self.c.get(i).copied()
    }

    fn is(&self, i: usize, want: char) -> bool {
        self.at(i) == Some(want)
    }

    fn at_matches(&self, i: usize, f: impl Fn(char) -> bool) -> bool {
        self.at(i).is_some_and(f)
    }

    /// The first position at or after `i` whose character does not satisfy `f`.
    fn skip(&self, i: usize, f: impl Fn(char) -> bool) -> usize {
        self.c[i..]
            .iter()
            .position(|&c| !f(c))
            .map_or(self.c.len(), |n| i + n)
    }

    fn emit(&mut self, start: usize, end: usize, is_word: bool) {
        let text = self.c[start..end].iter().collect();
        self.out.push(Token { text, is_word });
    }

    fn emit_other(&mut self, start: usize, end: usize) -> usize {
        self.emit(start, end, false);
        end
    }

    /// Reads the token at `i` and returns where the next one may start, or `None` when there is
    /// only a separator at `i`.
    fn step(&mut self, i: usize) -> Option<usize> {
        let c = self.c[i];
        if c == '<'
            && let Some(end) = self.tag(i)
        {
            self.note_special_tag(i, end);
            return Some(end);
        }
        if self.ignoring {
            return None;
        }
        match c {
            '&' => self.entity(i),
            '+' | '-' if self.at_matches(i + 1, |c| c.is_ascii_digit()) => {
                let (end, is_version) = self.number(i + 1);
                // Versions have no sign.
                Some(self.emit_other(i + usize::from(is_version), end))
            }
            '~' | '.' if self.in_space => None,
            '~' | '/' | '.' => {
                let end = self.path_start(i)?;
                Some(self.emit_other(i, end))
            }
            c if is_word_char(c) => Some(self.word(i)),
            _ => None,
        }
    }

    fn word(&mut self, i: usize) -> usize {
        let c = self.c[i];
        let digits_end = self.skip(i, |c| c.is_ascii_digit());
        if digits_end > i
            && let Some(end) = self.exponent(digits_end)
        {
            return self.emit_other(i, end);
        }
        if c.is_ascii_alphanumeric()
            && let Some(end) = self.host_token(i)
        {
            return end;
        }
        if let Some(end) = self.email(i) {
            return self.emit_other(i, end);
        }
        let ascii_end = self.skip(i, |c| c.is_ascii_alphanumeric());
        let digits_only = digits_end == ascii_end && !self.at_matches(ascii_end, is_letter);
        if c.is_ascii_digit() {
            let (end, _) = self.number(i);
            if end > digits_end || digits_only {
                if end == digits_end
                    && self.is(end, '/')
                    && let Some(end) = self.path(end + 1, PathPart::First)
                {
                    return self.emit_other(i, end);
                }
                return self.emit_other(i, end);
            }
        }
        let end = self.skip(i, is_word_char);
        let kind = self.kind(i, end);
        if ascii_end != end
            && kind == WordKind::Mixed
            && self.is(end, '@')
            && let Some(end) = self.host(end + 1)
        {
            return self.emit_other(i, end);
        }
        // Paths start with an ASCII word, or with any word that has a digit in it.
        if ascii_end == end || kind == WordKind::Mixed {
            let path = match self.at(end) {
                Some('.') if self.at_matches(end + 1, is_file_char) => {
                    self.path(end + 1, PathPart::Name)
                }
                Some('/') => self.path(end + 1, PathPart::First),
                _ => None,
            };
            if let Some(end) = path {
                return self.emit_other(i, end);
            }
        }
        if ascii_end == end
            && kind == WordKind::Letters
            && self.c[end..].starts_with(&[':', '/', '/'])
        {
            return end + 3;
        }
        if self.is(end, '-')
            && let Some(end) = self.compound(i, end)
        {
            return end;
        }
        self.emit(i, end, kind == WordKind::Letters);
        end
    }

    fn kind(&self, start: usize, end: usize) -> WordKind {
        if self.c[start..end].iter().any(char::is_ascii_digit) {
            WordKind::Mixed
        } else {
            WordKind::Letters
        }
    }

    /// Emits a hyphenated compound and its parts. `end` is where its first part ends.
    fn compound(&mut self, start: usize, mut end: usize) -> Option<usize> {
        let mut parts = vec![(start, end)];
        while self.is(end, '-') {
            let part_end = self.skip(end + 1, is_word_char);
            let part = &self.c[end + 1..part_end];
            if !part.iter().any(|&c| is_letter(c)) {
                break;
            }
            parts.push((end + 1, part_end));
            end = part_end;
        }
        if parts.len() == 1 {
            return None;
        }
        self.emit(start, end, self.kind(start, end) == WordKind::Letters);
        for (from, to) in parts {
            self.emit(from, to, self.kind(from, to) == WordKind::Letters);
        }
        // The hyphen after a compound is never the sign of a number.
        let hyphen = self.is(end, '-') && self.at_matches(end + 1, |c| c.is_ascii_digit());
        Some(end + usize::from(hyphen))
    }

    /// The end of the number whose digits start at `i`: an integer or a decimal, both with an
    /// optional exponent, or a version such as `1.2.3`. The flag tells whether it is a version.
    fn number(&self, i: usize) -> (usize, bool) {
        let digit = |c: char| c.is_ascii_digit();
        let mut end = self.skip(i, digit);
        if self.is(end, '.') && self.at_matches(end + 1, digit) {
            end = self.skip(end + 1, digit);
            let decimal_end = end;
            while self.is(end, '.') && self.at_matches(end + 1, digit) {
                end = self.skip(end + 1, digit);
            }
            if end > decimal_end {
                return (end, true);
            }
        }
        (self.exponent(end).unwrap_or(end), false)
    }

    /// The end of the exponent starting at `end`.
    fn exponent(&self, end: usize) -> Option<usize> {
        let digit = |c: char| c.is_ascii_digit();
        if self.at_matches(end, |c| matches!(c, 'e' | 'E')) {
            let sign = self.at_matches(end + 1, |c| matches!(c, '+' | '-'));
            let exponent = end + 1 + usize::from(sign);
            if self.at_matches(exponent, digit) {
                return Some(self.skip(exponent, digit));
            }
        }
        None
    }

    /// Emits a host name, with its URL and path when one follows.
    fn host_token(&mut self, i: usize) -> Option<usize> {
        let end = self.host(i)?;
        // `a.b@c.de` is an e-mail address, not a host.
        if self.is(end, '@') && self.email(i).is_some() {
            return None;
        }
        let end = self.port(end);
        if self.is(end, '/') && self.at_matches(end + 1, is_url_path_char) {
            let path_end = self.skip(end + 1, is_url_path_char);
            self.emit(i, path_end, false);
            self.emit(i, end, false);
            return Some(self.emit_other(end, path_end));
        }
        Some(self.emit_other(i, end))
    }

    fn port(&self, end: usize) -> usize {
        if self.is(end, ':') && self.at_matches(end + 1, |c| c.is_ascii_digit()) {
            self.skip(end + 1, |c| c.is_ascii_digit())
        } else {
            end
        }
    }

    /// The end of the longest host name starting at `i`: ASCII labels whose last one, after a
    /// dot, is at least two letters.
    fn host(&mut self, i: usize) -> Option<usize> {
        if i < self.no_host_before {
            return None;
        }
        let mut best = None;
        let mut from = i;
        let mut after_dot = false;
        loop {
            let end = self.skip(from, |c| c.is_ascii_alphanumeric());
            if end == from {
                break;
            }
            let label = &self.c[from..end];
            if after_dot && label.len() >= 2 && label.iter().all(char::is_ascii_alphabetic) {
                best = Some(end);
            }
            from = end;
            match self.at(end) {
                Some('.') => after_dot = true,
                Some('-' | '_') => after_dot = false,
                _ => break,
            }
            from += 1;
        }
        if best.is_none() {
            self.no_host_before = from;
        }
        best
    }

    /// The end of the e-mail address starting at `i`.
    fn email(&mut self, i: usize) -> Option<usize> {
        if i < self.no_email_before {
            return None;
        }
        let mut end = i;
        loop {
            let next = self.skip(end, |c| c.is_ascii_alphanumeric());
            if next == end {
                break;
            }
            end = next;
            if !self.at_matches(end, |c| matches!(c, '.' | '-' | '_'))
                || !self.at_matches(end + 1, |c| c.is_ascii_alphanumeric())
            {
                break;
            }
            end += 1;
        }
        if self.is(end, '@')
            && self.at_matches(end + 1, |c| c.is_ascii_alphanumeric())
            && let Some(host_end) = self.host(end + 1)
        {
            return Some(host_end);
        }
        self.no_email_before = end;
        None
    }

    /// A path starting with `~`, `/` or `.`.
    fn path_start(&mut self, i: usize) -> Option<usize> {
        match self.c[i] {
            '~' => self.path(i + 1, PathPart::Home),
            '/' => self.path(i + 1, PathPart::First),
            _ => match self.at(i + 1)? {
                '.' => self.path(i + 2, PathPart::Parent),
                '/' => self.path(i + 2, PathPart::First),
                _ => None,
            },
        }
    }

    /// The end of the path that continues at `i` with `part`.
    fn path(&mut self, mut i: usize, mut part: PathPart) -> Option<usize> {
        if part == PathPart::First && i <= self.no_path_before {
            return None;
        }
        // Where the path ends if the last `/` turns out not to be part of it.
        let mut end = None;
        let mut after_slash = 0;
        loop {
            let c = self.at(i);
            let is_name = c.is_some_and(is_file_char);
            match part {
                PathPart::First => {
                    after_slash = i;
                    let next = self.at(i + 1);
                    (i, part) = match (c, next) {
                        _ if is_name => (i, PathPart::Name),
                        (Some('~'), _) => (i + 1, PathPart::Home),
                        (Some('.'), Some('.')) => (i + 2, PathPart::Parent),
                        (Some('.'), Some('/')) => (i + 2, PathPart::First),
                        (Some('.'), Some(c)) if is_file_char(c) => (i + 1, PathPart::Name),
                        _ => break,
                    };
                }
                PathPart::Home if is_name => part = PathPart::Name,
                PathPart::Home if c == Some('/') => (i, part) = (i + 1, PathPart::First),
                PathPart::Home => break,
                PathPart::Parent if c == Some('/') => {
                    end = Some(i);
                    (i, part) = (i + 1, PathPart::First);
                }
                PathPart::Parent if c.is_none_or(char::is_whitespace) => return Some(i),
                PathPart::Parent => break,
                PathPart::Name => {
                    i = self.skip(i, |c| is_file_char(c) || c == '-');
                    match self.at(i) {
                        Some('.') if self.at_matches(i + 1, is_file_char) => i += 1,
                        Some('/') => {
                            end = Some(i);
                            (i, part) = (i + 1, PathPart::First);
                        }
                        _ => return Some(i),
                    }
                }
            }
        }
        // Later slashes of this dead end would only lead here again.
        self.no_path_before = after_slash;
        end
    }

    /// The end of the character reference starting at the `&` at `i`.
    fn entity(&self, i: usize) -> Option<usize> {
        let end = if self.is(i + 1, '#') {
            let hex = self.at_matches(i + 2, |c| matches!(c, 'x' | 'X'));
            let from = i + 2 + usize::from(hex);
            let end = self.skip(from.min(self.c.len()), |c| {
                c.is_ascii_digit() || (hex && c.is_ascii_hexdigit())
            });
            (end > from).then_some(end)?
        } else {
            let first = |c: char| c.is_ascii_alphabetic() || matches!(c, ':' | '_');
            if !self.at_matches(i + 1, first) {
                return None;
            }
            self.skip(i + 1, |c| {
                is_word_char(c) || matches!(c, ':' | '_' | '.' | '-')
            })
        };
        self.is(end, ';').then_some(end + 1)
    }

    /// The end of the markup tag or comment starting at the `<` at `i`.
    fn tag(&mut self, i: usize) -> Option<usize> {
        let letter = |c: char| c.is_ascii_alphabetic();
        match self.at(i + 1)? {
            '/' if self.at_matches(i + 2, letter) => {
                let end = self.skip(i + 2, |c| {
                    is_word_char(c) || matches!(c, ':' | '_' | '.' | '-')
                });
                self.is(end, '>').then_some(end + 1)
            }
            '!' if self.is(i + 2, '-') && self.is(i + 3, '-') => {
                if self.no_comment_end {
                    return None;
                }
                let end = self.c[i + 4..]
                    .windows(3)
                    .position(|w| w == ['-', '-', '>']);
                self.no_comment_end = end.is_none();
                end.map(|n| i + 4 + n + 3)
            }
            '!' => {
                let word: String = self.c[i + 2..].iter().take(7).collect();
                if !word.eq_ignore_ascii_case("doctype") {
                    return None;
                }
                self.tag_body(i + 9)
            }
            '?' => {
                let word: String = self.c[i + 2..].iter().take(3).collect();
                if !word.eq_ignore_ascii_case("xml") {
                    return None;
                }
                self.tag_body(i + 5)
            }
            c if letter(c) || matches!(c, ':' | '_') => {
                let end = self.skip(i + 1, |c| {
                    is_word_char(c) || matches!(c, ':' | '_' | '.' | '-')
                });
                match self.at(end)? {
                    '>' => Some(end + 1),
                    '/' => self.is(end + 1, '>').then_some(end + 2),
                    c if c.is_whitespace() => self.tag_body(end + 1),
                    _ => None,
                }
            }
            _ => None,
        }
    }

    fn tag_body(&self, mut i: usize) -> Option<usize> {
        loop {
            match self.at(i)? {
                '>' => return Some(i + 1),
                quote @ ('"' | '\'') => {
                    i += 1;
                    while self.at(i)? != quote {
                        i += 1 + usize::from(self.is(i, '\\'));
                    }
                }
                c if c.is_ascii_alphanumeric() || c.is_whitespace() => {}
                '=' | '-' | '_' | '#' | '/' | ':' | '.' | '&' | '?' | '%' | '~' => {}
                _ => return None,
            }
            i += 1;
        }
    }

    /// Skips the content of `<script>` and `<style>` elements.
    fn note_special_tag(&mut self, start: usize, end: usize) {
        let name: String = self.c[start + 1..end]
            .iter()
            .take_while(|c| c.is_ascii_alphabetic() || **c == '/')
            .collect::<String>()
            .to_ascii_lowercase();
        match name.as_str() {
            "script" | "style" => self.ignoring = true,
            "/script" | "/style" => self.ignoring = false,
            _ => {}
        }
    }
}
