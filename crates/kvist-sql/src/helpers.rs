//! `format()`, `quote_literal()` and `jsonb_set()`

use serde_json::Value as Json;

use crate::error::{SqlError, SqlResult};
use crate::eval::pg_quote_ident;
use crate::types::Value;

fn invalid_parameter(message: impl Into<String>) -> SqlError {
    SqlError::Pg {
        code: "22023",
        message: message.into(),
    }
}

/// `s` as a string constant.
pub(crate) fn quote_literal(s: &str) -> String {
    let quoted = s.replace('\'', "''");
    match s.contains('\\') {
        true => format!("E'{}'", quoted.replace('\\', "\\\\")),
        false => format!("'{quoted}'"),
    }
}

/// `format(template, args...)`
pub(crate) fn format(template: &str, args: &[Value]) -> SqlResult<String> {
    let mut out = String::with_capacity(template.len());
    let mut chars = template.chars().peekable();
    let unterminated = || {
        invalid_parameter("unterminated format() type specifier")
            .with_hint("For a single \"%\" use \"%%\".")
    };
    // The position of the argument that was used last.
    let mut last = 0usize;
    let argument = |position: usize| match position.checked_sub(1) {
        None => Err(invalid_parameter(
            "format specifies argument 0, but arguments are numbered from 1",
        )),
        Some(i) => (args.get(i)).ok_or_else(|| invalid_parameter("too few arguments for format()")),
    };
    while let Some(c) = chars.next() {
        if c != '%' {
            out.push(c);
            continue;
        }
        if chars.next_if_eq(&'%').is_some() {
            out.push('%');
            continue;
        }
        let mut number = || -> SqlResult<Option<usize>> {
            let mut n = None;
            while let Some(digit) = chars.peek().and_then(|c| c.to_digit(10)) {
                chars.next();
                let next = (n.unwrap_or(0usize) * 10) + digit as usize;
                if next > i32::MAX as usize {
                    return Err(SqlError::Pg {
                        code: "22003",
                        message: "number is out of range".into(),
                    });
                }
                n = Some(next);
            }
            Ok(n)
        };
        // `%1$s`, or a width.
        let first = number()?;
        let width;
        let mut position = None;
        let mut to_left = false;
        if first.is_some() && chars.next_if_eq(&'$').is_none() {
            width = first.map(|n| n as i64);
        } else {
            position = first;
            while chars.next_if_eq(&'-').is_some() {
                to_left = true;
            }
            if chars.next_if_eq(&'*').is_some() {
                // The width is an argument, too.
                let mut digits = String::new();
                while let Some(c) = chars.next_if(char::is_ascii_digit) {
                    digits.push(c);
                }
                let at = match digits.is_empty() {
                    true => last + 1,
                    false => {
                        if chars.next_if_eq(&'$').is_none() {
                            return Err(invalid_parameter(
                                "width argument position must be ended by \"$\"",
                            ));
                        }
                        digits.parse().map_err(|_| unterminated())?
                    }
                };
                width = Some(argument(at)?.as_i64()?.unwrap_or(0));
                last = at;
            } else {
                let mut n = None;
                while let Some(digit) = chars.peek().and_then(|c| c.to_digit(10)) {
                    chars.next();
                    n = Some((n.unwrap_or(0i64) * 10 + i64::from(digit)).min(i64::from(i32::MAX)));
                }
                width = n;
            }
        }
        let kind = chars.next().ok_or_else(unterminated)?;
        if !matches!(kind, 's' | 'I' | 'L') {
            return Err(invalid_parameter(format!(
                "unrecognized format() type specifier \"{kind}\""
            ))
            .with_hint("For a single \"%\" use \"%%\"."));
        }
        let at = position.unwrap_or(last + 1);
        let value = argument(at)?;
        last = at;
        let text = match (kind, value.is_null()) {
            ('s', true) => String::new(),
            ('L', true) => "NULL".into(),
            ('I', true) => {
                return Err(SqlError::Pg {
                    code: "22004",
                    message: "null values cannot be formatted as an SQL identifier".into(),
                });
            }
            ('I', false) => pg_quote_ident(&value.to_pg_text()),
            ('L', false) => quote_literal(&value.to_pg_text()),
            _ => value.to_pg_text(),
        };
        let width = width.unwrap_or(0);
        to_left |= width < 0;
        let wanted = usize::try_from(width.unsigned_abs()).unwrap_or(usize::MAX);
        let missing = wanted.saturating_sub(text.chars().count());
        if out.len() + missing + text.len() > MAX_FORMATTED {
            return Err(SqlError::Pg {
                code: "54000",
                message: "the result of format() is too long".into(),
            });
        }
        let padding = std::iter::repeat_n(' ', missing);
        if to_left {
            out.push_str(&text);
            out.extend(padding);
        } else {
            out.extend(padding);
            out.push_str(&text);
        }
    }
    Ok(out)
}

/// About as much as a text can have.
const MAX_FORMATTED: usize = 100_000_000;

/// `jsonb_set(target, path, new_value, create_if_missing)`. Nothing but the last step of the path
/// is created.
pub(crate) fn jsonb_set(
    mut target: Json,
    path: &[Value],
    new_value: Json,
    create: bool,
) -> SqlResult<Value> {
    if !matches!(target, Json::Object(_) | Json::Array(_)) {
        return Err(invalid_parameter("cannot set path in scalar"));
    }
    let mut at = &mut target;
    for (i, step) in path.iter().enumerate() {
        if step.is_null() {
            return Err(SqlError::Pg {
                code: "22004",
                message: format!("path element at position {} is null", i + 1),
            });
        }
        let step = step.to_pg_text();
        let is_last = i + 1 == path.len();
        let next = match at {
            Json::Object(fields) => {
                if is_last {
                    if create || fields.contains_key(&step) {
                        fields.insert(step, new_value);
                    }
                    break;
                }
                fields.get_mut(&step)
            }
            Json::Array(items) => {
                let index: i64 = step.trim().parse().map_err(|_| SqlError::Pg {
                    code: "22P02",
                    message: format!(
                        "path element at position {} is not an integer: \"{step}\"",
                        i + 1
                    ),
                })?;
                let len = items.len() as i64;
                let known = if index < 0 { index + len } else { index };
                let known = usize::try_from(known).ok().filter(|i| *i < items.len());
                if is_last {
                    match known {
                        Some(i) => items[i] = new_value,
                        None if create && index < 0 => items.insert(0, new_value),
                        None if create => items.push(new_value),
                        None => {}
                    }
                    break;
                }
                known.and_then(|i| items.get_mut(i))
            }
            _ => None,
        };
        match next {
            Some(next) => at = next,
            None => break,
        }
    }
    Value::jsonb(target)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn text(s: &str) -> Value {
        Value::Text(s.into())
    }

    #[test]
    fn formats() {
        let args = [text("a"), text("My Table"), Value::Null, text("it's")];
        let ok = |template| format(template, &args).unwrap();
        assert_eq!(ok("%s %I 100%%"), "a \"My Table\" 100%");
        assert_eq!(ok("%2$I %1$s %s"), "\"My Table\" a My Table");
        assert_eq!(ok("%3$s|%3$L|%4$L"), "|NULL|'it''s'");
        assert_eq!(ok("[%5s][%1$-5s][%1$5s]"), "[    a][a    ][    a]");
        for (template, code) in [
            ("%5$s", "22023"),
            ("%0$s", "22023"),
            ("%x", "22023"),
            ("%", "22023"),
            ("%3$I", "22004"),
        ] {
            assert_eq!(format(template, &args).unwrap_err().sqlstate(), code);
        }
        assert_eq!(quote_literal(r"a\b'"), r"E'a\\b'''");
        let huge = "%1$60000000s".repeat(100);
        assert_eq!(format(&huge, &args).unwrap_err().sqlstate(), "54000");
    }

    #[test]
    fn sets_json() {
        let set = |path: &[&str], create| {
            let target = json!({"a": {"b": 1}, "l": [1, 2, 3]});
            let path: Vec<Value> = path.iter().map(|s| text(s)).collect();
            jsonb_set(target, &path, json!("x"), create)
                .unwrap()
                .to_pg_text()
        };
        assert_eq!(
            set(&["a", "b"], false),
            r#"{"a": {"b": "x"}, "l": [1, 2, 3]}"#
        );
        assert_eq!(
            set(&["a", "c"], true),
            r#"{"a": {"b": 1, "c": "x"}, "l": [1, 2, 3]}"#
        );
        let same = r#"{"a": {"b": 1}, "l": [1, 2, 3]}"#;
        assert_eq!(set(&["a", "c"], false), same);
        assert_eq!(set(&["q", "c"], true), same);
        assert_eq!(set(&[], true), same);
        assert_eq!(
            set(&["l", "-1"], true),
            r#"{"a": {"b": 1}, "l": [1, 2, "x"]}"#
        );
        assert_eq!(
            set(&["l", "9"], true),
            r#"{"a": {"b": 1}, "l": [1, 2, 3, "x"]}"#
        );
        assert_eq!(
            set(&["l", "-9"], true),
            r#"{"a": {"b": 1}, "l": ["x", 1, 2, 3]}"#
        );
    }
}
