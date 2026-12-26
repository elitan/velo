use crate::ast::*;
use crate::error::{SqlError, SqlResult};
use crate::lexer::{Token, tokenize};
use crate::multimodal::VectorMetric;
use crate::types::{DataType, Value};

type ParsedDataType = (
    DataType,
    bool,
    Option<u16>,
    Option<u16>,
    Option<String>,
    Option<u32>,
);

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

    /// Branches are managed outside SQL so a connection can never leave its own branch.
    /// Reject the old branch commands explicitly: several of them (`SHOW BRANCHES`,
    /// `RESET BRANCH x`, `BEGIN SPECULATIVE`) would otherwise parse as ordinary Postgres statements.
    fn reject_branch_sql(&self) -> SqlResult<()> {
        const REMOVED: &[(&str, &str)] = &[
            ("CREATE", "BRANCH"),
            ("DROP", "BRANCH"),
            ("USE", "BRANCH"),
            ("RESET", "BRANCH"),
            ("DIFF", "BRANCH"),
            ("MERGE", "BRANCH"),
            ("SHOW", "BRANCHES"),
            ("SHOW", "COMMITS"),
            ("SHOW", "SNAPSHOTS"),
            ("CREATE", "SNAPSHOT"),
            ("DROP", "SNAPSHOT"),
            ("RESTORE", "SNAPSHOT"),
            ("BEGIN", "SPECULATIVE"),
            ("START", "SPECULATIVE"),
            ("COMMIT", "MERGE"),
            ("END", "MERGE"),
        ];
        match REMOVED
            .iter()
            .find(|(a, b)| self.is_kw(a) && self.is_kw_at(1, b))
        {
            Some((a, b)) => Err(SqlError::feature_not_supported(format!(
                "{a} {b} is not available in SQL; manage branches with the `kvistdb branch` \
                 command, the REST API or the dashboard"
            ))),
            None => Ok(()),
        }
    }

    fn parse_statement_inner(&mut self) -> SqlResult<Statement> {
        self.reject_branch_sql()?;
        if self.is_kw("WITH") {
            return self.parse_with_statement();
        }
        if self.is_kw("SELECT") || self.is_kw("VALUES") || matches!(self.peek(), Token::LParen) {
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
            return Ok(Statement::Insert(self.parse_insert(Vec::new(), false)?));
        }
        if self.eat_kw("UPDATE") {
            return Ok(Statement::Update(self.parse_update(Vec::new(), false)?));
        }
        if self.eat_kw("DELETE") {
            return Ok(Statement::Delete(self.parse_delete(Vec::new(), false)?));
        }
        if self.eat_kw("TRUNCATE") {
            let _ = self.eat_kw("TABLE");
            let mut tables = Vec::new();
            loop {
                tables.push(self.parse_object_name()?);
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
            let (schema, table) = self.parse_object_name()?;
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
                schema,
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
            let _ = self.eat_kw("TRANSACTION") || self.eat_kw("WORK");
            let mut isolation: Option<IsolationLevel> = None;
            let mut read_only: Option<bool> = None;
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
                } else if self.eat_kw("READ") {
                    if self.eat_kw("ONLY") {
                        read_only = Some(true);
                    } else if self.eat_kw("WRITE") {
                        read_only = Some(false);
                    }
                } else {
                    self.next();
                }
            }
            return Ok(Statement::Begin {
                isolation,
                read_only,
            });
        }
        if self.eat_kw("COMMIT") || self.eat_kw("END") {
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
        if self.eat_kw("RESET") {
            if self.eat_kw("VIEW") {
                let if_exists = self.parse_if_exists()?;
                let (schema, name) = self.parse_object_name()?;
                let _ = self.eat_kw("CASCADE") || self.eat_kw("RESTRICT");
                return Ok(Statement::DropView {
                    schema,
                    name,
                    if_exists,
                });
            }
            if self.eat_kw("TYPE") {
                let if_exists = self.parse_if_exists()?;
                let (schema, name) = self.parse_object_name()?;
                let _ = self.eat_kw("CASCADE") || self.eat_kw("RESTRICT");
                return Ok(Statement::DropType {
                    schema,
                    name,
                    if_exists,
                });
            }
            // `RESET ALL` keeps the settings of this connection.
            if !self.is_kw("ALL") {
                let mut name = self.parse_ident()?;
                if self.eat(&Token::Dot) {
                    name = format!("{name}.{}", self.parse_ident()?);
                }
                return Ok(Statement::Set {
                    name,
                    value: "default".into(),
                    is_local: false,
                });
            }
            while !self.at_eof() && !matches!(self.peek(), Token::Semi) {
                self.next();
            }
            return Ok(Statement::Empty);
        }
        // Gracefully ignore harmless Postgres session/metadata commands
        if self.eat_kw("DEALLOCATE")
            || self.eat_kw("DISCARD")
            || self.eat_kw("LISTEN")
            || self.eat_kw("UNLISTEN")
            || self.eat_kw("COMMENT")
            || self.eat_kw("GRANT")
            || self.eat_kw("REVOKE")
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

    fn parse_with_clauses(&mut self) -> SqlResult<(Vec<Cte>, bool)> {
        let mut with = Vec::new();
        let mut recursive = false;
        if self.eat_kw("WITH") {
            recursive = self.eat_kw("RECURSIVE");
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
                let body = if self.eat_kw("INSERT") {
                    CteBody::Insert(Box::new(self.parse_insert(Vec::new(), false)?))
                } else if self.eat_kw("UPDATE") {
                    CteBody::Update(Box::new(self.parse_update(Vec::new(), false)?))
                } else if self.eat_kw("DELETE") {
                    CteBody::Delete(Box::new(self.parse_delete(Vec::new(), false)?))
                } else {
                    CteBody::Query(Box::new(self.parse_query()?))
                };
                self.expect(&Token::RParen)?;
                with.push(Cte {
                    name,
                    columns,
                    body,
                });
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
        }
        Ok((with, recursive))
    }

    fn parse_with_statement(&mut self) -> SqlResult<Statement> {
        let (with, recursive) = self.parse_with_clauses()?;
        if self.eat_kw("INSERT") {
            return Ok(Statement::Insert(self.parse_insert(with, recursive)?));
        }
        if self.eat_kw("UPDATE") {
            return Ok(Statement::Update(self.parse_update(with, recursive)?));
        }
        if self.eat_kw("DELETE") {
            return Ok(Statement::Delete(self.parse_delete(with, recursive)?));
        }
        let q = self.parse_query_after_with(with, recursive)?;
        Ok(Statement::Query(q))
    }

    fn parse_create(&mut self) -> SqlResult<Statement> {
        if self.eat_kw("DATABASE") {
            let if_not_exists = self.parse_if_not_exists()?;
            let name = self.parse_ident()?;
            let mut template = None;
            let _ = self.eat_kw("WITH");
            while !self.at_eof() && !matches!(self.peek(), Token::Semi) {
                if self.eat_kw("TEMPLATE") {
                    let _ = self.eat(&Token::Eq);
                    template = Some(self.parse_ident()?);
                } else {
                    self.next();
                }
            }
            return Ok(Statement::CreateDatabase {
                name,
                if_not_exists,
                template,
            });
        }
        let unique = self.eat_kw("UNIQUE");
        if self.eat_kw("INDEX") {
            let _ = self.eat_kw("CONCURRENTLY");
            let if_not_exists = self.parse_if_not_exists()?;
            let name = if self.is_kw("ON") {
                String::new()
            } else {
                self.parse_ident()?
            };
            self.expect_kw("ON")?;
            let (schema, table) = self.parse_object_name()?;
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
            let mut expressions = Vec::new();
            let mut has_non_col_expr = false;
            let mut metric = VectorMetric::default();
            loop {
                let expr = self.parse_expr()?;
                match &expr {
                    Expr::Identifier(c) => columns.push(c.clone()),
                    _ => {
                        has_non_col_expr = true;
                    }
                }
                expressions.push(expr);
                // Consume optional ASC/DESC/NULLS FIRST|LAST/COLLATE/opclass
                while !matches!(self.peek(), Token::Comma | Token::RParen | Token::Eof) {
                    if let Token::Ident(class) = self.next()
                        && method == IndexMethod::Hnsw
                        && class.to_ascii_lowercase().ends_with("_ops")
                    {
                        metric = VectorMetric::from_operator_class(&class)?;
                    }
                }
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
            self.expect(&Token::RParen)?;
            if !has_non_col_expr {
                expressions.clear();
            } else {
                columns.clear();
            }
            // Consume optional INCLUDE (...) or WITH (...) parameters
            while self.eat_kw("INCLUDE") || self.eat_kw("WITH") {
                if self.eat(&Token::LParen) {
                    let mut depth = 1;
                    while depth > 0 && !self.at_eof() {
                        match self.next() {
                            Token::LParen => depth += 1,
                            Token::RParen => depth -= 1,
                            _ => {}
                        }
                    }
                }
            }
            if self.eat_kw("TABLESPACE") {
                let _ = self.parse_ident();
            }
            let where_clause = if self.eat_kw("WHERE") {
                Some(self.parse_expr()?)
            } else {
                None
            };
            return Ok(Statement::CreateIndex(CreateIndexStmt {
                schema,
                name,
                table,
                columns,
                expressions,
                where_clause,
                unique,
                if_not_exists,
                method,
                metric,
            }));
        }
        if self.eat_kw("TEMP") || self.eat_kw("TEMPORARY") {
            return Err(SqlError::feature_not_supported(
                "TEMP / TEMPORARY relations are not supported",
            ));
        }
        let _ = self.eat_kw("UNLOGGED");
        if self.eat_kw("SCHEMA") {
            let if_not_exists = self.parse_if_not_exists()?;
            let name = self.parse_ident()?;
            while !self.at_eof() && !matches!(self.peek(), Token::Semi) {
                self.next();
            }
            return Ok(Statement::CreateSchema {
                name,
                if_not_exists,
            });
        }
        if self.eat_kw("SEQUENCE") {
            return Err(SqlError::feature_not_supported(
                "CREATE SEQUENCE is not supported (use SERIAL or BIGSERIAL columns)",
            ));
        }
        if self.eat_kw("TYPE") {
            let (schema, name) = self.parse_object_name()?;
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
            return Ok(Statement::CreateEnum {
                schema,
                name,
                variants,
            });
        }
        let or_replace = if self.eat_kw("OR") {
            self.expect_kw("REPLACE")?;
            true
        } else {
            false
        };
        if self.eat_kw("VIEW") {
            let (schema, name) = self.parse_object_name()?;
            self.expect_kw("AS")?;
            let query = self.parse_query()?;
            return Ok(Statement::CreateView {
                schema,
                name,
                or_replace,
                query: Box::new(query),
            });
        }
        self.expect_kw("TABLE")?;
        let if_not_exists = self.parse_if_not_exists()?;
        let (schema, name) = self.parse_object_name()?;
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
            schema,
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
            Ok(TableConstraint::PrimaryKey {
                name,
                columns: cols,
            })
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
            let (ref_schema, ref_table) = self.parse_object_name()?;
            let ref_columns = if matches!(self.peek(), Token::LParen) {
                self.parse_ident_list()?
            } else {
                Vec::new()
            };
            let (on_delete, on_update) = self.parse_fk_actions()?;
            Ok(TableConstraint::ForeignKey {
                name,
                columns: cols,
                ref_schema,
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

    /// `[ON DELETE action] [ON UPDATE action] [DEFERRABLE ...]`. Foreign keys are always checked at
    /// the end of each statement, so a deferred one may only fail earlier than asked for.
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
        if (self.is_kw("NOT") && self.is_kw_at(1, "DEFERRABLE")) || self.is_kw("DEFERRABLE") {
            let _ = self.eat_kw("NOT");
            self.next();
        }
        if self.eat_kw("INITIALLY") {
            let _ = self.eat_kw("DEFERRED") || self.eat_kw("IMMEDIATE");
        }
        Ok((on_delete, on_update))
    }

    fn parse_column_def(&mut self) -> SqlResult<ColumnDef> {
        let name = self.parse_ident()?;
        let (
            data_type,
            mut auto_increment,
            numeric_precision,
            numeric_scale,
            type_display,
            char_max_length,
        ) = self.parse_data_type_detailed()?;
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
                let (ref_schema, ref_table) = self.parse_object_name()?;
                let ref_col = if self.eat(&Token::LParen) {
                    let c = self.parse_ident()?;
                    self.expect(&Token::RParen)?;
                    Some(c)
                } else {
                    None
                };
                let (on_delete, on_update) = self.parse_fk_actions()?;
                references = Some(ForeignKeyRef {
                    schema: ref_schema,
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
                if self.eat(&Token::Dot) {
                    let _ = self.parse_ident()?;
                }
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
            numeric_precision,
            numeric_scale,
            type_display,
            char_max_length,
        })
    }

    fn parse_data_type_detailed(&mut self) -> SqlResult<ParsedDataType> {
        let mut base_ident = self.parse_ident()?;
        let mut type_schema: Option<String> = None;
        // Support schema-qualified type names like `pg_catalog.regclass` or `auth.role_enum`
        if self.eat(&Token::Dot) {
            type_schema = Some(base_ident);
            base_ident = self.parse_ident()?;
        }
        let base_lower = base_ident.to_ascii_lowercase();
        let mut is_serial = false;
        let mut numeric_precision = None;
        let mut numeric_scale = None;
        let mut type_display = None;
        let mut char_max_length = None;

        let mut dt = match base_lower.as_str() {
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
                if self.eat(&Token::LParen) {
                    if let Token::IntLit(p) = self.next() {
                        numeric_precision = Some(p.clamp(0, 1000) as u16);
                    }
                    if self.eat(&Token::Comma)
                        && let Token::IntLit(s) = self.next()
                    {
                        numeric_scale = Some(s.clamp(0, 1000) as u16);
                    }
                    while !self.eat(&Token::RParen) && !self.at_eof() {
                        self.next();
                    }
                }
                DataType::Numeric
            }
            "text" | "varchar" | "char" | "character" | "citext" | "name" | "bpchar" => {
                let _ = self.eat_kw("VARYING");
                if self.eat(&Token::LParen) {
                    if let Token::IntLit(n) = self.next() {
                        if n < 1 {
                            return Err(SqlError::invalid_value(format!(
                                "length for type {base_lower} must be at least 1"
                            )));
                        }
                        char_max_length = Some(n.min(10_485_760) as u32);
                    }
                    while !self.eat(&Token::RParen) && !self.at_eof() {
                        self.next();
                    }
                }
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
            "interval" => {
                self.skip_type_modifiers();
                DataType::Interval
            }
            "json" | "jsonb" => DataType::Jsonb,
            "tsvector" => DataType::TsVector,
            "tsquery" => DataType::TsQuery,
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
            "oid" | "regclass" | "regtype" | "regnamespace" => DataType::Int4,
            other => {
                self.skip_type_modifiers();
                type_display = Some(match type_schema {
                    Some(schema) => format!("{}.{}", schema.to_ascii_lowercase(), other),
                    None => other.to_string(),
                });
                DataType::Text
            }
        };

        // Optional array brackets `TEXT[]`, `INT[]`
        while self.eat(&Token::LBracket) {
            self.expect(&Token::RBracket)?;
            dt = DataType::Array(Box::new(dt));
        }

        Ok((
            dt,
            is_serial,
            numeric_precision,
            numeric_scale,
            type_display,
            char_max_length,
        ))
    }

    fn parse_data_type(&mut self) -> SqlResult<(DataType, Option<u16>, Option<u16>)> {
        let (dt, _, p, s, _, _) = self.parse_data_type_detailed()?;
        Ok((dt, p, s))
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
        if self.eat_kw("DATABASE") {
            let if_exists = self.parse_if_exists()?;
            let name = self.parse_ident()?;
            // Consume optional WITH (FORCE)
            while !self.at_eof() && !matches!(self.peek(), Token::Semi) {
                self.next();
            }
            return Ok(Statement::DropDatabase { name, if_exists });
        }
        if self.eat_kw("SCHEMA") {
            let if_exists = self.parse_if_exists()?;
            let name = self.parse_ident()?;
            let cascade = self.eat_kw("CASCADE");
            let _ = self.eat_kw("RESTRICT");
            return Ok(Statement::DropSchema {
                name,
                if_exists,
                cascade,
            });
        }
        if self.eat_kw("SEQUENCE") {
            while !self.at_eof() && !matches!(self.peek(), Token::Semi) {
                self.next();
            }
            return Ok(Statement::Empty);
        }
        if self.eat_kw("TABLE") {
            let if_exists = self.parse_if_exists()?;
            let first = self.parse_object_name()?;
            let mut names = vec![first];
            while self.eat(&Token::Comma) {
                names.push(self.parse_object_name()?);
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
            let _ = self.eat_kw("CONCURRENTLY");
            let if_exists = self.parse_if_exists()?;
            let (schema, name) = self.parse_object_name()?;
            let _ = self.eat_kw("CASCADE") || self.eat_kw("RESTRICT");
            return Ok(Statement::DropIndex {
                schema,
                name,
                if_exists,
            });
        }
        if self.eat_kw("VIEW") {
            let if_exists = self.parse_if_exists()?;
            let (schema, name) = self.parse_object_name()?;
            let _ = self.eat_kw("CASCADE") || self.eat_kw("RESTRICT");
            return Ok(Statement::DropView {
                schema,
                name,
                if_exists,
            });
        }
        if self.eat_kw("TYPE") {
            let if_exists = self.parse_if_exists()?;
            let (schema, name) = self.parse_object_name()?;
            let _ = self.eat_kw("CASCADE") || self.eat_kw("RESTRICT");
            return Ok(Statement::DropType {
                schema,
                name,
                if_exists,
            });
        }
        Err(SqlError::syntax(format!(
            "unsupported DROP target {:?}",
            self.peek()
        )))
    }

    fn parse_alter(&mut self) -> SqlResult<Statement> {
        if self.eat_kw("SEQUENCE") || self.eat_kw("DATABASE") || self.eat_kw("SCHEMA") {
            while !self.at_eof() && !matches!(self.peek(), Token::Semi) {
                self.next();
            }
            return Ok(Statement::Empty);
        }
        self.expect_kw("TABLE")?;
        let _ = self.parse_if_exists()?;
        let _ = self.eat_kw("ONLY");
        let (schema, name) = self.parse_object_name()?;
        let mut actions = Vec::new();
        loop {
            actions.push(self.parse_alter_table_action()?);
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        Ok(Statement::AlterTable {
            schema,
            name,
            actions,
        })
    }

    fn parse_alter_table_action(&mut self) -> SqlResult<AlterTableAction> {
        if self.eat_kw("ADD") {
            if self.is_kw("CONSTRAINT")
                || self.is_kw("PRIMARY")
                || self.is_kw("UNIQUE")
                || self.is_kw("FOREIGN")
                || self.is_kw("CHECK")
            {
                let tc = self.parse_table_constraint()?;
                return Ok(AlterTableAction::AddConstraint(tc));
            }
            let _ = self.eat_kw("COLUMN");
            let if_not_exists = self.parse_if_not_exists()?;
            let col = self.parse_column_def()?;
            return Ok(AlterTableAction::AddColumn { col, if_not_exists });
        }
        if self.eat_kw("DROP") {
            if self.eat_kw("CONSTRAINT") {
                let if_exists = self.parse_if_exists()?;
                let cname = self.parse_ident()?;
                let cascade = self.eat_kw("CASCADE");
                let _ = !cascade && self.eat_kw("RESTRICT");
                return Ok(AlterTableAction::DropConstraint {
                    name: cname,
                    if_exists,
                    cascade,
                });
            }
            let _ = self.eat_kw("COLUMN");
            let if_exists = self.parse_if_exists()?;
            let col_name = self.parse_ident()?;
            let cascade = self.eat_kw("CASCADE");
            let _ = !cascade && self.eat_kw("RESTRICT");
            return Ok(AlterTableAction::DropColumn {
                name: col_name,
                if_exists,
                cascade,
            });
        }
        if self.eat_kw("ALTER") {
            let _ = self.eat_kw("COLUMN");
            let col_name = self.parse_ident()?;
            if self.eat_kw("SET") {
                if self.eat_kw("NOT") {
                    self.expect_kw("NULL")?;
                    return Ok(AlterTableAction::AlterColumnSetNotNull(col_name));
                }
                if self.eat_kw("DEFAULT") {
                    let expr = self.parse_expr()?;
                    return Ok(AlterTableAction::AlterColumnSetDefault {
                        name: col_name,
                        expr,
                    });
                }
                if self.eat_kw("DATA") {
                    self.expect_kw("TYPE")?;
                    let (dt, _, p, s, td, char_len) = self.parse_data_type_detailed()?;
                    let using = if self.eat_kw("USING") {
                        Some(self.parse_expr()?)
                    } else {
                        None
                    };
                    return Ok(AlterTableAction::AlterColumnType {
                        name: col_name,
                        data_type: dt,
                        numeric_precision: p,
                        numeric_scale: s,
                        type_display: td,
                        char_max_length: char_len,
                        using,
                    });
                }
            } else if self.eat_kw("DROP") {
                if self.eat_kw("NOT") {
                    self.expect_kw("NULL")?;
                    return Ok(AlterTableAction::AlterColumnDropNotNull(col_name));
                }
                if self.eat_kw("DEFAULT") {
                    return Ok(AlterTableAction::AlterColumnDropDefault(col_name));
                }
            } else if self.eat_kw("TYPE") {
                let (dt, _, p, s, td, char_len) = self.parse_data_type_detailed()?;
                let using = if self.eat_kw("USING") {
                    Some(self.parse_expr()?)
                } else {
                    None
                };
                return Ok(AlterTableAction::AlterColumnType {
                    name: col_name,
                    data_type: dt,
                    numeric_precision: p,
                    numeric_scale: s,
                    type_display: td,
                    char_max_length: char_len,
                    using,
                });
            }
            return Err(SqlError::syntax("unsupported ALTER COLUMN action"));
        }
        if self.eat_kw("RENAME") {
            if self.eat_kw("TO") {
                let new_name = self.parse_ident()?;
                return Ok(AlterTableAction::RenameTable(new_name));
            }
            let _ = self.eat_kw("COLUMN");
            let old = self.parse_ident()?;
            self.expect_kw("TO")?;
            let new = self.parse_ident()?;
            return Ok(AlterTableAction::RenameColumn { old, new });
        }
        Err(SqlError::syntax("unsupported ALTER TABLE action"))
    }

    fn parse_insert(&mut self, with: Vec<Cte>, recursive: bool) -> SqlResult<InsertStmt> {
        self.expect_kw("INTO")?;
        let (schema, table) = self.parse_object_name()?;
        let _ =
            self.parse_optional_alias(&["VALUES", "SELECT", "WITH", "DEFAULT", "ON", "RETURNING"])?;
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
                        row.push(if self.eat_kw("DEFAULT") {
                            Expr::Default
                        } else {
                            self.parse_expr()?
                        });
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
            let mut constraint_name = None;
            let mut target_columns = Vec::new();
            let mut target_where = None;
            if self.eat_kw("ON") {
                self.expect_kw("CONSTRAINT")?;
                constraint_name = Some(self.parse_ident()?);
            } else if matches!(self.peek(), Token::LParen) {
                target_columns = self.parse_ident_list()?;
                if self.eat_kw("WHERE") {
                    target_where = Some(self.parse_expr()?);
                }
            }
            self.expect_kw("DO")?;
            let action = if self.eat_kw("NOTHING") {
                OnConflictAction::DoNothing
            } else {
                self.expect_kw("UPDATE")?;
                if constraint_name.is_none() && target_columns.is_empty() {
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
            Some(OnConflict {
                constraint_name,
                target_columns,
                target_where,
                action,
            })
        } else {
            None
        };

        let returning = if self.eat_kw("RETURNING") {
            self.parse_select_items(false)?
        } else {
            Vec::new()
        };

        Ok(InsertStmt {
            with,
            recursive,
            schema,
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

    fn parse_update(&mut self, with: Vec<Cte>, recursive: bool) -> SqlResult<UpdateStmt> {
        let _ = self.eat_kw("ONLY");
        let (schema, table) = self.parse_object_name()?;
        let alias = self.parse_optional_alias(&["SET"])?;
        self.expect_kw("SET")?;
        let assignments = self.parse_assignments()?;
        let mut from = Vec::new();
        let mut from_joins = Vec::new();
        if self.eat_kw("FROM") {
            from.push(self.parse_table_factor()?);
            loop {
                if let Some(j) = self.try_parse_join()? {
                    from_joins.push(j);
                } else if self.eat(&Token::Comma) {
                    let right = self.parse_table_factor()?;
                    from_joins.push(Join {
                        join_type: JoinType::Cross,
                        right,
                        on: None,
                        using: Vec::new(),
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
        let returning = if self.eat_kw("RETURNING") {
            self.parse_select_items(false)?
        } else {
            Vec::new()
        };
        Ok(UpdateStmt {
            with,
            recursive,
            schema,
            table,
            alias,
            assignments,
            from,
            from_joins,
            where_clause,
            returning,
        })
    }

    fn parse_delete(&mut self, with: Vec<Cte>, recursive: bool) -> SqlResult<DeleteStmt> {
        self.expect_kw("FROM")?;
        let _ = self.eat_kw("ONLY");
        let (schema, table) = self.parse_object_name()?;
        let alias = self.parse_optional_alias(&["USING", "WHERE", "RETURNING"])?;
        let mut using = Vec::new();
        let mut using_joins = Vec::new();
        if self.eat_kw("USING") {
            using.push(self.parse_table_factor()?);
            loop {
                if let Some(j) = self.try_parse_join()? {
                    using_joins.push(j);
                } else if self.eat(&Token::Comma) {
                    let right = self.parse_table_factor()?;
                    using_joins.push(Join {
                        join_type: JoinType::Cross,
                        right,
                        on: None,
                        using: Vec::new(),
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
        let returning = if self.eat_kw("RETURNING") {
            self.parse_select_items(false)?
        } else {
            Vec::new()
        };
        Ok(DeleteStmt {
            with,
            recursive,
            schema,
            table,
            alias,
            using,
            using_joins,
            where_clause,
            returning,
        })
    }

    fn parse_query(&mut self) -> SqlResult<Query> {
        self.nested(Self::parse_query_inner)
    }

    fn parse_query_inner(&mut self) -> SqlResult<Query> {
        let (with, recursive) = self.parse_with_clauses()?;
        self.parse_query_after_with(with, recursive)
    }

    fn parse_query_after_with(&mut self, with: Vec<Cte>, recursive: bool) -> SqlResult<Query> {
        let mut body = self.parse_intersect()?;
        loop {
            let union = self.eat_kw("UNION");
            if !union && !self.eat_kw("EXCEPT") {
                break;
            }
            self.grow()?;
            let all = self.eat_kw("ALL");
            let _ = self.eat_kw("DISTINCT");
            let left = Box::new(body);
            let right = Box::new(self.parse_intersect()?);
            body = if union {
                SetExpr::Union { left, right, all }
            } else {
                SetExpr::Except { left, right, all }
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
            } else if self.eat_kw("FETCH") {
                let _ = self.eat_kw("FIRST") || self.eat_kw("NEXT");
                limit = Some(self.parse_expr()?);
                let _ = self.eat_kw("ROW") || self.eat_kw("ROWS");
                let _ = self.eat_kw("ONLY");
            } else if self.eat_kw("FOR") {
                let mode = if self.eat_kw("UPDATE") {
                    RowLockMode::Update
                } else if self.eat_kw("SHARE") {
                    RowLockMode::Share
                } else if self.eat_kw("NO") {
                    self.expect_kw("KEY")?;
                    self.expect_kw("UPDATE")?;
                    RowLockMode::NoKeyUpdate
                } else {
                    self.expect_kw("KEY")?;
                    self.expect_kw("SHARE")?;
                    RowLockMode::KeyShare
                };
                let mut of_tables = Vec::new();
                if self.eat_kw("OF") {
                    loop {
                        of_tables.push(self.parse_ident()?);
                        if !self.eat(&Token::Comma) {
                            break;
                        }
                    }
                }
                let wait = if self.eat_kw("NOWAIT") {
                    LockWaitPolicy::NoWait
                } else if self.eat_kw("SKIP") {
                    self.expect_kw("LOCKED")?;
                    LockWaitPolicy::SkipLocked
                } else {
                    LockWaitPolicy::Wait
                };
                if locking.is_some() {
                    return Err(SqlError::feature_not_supported(
                        "more than one FOR UPDATE / FOR SHARE clause is not supported",
                    ));
                }
                locking = Some(LockClause {
                    mode,
                    of_tables,
                    wait,
                });
            } else {
                break;
            }
        }

        Ok(Query {
            with,
            recursive,
            body,
            order_by,
            limit,
            offset,
            locking,
            id: QueryId::default(),
        })
    }

    /// `INTERSECT` binds tighter than `UNION` and `EXCEPT`.
    fn parse_intersect(&mut self) -> SqlResult<SetExpr> {
        let mut body = self.parse_set_expr_atom()?;
        while self.eat_kw("INTERSECT") {
            self.grow()?;
            let all = self.eat_kw("ALL");
            let _ = self.eat_kw("DISTINCT");
            body = SetExpr::Intersect {
                left: Box::new(body),
                right: Box::new(self.parse_set_expr_atom()?),
                all,
            };
        }
        Ok(body)
    }

    fn parse_set_expr_atom(&mut self) -> SqlResult<SetExpr> {
        if self.eat(&Token::LParen) {
            let q = self.parse_query()?;
            self.expect(&Token::RParen)?;
            if q.with.is_empty()
                && q.order_by.is_empty()
                && q.limit.is_none()
                && q.offset.is_none()
                && q.locking.is_none()
            {
                return Ok(q.body);
            }
            return Ok(SetExpr::Query(Box::new(q)));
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

        let projection = self.parse_select_items(true)?;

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
                        using: Vec::new(),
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

    fn parse_select_items(&mut self, allow_empty: bool) -> SqlResult<Vec<SelectItem>> {
        let mut items = Vec::new();
        // PostgreSQL allows an empty SELECT target list (e.g., `EXISTS (SELECT FROM tbl WHERE ...)`),
        // but NOT an empty RETURNING list.
        if allow_empty
            && (matches!(self.peek(), Token::RParen | Token::Semi | Token::Eof)
                || self.is_kw("FROM")
                || self.is_kw("WHERE")
                || self.is_kw("GROUP")
                || self.is_kw("HAVING")
                || self.is_kw("WINDOW")
                || self.is_kw("UNION")
                || self.is_kw("INTERSECT")
                || self.is_kw("EXCEPT")
                || self.is_kw("ORDER")
                || self.is_kw("LIMIT")
                || self.is_kw("OFFSET")
                || self.is_kw("FETCH")
                || self.is_kw("FOR"))
        {
            return Ok(items);
        }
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
                            "FROM",
                            "WHERE",
                            "GROUP",
                            "HAVING",
                            "ORDER",
                            "LIMIT",
                            "OFFSET",
                            "UNION",
                            "INTERSECT",
                            "EXCEPT",
                            "ON",
                            "JOIN",
                            "INNER",
                            "LEFT",
                            "RIGHT",
                            "FULL",
                            "CROSS",
                            "INTO",
                            "FOR",
                            "FETCH",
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
        let lateral = self.eat_kw("LATERAL");
        if self.eat(&Token::LParen) {
            if self.is_kw("SELECT") || self.is_kw("WITH") || self.is_kw("VALUES") {
                let query = self.parse_query()?;
                self.expect(&Token::RParen)?;
                let alias = self.parse_optional_alias(&[
                    "WHERE",
                    "GROUP",
                    "HAVING",
                    "ORDER",
                    "LIMIT",
                    "OFFSET",
                    "UNION",
                    "INTERSECT",
                    "EXCEPT",
                    "JOIN",
                    "INNER",
                    "LEFT",
                    "RIGHT",
                    "FULL",
                    "CROSS",
                    "ON",
                    "USING",
                    "FOR",
                    "FETCH",
                    "RETURNING",
                ])?;
                let col_aliases = if alias.is_some() && matches!(self.peek(), Token::LParen) {
                    self.parse_ident_list()?
                } else {
                    Vec::new()
                };
                return Ok(TableFactor::Subquery {
                    query: Box::new(query),
                    alias,
                    col_aliases,
                    lateral,
                });
            }
            // Parenthesized table/join expression: `FROM (tab0 AS cor0 CROSS JOIN tab0 cor1)`
            let first = self.parse_table_factor()?;
            let mut joins = Vec::new();
            loop {
                if let Some(j) = self.try_parse_join()? {
                    joins.push(j);
                } else if self.eat(&Token::Comma) {
                    let right = self.parse_table_factor()?;
                    joins.push(Join {
                        join_type: JoinType::Cross,
                        right,
                        on: None,
                        using: Vec::new(),
                    });
                } else {
                    break;
                }
            }
            self.expect(&Token::RParen)?;
            if joins.is_empty() {
                return Ok(first);
            }
            let synth = Query {
                with: Vec::new(),
                recursive: false,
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
                col_aliases: Vec::new(),
                lateral,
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
                "WHERE",
                "GROUP",
                "HAVING",
                "ORDER",
                "LIMIT",
                "OFFSET",
                "UNION",
                "INTERSECT",
                "EXCEPT",
                "JOIN",
                "INNER",
                "LEFT",
                "RIGHT",
                "FULL",
                "CROSS",
                "ON",
                "USING",
                "FOR",
                "FETCH",
                "RETURNING",
            ])?;
            return Ok(TableFactor::GenerateSeries {
                start,
                stop,
                step,
                alias,
                lateral,
            });
        }
        // Table-valued function: `unnest(arr1 [, arr2 ...]) [WITH ORDINALITY] [AS alias [(c1, c2)]]`
        if name == "unnest" && self.eat(&Token::LParen) {
            let mut exprs = Vec::new();
            if !matches!(self.peek(), Token::RParen) {
                loop {
                    exprs.push(self.parse_expr()?);
                    if !self.eat(&Token::Comma) {
                        break;
                    }
                }
            }
            self.expect(&Token::RParen)?;
            let with_ordinality = if self.eat_kw("WITH") {
                self.expect_kw("ORDINALITY")?;
                true
            } else {
                false
            };
            let alias = self.parse_optional_alias(&[
                "WHERE",
                "GROUP",
                "HAVING",
                "ORDER",
                "LIMIT",
                "OFFSET",
                "UNION",
                "INTERSECT",
                "EXCEPT",
                "JOIN",
                "INNER",
                "LEFT",
                "RIGHT",
                "FULL",
                "CROSS",
                "ON",
                "USING",
                "FOR",
                "FETCH",
                "RETURNING",
            ])?;
            let col_aliases = if alias.is_some() && matches!(self.peek(), Token::LParen) {
                self.parse_ident_list()?
            } else {
                Vec::new()
            };
            return Ok(TableFactor::Unnest {
                exprs,
                with_ordinality,
                alias,
                col_aliases,
                lateral,
            });
        }
        // Generic table-valued function in FROM: e.g. `pg_catalog.pg_partition_ancestors(x) [WITH ORDINALITY] [AS a(c1, c2)]`
        if self.eat(&Token::LParen) {
            let mut args = Vec::new();
            if !matches!(self.peek(), Token::RParen) {
                loop {
                    args.push(self.parse_expr()?);
                    if !self.eat(&Token::Comma) {
                        break;
                    }
                }
            }
            self.expect(&Token::RParen)?;
            let with_ordinality = if self.eat_kw("WITH") {
                self.expect_kw("ORDINALITY")?;
                true
            } else {
                false
            };
            let alias = self.parse_optional_alias(&[
                "WHERE",
                "GROUP",
                "HAVING",
                "ORDER",
                "LIMIT",
                "OFFSET",
                "UNION",
                "INTERSECT",
                "EXCEPT",
                "JOIN",
                "INNER",
                "LEFT",
                "RIGHT",
                "FULL",
                "CROSS",
                "ON",
                "USING",
                "FOR",
                "FETCH",
                "RETURNING",
            ])?;
            let col_aliases = if alias.is_some() && matches!(self.peek(), Token::LParen) {
                self.parse_ident_list()?
            } else {
                Vec::new()
            };
            return Ok(TableFactor::Unnest {
                exprs: vec![Expr::Function {
                    name,
                    args,
                    distinct: false,
                    over: None,
                    filter: None,
                    order_by: Vec::new(),
                }],
                with_ordinality,
                alias,
                col_aliases,
                lateral,
            });
        }
        if matches!(self.peek(), Token::At) {
            return Err(SqlError::feature_not_supported(
                "table@branch is not available in SQL; connect to the other branch instead",
            ));
        }
        // Time travel on this branch's own history: `AS OF '-5m'` (look ahead so `AS alias` still works!)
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
            "INTERSECT",
            "EXCEPT",
            "JOIN",
            "INNER",
            "LEFT",
            "RIGHT",
            "FULL",
            "CROSS",
            "ON",
            "USING",
            "SET",
            "RETURNING",
            "FOR",
            "FETCH",
        ])?;
        Ok(TableFactor::Table {
            schema,
            name,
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
        let mut on = None;
        let mut using = Vec::new();
        if self.eat_kw("ON") {
            on = Some(self.parse_expr()?);
        } else if self.eat_kw("USING") {
            using = self.parse_ident_list()?;
        }
        Ok(Some(Join {
            join_type,
            right,
            on,
            using,
        }))
    }

    fn parse_optional_alias(&mut self, stop_kws: &[&str]) -> SqlResult<Option<String>> {
        if self.eat_kw("AS") {
            return Ok(Some(self.parse_ident()?));
        }
        match self.peek() {
            // Would otherwise turn into an alias and a join without a condition.
            Token::Ident(s) if s.eq_ignore_ascii_case("NATURAL") => {
                Err(SqlError::feature_not_supported(
                    "NATURAL JOIN is not supported: use JOIN ... USING (columns)",
                ))
            }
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
            // Postfix array subscript `expr[idx]`
            if self.eat(&Token::LBracket) {
                let index = self.parse_expr()?;
                self.expect(&Token::RBracket)?;
                lhs = Expr::Subscript {
                    expr: Box::new(lhs),
                    index: Box::new(index),
                };
                continue;
            }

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
                        filter: None,
                        order_by: Vec::new(),
                    };
                } else if tname.eq_ignore_ascii_case("regtype") {
                    let is_array = if self.eat(&Token::LBracket) {
                        self.expect(&Token::RBracket)?;
                        true
                    } else {
                        false
                    };
                    lhs = Expr::Function {
                        name: if is_array {
                            "__kvist_regtype_array".into()
                        } else {
                            "__kvist_regtype".into()
                        },
                        args: vec![lhs],
                        distinct: false,
                        over: None,
                        filter: None,
                        order_by: Vec::new(),
                    };
                } else if tname.eq_ignore_ascii_case("regnamespace") {
                    lhs = Expr::Function {
                        name: "__kvist_regnamespace".into(),
                        args: vec![lhs],
                        distinct: false,
                        over: None,
                        filter: None,
                        order_by: Vec::new(),
                    };
                } else {
                    self.pos = save;
                    let (dt, p, s) = self.parse_data_type()?;
                    lhs = Expr::Cast {
                        expr: Box::new(lhs),
                        data_type: dt,
                        numeric_precision: p,
                        numeric_scale: s,
                    };
                }
                continue;
            }

            // Postfix `IS [NOT] NULL` / `IS [NOT] TRUE|FALSE` / `IS [NOT] DISTINCT FROM expr`
            if min_bp <= 30 && self.eat_kw("IS") {
                let negated = self.eat_kw("NOT");
                if self.eat_kw("NULL") {
                    lhs = Expr::IsNull {
                        expr: Box::new(lhs),
                        negated,
                    };
                    continue;
                } else if self.eat_kw("DISTINCT") {
                    self.expect_kw("FROM")?;
                    let rhs = self.parse_expr_bp(31)?;
                    lhs = Expr::Function {
                        name: if negated {
                            "__kvist_not_distinct_from".into()
                        } else {
                            "__kvist_distinct_from".into()
                        },
                        args: vec![lhs, rhs],
                        distinct: false,
                        over: None,
                        filter: None,
                        order_by: Vec::new(),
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
                        filter: None,
                        order_by: Vec::new(),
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
                        filter: None,
                        order_by: Vec::new(),
                    };
                    continue;
                } else {
                    return Err(SqlError::syntax(
                        "expected NULL, TRUE, FALSE, or DISTINCT FROM after IS",
                    ));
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
                    Token::AtAt => BinaryOp::TsMatch,
                    Token::VecL2 => BinaryOp::VecL2,
                    Token::VecCosine => BinaryOp::VecCosine,
                    Token::VecIp => BinaryOp::VecIp,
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
            // Check for `expr op ANY(...)` / `expr op SOME(...)` / `expr op ALL(...)`
            if (self.is_kw("ANY") || self.is_kw("SOME") || self.is_kw("ALL"))
                && matches!(self.peek_at(1), Token::LParen)
            {
                let is_all = self.eat_kw("ALL");
                if !is_all {
                    self.next();
                }
                self.expect(&Token::LParen)?;
                let right = if self.is_kw("SELECT") || self.is_kw("WITH") {
                    Expr::Subquery(Box::new(self.parse_query()?))
                } else {
                    self.parse_expr()?
                };
                self.expect(&Token::RParen)?;
                lhs = Expr::AnyAll {
                    expr: Box::new(lhs),
                    op,
                    all: is_all,
                    right: Box::new(right),
                };
                continue;
            }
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
            Token::LtAt => Some((BinaryOp::ContainedBy, 30, 31)),
            Token::AmpAmp => Some((BinaryOp::ArrayOverlap, 30, 31)),
            Token::Question => Some((BinaryOp::JsonKeyExists, 30, 31)),
            Token::QuestionPipe => Some((BinaryOp::JsonKeyAny, 30, 31)),
            Token::QuestionAmp => Some((BinaryOp::JsonKeyAll, 30, 31)),
            Token::Concat => Some((BinaryOp::Concat, 40, 41)),
            Token::VecL2 => Some((BinaryOp::VecL2, 42, 43)),
            Token::VecCosine => Some((BinaryOp::VecCosine, 42, 43)),
            Token::VecIp => Some((BinaryOp::VecIp, 42, 43)),
            Token::AtAt => Some((BinaryOp::TsMatch, 30, 31)),
            Token::Plus => Some((BinaryOp::Add, 50, 51)),
            Token::Minus => Some((BinaryOp::Sub, 50, 51)),
            Token::Star => Some((BinaryOp::Mul, 60, 61)),
            Token::Slash => Some((BinaryOp::Div, 60, 61)),
            Token::Percent => Some((BinaryOp::Mod, 60, 61)),
            Token::Amp => Some((BinaryOp::BitAnd, 55, 56)),
            Token::Pipe => Some((BinaryOp::BitOr, 52, 53)),
            Token::Arrow => Some((BinaryOp::JsonGet, 70, 71)),
            Token::DoubleArrow => Some((BinaryOp::JsonGetText, 70, 71)),
            Token::HashArrow => Some((BinaryOp::JsonPath, 70, 71)),
            Token::HashDoubleArrow => Some((BinaryOp::JsonPathText, 70, 71)),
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
        if self.eat(&Token::BangBang) {
            let inner = self.parse_expr_bp(75)?;
            return Ok(Expr::Function {
                name: "tsquery_not".into(),
                args: vec![inner],
                distinct: false,
                over: None,
                filter: None,
                order_by: Vec::new(),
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
                filter: None,
                order_by: Vec::new(),
            });
        }
        if self.eat_kw("CURRENT_DATE") {
            return Ok(Expr::Function {
                name: "current_date".into(),
                args: Vec::new(),
                distinct: false,
                over: None,
                filter: None,
                order_by: Vec::new(),
            });
        }
        if self.eat_kw("CURRENT_SCHEMA") && !matches!(self.peek(), Token::LParen) {
            return Ok(Expr::Function {
                name: "current_schema".into(),
                args: Vec::new(),
                distinct: false,
                over: None,
                filter: None,
                order_by: Vec::new(),
            });
        }
        if (self.eat_kw("CURRENT_USER") || self.eat_kw("SESSION_USER"))
            && !matches!(self.peek(), Token::LParen)
        {
            return Ok(Expr::Function {
                name: "current_user".into(),
                args: Vec::new(),
                distinct: false,
                over: None,
                filter: None,
                order_by: Vec::new(),
            });
        }
        if self.eat_kw("CURRENT_CATALOG") && !matches!(self.peek(), Token::LParen) {
            return Ok(Expr::Function {
                name: "current_database".into(),
                args: Vec::new(),
                distinct: false,
                over: None,
                filter: None,
                order_by: Vec::new(),
            });
        }
        if self.eat_kw("INTERVAL") {
            let spec = self.parse_string_lit()?;
            // Optional trailing SQL unit qualifier: `INTERVAL '30' DAY`
            let iv = if let Token::Ident(u) = self.peek()
                && matches!(
                    u.to_ascii_lowercase().as_str(),
                    "year"
                        | "years"
                        | "month"
                        | "months"
                        | "week"
                        | "weeks"
                        | "day"
                        | "days"
                        | "hour"
                        | "hours"
                        | "minute"
                        | "minutes"
                        | "second"
                        | "seconds"
                ) {
                let unit = self.parse_ident()?;
                crate::interval::PgInterval::parse_with_unit(&spec, &unit)?
            } else {
                crate::interval::PgInterval::parse(&spec)?
            };
            return Ok(Expr::Literal(Value::Interval(iv)));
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
                filter: None,
                order_by: Vec::new(),
            });
        }
        if self.eat_kw("CAST") {
            self.expect(&Token::LParen)?;
            let expr = self.parse_expr()?;
            self.expect_kw("AS")?;
            let (data_type, numeric_precision, numeric_scale) = self.parse_data_type()?;
            self.expect(&Token::RParen)?;
            return Ok(Expr::Cast {
                expr: Box::new(expr),
                data_type,
                numeric_precision,
                numeric_scale,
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
        if self.is_kw("ARRAY") && matches!(self.peek_at(1), Token::LBracket) {
            self.next();
            self.next();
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
        if self.is_kw("ARRAY") && matches!(self.peek_at(1), Token::LParen) {
            self.next();
            self.next();
            let sq = self.parse_query()?;
            self.expect(&Token::RParen)?;
            return Ok(Expr::Function {
                name: "__kvist_array_subquery".into(),
                args: vec![Expr::Subquery(Box::new(sq))],
                distinct: false,
                over: None,
                filter: None,
                order_by: Vec::new(),
            });
        }

        match self.next() {
            Token::IntLit(i) => Ok(Expr::Literal(Value::Int64(i))),
            Token::FloatLit(f) => Ok(Expr::Literal(Value::Float64(f))),
            Token::NumericLit(s) => Ok(Expr::Literal(Value::Numeric(
                crate::numeric::PgNumeric::parse(&s)?,
            ))),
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
                    loop {
                        if self.eat(&Token::Star) {
                            parts.push("*".into());
                            break;
                        }
                        parts.push(self.parse_ident()?);
                        if !self.eat(&Token::Dot) {
                            break;
                        }
                    }
                    if self.eat(&Token::LParen) {
                        let fname = parts.pop().unwrap();
                        return self.parse_function_call(fname);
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

    fn parse_window_frame(&mut self) -> SqlResult<Option<Box<WindowFrame>>> {
        let by_rows = self.eat_kw("ROWS");
        if !by_rows && !self.eat_kw("RANGE") {
            if self.is_kw("GROUPS") {
                return Err(SqlError::feature_not_supported("GROUPS in a window frame"));
            }
            return Ok(None);
        }
        let (start, end) = if self.eat_kw("BETWEEN") {
            let start = self.parse_frame_bound(by_rows)?;
            self.expect_kw("AND")?;
            (start, self.parse_frame_bound(by_rows)?)
        } else {
            (self.parse_frame_bound(by_rows)?, FrameBound::CurrentRow)
        };
        let order = |b: &FrameBound| match b {
            FrameBound::UnboundedPreceding => 0,
            FrameBound::Preceding(_) => 1,
            FrameBound::CurrentRow => 2,
            FrameBound::Following(_) => 3,
            FrameBound::UnboundedFollowing => 4,
        };
        if order(&start) == 4 || order(&end) == 0 || order(&start) > order(&end) {
            return Err(SqlError::Pg {
                code: "42P20",
                message: "window frame ends before it starts".into(),
            });
        }
        if self.is_kw("EXCLUDE") {
            return Err(SqlError::feature_not_supported("EXCLUDE in a window frame"));
        }
        Ok(Some(Box::new(WindowFrame {
            by_rows,
            start,
            end,
        })))
    }

    fn parse_frame_bound(&mut self, by_rows: bool) -> SqlResult<FrameBound> {
        if self.eat_kw("CURRENT") {
            self.expect_kw("ROW")?;
            return Ok(FrameBound::CurrentRow);
        }
        if self.eat_kw("UNBOUNDED") {
            if self.eat_kw("PRECEDING") {
                return Ok(FrameBound::UnboundedPreceding);
            }
            self.expect_kw("FOLLOWING")?;
            return Ok(FrameBound::UnboundedFollowing);
        }
        if !by_rows {
            return Err(SqlError::feature_not_supported(
                "RANGE with an offset in a window frame",
            ));
        }
        let offset = Box::new(self.parse_expr()?);
        if self.eat_kw("PRECEDING") {
            return Ok(FrameBound::Preceding(offset));
        }
        self.expect_kw("FOLLOWING")?;
        Ok(FrameBound::Following(offset))
    }

    fn parse_function_call(&mut self, name: String) -> SqlResult<Expr> {
        let mut distinct = false;
        let mut args = Vec::new();
        let mut order_by = Vec::new();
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
                if self.eat_kw("ORDER") {
                    self.expect_kw("BY")?;
                    order_by = self.parse_order_by_list()?;
                    break;
                }
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
            self.expect(&Token::RParen)?;
        }

        let filter = if self.eat_kw("FILTER") {
            self.expect(&Token::LParen)?;
            self.expect_kw("WHERE")?;
            let f = self.parse_expr()?;
            self.expect(&Token::RParen)?;
            Some(Box::new(f))
        } else {
            None
        };

        let over = if self.eat_kw("OVER") {
            self.expect(&Token::LParen)?;
            let mut partition_by = Vec::new();
            let mut win_order_by = Vec::new();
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
                win_order_by = self.parse_order_by_list()?;
            }
            let frame = self.parse_window_frame()?;
            self.expect(&Token::RParen)?;
            Some(WindowSpec {
                partition_by,
                order_by: win_order_by,
                frame,
            })
        } else {
            None
        };

        Ok(Expr::Function {
            name,
            args,
            distinct,
            over,
            filter,
            order_by,
        })
    }
}
