//! Parses the body of a function. The SQL in it goes to the SQL parser right away, so mistakes are
//! found when the function is created.

use std::ops::Range;

use super::ast::*;
use super::bind::{Named, OnConflict, Reference, Scope, Scopes, Sql, SqlKind, sql_text};
use super::conditions::{intern_state, is_state, state_of, states_of};
use super::lexer::{Tok, Token, tokenize};
use crate::ast::{Expr, SelectItem, SetExpr, Statement};
use crate::error::{SqlError, SqlResult};
use crate::parser::parse_one;
use crate::types::DataType;

/// How deeply statements may be nested. Unoptimized builds use much more stack per level.
const MAX_NESTING: usize = if cfg!(debug_assertions) { 50 } else { 100 };

/// Words that can't be the name of a variable without quotes.
const RESERVED: &[&str] = &[
    "all", "begin", "by", "case", "declare", "else", "end", "execute", "for", "foreach", "from",
    "if", "in", "into", "loop", "not", "null", "or", "strict", "then", "to", "using", "when",
    "while",
];

/// Parse the body of a function, which is what is in between the `$$`.
pub fn parse_function(signature: Signature, body: &str) -> SqlResult<Function> {
    let name = signature.name.clone();
    let failed = |offset: usize, e: SqlError| {
        let line = line_at(body, offset);
        e.in_context(|context| {
            let place = format!("compilation of PL/pgSQL function \"{name}\" near line {line}");
            *context = Some(match context.take() {
                Some(inner) => format!("{inner}\n{place}"),
                None => place,
            });
        })
    };
    let tokens = tokenize(body).map_err(|(offset, e)| failed(offset, e))?;
    let mut parser = Parser::new(body, tokens, &signature);
    let result = parser.function(signature);
    result.map_err(|e| {
        let at = &parser.tokens[parser.pos.min(parser.tokens.len() - 1)];
        failed(at.span.start, e)
    })
}

/// The same for a function in `LANGUAGE sql`. Its body is a list of statements.
pub fn parse_sql_function(signature: Signature, body: &str) -> SqlResult<Function> {
    let name = signature.name.clone();
    let failed = |e: SqlError| {
        e.in_context(|context| {
            let place = format!("SQL function \"{name}\"");
            *context = Some(match context.take() {
                Some(inner) => format!("{inner}\n{place}"),
                None => place,
            });
        })
    };
    let tokens = tokenize(body).map_err(|(_, e)| failed(e))?;
    let mut parser = Parser::new(body, tokens, &signature);
    parser.sql_function(signature).map_err(failed)
}

/// Parse the code of a `DO` block.
pub fn parse_do_block(code: &str) -> SqlResult<Function> {
    let signature = Signature {
        name: "inline_code_block".into(),
        args: Vec::new(),
        returns: Returns::Void,
    };
    let mut function = parse_function(signature, code)?;
    function.signature = function.name.clone();
    Ok(function)
}

/// Parse a type as it can be written for an argument or variable, like `numeric(10, 2)[]` or
/// `users%ROWTYPE`.
pub fn parse_type(text: &str) -> SqlResult<TypeSpec> {
    let tokens = tokenize(text).map_err(|(_, e)| e)?;
    type_spec(text, &tokens[..tokens.len() - 1], &Scopes::default(), &[])
}

fn line_at(src: &str, offset: usize) -> usize {
    1 + src[..offset].bytes().filter(|b| *b == b'\n').count()
}

struct Parser<'a> {
    src: &'a str,
    tokens: Vec<Token>,
    pos: usize,
    scopes: Scopes,
    variables: Vec<Variable>,
    /// Those of the blocks and loops around the current statement, innermost last.
    labels: Vec<Label>,
    sql_count: usize,
    nesting: usize,
    returns: Returns,
    has_outputs: bool,
}

struct Label {
    name: Option<String>,
    is_loop: bool,
}

impl<'a> Parser<'a> {
    fn new(src: &'a str, tokens: Vec<Token>, signature: &Signature) -> Self {
        Self {
            src,
            tokens,
            pos: 0,
            scopes: Scopes::default(),
            variables: Vec::new(),
            labels: Vec::new(),
            sql_count: 0,
            nesting: 0,
            returns: signature.returns.clone(),
            has_outputs: false,
        }
    }
}

impl Parser<'_> {
    // ---- Tokens

    fn tok(&self) -> &Tok {
        self.peek(0)
    }

    fn peek(&self, offset: usize) -> &Tok {
        let last = self.tokens.len() - 1;
        &self.tokens[(self.pos + offset).min(last)].tok
    }

    fn text(&self, index: usize) -> &str {
        &self.src[self.tokens[index].span.clone()]
    }

    fn line(&self) -> usize {
        line_at(self.src, self.tokens[self.pos].span.start)
    }

    fn advance(&mut self) {
        self.pos = (self.pos + 1).min(self.tokens.len() - 1);
    }

    fn is_word(&self, word: &str) -> bool {
        matches!(self.tok(), Tok::Word(w) if w == word)
    }

    fn eat_word(&mut self, word: &str) -> bool {
        let found = self.is_word(word);
        if found {
            self.advance();
        }
        found
    }

    fn expect_word(&mut self, word: &str) -> SqlResult<()> {
        match self.eat_word(word) {
            true => Ok(()),
            false => Err(self.unexpected()),
        }
    }

    fn eat(&mut self, c: char) -> bool {
        let found = *self.tok() == Tok::Punct(c);
        if found {
            self.advance();
        }
        found
    }

    fn expect(&mut self, c: char) -> SqlResult<()> {
        match self.eat(c) {
            true => Ok(()),
            false => Err(self.unexpected()),
        }
    }

    fn is_op(&self, offset: usize, op: &str) -> bool {
        *self.peek(offset) == Tok::Op && self.text(self.pos + offset) == op
    }

    /// `:=` or `=`
    fn eat_assign(&mut self) -> bool {
        let found = *self.tok() == Tok::Assign || self.is_op(0, "=");
        if found {
            self.advance();
        }
        found
    }

    fn unexpected(&self) -> SqlError {
        SqlError::syntax(match self.tok() {
            Tok::Eof => "syntax error at end of input".to_string(),
            _ => format!("syntax error at or near \"{}\"", self.text(self.pos)),
        })
    }

    /// Any name, also one that is a keyword.
    fn name(&mut self) -> SqlResult<String> {
        let (Tok::Word(name) | Tok::Quoted(name)) = self.tok() else {
            return Err(self.unexpected());
        };
        let name = name.clone();
        self.advance();
        Ok(name)
    }

    fn string(&mut self) -> SqlResult<String> {
        if *self.tok() != Tok::Str {
            return Err(self.unexpected());
        }
        let literal = crate::lexer::tokenize(self.text(self.pos))?;
        let Some(crate::lexer::Token::StringLit(s)) = literal.into_iter().next() else {
            return Err(self.unexpected());
        };
        self.advance();
        Ok(s)
    }

    // ---- SQL in between

    /// Skip to one of `words` or `puncts`, but not in parentheses or in a `CASE ... END`. The
    /// caller finds out which one it is.
    fn skip_until(&mut self, words: &[&str], puncts: &[char]) -> SqlResult<Range<usize>> {
        let start = self.pos;
        let mut brackets = Vec::new();
        let mut cases = 0usize;
        loop {
            let after_dot = self.pos > start && self.tokens[self.pos - 1].tok == Tok::Punct('.');
            match self.tok() {
                Tok::Eof => return Err(self.missing_end(words)),
                Tok::Word(_) if after_dot => {}
                Tok::Word(w)
                    if brackets.is_empty() && cases == 0 && words.contains(&w.as_str()) =>
                {
                    break;
                }
                Tok::Word(w) if w == "case" => cases += 1,
                Tok::Word(w) if w == "end" => cases = cases.saturating_sub(1),
                Tok::Punct(c) if brackets.is_empty() && cases == 0 && puncts.contains(c) => break,
                Tok::Punct(';') if !brackets.is_empty() => {
                    return Err(SqlError::syntax("mismatched parentheses"));
                }
                Tok::Punct(';') => return Err(self.missing_end(words)),
                Tok::Punct('(') => brackets.push(')'),
                Tok::Punct('[') => brackets.push(']'),
                Tok::Punct(c @ (')' | ']')) if brackets.pop() != Some(*c) => {
                    return Err(SqlError::syntax("mismatched parentheses"));
                }
                _ => {}
            }
            self.advance();
        }
        Ok(start..self.pos)
    }

    fn missing_end(&self, words: &[&str]) -> SqlError {
        match words.first() {
            Some(word) => SqlError::syntax(format!(
                "missing \"{}\" at end of SQL expression",
                word.to_uppercase()
            )),
            None => self.unexpected(),
        }
    }

    fn source(&self, tokens: Range<usize>) -> String {
        let is_variable = |name: &str| self.scopes.resolve(&[name.to_string()]).is_some();
        sql_text(self.src, &self.tokens[tokens], is_variable)
    }

    fn sql(&mut self, source: String, kind: SqlKind) -> SqlResult<Sql> {
        self.sql_count += 1;
        Sql::new(self.sql_count, source, kind, &self.scopes)
    }

    fn expression(&mut self, tokens: Range<usize>) -> SqlResult<Sql> {
        if tokens.is_empty() {
            return Err(SqlError::syntax(format!(
                "missing expression at or near \"{}\"",
                self.text(self.pos)
            )));
        }
        let source = format!("SELECT {}", self.source(tokens));
        self.sql(source, SqlKind::Expression)
    }

    fn expression_until(&mut self, words: &[&str], puncts: &[char]) -> SqlResult<Sql> {
        let tokens = self.skip_until(words, puncts)?;
        self.expression(tokens)
    }

    /// The expression before a keyword, which is skipped too.
    fn expression_before(&mut self, word: &str) -> SqlResult<Sql> {
        let sql = self.expression_until(&[word], &[])?;
        self.advance();
        Ok(sql)
    }

    /// The rest of a statement, with the semicolon.
    fn last_expression(&mut self) -> SqlResult<Sql> {
        let sql = self.expression_until(&[], &[';'])?;
        self.advance();
        Ok(sql)
    }

    // ---- Variables

    fn add_variable(&mut self, name: &str, ty: TypeSpec) -> usize {
        self.variables.push(Variable {
            name: name.to_string(),
            ty,
            constant: false,
            not_null: false,
        });
        self.variables.len() - 1
    }

    /// Make a variable known by `name` from here on. Fails if there is one in the same block.
    fn give_name(&mut self, name: &str, variable: usize) -> SqlResult<()> {
        let named = Named {
            variable,
            maybe_record: match &self.variables[variable].ty {
                TypeSpec::Record | TypeSpec::RowOf { .. } => true,
                TypeSpec::Scalar(ty) => ty.name.is_some(),
                TypeSpec::ColumnOf { .. } => false,
            },
        };
        let level = self.scopes.levels.last_mut().expect("in a block");
        match level.names.insert(name.to_string(), named) {
            None => Ok(()),
            Some(_) => Err(SqlError::syntax(format!(
                "duplicate declaration at or near \"{name}\""
            ))),
        }
    }

    fn declare(&mut self, name: &str, ty: impl Into<TypeSpec>) -> SqlResult<usize> {
        let variable = self.add_variable(name, ty.into());
        self.give_name(name, variable)?;
        Ok(variable)
    }

    fn push_scope(&mut self, label: Option<String>) {
        self.scopes.levels.push(Scope {
            label,
            ..Scope::default()
        });
    }

    /// Something to assign to, without the subscripts.
    fn place(&mut self) -> SqlResult<Place> {
        let start = self.pos;
        let mut parts = vec![match self.tok() {
            Tok::Param(n) => format!("${n}"),
            Tok::Word(w) if RESERVED.contains(&w.as_str()) => return Err(self.unexpected()),
            Tok::Word(w) | Tok::Quoted(w) => w.clone(),
            _ => return Err(self.unexpected()),
        }];
        self.advance();
        while self.eat('.') {
            parts.push(self.name()?);
        }
        let (variable, field) = match self.scopes.resolve(&parts) {
            Some(Reference::Whole(variable)) => (variable, None),
            Some(Reference::Field(variable, field)) => (variable, Some(field)),
            Some(Reference::IsNull(..)) | None => {
                self.pos = start;
                let name = parts.join(".");
                return Err(SqlError::syntax(format!(
                    "\"{name}\" is not a known variable"
                )));
            }
        };
        let known = &self.variables[variable];
        if known.constant {
            return Err(SqlError::Pg {
                code: "22005",
                message: format!("variable \"{}\" is declared CONSTANT", known.name),
            });
        }
        Ok(Place {
            variable,
            field,
            subscripts: Vec::new(),
        })
    }

    /// The variables that take a row.
    fn target(&mut self) -> SqlResult<Target> {
        let mut places = vec![self.place()?];
        while self.eat(',') {
            places.push(self.place()?);
        }
        let is_record = |p: &Place| {
            let ty = &self.variables[p.variable].ty;
            p.field.is_none() && matches!(ty, TypeSpec::Record | TypeSpec::RowOf { .. })
        };
        if places.len() > 1 && places.iter().any(is_record) {
            return Err(SqlError::syntax(
                "record variable cannot be part of multiple-item INTO list",
            ));
        }
        Ok(places)
    }

    // ---- Functions and blocks

    fn function(&mut self, signature: Signature) -> SqlResult<Function> {
        self.options()?;
        self.push_scope(Some(signature.name.clone()));
        let (mut inputs, mut outputs) = (Vec::new(), Vec::new());
        for (i, arg) in signature.args.iter().enumerate() {
            let position = format!("${}", i + 1);
            let name = arg.name.as_deref().unwrap_or(&position);
            let variable = self.add_variable(name, arg.ty.clone());
            self.give_name(&position, variable)?;
            if let Some(name) = &arg.name {
                self.give_name(name, variable)?;
            }
            if matches!(arg.mode, ArgumentMode::In | ArgumentMode::InOut) {
                inputs.push(variable);
            }
            if arg.mode != ArgumentMode::In {
                outputs.push(variable);
            }
        }
        self.has_outputs = !outputs.is_empty();
        let found = self.add_variable("found", DataType::Bool.into());
        // This hides an argument with the same name.
        let _ = self.give_name("found", found);
        let trigger = match signature.returns {
            Returns::Trigger => Some(self.trigger_variables()?),
            _ => None,
        };
        let label = self.label()?;
        let body = self.block(label)?;
        self.eat(';');
        if *self.tok() != Tok::Eof {
            return Err(self.unexpected());
        }
        let types: Vec<_> = (inputs.iter())
            .map(|v| describe_type(&self.variables[*v].ty))
            .collect();
        Ok(Function {
            signature: format!("{}({})", signature.name, types.join(",")),
            name: signature.name,
            returns: signature.returns,
            is_sql: false,
            variables: std::mem::take(&mut self.variables),
            inputs,
            outputs,
            found,
            trigger,
            body,
        })
    }

    fn sql_function(&mut self, signature: Signature) -> SqlResult<Function> {
        // As in PostgreSQL, a column comes before an argument with the same name, and only `$1` is
        // sure to be the argument.
        self.scopes.on_conflict = OnConflict::UseColumn;
        self.push_scope(Some(signature.name.clone()));
        let (mut inputs, mut outputs) = (Vec::new(), Vec::new());
        for arg in &signature.args {
            let position = format!("${}", inputs.len() + 1);
            let name = arg.name.as_deref().unwrap_or(&position);
            let variable = self.add_variable(name, arg.ty.clone());
            if matches!(arg.mode, ArgumentMode::In | ArgumentMode::InOut) {
                self.give_name(&position, variable)?;
                if let Some(name) = &arg.name {
                    self.give_name(name, variable)?;
                }
                inputs.push(variable);
            }
            if arg.mode != ArgumentMode::In {
                outputs.push(variable);
            }
        }
        let found = self.add_variable("found", DataType::Bool.into());
        let mut commands = Vec::new();
        while *self.tok() != Tok::Eof {
            let start = self.pos;
            let mut depth = 0usize;
            loop {
                match self.tok() {
                    Tok::Eof => break,
                    Tok::Punct(';') if depth == 0 => break,
                    Tok::Punct('(') => depth += 1,
                    Tok::Punct(')') => depth = depth.saturating_sub(1),
                    _ => {}
                }
                self.advance();
            }
            if self.pos > start {
                commands.push(start..self.pos);
            }
            self.eat(';');
        }
        // Then only the value of the last one matters, which can be faster.
        let is_value = matches!(signature.returns, Returns::One(_)) && outputs.len() < 2;
        let is_void = matches!(signature.returns, Returns::Void) && outputs.is_empty();
        let mut body = Vec::with_capacity(commands.len());
        let count = commands.len();
        for (i, tokens) in commands.into_iter().enumerate() {
            let is_last = i + 1 == count;
            let kind = match is_last && is_value {
                true => SqlKind::Expression,
                false => SqlKind::Command,
            };
            let source = self.source(tokens);
            let command = self.sql(source, kind)?;
            if is_last && !is_void && !command.gives_rows() {
                body.clear();
                break;
            }
            body.push(Stmt {
                line: i + 1,
                kind: StmtKind::SqlStep { command, is_last },
            });
        }
        if body.is_empty() && !is_void {
            return Err(SqlError::Pg {
                code: "42P13",
                message: "return type mismatch in function: it has no result".into(),
            }
            .with_detail(
                "Function's final statement must be SELECT or INSERT/UPDATE/DELETE RETURNING.",
            ));
        }
        Ok(Function {
            signature: signature.name.clone(),
            name: signature.name,
            returns: signature.returns,
            is_sql: true,
            variables: std::mem::take(&mut self.variables),
            inputs,
            outputs,
            found,
            trigger: None,
            body: Block {
                label: None,
                declarations: Vec::new(),
                body,
                exceptions: None,
            },
        })
    }

    fn trigger_variables(&mut self) -> SqlResult<TriggerVariables> {
        let texts = TypeSpec::from(DataType::Array(Box::new(DataType::Text)));
        let vars = TriggerVariables {
            new: self.declare("new", TypeSpec::Record)?,
            old: self.declare("old", TypeSpec::Record)?,
            op: self.declare("tg_op", DataType::Text)?,
            when: self.declare("tg_when", DataType::Text)?,
            level: self.declare("tg_level", DataType::Text)?,
            name: self.declare("tg_name", DataType::Text)?,
            relid: self.declare("tg_relid", DataType::Int8)?,
            table_name: self.declare("tg_table_name", DataType::Text)?,
            relname: self.declare("tg_relname", DataType::Text)?,
            table_schema: self.declare("tg_table_schema", DataType::Text)?,
            nargs: self.declare("tg_nargs", DataType::Int4)?,
            argv: self.declare("tg_argv", texts)?,
        };
        self.variables[vars.old].constant = true;
        self.scopes.argv = Some(vars.argv);
        Ok(vars)
    }

    /// `#variable_conflict use_column` and the like, before the first block.
    fn options(&mut self) -> SqlResult<()> {
        while self.is_op(0, "#") {
            self.advance();
            let (option, value) = (self.name()?, self.name()?);
            match (option.as_str(), value.as_str()) {
                ("variable_conflict", "error") => self.scopes.on_conflict = OnConflict::Error,
                ("variable_conflict", "use_variable") => {
                    self.scopes.on_conflict = OnConflict::UseVariable;
                }
                ("variable_conflict", "use_column") => {
                    self.scopes.on_conflict = OnConflict::UseColumn;
                }
                // Only for debugging.
                ("option", "dump") | ("print_strict_params", "on" | "off") => {}
                _ => {
                    self.pos -= 1;
                    return Err(self.unexpected());
                }
            }
        }
        Ok(())
    }

    /// `<<name>>`, if there is one.
    fn label(&mut self) -> SqlResult<Option<String>> {
        if !self.is_op(0, "<<") {
            return Ok(None);
        }
        self.advance();
        let name = self.name()?;
        if !self.is_op(0, ">>") {
            return Err(self.unexpected());
        }
        self.advance();
        Ok(Some(name))
    }

    /// The label may be repeated after `END` or `END LOOP`.
    fn end_label(&mut self, label: Option<&String>) -> SqlResult<()> {
        if !matches!(self.tok(), Tok::Word(_) | Tok::Quoted(_)) {
            return Ok(());
        }
        let end = self.name()?;
        match label {
            Some(label) if *label == end => Ok(()),
            Some(label) => Err(SqlError::syntax(format!(
                "end label \"{end}\" differs from block's label \"{label}\""
            ))),
            None => Err(SqlError::syntax(format!(
                "end label \"{end}\" specified for unlabeled block"
            ))),
        }
    }

    /// From `DECLARE` or `BEGIN` to `END`, without the semicolon after that.
    fn block(&mut self, label: Option<String>) -> SqlResult<Block> {
        self.push_scope(label.clone());
        let mut declarations = Vec::new();
        if self.eat_word("declare") {
            while !self.is_word("begin") {
                if !self.eat_word("declare") {
                    declarations.extend(self.declaration()?);
                }
            }
        }
        self.expect_word("begin")?;
        self.labels.push(Label {
            name: label.clone(),
            is_loop: false,
        });
        let body = self.statements()?;
        let exceptions = match self.eat_word("exception") {
            true => Some(self.exceptions()?),
            false => None,
        };
        self.labels.pop();
        self.scopes.levels.pop();
        self.expect_word("end")?;
        self.end_label(label.as_ref())?;
        Ok(Block {
            label,
            declarations,
            body,
            exceptions,
        })
    }

    fn declaration(&mut self) -> SqlResult<Option<Declaration>> {
        let line = self.line();
        if matches!(self.tok(), Tok::Word(w) if RESERVED.contains(&w.as_str())) {
            return Err(self.unexpected());
        }
        let name = self.name()?;
        if self.eat_word("alias") {
            self.expect_word("for")?;
            let other = match self.tok() {
                Tok::Param(n) => {
                    let name = format!("${n}");
                    self.advance();
                    name
                }
                _ => self.name()?,
            };
            let Some(Reference::Whole(variable)) =
                self.scopes.resolve(std::slice::from_ref(&other))
            else {
                self.pos -= 1;
                return Err(SqlError::Pg {
                    code: "42704",
                    message: format!("variable \"{other}\" does not exist"),
                });
            };
            self.give_name(&name, variable)?;
            self.expect(';')?;
            return Ok(None);
        }
        if ["cursor", "no", "scroll"].iter().any(|w| self.is_word(w)) {
            return Err(no_cursors());
        }
        let constant = self.eat_word("constant");
        let words = ["not", "default", "collate"];
        let start = self.pos;
        while !matches!(self.tok(), Tok::Eof | Tok::Assign | Tok::Punct(';'))
            && !self.is_op(0, "=")
            && !words.iter().any(|w| self.is_word(w))
        {
            self.advance();
        }
        if start == self.pos {
            return Err(SqlError::syntax(format!(
                "missing data type declaration at or near \"{}\"",
                self.text(self.pos)
            )));
        }
        let ty = &self.tokens[start..self.pos];
        let ty = type_spec(self.src, ty, &self.scopes, &self.variables)?;
        if self.is_word("collate") {
            return Err(SqlError::feature_not_supported(
                "COLLATE for a PL/pgSQL variable",
            ));
        }
        let not_null = self.eat_word("not");
        if not_null {
            self.expect_word("null")?;
        }
        let default = match self.eat_assign() || self.eat_word("default") {
            true => Some(self.expression_until(&[], &[';'])?),
            false => None,
        };
        self.expect(';')?;
        if not_null && default.is_none() {
            return Err(SqlError::Pg {
                code: "22004",
                message: format!(
                    "variable \"{name}\" must have a default value, since it's declared NOT NULL"
                ),
            });
        }
        let variable = self.declare(&name, ty)?;
        self.variables[variable].constant = constant;
        self.variables[variable].not_null = not_null;
        Ok(Some(Declaration {
            variable,
            default,
            line,
        }))
    }

    fn exceptions(&mut self) -> SqlResult<Exceptions> {
        self.push_scope(None);
        let sqlstate = self.declare("sqlstate", DataType::Text)?;
        let sqlerrm = self.declare("sqlerrm", DataType::Text)?;
        for variable in [sqlstate, sqlerrm] {
            self.variables[variable].constant = true;
        }
        let mut handlers = Vec::new();
        while self.eat_word("when") {
            let mut conditions = self.conditions()?;
            while self.eat_word("or") {
                conditions.extend(self.conditions()?);
            }
            self.expect_word("then")?;
            let body = self.statements()?;
            handlers.push(Handler { conditions, body });
        }
        self.scopes.levels.pop();
        match handlers.is_empty() {
            true => Err(self.unexpected()),
            false => Ok(Exceptions {
                sqlstate,
                sqlerrm,
                handlers,
            }),
        }
    }

    /// One name, which may stand for several codes.
    fn conditions(&mut self) -> SqlResult<Vec<Condition>> {
        if self.eat_word("sqlstate") {
            return Ok(vec![Condition::State(self.state()?.into())]);
        }
        let name = self.name()?;
        if name == "others" {
            return Ok(vec![Condition::Others]);
        }
        let states = states_of(&name);
        match states.is_empty() {
            true => {
                self.pos -= 1;
                Err(unknown_condition(&name))
            }
            false => Ok(states
                .iter()
                .map(|s| Condition::State((*s).into()))
                .collect()),
        }
    }

    /// The string after `SQLSTATE`.
    fn state(&mut self) -> SqlResult<&'static str> {
        let literal = self.text(self.pos).to_string();
        let state = self.string()?;
        match is_state(&state) {
            true => intern_state(&state),
            false => Err(SqlError::syntax(format!(
                "invalid SQLSTATE code at or near \"{literal}\""
            ))),
        }
    }

    // ---- Statements

    /// Until a word that ends them. The caller checks if it is the right one.
    fn statements(&mut self) -> SqlResult<Vec<Stmt>> {
        const ENDS: &[&str] = &["end", "else", "elsif", "elseif", "when", "exception"];
        self.nesting += 1;
        if self.nesting > MAX_NESTING {
            return Err(SqlError::too_complex());
        }
        let mut stmts = Vec::new();
        while !matches!(self.tok(), Tok::Word(w) if ENDS.contains(&w.as_str())) {
            let line = self.line();
            let kind = self.statement()?;
            stmts.push(Stmt { line, kind });
        }
        self.nesting -= 1;
        Ok(stmts)
    }

    fn statement(&mut self) -> SqlResult<StmtKind> {
        if self.is_assignment() {
            return self.assignment();
        }
        if let Some(label) = self.label()? {
            return self.labeled(Some(label));
        }
        let Tok::Word(word) = self.tok() else {
            // A query may start with a parenthesis.
            return match self.tok() {
                Tok::Punct('(') => self.command(),
                _ => Err(self.unexpected()),
            };
        };
        match word.as_str() {
            "declare" | "begin" | "loop" | "while" | "for" | "foreach" => {
                return self.labeled(None);
            }
            "if" => {
                self.advance();
                return self.if_stmt();
            }
            "case" => {
                self.advance();
                return self.case_stmt();
            }
            _ => {}
        }
        self.simple_statement()
    }

    /// A statement that contains no others. This is apart from `statement` because that one calls
    /// itself, so it should not need much stack.
    #[inline(never)]
    fn simple_statement(&mut self) -> SqlResult<StmtKind> {
        let Tok::Word(word) = self.tok().clone() else {
            return Err(self.unexpected());
        };
        match word.as_str() {
            "null" | "exit" | "continue" | "return" | "raise" | "assert" | "perform"
            | "execute" | "get" => self.advance(),
            "open" | "fetch" | "move" | "close" => return Err(no_cursors()),
            _ => return self.command(),
        }
        match word.as_str() {
            "null" => {
                self.expect(';')?;
                Ok(StmtKind::Null)
            }
            "exit" => Ok(StmtKind::Exit(self.jump(false)?)),
            "continue" => Ok(StmtKind::Continue(self.jump(true)?)),
            "return" => self.return_stmt(),
            "raise" => self.raise(),
            "assert" => {
                let condition = self.expression_until(&[], &[',', ';'])?;
                let message = match self.eat(',') {
                    true => Some(self.expression_until(&[], &[';'])?),
                    false => None,
                };
                self.expect(';')?;
                Ok(StmtKind::Assert { condition, message })
            }
            "perform" => {
                let tokens = self.skip_until(&[], &[';'])?;
                if tokens.is_empty() {
                    return Err(self.unexpected());
                }
                let source = format!("SELECT {}", self.source(tokens));
                self.expect(';')?;
                Ok(StmtKind::Perform(self.sql(source, SqlKind::Command)?))
            }
            "execute" => {
                let (command, into) = self.dynamic(&[])?;
                self.expect(';')?;
                Ok(StmtKind::Dynamic { command, into })
            }
            _ => self.get_diagnostics(),
        }
    }

    /// Whether a statement starts like `x :=`, `x =`, `x[` or `a.b =`. No other one does, so names
    /// that are keywords elsewhere are fine.
    fn is_assignment(&self) -> bool {
        if !matches!(self.tok(), Tok::Word(_) | Tok::Quoted(_) | Tok::Param(_)) {
            return false;
        }
        let mut next = 1;
        while *self.peek(next) == Tok::Punct('.') {
            next += 2;
        }
        matches!(self.peek(next), Tok::Assign | Tok::Punct('[')) || self.is_op(next, "=")
    }

    fn assignment(&mut self) -> SqlResult<StmtKind> {
        let mut target = self.place()?;
        while self.eat('[') {
            let tokens = self.skip_until(&[], &[']', ':'])?;
            if *self.tok() == Tok::Punct(':') {
                return Err(SqlError::feature_not_supported(
                    "assignment to a slice of an array",
                ));
            }
            target.subscripts.push(self.expression(tokens)?);
            self.advance();
        }
        if !self.eat_assign() {
            return Err(self.unexpected());
        }
        let value = self.last_expression()?;
        Ok(StmtKind::Assign { target, value })
    }

    fn labeled(&mut self, label: Option<String>) -> SqlResult<StmtKind> {
        if self.is_word("declare") || self.is_word("begin") {
            let block = self.block(label)?;
            self.expect(';')?;
            return Ok(StmtKind::Block(Box::new(block)));
        }
        let Tok::Word(word) = self.tok().clone() else {
            return Err(self.unexpected());
        };
        // Its variable is only known in the loop.
        self.push_scope(label.clone());
        let kind = match word.as_str() {
            "loop" => StmtKind::Loop(self.repeat(label)?),
            "while" => {
                self.advance();
                let condition = self.expression_until(&["loop"], &[])?;
                let repeat = self.repeat(label)?;
                StmtKind::While { condition, repeat }
            }
            "for" => {
                self.advance();
                self.for_stmt(label)?
            }
            "foreach" => {
                self.advance();
                self.foreach(label)?
            }
            _ => return Err(self.unexpected()),
        };
        self.scopes.levels.pop();
        Ok(kind)
    }

    /// `LOOP ... END LOOP;`
    fn repeat(&mut self, label: Option<String>) -> SqlResult<Loop> {
        self.expect_word("loop")?;
        self.labels.push(Label {
            name: label.clone(),
            is_loop: true,
        });
        let body = self.statements()?;
        self.labels.pop();
        self.expect_word("end")?;
        self.expect_word("loop")?;
        self.end_label(label.as_ref())?;
        self.expect(';')?;
        Ok(Loop { label, body })
    }

    fn for_stmt(&mut self, label: Option<String>) -> SqlResult<StmtKind> {
        let names = self.skip_until(&["in"], &[])?;
        self.advance();
        if self.eat_word("execute") {
            let after = self.pos;
            let target = self.loop_target(names)?;
            self.pos = after;
            let (command, _) = self.dynamic(&["loop"])?;
            return Ok(StmtKind::ForQuery {
                target,
                query: Query::Dynamic(command),
                repeat: self.repeat(label)?,
            });
        }
        let start = self.pos;
        let tokens = self.skip_until(&["loop"], &[])?;
        let end = self.pos;
        let mut depth = 0;
        let range = tokens.clone().find(|i| {
            match self.tokens[*i].tok {
                Tok::Punct('(' | '[') => depth += 1,
                Tok::Punct(')' | ']') => depth -= 1,
                _ => {}
            }
            depth == 0 && self.tokens[*i].tok == Tok::DotDot
        });
        let Some(dots) = range else {
            let target = self.loop_target(names)?;
            self.pos = start;
            const QUERIES: &[&str] = &["select", "with", "values", "insert", "update", "delete"];
            // Anything else would be the name of a cursor.
            if matches!(self.peek(0), Tok::Word(w) if !QUERIES.contains(&w.as_str())) {
                return Err(no_cursors());
            }
            let query = self.source(tokens);
            let query = Query::Static(self.sql(query, SqlKind::Command)?);
            self.pos = end;
            return Ok(StmtKind::ForQuery {
                target,
                query,
                repeat: self.repeat(label)?,
            });
        };
        if names.len() != 1 {
            return Err(SqlError::syntax(
                "integer FOR loop must have only one target variable",
            ));
        }
        self.pos = names.start;
        let name = self.name()?;
        self.pos = start;
        let reverse = self.eat_word("reverse");
        let from = self.expression(self.pos..dots)?;
        self.pos = dots + 1;
        let to = self.expression_until(&["loop", "by"], &[])?;
        let step = match self.eat_word("by") {
            true => Some(self.expression_until(&["loop"], &[])?),
            false => None,
        };
        let variable = self.declare(&name, DataType::Int4)?;
        Ok(StmtKind::ForRange(Box::new(ForRange {
            variable,
            reverse,
            from,
            to,
            step,
            repeat: self.repeat(label)?,
        })))
    }

    fn loop_target(&mut self, names: Range<usize>) -> SqlResult<Target> {
        self.pos = names.start;
        let target = self.target().map_err(|e| match e.sqlstate() {
            "42601" => SqlError::syntax(
                "loop variable of loop over rows must be a record variable or list of scalar \
                 variables",
            ),
            _ => e,
        })?;
        match self.pos == names.end {
            true => Ok(target),
            false => Err(self.unexpected()),
        }
    }

    fn foreach(&mut self, label: Option<String>) -> SqlResult<StmtKind> {
        let target = self.place().map_err(|e| match e.sqlstate() {
            "42601" => SqlError::syntax(
                "loop variable of FOREACH must be a known variable or list of variables",
            ),
            _ => e,
        })?;
        let slice = match self.eat_word("slice") {
            true => {
                let number = self.text(self.pos).parse().ok();
                let number = number.filter(|_| *self.tok() == Tok::Number);
                let slice = number.ok_or_else(|| self.unexpected())?;
                self.advance();
                slice
            }
            false => 0,
        };
        self.expect_word("in")?;
        self.expect_word("array")?;
        let array = self.expression_until(&["loop"], &[])?;
        Ok(StmtKind::ForEach {
            target,
            slice,
            array,
            repeat: self.repeat(label)?,
        })
    }

    fn if_stmt(&mut self) -> SqlResult<StmtKind> {
        let mut branches = Vec::new();
        loop {
            let condition = self.expression_before("then")?;
            branches.push((condition, self.statements()?));
            if !self.eat_word("elsif") && !self.eat_word("elseif") {
                break;
            }
        }
        let otherwise = match self.eat_word("else") {
            true => self.statements()?,
            false => Vec::new(),
        };
        self.expect_word("end")?;
        self.expect_word("if")?;
        self.expect(';')?;
        Ok(StmtKind::If {
            branches,
            otherwise,
        })
    }

    fn case_stmt(&mut self) -> SqlResult<StmtKind> {
        // The value is kept in a variable with a name that nobody else uses.
        let hidden = format!("__case_{}", self.pos);
        self.push_scope(None);
        let operand = match self.is_word("when") {
            true => None,
            false => {
                let value = self.expression_until(&["when"], &[])?;
                Some((self.declare(&hidden, DataType::Text)?, value))
            }
        };
        let mut branches = Vec::new();
        while self.eat_word("when") {
            let tokens = self.skip_until(&["then"], &[])?;
            let condition = match operand {
                Some(_) if !tokens.is_empty() => {
                    let values = self.source(tokens);
                    let source = format!("SELECT \"{hidden}\" IN ({values})");
                    self.sql(source, SqlKind::Expression)?
                }
                _ => self.expression(tokens)?,
            };
            self.advance();
            branches.push((condition, self.statements()?));
        }
        if branches.is_empty() {
            return Err(self.unexpected());
        }
        let otherwise = match self.eat_word("else") {
            true => Some(self.statements()?),
            false => None,
        };
        self.expect_word("end")?;
        self.expect_word("case")?;
        self.expect(';')?;
        self.scopes.levels.pop();
        Ok(StmtKind::Case {
            operand,
            branches,
            otherwise,
        })
    }

    /// The rest of `EXIT` or `CONTINUE`.
    fn jump(&mut self, is_continue: bool) -> SqlResult<Jump> {
        let mut label = None;
        if !self.is_word("when") && *self.tok() != Tok::Punct(';') {
            let name = self.name()?;
            let known = (self.labels.iter().rev()).find(|l| l.name.as_ref() == Some(&name));
            let problem = match known {
                None => format!(
                    "there is no label \"{name}\" attached to any block or loop enclosing this \
                     statement"
                ),
                Some(l) if is_continue && !l.is_loop => {
                    format!("block label \"{name}\" cannot be used in CONTINUE")
                }
                Some(_) => String::new(),
            };
            if !problem.is_empty() {
                self.pos -= 1;
                return Err(SqlError::syntax(problem));
            }
            label = Some(name);
        } else if !self.labels.iter().any(|l| l.is_loop) {
            return Err(SqlError::syntax(match is_continue {
                true => "CONTINUE cannot be used outside a loop",
                false => "EXIT cannot be used outside a loop, unless it has a label",
            }));
        }
        let when = match self.eat_word("when") {
            true => Some(self.expression_until(&[], &[';'])?),
            false => None,
        };
        self.expect(';')?;
        Ok(Jump { label, when })
    }

    fn return_stmt(&mut self) -> SqlResult<StmtKind> {
        let mismatch = |message: &str| {
            Err(SqlError::Pg {
                code: "42804",
                message: message.into(),
            })
        };
        let returns_set = matches!(self.returns, Returns::SetOf(_));
        if self.eat_word("next") {
            if !returns_set {
                return mismatch("cannot use RETURN NEXT in a non-SETOF function");
            }
            if self.eat(';') {
                return match self.has_outputs {
                    true => Ok(StmtKind::ReturnNext(None)),
                    false => Err(SqlError::syntax("missing expression at or near \";\"")),
                };
            }
            if self.has_outputs {
                return mismatch(
                    "RETURN NEXT cannot have a parameter in function with OUT parameters",
                );
            }
            return Ok(StmtKind::ReturnNext(Some(self.last_expression()?)));
        }
        if self.eat_word("query") {
            if !returns_set {
                return mismatch("cannot use RETURN QUERY in a non-SETOF function");
            }
            let query = match self.eat_word("execute") {
                true => Query::Dynamic(self.dynamic(&[])?.0),
                false => {
                    let tokens = self.skip_until(&[], &[';'])?;
                    if tokens.is_empty() {
                        return Err(self.unexpected());
                    }
                    let source = self.source(tokens);
                    Query::Static(self.sql(source, SqlKind::Command)?)
                }
            };
            self.expect(';')?;
            return Ok(StmtKind::ReturnQuery(query));
        }
        let is_void = matches!(self.returns, Returns::Void);
        if self.eat(';') {
            return match is_void || returns_set || self.has_outputs {
                true => Ok(StmtKind::Return(None)),
                false => Err(SqlError::syntax("missing expression at or near \";\"")),
            };
        }
        if returns_set {
            let e = mismatch("RETURN cannot have a parameter in function returning set");
            return e.map_err(|e| e.with_hint("Use RETURN NEXT or RETURN QUERY."));
        }
        if is_void {
            return mismatch("RETURN cannot have a parameter in function returning void");
        }
        if self.has_outputs {
            return mismatch("RETURN cannot have a parameter in function with OUT parameters");
        }
        Ok(StmtKind::Return(Some(self.last_expression()?)))
    }

    fn raise(&mut self) -> SqlResult<StmtKind> {
        let mut raise = Raise {
            severity: Severity::Exception,
            message: RaiseMessage::None,
            options: Vec::new(),
        };
        if self.eat(';') {
            raise.message = RaiseMessage::Again;
            return Ok(StmtKind::Raise(Box::new(raise)));
        }
        const SEVERITIES: &[(&str, Severity)] = &[
            ("exception", Severity::Exception),
            ("warning", Severity::Warning),
            ("notice", Severity::Notice),
            ("info", Severity::Info),
            ("log", Severity::Log),
            ("debug", Severity::Debug),
        ];
        if let Some((_, severity)) = SEVERITIES.iter().find(|(word, _)| self.is_word(word)) {
            raise.severity = *severity;
            self.advance();
        }
        if *self.tok() == Tok::Str {
            raise.message = self.raise_format()?;
        } else if self.eat_word("sqlstate") {
            let state = self.state()?;
            let name = state.to_string();
            raise.message = RaiseMessage::Condition { name, state };
        } else if !self.is_word("using") {
            let name = self.name()?;
            let Some(state) = state_of(&name) else {
                self.pos -= 1;
                return Err(unknown_condition(&name));
            };
            raise.message = RaiseMessage::Condition { name, state };
        }
        if self.eat_word("using") {
            loop {
                let option = match self.name()?.as_str() {
                    "message" => RaiseOption::Message,
                    "errcode" => RaiseOption::Errcode,
                    "detail" => RaiseOption::Detail,
                    "hint" => RaiseOption::Hint,
                    "column" => RaiseOption::Column,
                    "constraint" => RaiseOption::Constraint,
                    "datatype" => RaiseOption::Datatype,
                    "table" => RaiseOption::Table,
                    "schema" => RaiseOption::Schema,
                    _ => {
                        self.pos -= 1;
                        return Err(SqlError::syntax(format!(
                            "unrecognized RAISE statement option at or near \"{}\"",
                            self.text(self.pos)
                        )));
                    }
                };
                if !self.eat_assign() {
                    return Err(self.unexpected());
                }
                let value = self.expression_until(&[], &[',', ';'])?;
                raise.options.push((option, value));
                if !self.eat(',') {
                    break;
                }
            }
        }
        self.expect(';')?;
        Ok(StmtKind::Raise(Box::new(raise)))
    }

    /// `'text with % and %%', arg1, ...`
    fn raise_format(&mut self) -> SqlResult<RaiseMessage> {
        let format = self.string()?;
        let mut texts = vec![String::new()];
        let mut chars = format.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '%' && chars.next_if_eq(&'%').is_none() {
                texts.push(String::new());
            } else {
                texts.last_mut().expect("never empty").push(c);
            }
        }
        let mut args = Vec::new();
        while self.eat(',') {
            args.push(self.expression_until(&["using"], &[',', ';'])?);
        }
        let problem = match args.len().cmp(&(texts.len() - 1)) {
            std::cmp::Ordering::Equal => return Ok(RaiseMessage::Format { texts, args }),
            std::cmp::Ordering::Less => "too few parameters specified for RAISE",
            std::cmp::Ordering::Greater => "too many parameters specified for RAISE",
        };
        Err(SqlError::syntax(problem))
    }

    fn get_diagnostics(&mut self) -> SqlResult<StmtKind> {
        let stacked = self.eat_word("stacked");
        if !stacked {
            self.eat_word("current");
        }
        self.expect_word("diagnostics")?;
        let mut items = Vec::new();
        loop {
            let place = self.place()?;
            if !self.eat_assign() {
                return Err(self.unexpected());
            }
            let name = self.name()?;
            let item = match (stacked, name.as_str()) {
                (false, "row_count") => Diagnostic::RowCount,
                (false, "pg_context") => Diagnostic::Context,
                (true, "returned_sqlstate") => Diagnostic::ReturnedSqlstate,
                (true, "message_text") => Diagnostic::MessageText,
                (true, "pg_exception_detail") => Diagnostic::Detail,
                (true, "pg_exception_hint") => Diagnostic::Hint,
                (true, "pg_exception_context") => Diagnostic::ExceptionContext,
                (true, "column_name") => Diagnostic::ColumnName,
                (true, "constraint_name") => Diagnostic::ConstraintName,
                (true, "pg_datatype_name") => Diagnostic::DatatypeName,
                (true, "table_name") => Diagnostic::TableName,
                (true, "schema_name") => Diagnostic::SchemaName,
                _ => {
                    self.pos -= 1;
                    return Err(SqlError::syntax(format!(
                        "diagnostics item {} is not allowed in GET {} DIAGNOSTICS",
                        name.to_uppercase(),
                        if stacked { "STACKED" } else { "CURRENT" }
                    )));
                }
            };
            items.push((place, item));
            if !self.eat(',') {
                break;
            }
        }
        self.expect(';')?;
        Ok(StmtKind::GetDiagnostics { stacked, items })
    }

    /// The rest of `EXECUTE command [INTO ...] [USING ...]`, until `ends` or a semicolon. In a loop,
    /// there is no `INTO`.
    fn dynamic(&mut self, ends: &[&str]) -> SqlResult<(Dynamic, Option<Destination>)> {
        let words = [&["using", "into"], ends].concat();
        let puncts: &[char] = if ends.is_empty() { &[';'] } else { &[] };
        let command = self.expression_until(&words, puncts)?;
        let mut using = Vec::new();
        let mut into = None;
        loop {
            if into.is_none() && ends.is_empty() && self.eat_word("into") {
                into = Some(self.destination()?);
            } else if using.is_empty() && self.eat_word("using") {
                loop {
                    let puncts = [&[','], puncts].concat();
                    using.push(self.expression_until(&words, &puncts)?);
                    if !self.eat(',') {
                        break;
                    }
                }
            } else {
                return Ok((Dynamic { command, using }, into));
            }
        }
    }

    /// The rest of `INTO [STRICT] a, b`.
    fn destination(&mut self) -> SqlResult<Destination> {
        let strict = self.eat_word("strict");
        let target = self.target()?;
        Ok(Destination { strict, target })
    }

    /// Any SQL command. An `INTO` is taken out of it.
    fn command(&mut self) -> SqlResult<StmtKind> {
        let start = self.pos;
        let first = self.skip_to_into(start)?;
        let mut into = None;
        let mut source = self.source(first.clone());
        if self.eat_word("into") {
            into = Some(self.destination()?);
            let rest = self.skip_to_into(self.pos)?;
            if self.is_word("into") {
                return Err(SqlError::syntax("INTO specified more than once"));
            }
            source = format!("{source} {}", self.source(rest));
        }
        self.expect(';')?;
        // For errors in the command, which are at its start rather than at its end.
        let end = std::mem::replace(&mut self.pos, start);
        let command = self.sql(source, SqlKind::Command);
        let command = command.map_err(|e| {
            // The SQL parser shows its own tokens.
            let is_unknown = (e.to_string()).starts_with("unexpected token at start of statement");
            if is_unknown { self.unexpected() } else { e }
        })?;
        self.pos = end;
        Ok(StmtKind::Sql { command, into })
    }

    /// Until an `INTO` for variables, or the end of the statement.
    fn skip_to_into(&mut self, start: usize) -> SqlResult<Range<usize>> {
        loop {
            self.skip_until(&["into"], &[';'])?;
            let previous = self.pos.checked_sub(1).map(|i| &self.tokens[i].tok);
            let of_command =
                matches!(previous, Some(Tok::Word(w)) if w == "insert" || w == "merge");
            if !self.is_word("into") || !of_command {
                return Ok(start..self.pos);
            }
            self.advance();
        }
    }
}

fn no_cursors() -> SqlError {
    SqlError::feature_not_supported("cursors are not supported in PL/pgSQL")
}

pub(super) fn unknown_condition(name: &str) -> SqlError {
    SqlError::Pg {
        code: "42704",
        message: format!("unrecognized exception condition \"{name}\""),
    }
}

fn describe_type(ty: &TypeSpec) -> String {
    match ty {
        TypeSpec::Scalar(ty) => match &ty.name {
            Some(name) => name.clone(),
            None => ty.data_type.pg_display_name(),
        },
        TypeSpec::Record => "record".into(),
        TypeSpec::RowOf { table, .. } => table.clone(),
        TypeSpec::ColumnOf { table, column, .. } => format!("{table}.{column}%TYPE"),
    }
}

fn type_spec(
    src: &str,
    tokens: &[Token],
    scopes: &Scopes,
    variables: &[Variable],
) -> SqlResult<TypeSpec> {
    let (Some(first), Some(last)) = (tokens.first(), tokens.last()) else {
        return Err(SqlError::syntax("missing data type"));
    };
    let text = &src[first.span.start..last.span.end];
    let is_op = |t: &Token, op: &str| t.tok == Tok::Op && &src[t.span.clone()] == op;
    let Some(percent) = tokens.iter().position(|t| is_op(t, "%")) else {
        if matches!(tokens, [Token { tok: Tok::Word(w), .. }] if w == "record") {
            return Ok(TypeSpec::Record);
        }
        return scalar_type(text).map(TypeSpec::Scalar);
    };
    let invalid = || SqlError::syntax(format!("invalid type name \"{text}\""));
    let mut parts = Vec::new();
    for (i, token) in tokens[..percent].iter().enumerate() {
        match &token.tok {
            Tok::Word(name) | Tok::Quoted(name) if i % 2 == 0 => parts.push(name.clone()),
            Tok::Punct('.') if i % 2 == 1 => {}
            _ => return Err(invalid()),
        }
    }
    let Some((Tok::Word(kind), rest)) = tokens[percent + 1..]
        .split_first()
        .map(|(t, r)| (&t.tok, r))
    else {
        return Err(invalid());
    };
    let array = match rest {
        [] => false,
        // `[]`, `[3]` and `ARRAY` all mean the same.
        [
            Token {
                tok: Tok::Word(w), ..
            },
        ] if w == "array" => true,
        [open, .., close]
            if open.tok == Tok::Punct('[') && close.tok == Tok::Punct(']') && rest.len() <= 3 =>
        {
            true
        }
        _ => return Err(invalid()),
    };
    let last = parts.pop().ok_or_else(invalid)?;
    match (kind.as_str(), &parts[..]) {
        ("rowtype", [] | [_]) if !array => Ok(TypeSpec::RowOf {
            schema: parts.pop(),
            table: last,
        }),
        ("type", _) => {
            parts.push(last);
            let of_variable = match scopes.resolve(&parts) {
                Some(Reference::Whole(v)) => Some(variables[v].ty.clone()),
                Some(Reference::Field(v, column)) => match &variables[v].ty {
                    TypeSpec::RowOf { schema, table } => Some(TypeSpec::ColumnOf {
                        schema: schema.clone(),
                        table: table.clone(),
                        column,
                        array: false,
                    }),
                    _ => {
                        return Err(SqlError::feature_not_supported(
                            "%TYPE of a field of a record variable",
                        ));
                    }
                },
                _ => None,
            };
            match (of_variable, &parts[..]) {
                (Some(ty), _) if !array => Ok(ty),
                (Some(TypeSpec::Scalar(ty)), _) => Ok(TypeSpec::Scalar(ScalarType {
                    data_type: array_of(ty.data_type),
                    ..ty
                })),
                (Some(_), _) => Err(invalid()),
                (None, [name]) => Err(SqlError::Pg {
                    code: "42704",
                    message: format!("variable \"{name}\" does not exist"),
                }),
                (None, [.., table, column]) if parts.len() <= 3 => Ok(TypeSpec::ColumnOf {
                    schema: parts.len().checked_sub(3).map(|i| parts[i].clone()),
                    table: table.clone(),
                    column: column.clone(),
                    array,
                }),
                (None, _) => Err(invalid()),
            }
        }
        _ => Err(invalid()),
    }
}

/// The type of an array with such elements. How many dimensions it has is not part of the type.
pub(super) fn array_of(element: DataType) -> DataType {
    match element {
        DataType::Array(_) => element,
        _ => DataType::Array(Box::new(element)),
    }
}

/// Let the SQL parser deal with the many ways to write a type.
fn scalar_type(text: &str) -> SqlResult<ScalarType> {
    let unknown = || SqlError::feature_not_supported(format!("type \"{text}\" in PL/pgSQL"));
    let stmt = parse_one(&format!("SELECT CAST(NULL AS {text})"))?;
    let Statement::Query(query) = stmt else {
        return Err(unknown());
    };
    let SetExpr::Select(mut select) = query.body else {
        return Err(unknown());
    };
    match select.projection.pop() {
        Some(SelectItem::Expr {
            expr:
                Expr::Cast {
                    data_type,
                    numeric_precision,
                    numeric_scale,
                    type_name,
                    ..
                },
            ..
        }) => Ok(ScalarType {
            data_type,
            precision: numeric_precision,
            scale: numeric_scale,
            name: type_name,
        }),
        _ => Err(unknown()),
    }
}
