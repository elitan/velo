//! PostgreSQL full-text search: `tsvector`, `tsquery`, matching and ranking.
//!
//! Text is split and normalized like PostgreSQL's built-in `english` and `simple` configurations
//! do, so results can be compared lexeme by lexeme with a PostgreSQL server.

mod execute;
pub mod functions;
mod query;
mod rank;
mod stem;
mod tokenize;
mod vector;

pub use query::{Node, Term, TsQuery};
pub use rank::{Weights, rank, rank_cover_density};
pub use vector::{Lexeme, Position, TsVector, Weight};

use crate::error::{SqlError, SqlResult};

/// Lexemes this long or longer (in bytes) are not indexed.
const MAX_LEXEME_LEN: usize = 2047;

/// A text search configuration: how words are normalized.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Config {
    /// Stop words are dropped and the rest are stemmed.
    #[default]
    English,
    /// Words are only lower-cased.
    Simple,
}

impl Config {
    /// Looks up a `regconfig` name, optionally qualified with `pg_catalog`.
    pub fn from_name(name: &str) -> SqlResult<Self> {
        let folded = name.trim().to_ascii_lowercase();
        let folded = folded.replace('"', "");
        match folded.strip_prefix("pg_catalog.").unwrap_or(&folded) {
            "english" => Ok(Self::English),
            "simple" => Ok(Self::Simple),
            _ => Err(SqlError::Pg {
                code: "42704",
                message: format!("text search configuration \"{name}\" does not exist"),
            }),
        }
    }
}

impl Config {
    /// Accepts a value for `default_text_search_config` if it is the one that is always used.
    pub fn check_default(value: &str) -> SqlResult<()> {
        if value.eq_ignore_ascii_case("default") || Self::from_name(value)? == Self::default() {
            return Ok(());
        }
        Err(SqlError::feature_not_supported(
            "default_text_search_config is always \"english\"; \
             name the configuration in the function call instead",
        ))
    }
}

fn lower_case(text: &str) -> String {
    // PostgreSQL maps each character to one character.
    text.chars()
        .map(|c| c.to_lowercase().next().unwrap_or(c))
        .collect()
}

/// Calls `f` with every lexeme of `text` and its position, counted from 1. Stop words take a
/// position but are not reported. Returns the number of positions.
fn analyze(config: Config, text: &str, f: &mut dyn FnMut(usize, String)) -> usize {
    let mut position = 0;
    for token in tokenize::tokenize(text) {
        let word = lower_case(&token.text);
        // Some letters take more bytes in lower case.
        if token.text.len().max(word.len()) >= MAX_LEXEME_LEN {
            continue;
        }
        position += 1;
        if config == Config::Simple || !token.is_word {
            f(position, word);
        } else if !stem::is_english_stop_word(&word) {
            // The Snowball stemmer leaves very long words alone.
            let stemmed = if word.len() > 1000 {
                word
            } else {
                stem::stem_english(&word)
            };
            f(position, stemmed);
        }
    }
    position
}

/// `to_tsvector(config, text)`.
pub fn to_tsvector(config: Config, text: &str) -> TsVector {
    texts_to_tsvector(config, std::iter::once(text))
}

/// Indexes several texts as one document. A gap keeps phrases from matching across them.
pub fn texts_to_tsvector<'a>(config: Config, texts: impl Iterator<Item = &'a str>) -> TsVector {
    let mut lexemes = Vec::new();
    let mut offset = 0;
    for text in texts {
        let used = analyze(config, text, &mut |position, word| {
            lexemes.push(Lexeme {
                word,
                positions: vec![Position::new(offset + position, 0)],
            });
        });
        if used > 0 {
            offset += used + 1;
        }
    }
    TsVector::from_lexemes(lexemes)
}

/// `to_tsvector(config, json)`: the string values of a document, in order.
pub fn json_to_tsvector(config: Config, json: &serde_json::Value) -> TsVector {
    fn collect<'a>(json: &'a serde_json::Value, out: &mut Vec<&'a str>) {
        match json {
            serde_json::Value::String(s) => out.push(s),
            serde_json::Value::Array(items) => items.iter().for_each(|v| collect(v, out)),
            serde_json::Value::Object(map) => {
                // `jsonb` orders keys by length, then by bytes.
                let mut entries: Vec<_> = map.iter().collect();
                entries.sort_by_key(|(k, _)| (k.len(), k.as_str()));
                entries.into_iter().for_each(|(_, v)| collect(v, out));
            }
            _ => {}
        }
    }
    let mut texts = Vec::new();
    collect(json, &mut texts);
    texts_to_tsvector(config, texts.into_iter())
}

/// `vector @@ query`.
pub fn matches(vector: &TsVector, query: &TsQuery) -> bool {
    query
        .root()
        .is_some_and(|root| execute::matches(root, &execute::VectorLookup(vector)))
}
