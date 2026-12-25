use kvist_store::MergeStrategy;

use crate::ast::*;
use crate::error::{SqlError, SqlResult};
use crate::lexer::{Token, tokenize};
use crate::types::{DataType, Value};

pub fn parse_sql(sql: &str) -> SqlResult<Vec<Statement>> {
    let tokens = tokenize(sql)?;
    let mut p = Parser {
        tokens,
        pos: 0,
        depth: 0,
        height: 0,
    };
    let mut stmts = Vec::new();
    while !p.at_eof() {
        while p.eat(&Token::Semi) {}
        if p.at_eof() {
            break;
        }
        stmts.push(p.parse_statement()?);
        let _ = p.eat(&Token::Semi);
    }
    Ok(stmts)
}

pub fn parse_one(sql: &str) -> SqlResult<Statement> {
    let mut stmts = parse_sql(sql)?;
    if stmts.is_empty() {
        return Ok(Statement::Empty);
    }
    Ok(stmts.remove(0))
}

/// How deeply expressions and subqueries may be nested, e.g. `((((1))))`.
/// Unoptimized builds use several times more stack per level.
const MAX_NESTING: usize = if cfg!(debug_assertions) { 32 } else { 64 };
/// Maximum height of the syntax tree. Long operator chains (`a OR b OR ...`) are parsed in a loop
/// but still build a tree that is evaluated and dropped recursively.
const MAX_TREE_HEIGHT: usize = if cfg!(debug_assertions) { 250 } else { 1_000 };

struct Parser {
    tokens: Vec<Token>,
    pos: usize,
    /// Active `nested` calls.
    depth: usize,
    /// Height of the tallest syntax tree built so far inside the innermost `nested` call.
    height: usize,
}

impl Parser {
    /// Run a recursive production, failing cleanly instead of overflowing the thread's stack.
    fn nested<T>(&mut self, f: impl FnOnce(&mut Self) -> SqlResult<T>) -> SqlResult<T> {
        if self.depth >= MAX_NESTING {
            return Err(SqlError::too_complex());
        }
        self.depth += 1;
        let outer = std::mem::take(&mut self.height);
        let res = f(self).and_then(|v| self.grow().map(|()| v));
        self.height = self.height.max(outer);
        self.depth -= 1;
        res
    }

    /// The tree under construction got one level taller.
    fn grow(&mut self) -> SqlResult<()> {
        self.height += 1;
        if self.height > MAX_TREE_HEIGHT {
            return Err(SqlError::too_complex());
        }
        Ok(())
    }

    fn peek(&self) -> &Token {
        self.tokens.get(self.pos).unwrap_or(&Token::Eof)
    }

    fn peek_at(&self, offset: usize) -> &Token {
        self.tokens.get(self.pos + offset).unwrap_or(&Token::Eof)
    }

    fn at_eof(&self) -> bool {
        matches!(self.peek(), Token::Eof)
    }

    fn next(&mut self) -> Token {
        let t = self.peek().clone();
        if self.pos < self.tokens.len() {
            self.pos += 1;
        }
        t
    }

    fn eat(&mut self, expected: &Token) -> bool {
        if self.peek() == expected {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn expect(&mut self, expected: &Token) -> SqlResult<()> {
        if self.eat(expected) {
            Ok(())
        } else {
            Err(SqlError::syntax(format!(
                "expected {:?}, found {:?}",
                expected,
                self.peek()
            )))
        }
    }

    fn is_kw(&self, kw: &str) -> bool {
        matches!(self.peek(), Token::Ident(s) if s.eq_ignore_ascii_case(kw))
    }

    fn is_kw_at(&self, offset: usize, kw: &str) -> bool {
        matches!(self.peek_at(offset), Token::Ident(s) if s.eq_ignore_ascii_case(kw))
    }

    fn eat_kw(&mut self, kw: &str) -> bool {
        if self.is_kw(kw) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn expect_kw(&mut self, kw: &str) -> SqlResult<()> {
        if self.eat_kw(kw) {
            Ok(())
        } else {
            Err(SqlError::syntax(format!(
                "expected keyword {kw}, found {:?}",
                self.peek()
            )))
        }
    }

    fn parse_ident(&mut self) -> SqlResult<String> {
        match self.next() {
            Token::Ident(s) => Ok(s.to_ascii_lowercase()),
            Token::QuotedIdent(s) => Ok(s),
            other => Err(SqlError::syntax(format!(
                "expected identifier, found {other:?}"
            ))),
        }
    }

    fn parse_object_name(&mut self) -> SqlResult<(Option<String>, String)> {
        let first = self.parse_ident()?;
        if self.eat(&Token::Dot) {
            let second = self.parse_ident()?;
            Ok((Some(first), second))
        } else {
            Ok((None, first))
        }
    }

    fn parse_string_lit(&mut self) -> SqlResult<String> {
        match self.next() {
            Token::StringLit(s) => Ok(s),
            Token::Ident(s) => Ok(s),
            other => Err(SqlError::syntax(format!(
                "expected string literal, found {other:?}"
            ))),
        }
    }

    fn parse_statement(&mut self) -> SqlResult<Statement> {
        self.nested(Self::parse_statement_inner)
    }

    fn parse_statement_inner(&mut self) -> SqlResult<Statement> {
        if self.is_kw("SELECT")
            || self.is_kw("WITH")
            || self.is_kw("VALUES")
            || matches!(self.peek(), Token::LParen)
        {
            return Ok(Statement::Query(self.parse_query()?));
        }
        if self.eat_kw("CREATE") {
            return self.parse_create();
        }
        if self.eat_kw("DROP") {
            return self.parse_drop();
        }
        if self.eat_kw("ALTER") {
            return self.parse_alter();
        }
        if self.eat_kw("INSERT") {
            return Ok(Statement::Insert(self.parse_insert()?));
        }
        if self.eat_kw("UPDATE") {
            return Ok(Statement::Update(self.parse_update()?));
        }
        if self.eat_kw("DELETE") {
            return Ok(Statement::Delete(self.parse_delete()?));
        }
        if self.eat_kw("TRUNCATE") {
            let _ = self.eat_kw("TABLE");
            let mut tables = Vec::new();
            loop {
                let (_, t) = self.parse_object_name()?;
                tables.push(t);
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
            let mut cascade = false;
            while !self.at_eof() && !matches!(self.peek(), Token::Semi) {
                cascade |= self.is_kw_at(0, "CASCADE");
                self.next();
            }
            return Ok(Statement::Truncate { tables, cascade });
        }
        if self.eat_kw("COPY") {
            let (_, table) = self.parse_object_name()?;
            let columns = if matches!(self.peek(), Token::LParen) {
                Some(self.parse_ident_list()?)
            } else {
                None
            };
            self.expect_kw("FROM")?;
            let _ = self.eat_kw("STDIN")
                || matches!(self.next(), Token::Ident(_) | Token::StringLit(_));
            let mut delimiter = '\t';
            // Consume optional WITH (...) / DELIMITER / FORMAT options
            while !self.at_eof() && !matches!(self.peek(), Token::Semi) {
                if self.eat_kw("DELIMITER") {
                    if let Ok(d) = self.parse_string_lit()
                        && let Some(ch) = d.chars().next()
                    {
                        delimiter = ch;
                    }
                } else if (self.eat_kw("FORMAT") && !self.is_kw("TEXT"))
                    || self.is_kw("CSV")
                    || self.is_kw("BINARY")
                {
                    return Err(SqlError::feature_not_supported(
                        "COPY supports only the text format",
                    ));
                } else {
                    self.next();
                }
            }
            return Ok(Statement::CopyFromStdin {
                table,
                columns,
                delimiter,
            });
        }
        if self.eat_kw("VACUUM") {
            while !self.at_eof() && !matches!(self.peek(), Token::Semi) {
                self.next();
            }
            return Ok(Statement::Vacuum);
        }
        if self.eat_kw("ANALYZE") || self.eat_kw("ANALYSE") {
            while !self.at_eof() && !matches!(self.peek(), Token::Semi) {
                self.next();
            }
            return Ok(Statement::Analyze);
        }
        if self.eat_kw("BEGIN") || self.eat_kw("START") {
            if self.eat_kw("SPECULATIVE") {
                let _ = self.eat_kw("TRANSACTION");
                return Ok(Statement::BeginSpeculative);
            }
            let _ = self.eat_kw("TRANSACTION") || self.eat_kw("WORK");
            let mut isolation: Option<IsolationLevel> = None;
            while !self.at_eof() && !matches!(self.peek(), Token::Semi) {
                if self.eat_kw("ISOLATION") {
                    let _ = self.eat_kw("LEVEL");
                    if self.eat_kw("SERIALIZABLE") {
                        isolation = Some(IsolationLevel::Serializable);
                    } else if self.eat_kw("REPEATABLE") {
                        let _ = self.eat_kw("READ");
                        isolation = Some(IsolationLevel::RepeatableRead);
                    } else if self.eat_kw("READ") {
                        let _ = self.eat_kw("COMMITTED") || self.eat_kw("UNCOMMITTED");
                        isolation = Some(IsolationLevel::ReadCommitted);
                    }
                } else {
                    self.next();
                }
            }
            return Ok(Statement::Begin { isolation });
        }
        if self.eat_kw("COMMIT") || self.eat_kw("END") {
            if self.eat_kw("MERGE") {
                return Ok(Statement::CommitMerge);
            }
            let _ = self.eat_kw("TRANSACTION") || self.eat_kw("WORK");
            return Ok(Statement::Commit);
        }
        if self.eat_kw("ROLLBACK") || self.eat_kw("ABORT") {
            let _ = self.eat_kw("TRANSACTION") || self.eat_kw("WORK");
            if self.eat_kw("TO") {
                let _ = self.eat_kw("SAVEPOINT");
                let sp = self.parse_ident()?;
                return Ok(Statement::Rollback {
                    to_savepoint: Some(sp),
                });
            }
            return Ok(Statement::Rollback { to_savepoint: None });
        }
        if self.eat_kw("LISTEN") {
            let channel = self.parse_ident()?;
            return Ok(Statement::Listen { channel });
        }
        if self.eat_kw("UNLISTEN") {
            let channel = if self.eat(&Token::Star) {
                None
            } else {
                Some(self.parse_ident()?)
            };
            return Ok(Statement::Unlisten { channel });
        }
        if self.eat_kw("NOTIFY") {
            let channel = self.parse_ident()?;
            let payload = if self.eat(&Token::Comma) {
                Some(self.parse_string_lit()?)
            } else {
                None
            };
            return Ok(Statement::Notify { channel, payload });
        }
        if self.eat_kw("SAVEPOINT") {
            let sp = self.parse_ident()?;
            return Ok(Statement::Savepoint(sp));
        }
        if self.eat_kw("RELEASE") {
            let _ = self.eat_kw("SAVEPOINT");
            let sp = self.parse_ident()?;
            return Ok(Statement::ReleaseSavepoint(sp));
        }
        if self.eat_kw("SET") {
            let is_local = if self.eat_kw("LOCAL") {
                true
            } else {
                let _ = self.eat_kw("SESSION");
                false
            };
            let mut name = self.parse_ident()?;
            if self.eat(&Token::Dot) {
                let part = self.parse_ident()?;
                name = format!("{name}.{part}");
            }
            let _ = self.eat(&Token::Eq) || self.eat_kw("TO");
            let mut val_parts = Vec::new();
            while !self.at_eof() && !matches!(self.peek(), Token::Semi) {
                match self.next() {
                    Token::StringLit(s) | Token::Ident(s) | Token::QuotedIdent(s) => {
                        val_parts.push(s)
                    }
                    Token::IntLit(i) => val_parts.push(i.to_string()),
                    Token::Minus => {
                        if let Token::IntLit(i) = self.peek().clone() {
                            self.next();
                            val_parts.push(format!("-{i}"));
                        } else {
                            val_parts.push("-".into());
                        }
                    }
                    Token::Comma => val_parts.push(",".into()),
                    _ => {}
                }
            }
            return Ok(Statement::Set {
                name,
                value: val_parts.join(" "),
                is_local,
            });
        }
        if self.eat_kw("SHOW") {
            if self.eat_kw("BRANCHES") {
                return Ok(Statement::ShowBranches);
            }
            if self.eat_kw("SNAPSHOTS") {
                return Ok(Statement::ShowSnapshots);
            }
            if self.eat_kw("COMMITS") {
                let branch = if self.eat_kw("ON") {
                    Some(self.parse_ident()?)
                } else {
                    None
                };
                let limit = if self.eat_kw("LIMIT") {
                    match self.next() {
                        Token::IntLit(n) => Some(n.max(0) as usize),
                        _ => return Err(SqlError::syntax("expected integer after LIMIT")),
                    }
                } else {
                    None
                };
                return Ok(Statement::ShowCommits { branch, limit });
            }
            let mut name = self.parse_ident()?;
            if self.eat(&Token::Dot) {
                let part = self.parse_ident()?;
                name = format!("{name}.{part}");
            } else if self.is_kw("ZONE") {
                self.next();
                name.push_str("_zone");
            }
            return Ok(Statement::Show { name });
        }
        if self.eat_kw("EXPLAIN") {
            let mut analyze = false;
            if self.eat(&Token::LParen) {
                while !self.eat(&Token::RParen) && !self.at_eof() {
                    if self.eat_kw("ANALYZE") {
                        analyze = true;
                    } else {
                        self.next();
                    }
                }
            } else if self.eat_kw("ANALYZE") {
                analyze = true;
            }
            let inner = self.parse_statement()?;
            return Ok(Statement::Explain {
                analyze,
                inner: Box::new(inner),
            });
        }
        // Native Git-for-Data SQL
        if self.eat_kw("USE") {
            let _ = self.eat_kw("BRANCH");
            let name = self.parse_ident()?;
            return Ok(Statement::UseBranch { name });
        }
        if self.eat_kw("RESET") {
            if self.eat_kw("VIEW") {
                let if_exists = self.parse_if_exists()?;
                let (_, name) = self.parse_object_name()?;
                let _ = self.eat_kw("CASCADE") || self.eat_kw("RESTRICT");
                return Ok(Statement::DropView { name, if_exists });
            }
            if self.eat_kw("TYPE") {
                let if_exists = self.parse_if_exists()?;
                let (_, name) = self.parse_object_name()?;
                let _ = self.eat_kw("CASCADE") || self.eat_kw("RESTRICT");
                return Ok(Statement::DropType { name, if_exists });
            }
            if self.eat_kw("BRANCH") {
                let name = self.parse_ident()?;
                let target = if self.eat_kw("TO") {
                    Some(self.parse_ident()?)
                } else {
                    None
                };
                return Ok(Statement::ResetBranch { name, target });
            }
            // Standard PG RESET <param>
            while !self.at_eof() && !matches!(self.peek(), Token::Semi) {
                self.next();
            }
            return Ok(Statement::Empty);
        }
        if self.eat_kw("RESTORE") {
            self.expect_kw("SNAPSHOT")?;
            let name = self.parse_ident()?;
            let target_branch = if self.eat_kw("INTO") || self.eat_kw("TO") {
                Some(self.parse_ident()?)
            } else {
                None
            };
            return Ok(Statement::RestoreSnapshot {
                name,
                target_branch,
            });
        }
        if self.eat_kw("DIFF") {
            let _ = self.eat_kw("BRANCH");
            let branch_a = self.parse_ident()?;
            if !(self.eat_kw("WITH") || self.eat_kw("AND") || self.eat_kw("VS")) {
                return Err(SqlError::syntax("expected WITH after branch name in DIFF"));
            }
            let branch_b = self.parse_ident()?;
            let table = if self.eat_kw("TABLE") {
                Some(self.parse_ident()?)
            } else {
                None
            };
            return Ok(Statement::DiffBranch {
                branch_a,
                branch_b,
                table,
            });
        }
        if self.eat_kw("MERGE") {
            let _ = self.eat_kw("BRANCH");
            let source = self.parse_ident()?;
            self.expect_kw("INTO")?;
            let target = self.parse_ident()?;
            let mut strategy = MergeStrategy::AbortOnConflict;
            if self.eat_kw("PREFER") {
                strategy = if self.eat_kw("SOURCE") {
                    MergeStrategy::SourceWins
                } else {
                    self.expect_kw("TARGET")?;
                    MergeStrategy::TargetWins
                };
            } else if self.eat_kw("WITH") {
                let _ = self.eat(&Token::LParen);
                while !self.at_eof() && !matches!(self.peek(), Token::RParen | Token::Semi) {
                    if self.eat_kw("CONFLICT") {
                        let _ = self.eat(&Token::Eq);
                        let mode = self.parse_string_lit()?;
                        strategy = match mode.to_ascii_lowercase().as_str() {
                            "source" | "source_wins" | "theirs" => MergeStrategy::SourceWins,
                            "target" | "target_wins" | "ours" => MergeStrategy::TargetWins,
                            _ => MergeStrategy::AbortOnConflict,
                        };
                    } else {
                        self.next();
                    }
                }
                let _ = self.eat(&Token::RParen);
            }
            return Ok(Statement::MergeBranch {
                source,
                target,
                strategy,
            });
        }
        // Gracefully ignore harmless Postgres session commands (DEALLOCATE, DISCARD, UNLISTEN)
        if self.eat_kw("DEALLOCATE")
            || self.eat_kw("DISCARD")
            || self.eat_kw("LISTEN")
            || self.eat_kw("UNLISTEN")
        {
            while !self.at_eof() && !matches!(self.peek(), Token::Semi) {
                self.next();
            }
            return Ok(Statement::Empty);
        }

        Err(SqlError::syntax(format!(
            "unexpected token at start of statement: {:?}",
            self.peek()
        )))
    }

    fn parse_create(&mut self) -> SqlResult<Statement> {
        if self.eat_kw("BRANCH") {
            let if_not_exists = self.parse_if_not_exists()?;
            let name = self.parse_ident()?;
            let from = if self.eat_kw("FROM") {
                Some(self.parse_ident()?)
            } else {
                None
            };
            let as_of = if self.eat_kw("AS") {
                self.expect_kw("OF")?;
                Some(self.parse_string_lit()?)
            } else {
                None
            };
            return Ok(Statement::CreateBranch {
                name,
                from,
                as_of,
                if_not_exists,
            });
        }
        if self.eat_kw("SNAPSHOT") {
            let name = self.parse_ident()?;
            let from_branch = if self.eat_kw("FROM") || self.eat_kw("OF") || self.eat_kw("ON") {
                Some(self.parse_ident()?)
            } else {
                None
            };
            return Ok(Statement::CreateSnapshot { name, from_branch });
        }
        let unique = self.eat_kw("UNIQUE");
        if self.eat_kw("INDEX") {
            let _ = self.eat_kw("CONCURRENTLY");
            let if_not_exists = self.parse_if_not_exists()?;
            let name = self.parse_ident()?;
            self.expect_kw("ON")?;
            let (_, table) = self.parse_object_name()?;
            let mut method = IndexMethod::BTree;
            if self.eat_kw("USING") {
                let m = self.parse_ident()?;
                method = match m.as_str() {
                    "btree" => IndexMethod::BTree,
                    "gin" => IndexMethod::Gin,
                    "bm25" | "fts" => IndexMethod::Bm25,
                    "hnsw" | "ivfflat" | "vector" => IndexMethod::Hnsw,
                    other => {
                        return Err(SqlError::feature_not_supported(format!(
                            "unsupported index method: {other}"
                        )));
                    }
                };
            }
            self.expect(&Token::LParen)?;
            let mut columns = Vec::new();
            loop {
                columns.push(self.parse_ident()?);
                // Consume optional ASC/DESC/opclass
                while !matches!(self.peek(), Token::Comma | Token::RParen | Token::Eof) {
                    self.next();
                }
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
            self.expect(&Token::RParen)?;
            // Consume optional WITH (...) parameters
            if self.eat_kw("WITH") && self.eat(&Token::LParen) {
                let mut depth = 1;
                while depth > 0 && !self.at_eof() {
                    match self.next() {
                        Token::LParen => depth += 1,
                        Token::RParen => depth -= 1,
                        _ => {}
                    }
                }
            }
            return Ok(Statement::CreateIndex(CreateIndexStmt {
                name,
                table,
                columns,
                unique,
                if_not_exists,
                method,
            }));
        }
        let _ = self.eat_kw("TEMP") || self.eat_kw("TEMPORARY") || self.eat_kw("UNLOGGED");
        if self.eat_kw("SCHEMA") {
            while !self.at_eof() && !matches!(self.peek(), Token::Semi) {
                self.next();
            }
            return Ok(Statement::Empty);
        }
        if self.eat_kw("TYPE") {
            let (_, name) = self.parse_object_name()?;
            self.expect_kw("AS")?;
            self.expect_kw("ENUM")?;
            self.expect(&Token::LParen)?;
            let mut variants = Vec::new();
            while !matches!(self.peek(), Token::RParen | Token::Eof) {
                variants.push(self.parse_string_lit()?);
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
            self.expect(&Token::RParen)?;
            return Ok(Statement::CreateEnum { name, variants });
        }
        let or_replace = if self.eat_kw("OR") {
            self.expect_kw("REPLACE")?;
            true
        } else {
            false
        };
        if self.eat_kw("VIEW") {
            let (_, name) = self.parse_object_name()?;
            self.expect_kw("AS")?;
            let query = self.parse_query()?;
            return Ok(Statement::CreateView {
                name,
                or_replace,
                query: Box::new(query),
            });
        }
        self.expect_kw("TABLE")?;
        let if_not_exists = self.parse_if_not_exists()?;
        let (_, name) = self.parse_object_name()?;
        self.expect(&Token::LParen)?;

        let mut columns = Vec::new();
        let mut table_constraints = Vec::new();

        while !matches!(self.peek(), Token::RParen | Token::Eof) {
            if self.is_kw("CONSTRAINT")
                || self.is_kw("PRIMARY")
                || self.is_kw("UNIQUE")
                || self.is_kw("FOREIGN")
                || self.is_kw("CHECK")
            {
                table_constraints.push(self.parse_table_constraint()?);
            } else {
                columns.push(self.parse_column_def()?);
            }
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        self.expect(&Token::RParen)?;
        // Optional PostgreSQL storage clauses like `WITH (fillfactor = 100)` or `TABLESPACE ...`
        if self.eat_kw("WITH") && self.eat(&Token::LParen) {
            let mut depth = 1usize;
            while !self.at_eof() && depth > 0 {
                match self.next() {
                    Token::LParen => depth += 1,
                    Token::RParen => depth -= 1,
                    _ => {}
                }
            }
        }
        if self.eat_kw("TABLESPACE") {
            let _ = self.parse_ident();
        }

        Ok(Statement::CreateTable(CreateTableStmt {
            name,
            if_not_exists,
            columns,
            table_constraints,
        }))
    }

    fn parse_table_constraint(&mut self) -> SqlResult<TableConstraint> {
        let name = if self.eat_kw("CONSTRAINT") {
            Some(self.parse_ident()?)
        } else {
            None
        };
        if self.eat_kw("PRIMARY") {
            self.expect_kw("KEY")?;
            let cols = self.parse_ident_list()?;
            Ok(TableConstraint::PrimaryKey(cols))
        } else if self.eat_kw("UNIQUE") {
            let cols = self.parse_ident_list()?;
            Ok(TableConstraint::Unique {
                name,
                columns: cols,
            })
        } else if self.eat_kw("FOREIGN") {
            self.expect_kw("KEY")?;
            let cols = self.parse_ident_list()?;
            self.expect_kw("REFERENCES")?;
            let (_, ref_table) = self.parse_object_name()?;
            let ref_columns = if matches!(self.peek(), Token::LParen) {
                self.parse_ident_list()?
            } else {
                Vec::new()
            };
            let (on_delete, on_update) = self.parse_fk_actions()?;
            Ok(TableConstraint::ForeignKey {
                name,
                columns: cols,
                ref_table,
                ref_columns,
                on_delete,
                on_update,
            })
        } else if self.eat_kw("CHECK") {
            self.expect(&Token::LParen)?;
            let expr = self.parse_expr()?;
            self.expect(&Token::RParen)?;
            Ok(TableConstraint::Check { name, expr })
        } else {
            Err(SqlError::syntax(format!(
                "unexpected table constraint token {:?}",
                self.peek()
            )))
        }
    }

    /// `[ON DELETE action] [ON UPDATE action]`
    fn parse_fk_actions(&mut self) -> SqlResult<(ForeignKeyAction, ForeignKeyAction)> {
        let mut on_delete = ForeignKeyAction::NoAction;
        let mut on_update = ForeignKeyAction::NoAction;
        while self.eat_kw("ON") {
            let slot = if self.eat_kw("DELETE") {
                &mut on_delete
            } else {
                self.expect_kw("UPDATE")?;
                &mut on_update
            };
            *slot = if self.eat_kw("CASCADE") {
                ForeignKeyAction::Cascade
            } else if self.eat_kw("RESTRICT") {
                ForeignKeyAction::Restrict
            } else if self.eat_kw("SET") {
                if self.eat_kw("DEFAULT") {
                    return Err(SqlError::feature_not_supported(
                        "foreign key action SET DEFAULT is not supported",
                    ));
                }
                self.expect_kw("NULL")?;
                ForeignKeyAction::SetNull
            } else {
                self.expect_kw("NO")?;
                self.expect_kw("ACTION")?;
                ForeignKeyAction::NoAction
            };
        }
        Ok((on_delete, on_update))
    }

    fn parse_column_def(&mut self) -> SqlResult<ColumnDef> {
        let name = self.parse_ident()?;
        let (data_type, mut auto_increment) = self.parse_data_type_with_serial()?;
        let mut nullable = !auto_increment;
        let mut primary_key = false;
        let mut unique = false;
        let mut default_expr = None;
        let mut check_expr = None;
        let mut references = None;

        loop {
            if self.eat_kw("CONSTRAINT") {
                let _ = self.parse_ident()?;
                continue;
            }
            if self.eat_kw("NOT") {
                self.expect_kw("NULL")?;
                nullable = false;
            } else if self.eat_kw("NULL") {
                nullable = true;
            } else if self.eat_kw("PRIMARY") {
                self.expect_kw("KEY")?;
                primary_key = true;
                nullable = false;
            } else if self.eat_kw("UNIQUE") {
                unique = true;
            } else if self.eat_kw("DEFAULT") {
                default_expr = Some(self.parse_expr_bp(0)?);
            } else if self.eat_kw("CHECK") {
                self.expect(&Token::LParen)?;
                check_expr = Some(self.parse_expr()?);
                self.expect(&Token::RParen)?;
            } else if self.eat_kw("REFERENCES") {
                let (_, ref_table) = self.parse_object_name()?;
                let ref_col = if self.eat(&Token::LParen) {
                    let c = self.parse_ident()?;
                    self.expect(&Token::RParen)?;
                    Some(c)
                } else {
                    None
                };
                let (on_delete, on_update) = self.parse_fk_actions()?;
                references = Some(ForeignKeyRef {
                    table: ref_table,
                    column: ref_col,
                    on_delete,
                    on_update,
                });
            } else if self.eat_kw("GENERATED") {
                // GENERATED ALWAYS/BY DEFAULT AS IDENTITY
                let _ = self.eat_kw("ALWAYS") || (self.eat_kw("BY") && self.eat_kw("DEFAULT"));
                self.expect_kw("AS")?;
                self.expect_kw("IDENTITY")?;
                auto_increment = true;
                nullable = false;
            } else if self.eat_kw("COLLATE") {
                let _ = self.parse_ident()?;
            } else {
                break;
            }
        }

        Ok(ColumnDef {
            name,
            data_type,
            nullable,
            primary_key,
            unique,
            auto_increment,
            default_expr,
            check_expr,
            references,
        })
    }

    fn parse_data_type_with_serial(&mut self) -> SqlResult<(DataType, bool)> {
        let mut base_ident = self.parse_ident()?;
        // Support schema-qualified type names like `pg_catalog.regclass` or `pg_catalog.int4`
        if self.eat(&Token::Dot) {
            base_ident = self.parse_ident()?;
        }
        let base_ident = base_ident.to_ascii_lowercase();
        let mut is_serial = false;
        let mut dt = match base_ident.as_str() {
            "bool" | "boolean" => DataType::Bool,
            "smallint" | "int2" => DataType::Int2,
            "int" | "integer" | "int4" => DataType::Int4,
            "bigint" | "int8" => DataType::Int8,
            "smallserial" | "serial2" => {
                is_serial = true;
                DataType::Int2
            }
            "serial" | "serial4" => {
                is_serial = true;
                DataType::Int4
            }
            "bigserial" | "serial8" => {
                is_serial = true;
                DataType::Int8
            }
            "real" | "float4" => DataType::Float4,
            "float" | "float8" => DataType::Float8,
            "double" => {
                let _ = self.eat_kw("PRECISION");
                DataType::Float8
            }
            "numeric" | "decimal" => {
                self.skip_type_modifiers();
                DataType::Numeric
            }
            "text" | "varchar" | "char" | "character" | "citext" | "name" => {
                let _ = self.eat_kw("VARYING");
                self.skip_type_modifiers();
                DataType::Text
            }
            "bytea" | "blob" => DataType::Bytea,
            "uuid" => DataType::Uuid,
            "date" => DataType::Date,
            "timestamp" => {
                self.skip_type_modifiers();
                if self.eat_kw("WITH") {
                    let _ = self.eat_kw("TIME") && self.eat_kw("ZONE");
                    DataType::Timestamptz
                } else if self.eat_kw("WITHOUT") {
                    let _ = self.eat_kw("TIME") && self.eat_kw("ZONE");
                    DataType::Timestamp
                } else {
                    DataType::Timestamp
                }
            }
            "timestamptz" => {
                self.skip_type_modifiers();
                DataType::Timestamptz
            }
            "json" | "jsonb" => DataType::Jsonb,
            "vector" => {
                let mut dim = 0usize;
                if self.eat(&Token::LParen) {
                    if let Token::IntLit(n) = self.next() {
                        dim = n.max(0) as usize;
                    }
                    self.expect(&Token::RParen)?;
                }
                DataType::Vector(dim)
            }
            other => {
                self.skip_type_modifiers();
                // Fallback unknown custom types to Text for 80/20 compatibility
                let _ = other;
                DataType::Text
            }
        };

        // Optional array brackets `TEXT[]`, `INT[]`
        while self.eat(&Token::LBracket) {
            self.expect(&Token::RBracket)?;
            dt = DataType::Array(Box::new(dt));
        }

        Ok((dt, is_serial))
    }

    fn parse_data_type(&mut self) -> SqlResult<DataType> {
        Ok(self.parse_data_type_with_serial()?.0)
    }

    fn skip_type_modifiers(&mut self) {
        if self.eat(&Token::LParen) {
            while !self.eat(&Token::RParen) && !self.at_eof() {
                self.next();
            }
        }
    }

    fn parse_if_not_exists(&mut self) -> SqlResult<bool> {
        if self.eat_kw("IF") {
            self.expect_kw("NOT")?;
            self.expect_kw("EXISTS")?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn parse_if_exists(&mut self) -> SqlResult<bool> {
        if self.eat_kw("IF") {
            self.expect_kw("EXISTS")?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn parse_ident_list(&mut self) -> SqlResult<Vec<String>> {
        self.expect(&Token::LParen)?;
        let mut out = Vec::new();
        loop {
            out.push(self.parse_ident()?);
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        self.expect(&Token::RParen)?;
        Ok(out)
    }

    fn parse_drop(&mut self) -> SqlResult<Statement> {
        if self.eat_kw("TABLE") {
            let if_exists = self.parse_if_exists()?;
            let (_, first) = self.parse_object_name()?;
            let mut names = vec![first];
            while self.eat(&Token::Comma) {
                let (_, next_name) = self.parse_object_name()?;
                names.push(next_name);
            }
            let cascade = self.eat_kw("CASCADE");
            let _ = !cascade && self.eat_kw("RESTRICT");
            return Ok(Statement::DropTables {
                names,
                if_exists,
                cascade,
            });
        }
        if self.eat_kw("INDEX") {
            let if_exists = self.parse_if_exists()?;
            let (_, name) = self.parse_object_name()?;
            let _ = self.eat_kw("CASCADE") || self.eat_kw("RESTRICT");
            return Ok(Statement::DropIndex { name, if_exists });
        }
        if self.eat_kw("VIEW") {
            let if_exists = self.parse_if_exists()?;
            let (_, name) = self.parse_object_name()?;
            let _ = self.eat_kw("CASCADE") || self.eat_kw("RESTRICT");
            return Ok(Statement::DropView { name, if_exists });
        }
        if self.eat_kw("TYPE") {
            let if_exists = self.parse_if_exists()?;
            let (_, name) = self.parse_object_name()?;
            let _ = self.eat_kw("CASCADE") || self.eat_kw("RESTRICT");
            return Ok(Statement::DropType { name, if_exists });
        }
        if self.eat_kw("BRANCH") {
            let if_exists = self.parse_if_exists()?;
            let name = self.parse_ident()?;
            return Ok(Statement::DropBranch { name, if_exists });
        }
        if self.eat_kw("SNAPSHOT") {
            let if_exists = self.parse_if_exists()?;
            let name = self.parse_ident()?;
            return Ok(Statement::DropSnapshot { name, if_exists });
        }
        Err(SqlError::syntax(format!(
            "unsupported DROP target {:?}",
            self.peek()
        )))
    }

    fn parse_alter(&mut self) -> SqlResult<Statement> {
        self.expect_kw("TABLE")?;
        let _ = self.parse_if_exists()?;
        let (_, name) = self.parse_object_name()?;
        if self.eat_kw("ADD") {
            let constraint = ["CONSTRAINT", "PRIMARY", "UNIQUE", "FOREIGN", "CHECK"];
            if constraint.iter().any(|k| self.is_kw_at(0, k)) {
                let action = match self.parse_table_constraint()? {
                    TableConstraint::PrimaryKey(cols) => AlterTableAction::AddPrimaryKey(cols),
                    other => AlterTableAction::AddConstraint(other),
                };
                return Ok(Statement::AlterTable { name, action });
            }
            let _ = self.eat_kw("COLUMN");
            let if_not_exists = self.parse_if_not_exists()?;
            let column = self.parse_column_def()?;
            return Ok(Statement::AlterTable {
                name,
                action: AlterTableAction::AddColumn {
                    column,
                    if_not_exists,
                },
            });
        }
        if self.eat_kw("DROP") {
            let _ = self.eat_kw("COLUMN");
            let if_exists = self.parse_if_exists()?;
            let col_name = self.parse_ident()?;
            return Ok(Statement::AlterTable {
                name,
                action: AlterTableAction::DropColumn {
                    name: col_name,
                    if_exists,
                },
            });
        }
        if self.eat_kw("RENAME") {
            if self.eat_kw("TO") {
                let new_name = self.parse_ident()?;
                return Ok(Statement::AlterTable {
                    name,
                    action: AlterTableAction::RenameTable(new_name),
                });
            }
            let _ = self.eat_kw("COLUMN");
            let old = self.parse_ident()?;
            self.expect_kw("TO")?;
            let new = self.parse_ident()?;
            return Ok(Statement::AlterTable {
                name,
                action: AlterTableAction::RenameColumn { old, new },
            });
        }
        Err(SqlError::syntax("unsupported ALTER TABLE action"))
    }

    fn parse_insert(&mut self) -> SqlResult<InsertStmt> {
        self.expect_kw("INTO")?;
        let (_, table) = self.parse_object_name()?;
        let columns = if matches!(self.peek(), Token::LParen) && !self.is_kw_at(1, "SELECT") {
            Some(self.parse_ident_list()?)
        } else {
            None
        };

        let source = if self.eat_kw("DEFAULT") {
            self.expect_kw("VALUES")?;
            InsertSource::DefaultValues
        } else if self.eat_kw("VALUES") {
            let mut rows = Vec::new();
            loop {
                self.expect(&Token::LParen)?;
                let mut row = Vec::new();
                if !matches!(self.peek(), Token::RParen) {
                    loop {
                        row.push(self.parse_expr()?);
                        if !self.eat(&Token::Comma) {
                            break;
                        }
                    }
                }
                self.expect(&Token::RParen)?;
                rows.push(row);
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
            InsertSource::Values(rows)
        } else {
            InsertSource::Query(Box::new(self.parse_query()?))
        };

        let on_conflict = if self.eat_kw("ON") {
            self.expect_kw("CONFLICT")?;
            let target = if matches!(self.peek(), Token::LParen) {
                ConflictTarget::Columns(self.parse_ident_list()?)
            } else if self.eat_kw("ON") {
                self.expect_kw("CONSTRAINT")?;
                ConflictTarget::Constraint(self.parse_ident()?)
            } else {
                ConflictTarget::Any
            };
            self.expect_kw("DO")?;
            let action = if self.eat_kw("NOTHING") {
                OnConflictAction::DoNothing
            } else {
                self.expect_kw("UPDATE")?;
                if matches!(target, ConflictTarget::Any) {
                    return Err(SqlError::syntax(
                        "ON CONFLICT DO UPDATE requires inference specification or constraint name",
                    ));
                }
                self.expect_kw("SET")?;
                let assignments = self.parse_assignments()?;
                let where_clause = if self.eat_kw("WHERE") {
                    Some(self.parse_expr()?)
                } else {
                    None
                };
                OnConflictAction::DoUpdate {
                    assignments,
                    where_clause,
                }
            };
            Some(OnConflict { target, action })
        } else {
            None
        };

        let returning = if self.eat_kw("RETURNING") {
            self.parse_select_items()?
        } else {
            Vec::new()
        };

        Ok(InsertStmt {
            table,
            columns,
            source,
            on_conflict,
            returning,
        })
    }

    fn parse_assignments(&mut self) -> SqlResult<Vec<(String, Expr)>> {
        let mut out = Vec::new();
        loop {
            let col = self.parse_ident()?;
            self.expect(&Token::Eq)?;
            let val = self.parse_expr()?;
            out.push((col, val));
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        Ok(out)
    }

    fn parse_update(&mut self) -> SqlResult<UpdateStmt> {
        let (_, table) = self.parse_object_name()?;
        let alias = self.parse_optional_alias(&["SET"])?;
        self.expect_kw("SET")?;
        let assignments = self.parse_assignments()?;
        let where_clause = if self.eat_kw("WHERE") {
            Some(self.parse_expr()?)
        } else {
            None
        };
        let returning = if self.eat_kw("RETURNING") {
            self.parse_select_items()?
        } else {
            Vec::new()
        };
        Ok(UpdateStmt {
            table,
            alias,
            assignments,
            where_clause,
            returning,
        })
    }

    fn parse_delete(&mut self) -> SqlResult<DeleteStmt> {
        self.expect_kw("FROM")?;
        let (_, table) = self.parse_object_name()?;
        let alias = self.parse_optional_alias(&["WHERE", "RETURNING"])?;
        let where_clause = if self.eat_kw("WHERE") {
            Some(self.parse_expr()?)
        } else {
            None
        };
        let returning = if self.eat_kw("RETURNING") {
            self.parse_select_items()?
        } else {
            Vec::new()
        };
        Ok(DeleteStmt {
            table,
            alias,
            where_clause,
            returning,
        })
    }

    fn parse_query(&mut self) -> SqlResult<Query> {
        self.nested(Self::parse_query_inner)
    }

    fn parse_query_inner(&mut self) -> SqlResult<Query> {
        let mut with = Vec::new();
        if self.eat_kw("WITH") {
            let _ = self.eat_kw("RECURSIVE");
            loop {
                let name = self.parse_ident()?;
                let columns = if matches!(self.peek(), Token::LParen) {
                    self.parse_ident_list()?
                } else {
                    Vec::new()
                };
                self.expect_kw("AS")?;
                let _ = self.eat_kw("MATERIALIZED")
                    || (self.eat_kw("NOT") && self.eat_kw("MATERIALIZED"));
                self.expect(&Token::LParen)?;
                let q = self.parse_query()?;
                self.expect(&Token::RParen)?;
                with.push(Cte {
                    name,
                    columns,
                    query: Box::new(q),
                });
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
        }

        let mut body = self.parse_set_expr_atom()?;
        while self.eat_kw("UNION") {
            self.grow()?;
            let all = self.eat_kw("ALL");
            let right = self.parse_set_expr_atom()?;
            body = SetExpr::Union {
                left: Box::new(body),
                right: Box::new(right),
                all,
            };
        }

        let order_by = if self.eat_kw("ORDER") {
            self.expect_kw("BY")?;
            self.parse_order_by_list()?
        } else {
            Vec::new()
        };

        let mut limit = None;
        let mut offset = None;
        let mut locking = None;
        loop {
            if self.eat_kw("LIMIT") {
                if self.eat_kw("ALL") {
                    limit = None;
                } else {
                    limit = Some(self.parse_expr()?);
                }
            } else if self.eat_kw("OFFSET") {
                offset = Some(self.parse_expr()?);
                let _ = self.eat_kw("ROW") || self.eat_kw("ROWS");
            } else if self.eat_kw("FOR") {
                if self.eat_kw("NO") {
                    self.expect_kw("KEY")?;
                    self.expect_kw("UPDATE")?;
                } else if self.eat_kw("KEY") || !self.eat_kw("UPDATE") {
                    self.expect_kw("SHARE")?;
                }
                let mut of = Vec::new();
                if self.eat_kw("OF") {
                    of.push(self.parse_ident()?);
                    while self.eat(&Token::Comma) {
                        of.push(self.parse_ident()?);
                    }
                }
                let wait = if self.eat_kw("NOWAIT") {
                    LockWait::NoWait
                } else if self.eat_kw("SKIP") {
                    self.expect_kw("LOCKED")?;
                    LockWait::SkipLocked
                } else {
                    LockWait::Wait
                };
                if locking.is_some() {
                    return Err(SqlError::feature_not_supported(
                        "more than one FOR UPDATE / FOR SHARE clause is not supported",
                    ));
                }
                locking = Some(Locking { of, wait });
            } else {
                break;
            }
        }

        Ok(Query {
            with,
            body,
            order_by,
            limit,
            offset,
            locking,
            id: QueryId::default(),
        })
    }

    fn parse_set_expr_atom(&mut self) -> SqlResult<SetExpr> {
        if self.eat(&Token::LParen) {
            let q = self.parse_query()?;
            self.expect(&Token::RParen)?;
            return Ok(q.body);
        }
        if self.eat_kw("VALUES") {
            let mut rows = Vec::new();
            loop {
                self.expect(&Token::LParen)?;
                let mut r = Vec::new();
                loop {
                    r.push(self.parse_expr()?);
                    if !self.eat(&Token::Comma) {
                        break;
                    }
                }
                self.expect(&Token::RParen)?;
                rows.push(r);
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
            return Ok(SetExpr::Values(rows));
        }
        self.expect_kw("SELECT")?;
        let mut distinct = false;
        let mut distinct_on = Vec::new();
        let _ = self.eat_kw("ALL");
        if self.eat_kw("DISTINCT") {
            distinct = true;
            if self.eat_kw("ON") {
                self.expect(&Token::LParen)?;
                loop {
                    distinct_on.push(self.parse_expr()?);
                    if !self.eat(&Token::Comma) {
                        break;
                    }
                }
                self.expect(&Token::RParen)?;
            }
        } else {
            let _ = self.eat_kw("ALL");
        }

        let projection = self.parse_select_items()?;

        let mut from = Vec::new();
        let mut joins = Vec::new();
        if self.eat_kw("FROM") {
            from.push(self.parse_table_factor()?);
            loop {
                if let Some(j) = self.try_parse_join()? {
                    joins.push(j);
                } else if self.eat(&Token::Comma) {
                    let right = self.parse_table_factor()?;
                    joins.push(Join {
                        join_type: JoinType::Cross,
                        right,
                        on: None,
                    });
                } else {
                    break;
                }
            }
        }

        let where_clause = if self.eat_kw("WHERE") {
            Some(self.parse_expr()?)
        } else {
            None
        };

        let group_by = if self.eat_kw("GROUP") {
            self.expect_kw("BY")?;
            let mut g = Vec::new();
            loop {
                g.push(self.parse_expr()?);
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
            g
        } else {
            Vec::new()
        };

        let having = if self.eat_kw("HAVING") {
            Some(self.parse_expr()?)
        } else {
            None
        };

        Ok(SetExpr::Select(Box::new(SelectStmt {
            distinct,
            distinct_on,
            projection,
            from,
            joins,
            where_clause,
            group_by,
            having,
        })))
    }

    fn parse_select_items(&mut self) -> SqlResult<Vec<SelectItem>> {
        let mut items = Vec::new();
        loop {
            if self.eat(&Token::Star) {
                items.push(SelectItem::Wildcard);
            } else {
                let expr = self.parse_expr()?;
                // Handle `t.*`
                if let Expr::CompoundIdent(parts) = &expr
                    && parts.last().map(|s| s.as_str()) == Some("*")
                    && parts.len() == 2
                {
                    items.push(SelectItem::QualifiedWildcard(parts[0].clone()));
                } else {
                    let alias = if self.eat_kw("AS") {
                        Some(self.parse_ident()?)
                    } else {
                        self.parse_optional_alias(&[
                            "FROM", "WHERE", "GROUP", "HAVING", "ORDER", "LIMIT", "FOR", "OFFSET",
                            "UNION", "ON", "JOIN", "INNER", "LEFT", "RIGHT", "FULL", "CROSS",
                            "INTO",
                        ])?
                    };
                    items.push(SelectItem::Expr { expr, alias });
                }
            }
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        Ok(items)
    }

    fn parse_table_factor(&mut self) -> SqlResult<TableFactor> {
        self.nested(Self::parse_table_factor_inner)
    }

    fn parse_table_factor_inner(&mut self) -> SqlResult<TableFactor> {
        if self.eat(&Token::LParen) {
            if self.is_kw("SELECT") || self.is_kw("WITH") || self.is_kw("VALUES") {
                let query = self.parse_query()?;
                self.expect(&Token::RParen)?;
                let alias = self.parse_optional_alias(&[
                    "WHERE", "GROUP", "HAVING", "ORDER", "LIMIT", "OFFSET", "UNION", "JOIN", "FOR",
                    "INNER", "LEFT", "RIGHT", "FULL", "CROSS", "ON",
                ])?;
                return Ok(TableFactor::Subquery {
                    query: Box::new(query),
                    alias,
                });
            }
            // Parenthesized table/join expression: `FROM (tab0 AS cor0 CROSS JOIN tab0 cor1)`
            let first = self.parse_table_factor()?;
            let mut joins = Vec::new();
            loop {
                let join_type = if self.eat_kw("JOIN") {
                    Some(JoinType::Inner)
                } else if self.eat_kw("INNER") {
                    self.expect_kw("JOIN")?;
                    Some(JoinType::Inner)
                } else if self.eat_kw("LEFT") {
                    let _ = self.eat_kw("OUTER");
                    self.expect_kw("JOIN")?;
                    Some(JoinType::Left)
                } else if self.eat_kw("RIGHT") {
                    let _ = self.eat_kw("OUTER");
                    self.expect_kw("JOIN")?;
                    Some(JoinType::Right)
                } else if self.eat_kw("FULL") {
                    let _ = self.eat_kw("OUTER");
                    self.expect_kw("JOIN")?;
                    Some(JoinType::Full)
                } else if self.eat_kw("CROSS") {
                    self.expect_kw("JOIN")?;
                    Some(JoinType::Cross)
                } else if self.eat(&Token::Comma) {
                    Some(JoinType::Cross)
                } else {
                    None
                };
                let Some(jt) = join_type else {
                    break;
                };
                let right = self.parse_table_factor()?;
                let on = if self.eat_kw("ON") {
                    Some(self.parse_expr()?)
                } else {
                    None
                };
                joins.push(Join {
                    join_type: jt,
                    right,
                    on,
                });
            }
            self.expect(&Token::RParen)?;
            if joins.is_empty() {
                return Ok(first);
            }
            let synth = Query {
                with: Vec::new(),
                body: SetExpr::Select(Box::new(SelectStmt {
                    distinct: false,
                    distinct_on: Vec::new(),
                    projection: vec![SelectItem::Wildcard],
                    from: vec![first],
                    joins,
                    where_clause: None,
                    group_by: Vec::new(),
                    having: None,
                })),
                order_by: Vec::new(),
                limit: None,
                offset: None,
                locking: None,
                id: QueryId::default(),
            };
            return Ok(TableFactor::Subquery {
                query: Box::new(synth),
                alias: None,
            });
        }
        let (schema, name) = self.parse_object_name()?;
        // Table-valued function: `generate_series(start, stop [, step]) [AS alias]`
        if name == "generate_series" && self.eat(&Token::LParen) {
            let start = self.parse_expr()?;
            self.expect(&Token::Comma)?;
            let stop = self.parse_expr()?;
            let step = if self.eat(&Token::Comma) {
                Some(self.parse_expr()?)
            } else {
                None
            };
            self.expect(&Token::RParen)?;
            let alias = self.parse_optional_alias(&[
                "WHERE", "GROUP", "HAVING", "ORDER", "LIMIT", "OFFSET", "UNION", "JOIN", "FOR",
                "INNER", "LEFT", "RIGHT", "FULL", "CROSS", "ON",
            ])?;
            return Ok(TableFactor::GenerateSeries {
                start,
                stop,
                step,
                alias,
            });
        }
        // Native Git-for-Data: `users@feat`
        let branch = if self.eat(&Token::At) {
            Some(self.parse_ident()?)
        } else {
            None
        };
        // Native Git-for-Data: `AS OF '-5m'` (look ahead so `AS alias` still works!)
        let as_of = if self.is_kw("AS") && self.is_kw_at(1, "OF") {
            self.next();
            self.next();
            Some(self.parse_string_lit()?)
        } else {
            None
        };
        let alias = self.parse_optional_alias(&[
            "WHERE",
            "GROUP",
            "HAVING",
            "ORDER",
            "FOR",
            "LIMIT",
            "OFFSET",
            "UNION",
            "JOIN",
            "INNER",
            "LEFT",
            "RIGHT",
            "FULL",
            "CROSS",
            "ON",
            "SET",
            "RETURNING",
        ])?;
        Ok(TableFactor::Table {
            schema,
            name,
            branch,
            as_of,
            alias,
        })
    }

    fn try_parse_join(&mut self) -> SqlResult<Option<Join>> {
        let join_type = if self.eat_kw("JOIN") {
            JoinType::Inner
        } else if self.eat_kw("INNER") {
            self.expect_kw("JOIN")?;
            JoinType::Inner
        } else if self.eat_kw("LEFT") {
            let _ = self.eat_kw("OUTER");
            self.expect_kw("JOIN")?;
            JoinType::Left
        } else if self.eat_kw("RIGHT") {
            let _ = self.eat_kw("OUTER");
            self.expect_kw("JOIN")?;
            JoinType::Right
        } else if self.eat_kw("FULL") {
            let _ = self.eat_kw("OUTER");
            self.expect_kw("JOIN")?;
            JoinType::Full
        } else if self.eat_kw("CROSS") {
            self.expect_kw("JOIN")?;
            JoinType::Cross
        } else {
            return Ok(None);
        };

        let right = self.parse_table_factor()?;
        let on = if self.eat_kw("ON") {
            Some(self.parse_expr()?)
        } else {
            None
        };
        Ok(Some(Join {
            join_type,
            right,
            on,
        }))
    }

    fn parse_optional_alias(&mut self, stop_kws: &[&str]) -> SqlResult<Option<String>> {
        if self.eat_kw("AS") {
            return Ok(Some(self.parse_ident()?));
        }
        match self.peek() {
            Token::Ident(s) => {
                if stop_kws.iter().any(|kw| s.eq_ignore_ascii_case(kw)) {
                    Ok(None)
                } else {
                    Ok(Some(self.parse_ident()?))
                }
            }
            Token::QuotedIdent(_) => Ok(Some(self.parse_ident()?)),
            _ => Ok(None),
        }
    }

    fn parse_order_by_list(&mut self) -> SqlResult<Vec<OrderByExpr>> {
        let mut out = Vec::new();
        loop {
            let expr = self.parse_expr()?;
            let asc = if self.eat_kw("DESC") {
                false
            } else {
                let _ = self.eat_kw("ASC");
                true
            };
            let nulls_first = if self.eat_kw("NULLS") {
                if self.eat_kw("FIRST") {
                    Some(true)
                } else {
                    self.expect_kw("LAST")?;
                    Some(false)
                }
            } else {
                None
            };
            out.push(OrderByExpr {
                expr,
                asc,
                nulls_first,
            });
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        Ok(out)
    }

    // ---- Pratt expression parser ----

    fn parse_expr(&mut self) -> SqlResult<Expr> {
        self.parse_expr_bp(0)
    }

    fn parse_expr_bp(&mut self, min_bp: u8) -> SqlResult<Expr> {
        self.nested(|p| p.parse_expr_bp_inner(min_bp))
    }

    fn parse_expr_bp_inner(&mut self, min_bp: u8) -> SqlResult<Expr> {
        let mut lhs = self.parse_prefix_expr()?;

        loop {
            // Every round wraps `lhs` in one more node.
            self.grow()?;
            // Postfix `::type` cast (highest precedence)
            if self.eat(&Token::DoubleColon) {
                let save = self.pos;
                let mut tname = self.parse_ident().unwrap_or_default();
                if self.eat(&Token::Dot) {
                    tname = self.parse_ident().unwrap_or_default();
                }
                if tname.eq_ignore_ascii_case("regclass") {
                    lhs = Expr::Function {
                        name: "__kvist_regclass".into(),
                        args: vec![lhs],
                        distinct: false,
                        over: None,
                    };
                } else {
                    self.pos = save;
                    let dt = self.parse_data_type()?;
                    lhs = Expr::Cast {
                        expr: Box::new(lhs),
                        data_type: dt,
                    };
                }
                continue;
            }

            // Postfix `IS [NOT] NULL` / `IS [NOT] TRUE|FALSE`
            if min_bp <= 30 && self.eat_kw("IS") {
                let negated = self.eat_kw("NOT");
                if self.eat_kw("NULL") {
                    lhs = Expr::IsNull {
                        expr: Box::new(lhs),
                        negated,
                    };
                    continue;
                } else if self.eat_kw("TRUE") {
                    // ANSI SQL: `NULL IS TRUE` => false, `NULL IS NOT TRUE` => true!
                    lhs = Expr::Function {
                        name: "coalesce".into(),
                        args: vec![
                            Expr::Binary {
                                left: Box::new(lhs),
                                op: if negated { BinaryOp::Neq } else { BinaryOp::Eq },
                                right: Box::new(Expr::Literal(Value::Bool(true))),
                            },
                            Expr::Literal(Value::Bool(negated)),
                        ],
                        distinct: false,
                        over: None,
                    };
                    continue;
                } else if self.eat_kw("FALSE") {
                    // ANSI SQL: `NULL IS FALSE` => false, `NULL IS NOT FALSE` => true!
                    lhs = Expr::Function {
                        name: "coalesce".into(),
                        args: vec![
                            Expr::Binary {
                                left: Box::new(lhs),
                                op: if negated { BinaryOp::Neq } else { BinaryOp::Eq },
                                right: Box::new(Expr::Literal(Value::Bool(false))),
                            },
                            Expr::Literal(Value::Bool(negated)),
                        ],
                        distinct: false,
                        over: None,
                    };
                    continue;
                } else {
                    return Err(SqlError::syntax("expected NULL, TRUE, or FALSE after IS"));
                }
            }

            // `[NOT] IN (...)`, `[NOT] BETWEEN a AND b`, `[NOT] LIKE / ILIKE`
            if min_bp <= 30
                && (self.is_kw("IN")
                    || self.is_kw("BETWEEN")
                    || self.is_kw("LIKE")
                    || self.is_kw("ILIKE")
                    || (self.is_kw("NOT")
                        && (self.is_kw_at(1, "IN")
                            || self.is_kw_at(1, "BETWEEN")
                            || self.is_kw_at(1, "LIKE")
                            || self.is_kw_at(1, "ILIKE"))))
            {
                let negated = self.eat_kw("NOT");
                if self.eat_kw("IN") {
                    self.expect(&Token::LParen)?;
                    if self.is_kw("SELECT") || self.is_kw("WITH") {
                        let sq = self.parse_query()?;
                        self.expect(&Token::RParen)?;
                        lhs = Expr::InSubquery {
                            expr: Box::new(lhs),
                            subquery: Box::new(sq),
                            negated,
                        };
                    } else {
                        let mut list = Vec::new();
                        if !matches!(self.peek(), Token::RParen) {
                            loop {
                                list.push(self.parse_expr()?);
                                if !self.eat(&Token::Comma) {
                                    break;
                                }
                            }
                        }
                        self.expect(&Token::RParen)?;
                        lhs = Expr::InList {
                            expr: Box::new(lhs),
                            list,
                            negated,
                        };
                    }
                    continue;
                }
                if self.eat_kw("BETWEEN") {
                    let low = self.parse_expr_bp(35)?;
                    self.expect_kw("AND")?;
                    let high = self.parse_expr_bp(35)?;
                    lhs = Expr::Between {
                        expr: Box::new(lhs),
                        low: Box::new(low),
                        high: Box::new(high),
                        negated,
                    };
                    continue;
                }
                let is_ilike = self.eat_kw("ILIKE");
                if !is_ilike {
                    self.expect_kw("LIKE")?;
                }
                let rhs = self.parse_expr_bp(35)?;
                let mut e = Expr::Binary {
                    left: Box::new(lhs),
                    op: if is_ilike {
                        BinaryOp::ILike
                    } else {
                        BinaryOp::Like
                    },
                    right: Box::new(rhs),
                };
                if negated {
                    e = Expr::Unary {
                        op: UnaryOp::Not,
                        expr: Box::new(e),
                    };
                }
                lhs = e;
                continue;
            }

            // Postfix `COLLATE <schema.collation | collation>` (standard PG no-op pass-through)
            if self.eat_kw("COLLATE") {
                let _ = self.parse_ident()?;
                if self.eat(&Token::Dot) {
                    let _ = self.parse_ident()?;
                }
                continue;
            }

            // PostgreSQL `OPERATOR(schema.op)` infix operator syntax (used by `psql \d`)
            if min_bp <= 30 && self.eat_kw("OPERATOR") {
                self.expect(&Token::LParen)?;
                if matches!(self.peek(), Token::Ident(_)) && matches!(self.peek_at(1), Token::Dot) {
                    self.next();
                    self.next();
                }
                let op = match self.next() {
                    Token::Tilde => BinaryOp::RegexMatch,
                    Token::TildeStar => BinaryOp::RegexIMatch,
                    Token::BangTilde => BinaryOp::RegexNotMatch,
                    Token::BangTildeStar => BinaryOp::RegexNotIMatch,
                    Token::Eq => BinaryOp::Eq,
                    Token::Neq => BinaryOp::Neq,
                    Token::Lt => BinaryOp::Lt,
                    Token::Lte => BinaryOp::Lte,
                    Token::Gt => BinaryOp::Gt,
                    Token::Gte => BinaryOp::Gte,
                    Token::Plus => BinaryOp::Add,
                    Token::Minus => BinaryOp::Sub,
                    Token::Star => BinaryOp::Mul,
                    Token::Slash => BinaryOp::Div,
                    other => {
                        return Err(SqlError::syntax(format!("unsupported OPERATOR({other:?})")));
                    }
                };
                self.expect(&Token::RParen)?;
                let rhs = self.parse_expr_bp(31)?;
                lhs = Expr::Binary {
                    left: Box::new(lhs),
                    op,
                    right: Box::new(rhs),
                };
                continue;
            }

            // Infix binary operators
            let Some((op, l_bp, r_bp)) = self.peek_infix_op() else {
                break;
            };
            if l_bp < min_bp {
                break;
            }
            self.next();
            let rhs = self.parse_expr_bp(r_bp)?;
            lhs = Expr::Binary {
                left: Box::new(lhs),
                op,
                right: Box::new(rhs),
            };
        }

        Ok(lhs)
    }

    fn peek_infix_op(&self) -> Option<(BinaryOp, u8, u8)> {
        match self.peek() {
            Token::Ident(s) if s.eq_ignore_ascii_case("OR") => Some((BinaryOp::Or, 10, 11)),
            Token::Ident(s) if s.eq_ignore_ascii_case("AND") => Some((BinaryOp::And, 20, 21)),
            Token::Eq => Some((BinaryOp::Eq, 30, 31)),
            Token::Neq => Some((BinaryOp::Neq, 30, 31)),
            Token::Lt => Some((BinaryOp::Lt, 30, 31)),
            Token::Lte => Some((BinaryOp::Lte, 30, 31)),
            Token::Gt => Some((BinaryOp::Gt, 30, 31)),
            Token::Gte => Some((BinaryOp::Gte, 30, 31)),
            Token::Tilde => Some((BinaryOp::RegexMatch, 30, 31)),
            Token::TildeStar => Some((BinaryOp::RegexIMatch, 30, 31)),
            Token::BangTilde => Some((BinaryOp::RegexNotMatch, 30, 31)),
            Token::BangTildeStar => Some((BinaryOp::RegexNotIMatch, 30, 31)),
            Token::AtGt => Some((BinaryOp::JsonContains, 30, 31)),
            Token::Concat => Some((BinaryOp::Concat, 40, 41)),
            Token::VecL2 => Some((BinaryOp::VecL2, 42, 43)),
            Token::VecCosine => Some((BinaryOp::VecCosine, 42, 43)),
            Token::Plus => Some((BinaryOp::Add, 50, 51)),
            Token::Minus => Some((BinaryOp::Sub, 50, 51)),
            Token::Star => Some((BinaryOp::Mul, 60, 61)),
            Token::Slash => Some((BinaryOp::Div, 60, 61)),
            Token::Percent => Some((BinaryOp::Mod, 60, 61)),
            Token::Arrow => Some((BinaryOp::JsonGet, 70, 71)),
            Token::DoubleArrow => Some((BinaryOp::JsonGetText, 70, 71)),
            _ => None,
        }
    }

    fn parse_prefix_expr(&mut self) -> SqlResult<Expr> {
        if self.eat_kw("NOT") {
            if self.eat_kw("EXISTS") {
                self.expect(&Token::LParen)?;
                let sq = self.parse_query()?;
                self.expect(&Token::RParen)?;
                return Ok(Expr::Exists {
                    subquery: Box::new(sq),
                    negated: true,
                });
            }
            let inner = self.parse_expr_bp(25)?;
            return Ok(Expr::Unary {
                op: UnaryOp::Not,
                expr: Box::new(inner),
            });
        }
        if self.eat(&Token::Minus) {
            let inner = self.parse_expr_bp(75)?;
            return Ok(Expr::Unary {
                op: UnaryOp::Neg,
                expr: Box::new(inner),
            });
        }
        if self.eat(&Token::Plus) {
            let inner = self.parse_expr_bp(75)?;
            return Ok(Expr::Unary {
                op: UnaryOp::Plus,
                expr: Box::new(inner),
            });
        }
        if self.eat_kw("EXISTS") {
            self.expect(&Token::LParen)?;
            let sq = self.parse_query()?;
            self.expect(&Token::RParen)?;
            return Ok(Expr::Exists {
                subquery: Box::new(sq),
                negated: false,
            });
        }
        if self.eat_kw("NULL") {
            return Ok(Expr::Literal(Value::Null));
        }
        if self.eat_kw("TRUE") {
            return Ok(Expr::Literal(Value::Bool(true)));
        }
        if self.eat_kw("FALSE") {
            return Ok(Expr::Literal(Value::Bool(false)));
        }
        if self.eat_kw("CURRENT_TIMESTAMP") {
            return Ok(Expr::Function {
                name: "now".into(),
                args: Vec::new(),
                distinct: false,
                over: None,
            });
        }
        if self.eat_kw("CURRENT_DATE") {
            return Ok(Expr::Function {
                name: "current_date".into(),
                args: Vec::new(),
                distinct: false,
                over: None,
            });
        }
        if self.eat_kw("INTERVAL") {
            let spec = self.parse_string_lit()?;
            let micros = parse_interval_micros(&spec)?;
            return Ok(Expr::Literal(Value::Int64(micros)));
        }
        if self.eat_kw("EXTRACT") {
            self.expect(&Token::LParen)?;
            let field = self.parse_ident()?;
            self.expect_kw("FROM")?;
            let target = self.parse_expr()?;
            self.expect(&Token::RParen)?;
            return Ok(Expr::Function {
                name: "extract".into(),
                args: vec![Expr::Literal(Value::Text(field)), target],
                distinct: false,
                over: None,
            });
        }
        if self.eat_kw("CAST") {
            self.expect(&Token::LParen)?;
            let expr = self.parse_expr()?;
            self.expect_kw("AS")?;
            let data_type = self.parse_data_type()?;
            self.expect(&Token::RParen)?;
            return Ok(Expr::Cast {
                expr: Box::new(expr),
                data_type,
            });
        }
        if self.eat_kw("CASE") {
            let operand = if !self.is_kw("WHEN") {
                Some(Box::new(self.parse_expr()?))
            } else {
                None
            };
            let mut when_then = Vec::new();
            while self.eat_kw("WHEN") {
                let cond = self.parse_expr()?;
                self.expect_kw("THEN")?;
                let res = self.parse_expr()?;
                when_then.push((cond, res));
            }
            let else_expr = if self.eat_kw("ELSE") {
                Some(Box::new(self.parse_expr()?))
            } else {
                None
            };
            self.expect_kw("END")?;
            return Ok(Expr::Case {
                operand,
                when_then,
                else_expr,
            });
        }
        if self.eat_kw("ARRAY") && self.eat(&Token::LBracket) {
            let mut items = Vec::new();
            if !matches!(self.peek(), Token::RBracket) {
                loop {
                    items.push(self.parse_expr()?);
                    if !self.eat(&Token::Comma) {
                        break;
                    }
                }
            }
            self.expect(&Token::RBracket)?;
            return Ok(Expr::ArrayLiteral(items));
        }

        match self.next() {
            Token::IntLit(i) => Ok(Expr::Literal(Value::Int64(i))),
            Token::FloatLit(f) => Ok(Expr::Literal(Value::Float64(f))),
            Token::StringLit(s) => Ok(Expr::Literal(Value::Text(s))),
            Token::Param(n) => Ok(Expr::Param(n)),
            Token::Star => Ok(Expr::Wildcard),
            Token::LParen => {
                if self.is_kw("SELECT") || self.is_kw("WITH") {
                    let sq = self.parse_query()?;
                    self.expect(&Token::RParen)?;
                    Ok(Expr::Subquery(Box::new(sq)))
                } else {
                    let e = self.parse_expr()?;
                    self.expect(&Token::RParen)?;
                    Ok(e)
                }
            }
            Token::Ident(s) => {
                let lower = s.to_ascii_lowercase();
                // Function call: `name(...)`
                if self.eat(&Token::LParen) {
                    return self.parse_function_call(lower);
                }
                // Qualified name: `table.col` or `table.*` or `schema.fn(...)`
                if self.eat(&Token::Dot) {
                    let mut parts = vec![lower];
                    loop {
                        if self.eat(&Token::Star) {
                            parts.push("*".into());
                            break;
                        }
                        let part = self.parse_ident()?;
                        parts.push(part);
                        if !self.eat(&Token::Dot) {
                            break;
                        }
                    }
                    if self.eat(&Token::LParen) {
                        let fname = parts.pop().unwrap();
                        return self.parse_function_call(fname);
                    }
                    return Ok(Expr::CompoundIdent(parts));
                }
                Ok(Expr::Identifier(lower))
            }
            Token::QuotedIdent(s) => {
                if self.eat(&Token::Dot) {
                    let mut parts = vec![s];
                    if self.eat(&Token::Star) {
                        parts.push("*".into());
                    } else {
                        parts.push(self.parse_ident()?);
                    }
                    Ok(Expr::CompoundIdent(parts))
                } else {
                    Ok(Expr::Identifier(s))
                }
            }
            other => Err(SqlError::syntax(format!(
                "unexpected token in expression: {other:?}"
            ))),
        }
    }

    fn parse_function_call(&mut self, name: String) -> SqlResult<Expr> {
        let mut distinct = false;
        let mut args = Vec::new();
        if !self.eat(&Token::RParen) {
            if self.eat_kw("DISTINCT") {
                distinct = true;
            } else {
                let _ = self.eat_kw("ALL");
            }
            loop {
                if self.eat(&Token::Star) {
                    args.push(Expr::Wildcard);
                } else {
                    args.push(self.parse_expr()?);
                }
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
            self.expect(&Token::RParen)?;
        }

        let over = if self.eat_kw("OVER") {
            self.expect(&Token::LParen)?;
            let mut partition_by = Vec::new();
            let mut order_by = Vec::new();
            if self.eat_kw("PARTITION") {
                self.expect_kw("BY")?;
                loop {
                    partition_by.push(self.parse_expr()?);
                    if !self.eat(&Token::Comma) {
                        break;
                    }
                }
            }
            if self.eat_kw("ORDER") {
                self.expect_kw("BY")?;
                order_by = self.parse_order_by_list()?;
            }
            self.expect(&Token::RParen)?;
            Some(WindowSpec {
                partition_by,
                order_by,
            })
        } else {
            None
        };

        Ok(Expr::Function {
            name,
            args,
            distinct,
            over,
        })
    }
}

/// Parse Postgres-style interval literals like `'13 days'`, `'1 day'`, `'5 minutes'`, `'2 hours'`, `'-30 seconds'`.
/// Returns microseconds as `i64`.
fn parse_interval_micros(spec: &str) -> SqlResult<i64> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return Err(SqlError::syntax("empty interval literal"));
    }
    let parts: Vec<&str> = trimmed.split_whitespace().collect();
    if parts.len() == 2 {
        let n: f64 = parts[0]
            .parse()
            .map_err(|_| SqlError::syntax(format!("invalid interval amount: '{}'", parts[0])))?;
        let unit = parts[1].to_ascii_lowercase();
        let unit_us: f64 = match unit.as_str() {
            "us" | "usec" | "usecs" | "microsecond" | "microseconds" => 1.0,
            "ms" | "msec" | "msecs" | "millisecond" | "milliseconds" => 1_000.0,
            "s" | "sec" | "secs" | "second" | "seconds" => 1_000_000.0,
            "m" | "min" | "mins" | "minute" | "minutes" => 60_000_000.0,
            "h" | "hr" | "hrs" | "hour" | "hours" => 3_600_000_000.0,
            "d" | "day" | "days" => 86_400_000_000.0,
            "w" | "week" | "weeks" => 7.0 * 86_400_000_000.0,
            "mon" | "mons" | "month" | "months" => 30.0 * 86_400_000_000.0,
            "y" | "yr" | "yrs" | "year" | "years" => 365.0 * 86_400_000_000.0,
            _ => {
                return Err(SqlError::syntax(format!(
                    "unsupported interval unit: '{}'",
                    parts[1]
                )));
            }
        };
        return Ok((n * unit_us).round() as i64);
    }
    Err(SqlError::syntax(format!(
        "unsupported interval literal: '{spec}'"
    )))
}
