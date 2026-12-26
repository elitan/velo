//! `kvistdb import`: run an SQL script, such as the output of `pg_dump`, on a branch.

use std::borrow::Cow;
use std::fs::File;
use std::io::{BufRead, BufReader, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::pin::pin;
use std::time::{Duration, Instant};

use futures_util::SinkExt;
use kvist_sql::extensions;
use kvist_sql::lexer::{Token, tokenize};
use serde::Serialize;
use tokio_postgres::Client;

use super::git::{Head, git_branch_slug, head, named_branch};
use super::sql_split::{Item, ScriptError, Splitter};
use super::{Backend, Target, connect};
use crate::client::format_pg_error;

const READ_BUFFER: usize = 1 << 20;
/// How much `COPY` data goes into one message.
const COPY_MESSAGE: usize = 256 << 10;
const MAX_COPY_MESSAGE: usize = 8 << 20;
/// Kvist takes 256 MiB in one `COPY`, so a larger table is loaded with more than one.
const COPY_PART: usize = 64 << 20;
const PROGRESS_EVERY: Duration = Duration::from_millis(500);

/// Where to import to.
#[derive(Clone)]
pub enum ImportTarget {
    /// A branch of a server. `None` means the one for the current git branch, or `main` outside of a
    /// git repository.
    Branch {
        server: Target,
        branch: Option<String>,
    },
    /// A connection string.
    Url(String),
}

// Written by hand to keep the password out of logs.
impl std::fmt::Debug for ImportTarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Branch { server, branch } => f
                .debug_struct("Branch")
                .field("server", server)
                .field("branch", branch)
                .finish(),
            Self::Url(_) => f.debug_struct("Url").finish_non_exhaustive(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ImportOptions {
    /// `None` reads standard input.
    pub file: Option<PathBuf>,
    /// Skip nothing: fail on everything that Kvist does not support.
    pub strict: bool,
}

/// The names of the counters are part of the output of `--json`.
#[derive(Debug, Default, Serialize)]
struct Summary {
    #[serde(skip_serializing_if = "Option::is_none")]
    branch: Option<String>,
    /// Statements that ran, also `COPY`.
    statements: u64,
    copy_rows: u64,
    skipped: u64,
    duration_ms: u64,
    /// What was skipped, except for settings that make no difference.
    warnings: Vec<Warning>,
}

#[derive(Debug, Serialize)]
struct Warning {
    skipped: &'static str,
    count: u64,
    first_line: u64,
}

impl Summary {
    fn skip(&mut self, what: &'static str, line: u64) {
        self.skipped += 1;
        if let Some(known) = self.warnings.iter_mut().find(|w| w.skipped == what) {
            known.count += 1;
        } else {
            self.warnings.push(Warning {
                skipped: what,
                count: 1,
                first_line: line,
            });
        }
    }
}

/// What to do with a statement.
#[derive(Debug, PartialEq)]
enum Plan {
    Run,
    /// `COPY ... FROM stdin`. With `in_parts`, every line is a row, so the data can be cut anywhere.
    CopyIn {
        in_parts: bool,
    },
    /// It makes no difference to Kvist.
    SkipQuietly,
    /// Kvist does not have this, and the data does not need it.
    Skip(&'static str),
    RunInstead(&'static str),
    /// `CREATE EXTENSION ... SCHEMA name`. Dumps of hosted databases can leave out that schema.
    CreateExtensionIn(String),
    Refuse(&'static str),
    /// Starts a transaction.
    Begin,
    /// Ends a transaction.
    End,
}

/// Settings at the start of every dump. They are about how PostgreSQL restores it.
const DUMP_SETTINGS: [&str; 14] = [
    "check_function_bodies",
    "client_encoding",
    "client_min_messages",
    "default_table_access_method",
    "default_tablespace",
    "default_with_oids",
    "escape_string_warning",
    "idle_in_transaction_session_timeout",
    "lock_timeout",
    "row_security",
    "standard_conforming_strings",
    "statement_timeout",
    "transaction_timeout",
    "xmloption",
];

/// `tokens` are those after `CREATE EXTENSION`.
fn extension_plan(tokens: &[Token]) -> Plan {
    let is = |at: usize, word: &str| matches!(tokens.get(at), Some(Token::Ident(w)) if w.eq_ignore_ascii_case(word));
    let name = |at: usize| match tokens.get(at) {
        Some(Token::Ident(name)) => Some(name.to_ascii_lowercase()),
        Some(Token::QuotedIdent(name)) => Some(name.clone()),
        _ => None,
    };
    // `IF NOT EXISTS`
    let extension = name(if is(0, "IF") && is(1, "NOT") { 3 } else { 0 });
    // A dump of a hosted database also has extensions for its operation, like
    // `pg_stat_statements`. If the schema does need one, a later statement fails.
    if extension.is_some_and(|e| extensions::find(&e).is_none()) {
        return Plan::Skip("CREATE EXTENSION of extensions that Kvist does not have");
    }
    let schema = (0..tokens.len()).find(|&at| is(at, "SCHEMA"));
    match schema.and_then(|at| name(at + 1)) {
        Some(schema) if !matches!(&*schema, "public" | "pg_catalog") => {
            Plan::CreateExtensionIn(schema)
        }
        _ => Plan::Run,
    }
}

fn plan(sql: &str, strict: bool) -> Plan {
    // Only these can need more than running them. The rest can be long, so look no further.
    let first = sql.split(|c: char| !c.is_ascii_alphabetic()).next();
    let first = first.unwrap_or_default().to_ascii_uppercase();
    if ![
        "ABORT", "ALTER", "BEGIN", "COMMENT", "COMMIT", "COPY", "CREATE", "DROP", "END",
        "ROLLBACK", "SECURITY", "SELECT", "SET", "START",
    ]
    .contains(&first.as_str())
    {
        return Plan::Run;
    }
    // Kvist will say what is wrong with it.
    let Ok(mut tokens) = tokenize(sql) else {
        return Plan::Run;
    };
    tokens.pop_if(|t| *t == Token::Eof);
    let is = |at: usize, word: &str| matches!(tokens.get(at), Some(Token::Ident(w)) if w.eq_ignore_ascii_case(word));
    let starts = |words: &str| words.split(' ').enumerate().all(|(at, w)| is(at, w));
    let len = tokens.len();

    match first.as_str() {
        "BEGIN" | "START" => return Plan::Begin,
        "COMMIT" | "END" | "ABORT" => return Plan::End,
        "ROLLBACK" if !(1..=2).any(|at| is(at, "TO")) => return Plan::End,
        "COPY" => return copy_plan(&tokens),
        "SET" => {
            if let Some(plan) = setting_plan(&tokens) {
                return match plan {
                    Plan::SkipQuietly if strict => Plan::Run,
                    plan => plan,
                };
            }
        }
        _ => {}
    }
    if strict {
        return Plan::Run;
    }
    if first == "SELECT" {
        // Only an empty search path: names in the dump have their schema then.
        let call = &tokens[1..];
        let call = match call {
            [Token::Ident(schema), Token::Dot, call @ ..]
                if schema.eq_ignore_ascii_case("pg_catalog") =>
            {
                call
            }
            call => call,
        };
        return match call {
            [
                Token::Ident(function),
                Token::LParen,
                Token::StringLit(name),
                Token::Comma,
                Token::StringLit(value),
                ..,
            ] if function.eq_ignore_ascii_case("set_config")
                && name == "search_path"
                && value.is_empty() =>
            {
                Plan::SkipQuietly
            }
            _ => Plan::Run,
        };
    }
    if starts("CREATE EXTENSION") {
        return extension_plan(&tokens[2..]);
    }
    for (words, what) in [
        ("COMMENT ON EXTENSION", "COMMENT ON EXTENSION"),
        ("ALTER EXTENSION", "ALTER EXTENSION"),
        ("DROP EXTENSION", "DROP EXTENSION"),
        ("ALTER DEFAULT PRIVILEGES", "ALTER DEFAULT PRIVILEGES"),
        ("SECURITY LABEL", "SECURITY LABEL"),
        // One file is one database here: the branch.
        ("CREATE DATABASE", "CREATE DATABASE"),
        ("ALTER DATABASE", "ALTER DATABASE"),
        ("DROP DATABASE", "DROP DATABASE"),
        ("COMMENT ON DATABASE", "COMMENT ON DATABASE"),
        ("CREATE PUBLICATION", "CREATE PUBLICATION"),
        ("ALTER PUBLICATION", "ALTER PUBLICATION"),
        ("CREATE STATISTICS", "CREATE STATISTICS"),
    ] {
        if starts(words) {
            return Plan::Skip(what);
        }
    }
    // Other actions in the same statement have to run.
    if first == "ALTER" && !has_list(&tokens) {
        let renames = (1..len).any(|at| is(at, "RENAME"));
        if len >= 3 && is(len - 3, "OWNER") && is(len - 2, "TO") && !renames {
            return Plan::Skip("ALTER ... OWNER TO");
        }
        let pair = |a: &str, b: &str| (2..len).any(|at| is(at, a) && is(at + 1, b));
        for (a, b, what) in [
            ("REPLICA", "IDENTITY", "ALTER TABLE ... REPLICA IDENTITY"),
            ("SET", "STORAGE", "ALTER TABLE ... SET STORAGE"),
            ("SET", "STATISTICS", "ALTER TABLE ... SET STATISTICS"),
            ("CLUSTER", "ON", "ALTER TABLE ... CLUSTER ON"),
        ] {
            if is(1, "TABLE") && pair(a, b) {
                return Plan::Skip(what);
            }
        }
    }
    // It always exists, unless the dump has dropped it.
    if len == 3 && starts("CREATE SCHEMA public") {
        return Plan::RunInstead("CREATE SCHEMA IF NOT EXISTS public");
    }
    Plan::Run
}

/// Whether there is a comma outside of brackets.
fn has_list(tokens: &[Token]) -> bool {
    let mut depth = 0;
    tokens.iter().any(|token| {
        match token {
            Token::LParen => depth += 1,
            Token::RParen => depth -= 1,
            _ => {}
        }
        depth == 0 && *token == Token::Comma
    })
}

fn copy_plan(tokens: &[Token]) -> Plan {
    let mut depth = 0;
    for (at, token) in tokens.iter().enumerate() {
        match token {
            Token::LParen => depth += 1,
            Token::RParen => depth -= 1,
            Token::Ident(word) if depth == 0 => {
                let next = match tokens.get(at + 1) {
                    Some(Token::Ident(next)) => next.as_str(),
                    _ => "",
                };
                if word.eq_ignore_ascii_case("from") && next.eq_ignore_ascii_case("stdin") {
                    return Plan::CopyIn {
                        in_parts: tokens.len() == at + 2,
                    };
                }
                if word.eq_ignore_ascii_case("to") {
                    return Plan::Refuse("import cannot run COPY ... TO");
                }
            }
            _ => {}
        }
    }
    Plan::Run
}

/// For `SET name = value` of a setting that dumps have.
fn setting_plan(tokens: &[Token]) -> Option<Plan> {
    let at = match tokens.get(1)? {
        Token::Ident(w)
            if ["session", "local"]
                .iter()
                .any(|s| w.eq_ignore_ascii_case(s)) =>
        {
            2
        }
        _ => 1,
    };
    let Token::Ident(name) = tokens.get(at)? else {
        return None;
    };
    let name = name.to_ascii_lowercase();
    if !DUMP_SETTINGS.contains(&name.as_str()) {
        return None;
    }
    let value = match tokens.get(at + 2)? {
        Token::Ident(v) | Token::QuotedIdent(v) | Token::StringLit(v) => v.to_ascii_lowercase(),
        _ => String::new(),
    };
    // These two change what the rest of the file means.
    Some(match name.as_str() {
        "client_encoding" if !is_utf8(&value) => {
            Plan::Refuse("the file must be UTF-8; make the dump with `pg_dump --encoding=UTF8`")
        }
        "standard_conforming_strings" if !["on", "true", "yes"].contains(&value.as_str()) => {
            Plan::Refuse("Kvist always has standard_conforming_strings on")
        }
        _ => Plan::SkipQuietly,
    })
}

fn is_utf8(encoding: &str) -> bool {
    ["utf8", "utf-8", "unicode"]
        .iter()
        .any(|e| encoding.eq_ignore_ascii_case(e))
}

const CONNECT: &str = "\\connect";

/// What to do with a `psql` command.
fn meta_plan(command: &str, strict: bool) -> Plan {
    if strict {
        return Plan::Refuse("--strict does not take psql commands");
    }
    let mut words = command.split_whitespace();
    match words.next().unwrap_or_default() {
        "\\restrict" | "\\unrestrict" => Plan::SkipQuietly,
        "\\connect" | "\\c" => Plan::Skip(CONNECT),
        "\\echo" | "\\qecho" | "\\warn" | "\\set" | "\\unset" | "\\pset" | "\\timing" => {
            Plan::Skip("psql output and variable commands")
        }
        "\\encoding" if words.next().is_none_or(is_utf8) => Plan::SkipQuietly,
        "\\encoding" => {
            Plan::Refuse("the file must be UTF-8; make the dump with `pg_dump --encoding=UTF8`")
        }
        "\\." => Plan::Refuse("a \\. without a COPY before it"),
        // Without `\i` or `\copy`, for example, a part of the data would be missing.
        _ => Plan::Refuse("import does not know this psql command"),
    }
}

/// The first words of a statement, to find it. Never its values: they may be secret.
fn title(sql: &str) -> String {
    const WORDS: [&str; 34] = [
        "ALTER",
        "CONCURRENTLY",
        "COPY",
        "CREATE",
        "DATABASE",
        "DELETE",
        "DO",
        "DOMAIN",
        "DROP",
        "FOREIGN",
        "FROM",
        "FUNCTION",
        "INDEX",
        "INSERT",
        "INTO",
        "MATERIALIZED",
        "OR",
        "POLICY",
        "PROCEDURE",
        "REPLACE",
        "ROLE",
        "RULE",
        "SCHEMA",
        "SELECT",
        "SEQUENCE",
        "SET",
        "TABLE",
        "TEMP",
        "TRIGGER",
        "TYPE",
        "UNIQUE",
        "UPDATE",
        "USER",
        "VIEW",
    ];
    let words = sql.split_whitespace().map(str::to_ascii_uppercase);
    let known = words.take_while(|w| WORDS.contains(&w.as_str()));
    let title = known.take(5).collect::<Vec<_>>().join(" ");
    match title.is_empty() {
        true => "statement".into(),
        false => title,
    }
}

/// The line number that an error in the data of a `COPY` has: `COPY users, line 3, column id: "x"`.
fn copy_error_line(context: &str) -> Option<u64> {
    let (_, rest) = context.strip_prefix("COPY ")?.split_once(", line ")?;
    let end = rest.find(|c: char| !c.is_ascii_digit());
    rest[..end.unwrap_or(rest.len())].parse().ok()
}

fn describe_error(e: &tokio_postgres::Error) -> String {
    match e.as_db_error() {
        Some(db) => format!("{} [{}]", format_pg_error(e), db.code().code()),
        None => format!("lost the connection to Kvist: {e}"),
    }
}

struct Import<'a> {
    client: &'a Client,
    strict: bool,
    summary: Summary,
    /// The line of a `BEGIN` without a `COMMIT` so far.
    transaction: Option<u64>,
    /// While a `COPY` runs in parts: the last line of the parts that are done.
    copied_to: Option<u64>,
    /// The database of the first `\connect`.
    database: Option<String>,
    progress: Option<Instant>,
}

impl Import<'_> {
    async fn run<R: BufRead>(&mut self, script: &mut Splitter<R>) -> Result<(), ScriptError> {
        while let Some((line, item)) = script.next()? {
            let fail = |message: String| ScriptError { line, message };
            let (sql, plan) = match item {
                Item::Meta(command) => {
                    let plan = meta_plan(&command, self.strict);
                    (command, plan)
                }
                Item::Statement(sql) => {
                    let plan = plan(&sql, self.strict);
                    (sql, plan)
                }
            };
            match plan {
                Plan::SkipQuietly => self.summary.skipped += 1,
                Plan::Skip(what) => {
                    if what == CONNECT && !self.is_same_database(&sql) {
                        return Err(fail(
                            "a second \\connect: the file has more than one database. Import \
                             each into its own branch"
                                .into(),
                        ));
                    }
                    self.summary.skip(what, line);
                }
                Plan::Refuse(why) => return Err(fail(why.into())),
                Plan::CopyIn { in_parts } => self.copy_in(script, line, &sql, in_parts).await?,
                Plan::Run
                | Plan::RunInstead(_)
                | Plan::CreateExtensionIn(_)
                | Plan::Begin
                | Plan::End => {
                    let run = match &plan {
                        Plan::RunInstead(other) => Cow::Borrowed(*other),
                        Plan::CreateExtensionIn(schema) => {
                            let schema = schema.replace('"', "\"\"");
                            format!("CREATE SCHEMA IF NOT EXISTS \"{schema}\"; {sql}").into()
                        }
                        _ => Cow::Borrowed(&*sql),
                    };
                    let done = self.client.batch_execute(&run).await;
                    done.map_err(|e| fail(format!("{}: {}", title(&sql), describe_error(&e))))?;
                    self.summary.statements += 1;
                    match plan {
                        Plan::Begin => self.transaction = Some(line),
                        Plan::End => self.transaction = None,
                        _ => {}
                    }
                }
            }
            self.show_progress();
        }
        let fail = |line, message: &str| {
            Err(ScriptError {
                line,
                message: message.into(),
            })
        };
        if let Some(line) = self.transaction {
            return fail(line, "this transaction has no COMMIT");
        }
        // Such as when `pg_dump` fails in `pg_dump | kvistdb import -`: the shell does not tell.
        if script.is_cut_off() {
            let message = "the dump stops before `PostgreSQL database dump complete`; did pg_dump \
                           fail?";
            return fail(script.line_number, message);
        }
        if self.summary.statements + self.summary.skipped == 0 {
            return fail(1, "there is no SQL in it; did pg_dump fail?");
        }
        Ok(())
    }

    /// Whether a `\connect` stays in the database of the ones before it.
    fn is_same_database(&mut self, command: &str) -> bool {
        let arguments = command.split_once(char::is_whitespace);
        let arguments = arguments.map_or("", |(_, rest)| rest.trim());
        // `\connect - user` only changes the user.
        if arguments.is_empty() || arguments.starts_with("- ") || arguments == "-" {
            return true;
        }
        let first = self.database.get_or_insert_with(|| arguments.into());
        first == arguments
    }

    async fn copy_in<R: BufRead>(
        &mut self,
        script: &mut Splitter<R>,
        line: u64,
        sql: &str,
        in_parts: bool,
    ) -> Result<(), ScriptError> {
        script.begin_copy()?;
        let mut more = true;
        while more {
            let before = script.line_number;
            // The rows that go on for another line, once for every such line.
            let mut continued = Vec::new();
            let sink = self.client.copy_in::<_, bytes::Bytes>(sql).await;
            let failed = |e: tokio_postgres::Error, continued: &[u64]| {
                let context = e.as_db_error().and_then(|db| db.where_());
                let row = context.and_then(copy_error_line);
                let in_file = |row| {
                    let more = continued.iter().filter(|r| **r < row).count();
                    before + row + more as u64
                };
                ScriptError {
                    line: row.map_or(line, in_file),
                    message: format!("COPY: {}", describe_error(&e)),
                }
            };
            let mut sink = pin!(sink.map_err(|e| failed(e, &[]))?);
            let (mut sent, mut rows) = (0, 0);
            // Whether the next line starts a row.
            let mut cut = true;
            loop {
                let mut data = Vec::with_capacity(COPY_MESSAGE + 1024);
                while more && data.len() < COPY_MESSAGE {
                    let start = data.len();
                    // Dropping `sink` on an error cancels this COPY.
                    more = script.copy_line(&mut data)?;
                    if !more || !in_parts {
                        continue;
                    }
                    match cut {
                        true => rows += 1,
                        false => continued.push(rows),
                    }
                    // A backslash at the end of a line makes the next one a part of the same row.
                    let row = data[start..].strip_suffix(b"\n").unwrap_or(&data[start..]);
                    let row = row.strip_suffix(b"\r").unwrap_or(row);
                    let slashes = row.iter().rev().take_while(|b| **b == b'\\').count();
                    cut = slashes % 2 == 0;
                }
                sent += data.len();
                let mut data = bytes::Bytes::from(data);
                while !data.is_empty() {
                    // A single row can be longer than a message may be.
                    let message = data.split_to(data.len().min(MAX_COPY_MESSAGE));
                    let sending = sink.send(message).await;
                    sending.map_err(|e| failed(e, &continued))?;
                }
                self.show_progress();
                if !more || (in_parts && cut && sent >= COPY_PART) {
                    break;
                }
            }
            let done = sink.as_mut().finish().await;
            self.summary.copy_rows += done.map_err(|e| failed(e, &continued))?;
            self.copied_to = Some(script.line_number);
        }
        self.copied_to = None;
        self.summary.statements += 1;
        Ok(())
    }

    /// What is on the branch after an error.
    fn kept(&self, into: &str) -> String {
        match (self.transaction, self.copied_to, self.summary.statements) {
            (Some(line), ..) => format!("The transaction from line {line} was rolled back"),
            (None, Some(line), _) => format!("Everything up to line {line} is on {into}"),
            (None, None, 0) => "Nothing was imported".into(),
            (None, None, 1) => format!("The statement before it ran on {into}"),
            (None, None, n) => format!("The {n} statements before it ran on {into}"),
        }
    }

    fn show_progress(&mut self) {
        if let Some(shown) = &mut self.progress
            && shown.elapsed() >= PROGRESS_EVERY
        {
            *shown = Instant::now();
            let Summary {
                statements,
                copy_rows,
                ..
            } = self.summary;
            eprint!("\r{statements} statements, {copy_rows} rows copied");
        }
    }
}

/// The name and connection string of the branch to import to.
fn resolve(target: &ImportTarget) -> Result<(Option<String>, String), String> {
    let (server, branch) = match target {
        ImportTarget::Url(url) => return Ok((None, url.clone())),
        ImportTarget::Branch { server, branch } => (server, branch),
    };
    let backend = server.open()?;
    let backend: &dyn Backend = backend.as_ref();
    let (name, hint) = match branch {
        Some(name) => (named_branch(name)?, ""),
        None => match head()? {
            Head::Branch(git) => (
                git_branch_slug(&git)?,
                ", which belongs to the current git branch. Create it with \
                 `kvistdb branch sync`, or pass --branch",
            ),
            // Importing into `main` instead could overwrite what others use.
            Head::Detached => {
                return Err("no git branch is checked out here; pass --branch".into());
            }
            Head::NoRepository => ("main".into(), ""),
            Head::NoGit => return Err("git is not installed here; pass --branch".into()),
        },
    };
    let found = backend.find(&name)?;
    let branch = found.ok_or_else(|| format!("branch not found: {name}{hint}"))?;
    let url = backend.url(&branch.name)?;
    Ok((Some(branch.name), url))
}

pub(super) fn import(
    target: &ImportTarget,
    options: &ImportOptions,
    json: bool,
    out: &mut dyn Write,
) -> Result<(), String> {
    let shown = match &options.file {
        Some(path) => path.display().to_string(),
        None => "standard input".into(),
    };
    let input: Box<dyn BufRead> = match &options.file {
        Some(path) => {
            let file = open_script(path).map_err(|e| format!("cannot read {shown}: {e}"))?;
            Box::new(BufReader::with_capacity(READ_BUFFER, file))
        }
        None => Box::new(BufReader::with_capacity(READ_BUFFER, std::io::stdin())),
    };
    let (branch, url) = resolve(target)?;
    let into = branch.clone().unwrap_or_else(|| "the database".into());

    let started = Instant::now();
    // The connection has a thread of its own, so it sends while this one reads the file.
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;
    let show_progress = !json && std::io::stderr().is_terminal();
    let (summary, result) = runtime.block_on(async {
        let client = connect::connect(&url).await?;
        let mut import = Import {
            client: &client,
            strict: options.strict,
            summary: Summary::default(),
            transaction: None,
            copied_to: None,
            database: None,
            progress: show_progress.then(Instant::now),
        };
        let result = import.run(&mut Splitter::new(input)).await;
        let result = result.map_err(|e| (e, import.kept(&into)));
        Ok::<_, String>((import.summary, result))
    })?;
    if show_progress {
        // Remove the progress.
        eprint!("\r\x1b[K");
    }
    if let Err((e, kept)) = result {
        let stop = if e.message.ends_with('?') { "" } else { "." };
        return Err(format!("{shown}:{}: {}{stop} {kept}", e.line, e.message));
    }
    let summary = Summary {
        branch,
        duration_ms: started.elapsed().as_millis() as u64,
        ..summary
    };
    if json {
        return writeln!(out, "{}", serde_json::json!(summary)).map_err(|e| e.to_string());
    }
    for w in &summary.warnings {
        let times = if w.count == 1 { "" } else { "s" };
        eprintln!(
            "Skipped {} ({} time{times}, first on line {})",
            w.skipped, w.count, w.first_line
        );
    }
    writeln!(
        out,
        "Imported {shown} into {into}: {} statements, {} rows copied, {} skipped, {} ms",
        summary.statements, summary.copy_rows, summary.skipped, summary.duration_ms
    )
    .map_err(|e| e.to_string())
}

fn open_script(path: &Path) -> std::io::Result<File> {
    let file = File::open(path)?;
    if file.metadata()?.is_dir() {
        return Err(std::io::ErrorKind::IsADirectory.into());
    }
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skips_what_a_dump_has_and_kvist_does_not_need() {
        for sql in [
            "SET statement_timeout = 0",
            "set LOCAL lock_timeout TO 0",
            "SET client_encoding = 'UTF8'",
            "SET standard_conforming_strings = on",
            "SET default_tablespace = ''",
            "SELECT pg_catalog.set_config('search_path', '', false)",
        ] {
            assert_eq!(plan(sql, false), Plan::SkipQuietly, "{sql}");
            assert_eq!(plan(sql, true), Plan::Run, "{sql}");
        }
        for sql in [
            "ALTER TABLE public.\"a;b\" OWNER TO \"neon\"",
            "ALTER FUNCTION public.f(a integer, b text) OWNER TO app",
            "ALTER SCHEMA x\n  OWNER TO app",
            "COMMENT ON EXTENSION pgcrypto IS 'x'",
            "CREATE EXTENSION IF NOT EXISTS pg_stat_statements WITH SCHEMA public",
            "CREATE EXTENSION \"hstore\"",
            "ALTER DEFAULT PRIVILEGES FOR ROLE a GRANT ALL ON TABLES TO b",
            "CREATE DATABASE app WITH TEMPLATE = template0",
            "ALTER TABLE ONLY public.t REPLICA IDENTITY FULL",
            "ALTER TABLE ONLY public.t ALTER COLUMN a SET STORAGE EXTERNAL",
        ] {
            assert!(matches!(plan(sql, false), Plan::Skip(_)), "{sql}");
            assert_eq!(plan(sql, true), Plan::Run, "{sql}");
        }
        for sql in [
            "CREATE EXTENSION IF NOT EXISTS vector WITH SCHEMA public",
            "create extension PGCRYPTO",
            "CREATE EXTENSION \"uuid-ossp\"",
            "CREATE EXTENSION IF NOT EXISTS plpgsql WITH SCHEMA pg_catalog",
            "SET search_path = billing, pg_catalog",
            "SELECT pg_catalog.set_config('search_path', 'billing', false)",
            "SELECT pg_catalog.setval('public.a_id_seq', 3, true)",
            "ALTER TABLE t RENAME COLUMN owner TO owner_id",
            "ALTER TABLE t ADD COLUMN a INT, OWNER TO app",
            "ALTER TABLE t ADD COLUMN storage TEXT DEFAULT 'OWNER TO x'",
            "INSERT INTO t VALUES ('ALTER TABLE t OWNER TO x')",
            "COMMENT ON TABLE t IS 'COMMENT ON EXTENSION'",
            // Skipping these would change what people can see, or lose logic.
            "ALTER TABLE t ENABLE ROW LEVEL SECURITY",
            "CREATE POLICY p ON t USING (true)",
            "CREATE FUNCTION f() RETURNS int LANGUAGE sql AS $$SELECT 1$$",
            "CREATE TRIGGER a BEFORE INSERT ON t EXECUTE FUNCTION f()",
            "ROLLBACK TO SAVEPOINT a",
        ] {
            assert_eq!(plan(sql, false), Plan::Run, "{sql}");
        }
        let public = "CREATE SCHEMA public";
        assert!(matches!(plan(public, false), Plan::RunInstead(_)));
        let hosted = "CREATE EXTENSION IF NOT EXISTS \"pgcrypto\" WITH SCHEMA \"extensions\"";
        assert_eq!(
            plan(hosted, false),
            Plan::CreateExtensionIn("extensions".into())
        );
        assert_eq!(plan(hosted, true), Plan::Run);
        assert_eq!(plan(public, true), Plan::Run);
        for sql in [
            "SET client_encoding = 'LATIN1'",
            "SET standard_conforming_strings = off",
        ] {
            for strict in [false, true] {
                assert!(matches!(plan(sql, strict), Plan::Refuse(_)), "{sql}");
            }
        }
    }

    #[test]
    fn finds_copy_and_transactions() {
        let copy = |in_parts| Plan::CopyIn { in_parts };
        for (sql, expected) in [
            ("COPY public.t (id, \"from\") FROM stdin", copy(true)),
            ("copy t from STDIN WITH (FORMAT csv)", copy(false)),
            ("COPY t FROM '/tmp/x'", Plan::Run),
            ("BEGIN", Plan::Begin),
            ("START TRANSACTION READ WRITE", Plan::Begin),
            ("COMMIT", Plan::End),
            ("ROLLBACK", Plan::End),
        ] {
            assert_eq!(plan(sql, false), expected, "{sql}");
            assert_eq!(plan(sql, true), expected, "{sql}");
        }
        assert!(matches!(
            plan("COPY (SELECT 1 FROM stdin) TO STDOUT", false),
            Plan::Refuse(_)
        ));
    }

    #[test]
    fn knows_the_psql_commands_of_dumps() {
        for command in ["\\restrict abc", "\\unrestrict abc", "\\encoding UTF8"] {
            assert_eq!(meta_plan(command, false), Plan::SkipQuietly);
        }
        assert!(matches!(meta_plan("\\connect app", false), Plan::Skip(_)));
        for command in [
            "\\i more.sql",
            "\\copy t from x",
            "\\encoding LATIN1",
            "\\.",
        ] {
            assert!(matches!(meta_plan(command, false), Plan::Refuse(_)));
        }
        assert!(matches!(meta_plan("\\restrict a", true), Plan::Refuse(_)));
    }

    #[test]
    fn errors_name_the_line_but_not_the_values() {
        assert_eq!(
            copy_error_line("COPY c, line 12, column id: \"x\""),
            Some(12)
        );
        assert_eq!(copy_error_line("COPY c, line 2: \"a, line 9\""), Some(2));
        assert_eq!(copy_error_line("SQL function"), None);
        let sql = "CREATE OR REPLACE FUNCTION secret() RETURNS int";
        assert_eq!(title(sql), "CREATE OR REPLACE FUNCTION");
        assert_eq!(title("CREATE ROLE a PASSWORD 'hunter2'"), "CREATE ROLE");
        assert_eq!(title("'hunter2'"), "statement");
    }
}
