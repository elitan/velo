//! PostgreSQL regular expressions (`~`, `substring(s FROM pattern)`), run by the `regex` crate.

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};

use regex::{Regex, RegexBuilder};

use crate::error::{SqlError, SqlResult};

/// Compiled patterns kept per thread.
const CACHE_SIZE: usize = 32;
/// Memory for one of them in bytes.
const CACHED_BYTES: usize = 1 << 20;
/// Of patterns that need more, like `\w{1,255}`, only two are kept.
const MAX_BYTES: usize = 16 << 20;

#[derive(Default)]
struct Cache {
    small: HashMap<(String, bool), Regex>,
    large: VecDeque<((String, bool), Regex)>,
}

thread_local! {
    static CACHE: RefCell<Cache> = RefCell::default();
}

fn with_regex<T>(pattern: &str, ignore_case: bool, f: impl Fn(&Regex) -> T) -> SqlResult<T> {
    CACHE.with_borrow_mut(|cache| {
        let key = (pattern.to_string(), ignore_case);
        let large = cache.large.iter().find(|(k, _)| *k == key);
        if let Some(re) = cache.small.get(&key).or(large.map(|(_, re)| re)) {
            return Ok(f(re));
        }
        let translated = translate(pattern)?;
        let build = |max_bytes| {
            RegexBuilder::new(&translated)
                .case_insensitive(ignore_case)
                .dot_matches_new_line(true)
                .size_limit(max_bytes)
                .build()
        };
        match build(CACHED_BYTES) {
            Ok(re) => {
                if cache.small.len() >= CACHE_SIZE {
                    cache.small.clear();
                }
                let out = f(&re);
                cache.small.insert(key, re);
                Ok(out)
            }
            Err(regex::Error::CompiledTooBig(_)) => {
                let re = build(MAX_BYTES).map_err(|_| invalid("it is too complex"))?;
                let out = f(&re);
                cache.large.truncate(1);
                cache.large.push_front((key, re));
                Ok(out)
            }
            Err(_) => Err(invalid(&format!("\"{pattern}\""))),
        }
    })
}

pub fn is_match(text: &str, pattern: &str, ignore_case: bool) -> SqlResult<bool> {
    with_regex(pattern, ignore_case, |re| re.is_match(text))
}

/// The first match, or its first group if the pattern has one.
pub fn first_match(text: &str, pattern: &str) -> SqlResult<Option<String>> {
    with_regex(pattern, false, |re| {
        let found = re.captures(text)?;
        let part = found.get(usize::from(found.len() > 1))?;
        Some(part.as_str().to_string())
    })
}

fn invalid(problem: &str) -> SqlError {
    SqlError::Pg {
        code: "2201B",
        message: format!("invalid regular expression: {problem}"),
    }
}

/// Rewrite PostgreSQL's syntax where the `regex` crate has another one.
fn translate(pattern: &str) -> SqlResult<String> {
    let mut out = String::with_capacity(pattern.len() + 8);
    let mut chars = pattern.chars().peekable();
    let mut in_class = false;
    // `*` and the like need something to repeat.
    let mut can_repeat = false;
    while let Some(c) = chars.next() {
        let is_quantifier = matches!(c, '*' | '+' | '?')
            || c == '{' && chars.peek().is_some_and(char::is_ascii_digit);
        if !in_class && is_quantifier {
            if !can_repeat {
                return Err(invalid("quantifier operand invalid"));
            }
            out.push(c);
            if c == '{' {
                let mut count = 0;
                while let Some(c) = chars.next_if(|c| c.is_ascii_digit() || matches!(c, ',' | '}'))
                {
                    out.push(c);
                    count = c.to_digit(10).map_or(0, |digit| count * 10 + digit);
                    if count > 255 {
                        return Err(invalid("invalid repetition count(s)"));
                    }
                    if c == '}' {
                        break;
                    }
                }
            }
            // As few as possible.
            out.extend(chars.next_if_eq(&'?'));
            can_repeat = false;
            continue;
        }
        can_repeat = in_class || !matches!(c, '^' | '|' | '(');
        match c {
            '\\' => match chars.next() {
                Some('y') if !in_class => out.push_str(r"\b"),
                Some('Y') if !in_class => out.push_str(r"\B"),
                Some('m') if !in_class => out.push_str(r"\b{start}"),
                Some('M') if !in_class => out.push_str(r"\b{end}"),
                Some('Z') if !in_class => out.push_str(r"\z"),
                Some('e') => out.push_str(r"\x1B"),
                Some('1'..='9') if !in_class => {
                    return Err(SqlError::feature_not_supported(
                        "back references in regular expressions are not supported",
                    ));
                }
                Some(c) if c.is_ascii_alphanumeric() => out.extend(['\\', c]),
                // Itself, also if it means something after a backslash to the crate, like `\<`.
                Some(c) => out.push_str(&regex::escape(c.encode_utf8(&mut [0; 4]))),
                None => out.push('\\'),
            },
            '[' if in_class => match chars.peek() {
                // `[:alpha:]` inside brackets.
                Some(':') => {
                    out.push('[');
                    while let Some(c) = chars.next() {
                        out.push(c);
                        if c == ':' && chars.peek() == Some(&']') {
                            out.extend(chars.next());
                            break;
                        }
                    }
                }
                _ => out.push_str(r"\["),
            },
            '[' => {
                in_class = true;
                out.push('[');
                out.extend(chars.next_if_eq(&'^'));
                // A bracket right at the start is an ordinary character.
                if chars.next_if_eq(&']').is_some() {
                    out.push_str(r"\]");
                }
            }
            ']' if in_class => {
                in_class = false;
                out.push(']');
            }
            '&' | '~' if in_class => out.extend(['\\', c]),
            // Not before a digit, which would start a repetition.
            '{' if !in_class => out.push_str(r"\{"),
            // `(?:...)` and flags.
            '(' if !in_class => {
                out.push('(');
                if chars.next_if_eq(&'?').is_some() {
                    out.push('?');
                    if matches!(chars.peek(), Some('=' | '!' | '<')) {
                        return Err(SqlError::feature_not_supported(
                            "lookaround in regular expressions is not supported",
                        ));
                    }
                }
            }
            c => out.push(c),
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patterns_work_like_in_postgres() {
        for (text, pattern, expected) in [
            ("foobar", "^foo.*r$", Ok(true)),
            ("a{b", "a{b", Ok(true)),
            ("aaa", "^a{2,3}?$", Ok(true)),
            ("ab", "(?:a|b)+", Ok(true)),
            ("a*", "[*+?]$", Ok(true)),
            ("x<b>", r"x\<b\>$", Ok(true)),
            ("a-<", r"^[\<\-a]+$", Ok(true)),
            ("a", r"^\w{0,255}$", Ok(true)),
            ("a b", r"\mb\M", Ok(true)),
            ("]", "[]]", Ok(true)),
            ("a", "a**", Err("2201B")),
            ("a", "a{2}{3}", Err("2201B")),
            ("a", "a{256}", Err("2201B")),
            ("a", "a{1,99999999999}", Err("2201B")),
            ("a", "a{0,255}", Ok(true)),
            ("a", "*a", Err("2201B")),
            ("a", "^*", Err("2201B")),
            ("a", "b|+", Err("2201B")),
            ("a", "(*a)", Err("2201B")),
            ("a", "(a", Err("2201B")),
            ("a", "a(?=b)", Err("0A000")),
            ("a", r"(a)\1", Err("0A000")),
        ] {
            let found = is_match(text, pattern, false);
            assert_eq!(
                found.as_ref().map_err(|e| e.sqlstate()),
                expected.as_ref().map_err(|e| *e),
                "{pattern}"
            );
        }
    }
}
