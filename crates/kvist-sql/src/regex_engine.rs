//! Linear-time POSIX / PostgreSQL regular expression matcher (Thompson NFA).
//!
//! Replaces the naive recursive backtracker to guarantee:
//! - O(|pattern| * |text|) worst-case time (zero ReDoS / exponential backtracking)
//! - Bounded parse recursion depth and NFA state count (zero stack overflow / OOM)
//! - Full support for common POSIX/PG syntax: `[a-z]`, `[^...]`, POSIX named classes
//!   (`[:alpha:]`, `[:digit:]`, etc.), `\d`/`\w`/`\s`/`\D`/`\W`/`\S`, `{m}`, `{m,}`, `{m,n}`,
//!   nested groups `(...)` / `(?:...)`, alternation `|`, `^`, `$`, `.`, `*`, `+`, `?`
//! - Clean SQLSTATE `2201B` (`invalid_regular_expression`) on invalid or oversized patterns.

use crate::error::{SqlError, SqlResult};

const MAX_PARSE_DEPTH: usize = 64;
const MAX_NFA_STATES: usize = 16_384;
const MAX_REPEAT: usize = 1_000;
const MAX_PATTERN_LEN: usize = 4_096;

fn bad_regex(msg: impl Into<String>) -> SqlError {
    SqlError::Pg {
        code: "2201B",
        message: format!("invalid regular expression: {}", msg.into()),
    }
}

#[derive(Debug, Clone)]
enum CharMatcher {
    Any,
    Lit(char),
    Digit(bool),
    Word(bool),
    Space(bool),
    Class {
        negated: bool,
        ranges: Vec<(char, char)>,
        shorthands: Vec<CharMatcher>,
    },
}

impl CharMatcher {
    fn matches(&self, c: char, ci: bool) -> bool {
        let eq = |a: char, b: char| {
            if ci {
                a.eq_ignore_ascii_case(&b)
            } else {
                a == b
            }
        };
        match self {
            Self::Any => true,
            Self::Lit(ch) => eq(c, *ch),
            Self::Digit(neg) => c.is_ascii_digit() ^ *neg,
            Self::Word(neg) => (c.is_ascii_alphanumeric() || c == '_') ^ *neg,
            Self::Space(neg) => c.is_whitespace() ^ *neg,
            Self::Class {
                negated,
                ranges,
                shorthands,
            } => {
                let hit = ranges.iter().any(|&(lo, hi)| {
                    if ci {
                        let lc = c.to_ascii_lowercase();
                        let llo = lo.to_ascii_lowercase();
                        let lhi = hi.to_ascii_lowercase();
                        (llo <= lhi && lc >= llo && lc <= lhi) || (c >= lo && c <= hi)
                    } else {
                        c >= lo && c <= hi
                    }
                }) || shorthands.iter().any(|s| s.matches(c, ci));
                hit ^ *negated
            }
        }
    }
}

#[derive(Debug, Clone)]
enum State {
    Match,
    Char { matcher: CharMatcher, out: usize },
    Split { out1: usize, out2: usize },
    AnchorStart { out: usize },
    AnchorEnd { out: usize },
    Epsilon { out: usize },
}

struct Nfa {
    states: Vec<State>,
    start: usize,
}

impl Nfa {
    fn new() -> Self {
        Self {
            states: Vec::new(),
            start: 0,
        }
    }

    fn push(&mut self, s: State) -> SqlResult<usize> {
        if self.states.len() >= MAX_NFA_STATES {
            return Err(bad_regex("pattern exceeds maximum state limit"));
        }
        let id = self.states.len();
        self.states.push(s);
        Ok(id)
    }

    fn patch(&mut self, holes: &[Hole], target: usize) {
        for &h in holes {
            match (&mut self.states[h.state], h.slot) {
                (State::Char { out, .. }, 0)
                | (State::AnchorStart { out }, 0)
                | (State::AnchorEnd { out }, 0)
                | (State::Epsilon { out }, 0) => *out = target,
                (State::Split { out1, .. }, 0) => *out1 = target,
                (State::Split { out2, .. }, 1) => *out2 = target,
                _ => {}
            }
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct Hole {
    state: usize,
    slot: u8,
}

struct Frag {
    start: usize,
    outs: Vec<Hole>,
}

#[derive(Debug, Clone)]
enum Ast {
    Empty,
    AnchorStart,
    AnchorEnd,
    Atom(CharMatcher),
    Concat(Vec<Ast>),
    Alt(Vec<Ast>),
    Repeat {
        inner: Box<Ast>,
        min: usize,
        max: Option<usize>,
    },
}

struct Parser<'a> {
    chars: &'a [char],
    pos: usize,
    depth: usize,
}

impl<'a> Parser<'a> {
    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn next(&mut self) -> Option<char> {
        let c = self.peek()?;
        self.pos += 1;
        Some(c)
    }

    fn parse_alt(&mut self) -> SqlResult<Ast> {
        let mut branches = vec![self.parse_concat()?];
        while self.peek() == Some('|') {
            self.next();
            branches.push(self.parse_concat()?);
        }
        if branches.len() == 1 {
            Ok(branches.pop().unwrap())
        } else {
            Ok(Ast::Alt(branches))
        }
    }

    fn parse_concat(&mut self) -> SqlResult<Ast> {
        let mut items = Vec::new();
        while let Some(c) = self.peek() {
            if c == '|' || c == ')' {
                break;
            }
            items.push(self.parse_quantified()?);
        }
        if items.is_empty() {
            Ok(Ast::Empty)
        } else if items.len() == 1 {
            Ok(items.pop().unwrap())
        } else {
            Ok(Ast::Concat(items))
        }
    }

    fn parse_quantified(&mut self) -> SqlResult<Ast> {
        let mut atom = self.parse_atom()?;
        let mut quantified = false;
        loop {
            match self.peek() {
                Some('*') => {
                    if quantified {
                        return Err(bad_regex("quantifier operand invalid"));
                    }
                    quantified = true;
                    self.next();
                    if self.peek() == Some('?') {
                        self.next();
                    }
                    atom = Ast::Repeat {
                        inner: Box::new(atom),
                        min: 0,
                        max: None,
                    };
                }
                Some('+') => {
                    if quantified {
                        return Err(bad_regex("quantifier operand invalid"));
                    }
                    quantified = true;
                    self.next();
                    if self.peek() == Some('?') {
                        self.next();
                    }
                    atom = Ast::Repeat {
                        inner: Box::new(atom),
                        min: 1,
                        max: None,
                    };
                }
                Some('?') => {
                    if quantified {
                        return Err(bad_regex("quantifier operand invalid"));
                    }
                    quantified = true;
                    self.next();
                    if self.peek() == Some('?') {
                        self.next();
                    }
                    atom = Ast::Repeat {
                        inner: Box::new(atom),
                        min: 0,
                        max: Some(1),
                    };
                }
                Some('{') => {
                    if quantified {
                        return Err(bad_regex("quantifier operand invalid"));
                    }
                    quantified = true;
                    let (min, max) = self.parse_brace_quantifier()?;
                    if self.peek() == Some('?') {
                        self.next();
                    }
                    atom = Ast::Repeat {
                        inner: Box::new(atom),
                        min,
                        max,
                    };
                }
                _ => break,
            }
        }
        Ok(atom)
    }

    fn parse_brace_quantifier(&mut self) -> SqlResult<(usize, Option<usize>)> {
        self.next(); // consume '{'
        let min = self.parse_uint()?;
        if min > MAX_REPEAT {
            return Err(bad_regex("repetition count too large"));
        }
        if self.peek() == Some('}') {
            self.next();
            return Ok((min, Some(min)));
        }
        if self.peek() != Some(',') {
            return Err(bad_regex("invalid repetition count(s)"));
        }
        self.next(); // consume ','
        if self.peek() == Some('}') {
            self.next();
            return Ok((min, None));
        }
        let max = self.parse_uint()?;
        if self.next() != Some('}') {
            return Err(bad_regex("unclosed repetition quantifier '{'"));
        }
        if max > MAX_REPEAT {
            return Err(bad_regex("repetition count too large"));
        }
        if max < min {
            return Err(bad_regex("invalid repetition count(s): max < min"));
        }
        Ok((min, Some(max)))
    }

    fn parse_uint(&mut self) -> SqlResult<usize> {
        let start = self.pos;
        let mut val = 0usize;
        while let Some(c) = self.peek() {
            if let Some(d) = c.to_digit(10) {
                self.next();
                val = val
                    .checked_mul(10)
                    .and_then(|v| v.checked_add(d as usize))
                    .ok_or_else(|| bad_regex("repetition count overflow"))?;
            } else {
                break;
            }
        }
        if self.pos == start {
            return Err(bad_regex("expected integer in repetition quantifier"));
        }
        Ok(val)
    }

    fn parse_atom(&mut self) -> SqlResult<Ast> {
        let Some(c) = self.next() else {
            return Err(bad_regex("unexpected end of pattern"));
        };
        match c {
            '^' => Ok(Ast::AnchorStart),
            '$' => Ok(Ast::AnchorEnd),
            '.' => Ok(Ast::Atom(CharMatcher::Any)),
            '*' | '+' | '?' | '{' => Err(bad_regex(format!("quantifier '{c}' follows nothing"))),
            '(' => {
                if self.depth >= MAX_PARSE_DEPTH {
                    return Err(bad_regex("parentheses nested too deeply"));
                }
                // Support non-capturing `(?:...)` and inline flags `(?i)` prefix?
                if self.peek() == Some('?') && self.chars.get(self.pos + 1) == Some(&':') {
                    self.pos += 2;
                }
                self.depth += 1;
                let inner = self.parse_alt()?;
                self.depth -= 1;
                if self.next() != Some(')') {
                    return Err(bad_regex("parentheses () not balanced"));
                }
                Ok(inner)
            }
            '[' => self.parse_char_class(),
            '\\' => Ok(Ast::Atom(self.parse_escape()?)),
            other => Ok(Ast::Atom(CharMatcher::Lit(other))),
        }
    }

    fn parse_escape(&mut self) -> SqlResult<CharMatcher> {
        let Some(c) = self.next() else {
            return Err(bad_regex("invalid escape \\ at end of pattern"));
        };
        match c {
            'd' => Ok(CharMatcher::Digit(false)),
            'D' => Ok(CharMatcher::Digit(true)),
            'w' => Ok(CharMatcher::Word(false)),
            'W' => Ok(CharMatcher::Word(true)),
            's' => Ok(CharMatcher::Space(false)),
            'S' => Ok(CharMatcher::Space(true)),
            'n' => Ok(CharMatcher::Lit('\n')),
            'r' => Ok(CharMatcher::Lit('\r')),
            't' => Ok(CharMatcher::Lit('\t')),
            '1'..='9' => Err(bad_regex("backreferences are not supported")),
            other => Ok(CharMatcher::Lit(other)),
        }
    }

    fn parse_char_class(&mut self) -> SqlResult<Ast> {
        let negated = if self.peek() == Some('^') {
            self.next();
            true
        } else {
            false
        };
        let mut ranges = Vec::new();
        let mut shorthands = Vec::new();
        let mut first = true;
        loop {
            let Some(c) = self.peek() else {
                return Err(bad_regex("brackets [] not balanced"));
            };
            if c == ']' && !first {
                self.next();
                break;
            }
            first = false;
            // POSIX named character class `[:alpha:]`
            if c == '['
                && self.chars.get(self.pos + 1) == Some(&':')
                && let Some(named) = self.try_parse_posix_class()?
            {
                shorthands.push(named);
                continue;
            }
            let item = if c == '\\' {
                self.next();
                self.parse_escape()?
            } else {
                self.next();
                CharMatcher::Lit(c)
            };
            match item {
                CharMatcher::Lit(lo)
                    if self.peek() == Some('-') && self.chars.get(self.pos + 1) != Some(&']') =>
                {
                    self.next(); // consume '-'
                    let hi_ch = match self.next() {
                        Some('\\') => match self.parse_escape()? {
                            CharMatcher::Lit(h) => h,
                            _ => return Err(bad_regex("invalid character range")),
                        },
                        Some(h) => h,
                        None => return Err(bad_regex("brackets [] not balanced")),
                    };
                    if hi_ch < lo {
                        return Err(bad_regex("invalid character range"));
                    }
                    ranges.push((lo, hi_ch));
                }
                CharMatcher::Lit(ch) => ranges.push((ch, ch)),
                other => shorthands.push(other),
            }
        }
        Ok(Ast::Atom(CharMatcher::Class {
            negated,
            ranges,
            shorthands,
        }))
    }

    fn try_parse_posix_class(&mut self) -> SqlResult<Option<CharMatcher>> {
        // Expect `[:name:]` starting at `self.pos`.
        let start = self.pos + 2;
        let mut end = start;
        while end + 1 < self.chars.len() {
            if self.chars[end] == ':' && self.chars[end + 1] == ']' {
                let name: String = self.chars[start..end].iter().collect();
                let matcher = match name.as_str() {
                    "digit" => CharMatcher::Digit(false),
                    "space" => CharMatcher::Space(false),
                    "alpha" => CharMatcher::Class {
                        negated: false,
                        ranges: vec![('a', 'z'), ('A', 'Z')],
                        shorthands: vec![],
                    },
                    "alnum" => CharMatcher::Class {
                        negated: false,
                        ranges: vec![('a', 'z'), ('A', 'Z'), ('0', '9')],
                        shorthands: vec![],
                    },
                    "lower" => CharMatcher::Class {
                        negated: false,
                        ranges: vec![('a', 'z')],
                        shorthands: vec![],
                    },
                    "upper" => CharMatcher::Class {
                        negated: false,
                        ranges: vec![('A', 'Z')],
                        shorthands: vec![],
                    },
                    "xdigit" => CharMatcher::Class {
                        negated: false,
                        ranges: vec![('0', '9'), ('a', 'f'), ('A', 'F')],
                        shorthands: vec![],
                    },
                    "blank" => CharMatcher::Class {
                        negated: false,
                        ranges: vec![(' ', ' '), ('\t', '\t')],
                        shorthands: vec![],
                    },
                    "word" => CharMatcher::Word(false),
                    "punct" => CharMatcher::Class {
                        negated: false,
                        ranges: vec![('!', '/'), (':', '@'), ('[', '`'), ('{', '~')],
                        shorthands: vec![],
                    },
                    _ => return Err(bad_regex(format!("invalid character class: [:{name}:]"))),
                };
                self.pos = end + 2;
                return Ok(Some(matcher));
            }
            end += 1;
        }
        Ok(None)
    }
}

fn compile_ast(nfa: &mut Nfa, ast: &Ast) -> SqlResult<Frag> {
    match ast {
        Ast::Empty => {
            let s = nfa.push(State::Epsilon { out: 0 })?;
            Ok(Frag {
                start: s,
                outs: vec![Hole { state: s, slot: 0 }],
            })
        }
        Ast::AnchorStart => {
            let s = nfa.push(State::AnchorStart { out: 0 })?;
            Ok(Frag {
                start: s,
                outs: vec![Hole { state: s, slot: 0 }],
            })
        }
        Ast::AnchorEnd => {
            let s = nfa.push(State::AnchorEnd { out: 0 })?;
            Ok(Frag {
                start: s,
                outs: vec![Hole { state: s, slot: 0 }],
            })
        }
        Ast::Atom(m) => {
            let s = nfa.push(State::Char {
                matcher: m.clone(),
                out: 0,
            })?;
            Ok(Frag {
                start: s,
                outs: vec![Hole { state: s, slot: 0 }],
            })
        }
        Ast::Concat(items) => {
            let mut iter = items.iter();
            let Some(first) = iter.next() else {
                return compile_ast(nfa, &Ast::Empty);
            };
            let mut acc = compile_ast(nfa, first)?;
            for item in iter {
                let next = compile_ast(nfa, item)?;
                nfa.patch(&acc.outs, next.start);
                acc.outs = next.outs;
            }
            Ok(acc)
        }
        Ast::Alt(branches) => {
            let mut iter = branches.iter();
            let Some(first) = iter.next() else {
                return compile_ast(nfa, &Ast::Empty);
            };
            let mut acc = compile_ast(nfa, first)?;
            for br in iter {
                let right = compile_ast(nfa, br)?;
                let split = nfa.push(State::Split {
                    out1: acc.start,
                    out2: right.start,
                })?;
                let mut outs = acc.outs;
                outs.extend(right.outs);
                acc = Frag { start: split, outs };
            }
            Ok(acc)
        }
        Ast::Repeat { inner, min, max } => {
            let mut acc: Option<Frag> = None;
            let append = |nfa: &mut Nfa, acc: &mut Option<Frag>, frag: Frag| {
                if let Some(prev) = acc.take() {
                    nfa.patch(&prev.outs, frag.start);
                    *acc = Some(Frag {
                        start: prev.start,
                        outs: frag.outs,
                    });
                } else {
                    *acc = Some(frag);
                }
            };
            for _ in 0..*min {
                let f = compile_ast(nfa, inner)?;
                append(nfa, &mut acc, f);
            }
            match max {
                None => {
                    let f = compile_ast(nfa, inner)?;
                    let split = nfa.push(State::Split {
                        out1: f.start,
                        out2: 0,
                    })?;
                    nfa.patch(&f.outs, split);
                    append(
                        nfa,
                        &mut acc,
                        Frag {
                            start: split,
                            outs: vec![Hole {
                                state: split,
                                slot: 1,
                            }],
                        },
                    );
                }
                Some(m) => {
                    for _ in *min..*m {
                        let f = compile_ast(nfa, inner)?;
                        let split = nfa.push(State::Split {
                            out1: f.start,
                            out2: 0,
                        })?;
                        let mut outs = f.outs;
                        outs.push(Hole {
                            state: split,
                            slot: 1,
                        });
                        append(nfa, &mut acc, Frag { start: split, outs });
                    }
                }
            }
            match acc {
                Some(f) => Ok(f),
                None => compile_ast(nfa, &Ast::Empty),
            }
        }
    }
}

fn compile_pattern(pattern: &str) -> SqlResult<Nfa> {
    let chars: Vec<char> = pattern.chars().collect();
    let mut parser = Parser {
        chars: &chars,
        pos: 0,
        depth: 0,
    };
    let ast = parser.parse_alt()?;
    if parser.pos < chars.len() {
        return Err(bad_regex("parentheses () not balanced"));
    }
    let mut nfa = Nfa::new();
    let frag = compile_ast(&mut nfa, &ast)?;
    let matched = nfa.push(State::Match)?;
    nfa.patch(&frag.outs, matched);
    nfa.start = frag.start;
    Ok(nfa)
}

/// Evaluate a PostgreSQL POSIX regex match (`~` / `~*`). Unanchored unless `^` / `$` are present.
pub(crate) fn pg_regex_match(text: &str, pattern: &str, case_insensitive: bool) -> SqlResult<bool> {
    if pattern.len() > MAX_PATTERN_LEN {
        return Err(bad_regex("regular expression too long"));
    }
    let nfa = compile_pattern(pattern)?;
    let chars: Vec<char> = text.chars().collect();
    let n_states = nfa.states.len();

    let mut cur = Vec::with_capacity(64);
    let mut next = Vec::with_capacity(64);
    let mut stack = Vec::with_capacity(64);
    let mut visited = vec![0u64; n_states];
    let mut stamp = 1u64;

    let add_state = |start_id: usize,
                     pos: usize,
                     len: usize,
                     stamp: u64,
                     out: &mut Vec<usize>,
                     stack: &mut Vec<usize>,
                     visited: &mut [u64]| {
        stack.push(start_id);
        while let Some(sid) = stack.pop() {
            if visited[sid] == stamp {
                continue;
            }
            visited[sid] = stamp;
            match &nfa.states[sid] {
                State::Epsilon { out: o } => stack.push(*o),
                State::Split { out1, out2 } => {
                    stack.push(*out2);
                    stack.push(*out1);
                }
                State::AnchorStart { out: o } => {
                    if pos == 0 {
                        stack.push(*o);
                    }
                }
                State::AnchorEnd { out: o } => {
                    if pos == len {
                        stack.push(*o);
                    }
                }
                State::Char { .. } | State::Match => out.push(sid),
            }
        }
    };

    // Unanchored search: allow a match to start at every character position 0..=chars.len().
    add_state(
        nfa.start,
        0,
        chars.len(),
        stamp,
        &mut cur,
        &mut stack,
        &mut visited,
    );
    if cur.iter().any(|&s| matches!(nfa.states[s], State::Match)) {
        return Ok(true);
    }

    for (idx, &ch) in chars.iter().enumerate() {
        stamp += 1;
        next.clear();
        let next_pos = idx + 1;
        for &sid in &cur {
            if let State::Char { matcher, out } = &nfa.states[sid]
                && matcher.matches(ch, case_insensitive)
            {
                add_state(
                    *out,
                    next_pos,
                    chars.len(),
                    stamp,
                    &mut next,
                    &mut stack,
                    &mut visited,
                );
            }
        }
        // Also start a fresh unanchored attempt at `next_pos`.
        add_state(
            nfa.start,
            next_pos,
            chars.len(),
            stamp,
            &mut next,
            &mut stack,
            &mut visited,
        );
        if next.iter().any(|&s| matches!(nfa.states[s], State::Match)) {
            return Ok(true);
        }
        std::mem::swap(&mut cur, &mut next);
    }

    Ok(false)
}
