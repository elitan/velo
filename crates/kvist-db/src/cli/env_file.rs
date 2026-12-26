//! Set variables in a `.env` file and leave everything else in it as it is.

use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::ops::Range;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

/// Whether `name` can be the name of a variable in every shell.
pub(super) fn is_variable_name(name: &str) -> bool {
    !name.starts_with(|c: char| c.is_ascii_digit())
        && !name.is_empty()
        && (name.bytes()).all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// An assignment in the text of a file.
struct Assignment<'a> {
    name: &'a str,
    /// Where the value is, with its quotes.
    value: Range<usize>,
}

/// Where the closing quote of a value is that starts with `quote`.
fn closing_quote(text: &str, quote: u8) -> Option<usize> {
    let mut bytes = text.bytes().enumerate().skip(1);
    while let Some((i, b)) = bytes.next() {
        if b == b'\\' && quote == b'"' {
            bytes.next();
        } else if b == quote {
            return Some(i);
        }
    }
    None
}

fn assignments(text: &str) -> Vec<Assignment<'_>> {
    let mut found = Vec::new();
    let mut at = 0;
    while at < text.len() {
        let end = text[at..].find('\n').map_or(text.len(), |i| at + i);
        let line = text[at..end].trim_end_matches('\r');
        let start = at;
        at = end + 1;
        let Some((left, right)) = line.split_once('=') else {
            continue;
        };
        let left = left.trim_start_matches('\u{feff}').trim();
        let name = match left.strip_prefix("export") {
            Some(rest) if rest.starts_with([' ', '\t']) => rest.trim_start(),
            _ => left,
        };
        if !is_variable_name(name) {
            continue;
        }
        let blank = right.len() - right.trim_start().len();
        let value_at = start + line.len() - right.len() + blank;
        let value = &line[value_at - start..];
        let quote = value.bytes().next().filter(|b| b"\"'`".contains(b));
        // A quoted value may go on for many lines. Without an end it is not a quoted value.
        let close = quote.and_then(|q| closing_quote(&text[value_at..], q));
        // What follows the quotes up to a comment is a part of the value too: "a"$B"c".
        let rest_at = close.map_or(value_at, |close| value_at + close + 1);
        let rest_end = text[rest_at..]
            .find('\n')
            .map_or(text.len(), |i| rest_at + i);
        at = rest_end + 1;
        let rest = &text[rest_at..rest_end];
        let comment = if close.is_none() && rest.starts_with('#') {
            Some(0)
        } else {
            [" #", "\t#"].iter().filter_map(|c| rest.find(c)).min()
        };
        let value_end = rest_at + rest[..comment.unwrap_or(rest.len())].trim_end().len();
        found.push(Assignment {
            name,
            value: value_at..value_end,
        });
    }
    found
}

/// The value as the usual `.env` readers and shells understand it.
fn quoted(value: &str) -> Result<String, String> {
    if value.contains(['\'', '\n', '\r']) {
        return Err("a value for the env file has a quote or a line break in it".into());
    }
    let plain = |b: u8| b.is_ascii_alphanumeric() || b"_-./:@%+,=".contains(&b);
    Ok(match !value.is_empty() && value.bytes().all(plain) {
        true => value.into(),
        false => format!("'{value}'"),
    })
}

/// `text` with every variable of `set` changed, or added at the end.
fn with_variables(text: &str, set: &[(&str, &str)]) -> Result<String, String> {
    let mut out = String::with_capacity(text.len() + 256);
    let mut copied = 0;
    let found = assignments(text);
    for a in &found {
        // All of them, because readers do not agree on which one counts.
        if let Some((_, value)) = set.iter().find(|(name, _)| *name == a.name) {
            out.push_str(&text[copied..a.value.start]);
            out.push_str(&quoted(value)?);
            // A comment right after an empty value would become a part of the new one.
            if text[a.value.end..].starts_with('#') {
                out.push(' ');
            }
            copied = a.value.end;
        }
    }
    out.push_str(&text[copied..]);
    let line_end = if text.contains("\r\n") { "\r\n" } else { "\n" };
    for (name, value) in set {
        if !found.iter().any(|a| a.name == *name) {
            if !out.is_empty() && !out.ends_with('\n') {
                out.push_str(line_end);
            }
            out.push_str(&format!("{name}={}{line_end}", quoted(value)?));
        }
    }
    Ok(out)
}

pub(super) struct EnvFile {
    path: PathBuf,
    /// `None` if there is no file yet.
    text: Option<String>,
    mode: u32,
}

impl EnvFile {
    /// Read the file, and check that it can be replaced.
    pub fn open(path: &Path) -> Result<Self, String> {
        let shown = path.display();
        let fail = |e: std::io::Error| format!("cannot use {shown}: {e}");
        if path.file_name().is_none() {
            return Err(format!("{shown} is not the name of a file"));
        }
        let info = match fs::symlink_metadata(path) {
            Ok(info) => info,
            Err(e) if e.kind() == ErrorKind::NotFound => {
                let dir = directory(path);
                if !dir.is_dir() {
                    return Err(format!("the directory {} does not exist", dir.display()));
                }
                return Ok(Self {
                    path: path.into(),
                    text: None,
                    // It gets a password.
                    mode: 0o600,
                });
            }
            Err(e) => return Err(fail(e)),
        };
        if info.is_symlink() {
            // Worktrees often share one file like this, and would then share the branch too.
            return Err(format!(
                "{shown} is a symbolic link, so other directories may use the same file. \
                 Replace it with a copy, or pass the file it points to"
            ));
        }
        if !info.is_file() {
            return Err(format!("{shown} is not a file"));
        }
        let text = fs::read(path).map_err(fail)?;
        Ok(Self {
            path: path.into(),
            text: Some(String::from_utf8(text).map_err(|_| format!("{shown} is not UTF-8 text"))?),
            mode: info.permissions().mode() & 0o7777,
        })
    }

    /// The value of a variable, without quotes.
    pub fn get(&self, name: &str) -> Option<&str> {
        let text = self.text.as_deref()?;
        // Most readers take the last one.
        let found = assignments(text).into_iter().rfind(|a| a.name == name)?;
        let value = &text[found.value];
        let inner = ['"', '\'', '`']
            .iter()
            .find_map(|q| value.strip_prefix(*q)?.strip_suffix(*q));
        Some(inner.unwrap_or(value))
    }

    /// Set variables in the file as it is now. Returns whether it changed.
    pub fn update(path: &Path, variables: &[(&str, &str)]) -> Result<bool, String> {
        // Two of these at the same time must not undo each other. Without support for locks, such as
        // on some network drives, that is a small risk.
        let directory = fs::File::open(directory(path));
        let _locked = directory.and_then(|d| d.lock().map(|()| d));
        Self::open(path)?.set(variables)
    }

    /// Set variables. Other programs see either the old or the new file. Returns whether it changed.
    fn set(&self, variables: &[(&str, &str)]) -> Result<bool, String> {
        let text = with_variables(self.text.as_deref().unwrap_or_default(), variables)?;
        if self.text.as_ref() == Some(&text) {
            return Ok(false);
        }
        self.replace(&text)
            .map(|()| true)
            .map_err(|e| format!("cannot write {}: {e}", self.path.display()))
    }

    fn replace(&self, text: &str) -> std::io::Result<()> {
        let name = self.path.file_name().unwrap_or_default().to_string_lossy();
        // The usual `.env*` patterns in a .gitignore match it too.
        let temporary = format!("{name}.{:016x}.tmp", rand::random::<u64>());
        let temporary = directory(&self.path).join(temporary);
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temporary)?;
        let written = (|| {
            file.write_all(text.as_bytes())?;
            file.set_permissions(fs::Permissions::from_mode(self.mode))?;
            file.sync_all()?;
            fs::rename(&temporary, &self.path)
        })();
        if written.is_err() {
            let _ = fs::remove_file(&temporary);
        }
        written
    }
}

fn directory(path: &Path) -> &Path {
    match path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir,
        _ => Path::new("."),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SET: [(&str, &str); 2] = [("DATABASE_URL", "postgres://new"), ("KVIST_BRANCH", "b")];

    fn changed(text: &str) -> String {
        let new = with_variables(text, &SET).unwrap();
        assert_eq!(with_variables(&new, &SET).unwrap(), new, "not idempotent");
        new
    }

    #[test]
    fn changes_only_the_variables() {
        assert_eq!(changed(""), "DATABASE_URL=postgres://new\nKVIST_BRANCH=b\n");
        assert_eq!(
            changed("# DATABASE_URL=no\n\nA=1 # x\n  export DATABASE_URL = \"old\"  # keep\nB='2'"),
            "# DATABASE_URL=no\n\nA=1 # x\n  export DATABASE_URL = postgres://new  # keep\nB='2'\n\
             KVIST_BRANCH=b\n"
        );
        assert_eq!(
            changed("KVIST_BRANCH=\r\nMY_DATABASE_URL=x\r\nDATABASE_URL=a b # c\r\n"),
            "KVIST_BRANCH=b\r\nMY_DATABASE_URL=x\r\nDATABASE_URL=postgres://new # c\r\n"
        );
        // Every one of them, also with a password that has a # in it.
        assert_eq!(
            changed("DATABASE_URL=a#b\nKVIST_BRANCH=#c\nDATABASE_URL='x'\n"),
            "DATABASE_URL=postgres://new\nKVIST_BRANCH=b #c\nDATABASE_URL=postgres://new\n"
        );
    }

    #[test]
    fn values_over_many_lines_stay_whole() {
        let key = "KEY=\"---\nDATABASE_URL=not this\n\\\"\n---\" # k\n";
        assert_eq!(
            changed(&format!("{key}DATABASE_URL='a\nb'\nX=1\nKVIST_BRANCH=a\n")),
            format!("{key}DATABASE_URL=postgres://new\nX=1\nKVIST_BRANCH=b\n")
        );
        // Also one that is put together from parts.
        assert_eq!(
            changed("DATABASE_URL=\"a@\"$HOST\"/b\" # c\nKVIST_BRANCH='it\\'s old'\r\nX=1\n"),
            "DATABASE_URL=postgres://new # c\nKVIST_BRANCH=b\r\nX=1\n"
        );
        // An apostrophe that never closes is only a character.
        assert_eq!(
            changed("A='tis\nDATABASE_URL=x\nKVIST_BRANCH=y"),
            "A='tis\nDATABASE_URL=postgres://new\nKVIST_BRANCH=b"
        );
    }

    #[test]
    fn quotes_values_with_special_characters() {
        let url = "postgresql://a:b@h/db?sslmode=require&options=x$y";
        let text = with_variables("", &[("U", url)]).unwrap();
        assert_eq!(text, format!("U='{url}'\n"));
        for bad in ["it's", "a\nB=1"] {
            assert!(with_variables("", &[("U", bad)]).is_err());
        }
    }

    #[test]
    fn writes_the_file_in_one_step() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".env");
        let mode = || fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert!(EnvFile::open(&path).unwrap().set(&SET).unwrap());
        assert_eq!(mode(), 0o600);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
        let file = EnvFile::open(&path).unwrap();
        assert!(!file.set(&SET).unwrap());
        assert_eq!(file.get("KVIST_BRANCH"), Some("b"));
        assert_eq!(file.get("NOPE"), None);
        assert!(file.set(&[("KVIST_BRANCH", "c d")]).unwrap());
        assert_eq!(mode(), 0o640);
        let file = EnvFile::open(&path).unwrap();
        assert_eq!(file.get("KVIST_BRANCH"), Some("c d"));
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);

        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        for bad in [&link, dir.path(), &dir.path().join("no/.env")] {
            assert!(EnvFile::open(bad).is_err(), "{}", bad.display());
        }
    }
}
