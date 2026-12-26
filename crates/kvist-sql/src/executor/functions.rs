//! Functions made with `CREATE FUNCTION`: finding them, calling them, and running their SQL.
//!
//! Expressions are evaluated with a shared borrow of the session, so a function that only reads runs
//! right in it. As soon as one writes, or needs a savepoint, it goes on in a *fork*: another session
//! in the same transaction, with the same locks. The rest of the statement calls its functions in
//! there, too, so they see what the others wrote. Its changes become those of the session before
//! the statement writes anything itself, or at its end, see [`Session::end_functions`].

use std::sync::{Mutex, OnceLock, PoisonError};

use super::ddl::undefined_object;
use super::describe::Relation as Columns;
use super::select::item_name;
use super::*;
use crate::builtins::is_builtin;
use crate::eval::pg_quote_ident;
use crate::helpers::quote_literal;
use crate::parser::{NAMED_ARG, VARIADIC_ARG, argument_value};
use crate::pg_catalog::function_oid;
use crate::plpgsql::{
    self, Argument, ArgumentMode, Budget, Function, Notice, Params, PlPgSqlHost, Returned, Returns,
    ScalarType, Severity, Signature, TriggerCall, TypeSpec,
};
use crate::typing::UserFunctions;

/// How many messages are kept for the client.
const MAX_NOTICES: usize = 10_000;

/// How much stack a statement may use before it can't call another function. Threads have 2 MB.
const MAX_STACK: usize = 1_200_000;

pub(super) struct UserFunction {
    pub schema: FunctionSchema,
    compiled: OnceLock<Function>,
    /// Judging by its words, it may change something. If that is wrong, the statement runs again.
    may_write: bool,
    /// Names of functions that it may call, which are not built in.
    calls: Vec<String>,
}

/// All functions of a database.
#[derive(Default)]
pub(super) struct Functions {
    entries: Vec<(Vec<u8>, Vec<u8>)>,
    by_name: HashMap<String, Vec<Arc<UserFunction>>>,
}

/// The functions that the session saw last, and the version of the catalog if that has one.
pub(super) type FunctionsCache = Option<(Option<u64>, Arc<Functions>)>;

/// An argument of a call.
struct Given {
    name: Option<String>,
    is_variadic: bool,
    /// `None` if it is not known, as for a string literal.
    ty: Option<DataType>,
}

/// Where the value of a declared argument comes from.
#[derive(Clone)]
enum Source {
    Given(usize),
    /// All arguments from this one on, as an array.
    Rest(usize),
    Default(Expr),
}

/// The function that a call means.
struct Match {
    function: Arc<UserFunction>,
    sources: Vec<Source>,
}

fn invalid_definition(message: impl Into<String>) -> SqlError {
    SqlError::Pg {
        code: "42P13",
        message: message.into(),
    }
}

fn split_name(name: &str) -> (Option<&str>, &str) {
    match name.split_once('.') {
        Some((schema, name)) => (Some(schema), name),
        None => (None, name),
    }
}

fn given(args: &[Expr], types: impl IntoIterator<Item = Option<DataType>>) -> Vec<Given> {
    let one = |(arg, ty): (&Expr, _)| match arg {
        Expr::Function { name, args, .. } if name == NAMED_ARG => Given {
            name: match args.first() {
                Some(Expr::Literal(Value::Text(name))) => Some(name.clone()),
                _ => None,
            },
            is_variadic: false,
            ty,
        },
        arg => Given {
            name: None,
            is_variadic: matches!(arg, Expr::Function { name, .. } if name == VARIADIC_ARG),
            ty,
        },
    };
    args.iter().zip(types).map(one).collect()
}

/// How well a value of type `from` fits an argument, or `None` if it can't be passed.
fn fit(from: Option<&DataType>, to: &FunctionType) -> Option<u32> {
    use DataType::{Float4, Float8, Int2, Int4, Int8, Numeric};
    let Some(from) = from else {
        // As in PostgreSQL, a string literal is a text if there is a choice.
        return Some(if to.data_type == DataType::Text && to.name.is_none() {
            2
        } else {
            1
        });
    };
    if to.name.is_some() {
        let is_row = *from == DataType::Jsonb && to.data_type == DataType::Jsonb;
        return (is_row || *from == to.data_type).then_some(3);
    }
    if *from == to.data_type {
        return Some(4);
    }
    let rank = |t: &DataType| match t {
        Int2 => 1,
        Int4 => 2,
        Int8 => 3,
        Numeric => 4,
        Float4 => 5,
        Float8 => 6,
        DataType::Date => 11,
        DataType::Timestamp => 12,
        DataType::Timestamptz => 13,
        _ => 0,
    };
    match (from, &to.data_type) {
        (DataType::Array(from), DataType::Array(to)) => {
            let item = FunctionType {
                data_type: (**to).clone(),
                name: None,
                column: None,
            };
            fit(Some(from), &item)
        }
        (DataType::Vector(_), DataType::Vector(_)) => Some(4),
        (DataType::Array(_), DataType::Vector(_)) => Some(1),
        (from, to) => {
            let common = common_type(from, to)?;
            // Integers have no size at run time, so a smaller type is fine as well, if it must be.
            Some(if common == *to && rank(from) < rank(to) {
                2
            } else {
                0
            })
        }
    }
}

impl UserFunction {
    fn new(schema: FunctionSchema) -> Self {
        let body = schema.body.to_ascii_lowercase();
        let mut words = body.split(|c: char| !c.is_ascii_alphanumeric() && c != '_');
        let may_write = schema.options.volatility == Volatility::Volatile
            && words.any(|w| {
                matches!(
                    w,
                    "insert"
                        | "update"
                        | "delete"
                        | "truncate"
                        | "create"
                        | "alter"
                        | "drop"
                        | "execute"
                        | "exception"
                        | "notify"
                        | "set"
                )
            });
        let mut calls: Vec<String> = Vec::new();
        for (i, _) in body.match_indices('(') {
            let before = body[..i].trim_end();
            let is_name = |c: char| c.is_alphanumeric() || matches!(c, '_' | '$' | '.' | '"');
            let name = &before[before.trim_end_matches(is_name).len()..];
            let name = name.replace('"', "");
            if !name.is_empty() && !is_builtin(&name) && !calls.contains(&name) {
                calls.push(name);
            }
        }
        Self {
            schema,
            compiled: OnceLock::new(),
            may_write,
            calls,
        }
    }

    fn compiled(&self) -> SqlResult<&Function> {
        if let Some(function) = self.compiled.get() {
            return Ok(function);
        }
        let function = compile(&self.schema)?;
        Ok(self.compiled.get_or_init(|| function))
    }

    /// Match the arguments of a call with those that are declared. The better they fit, the larger
    /// is the number.
    fn matches(&self, given: &[Given]) -> Option<(Vec<Source>, (u32, bool, usize))> {
        let inputs: Vec<&FunctionArg> = self.schema.inputs().collect();
        let mut sources: Vec<Option<Source>> = vec![None; inputs.len()];
        let mut score = 0;
        let positional = given.iter().take_while(|g| g.name.is_none()).count();
        let last = inputs
            .last()
            .filter(|a| a.mode == FunctionArgMode::Variadic);
        let is_spread = last.is_some()
            && positional >= inputs.len()
            && !given[..positional].iter().any(|g| g.is_variadic);
        if given.iter().any(|g| g.is_variadic) && (last.is_none() || positional != inputs.len()) {
            return None;
        }
        for (i, arg) in given.iter().enumerate() {
            let (at, ty) = match &arg.name {
                None if is_spread && i + 1 >= inputs.len() => {
                    let at = inputs.len() - 1;
                    let DataType::Array(item) = &inputs[at].ty.data_type else {
                        return None;
                    };
                    let item = FunctionType {
                        data_type: (**item).clone(),
                        ..inputs[at].ty.clone()
                    };
                    score += fit(arg.ty.as_ref(), &item)?;
                    sources[at].get_or_insert(Source::Rest(i));
                    continue;
                }
                None => (i, &inputs.get(i)?.ty),
                Some(name) => {
                    let at = (inputs.iter()).position(|a| a.name.as_ref() == Some(name))?;
                    (at, &inputs[at].ty)
                }
            };
            score += fit(arg.ty.as_ref(), ty)?;
            if sources[at].replace(Source::Given(i)).is_some() {
                return None;
            }
        }
        let mut defaults = 0;
        let sources = (sources.into_iter().zip(&inputs))
            .map(|(source, arg)| {
                source.or_else(|| {
                    defaults += 1;
                    arg.default.clone().map(Source::Default)
                })
            })
            .collect::<Option<Vec<_>>>()?;
        // The fewer defaults, the better.
        Some((sources, (score, !is_spread, usize::MAX - defaults)))
    }
}

/// The parsed body of a function.
fn compile(schema: &FunctionSchema) -> SqlResult<Function> {
    let spec = |ty: &FunctionType| match ty.is("record") {
        true => TypeSpec::Record,
        false => TypeSpec::Scalar(ScalarType {
            data_type: ty.data_type.clone(),
            precision: None,
            scale: None,
            name: ty.name.clone(),
        }),
    };
    let args = schema.args.iter().map(|arg| Argument {
        name: arg.name.clone(),
        mode: match arg.mode {
            FunctionArgMode::In | FunctionArgMode::Variadic => ArgumentMode::In,
            FunctionArgMode::Out => ArgumentMode::Out,
            FunctionArgMode::InOut => ArgumentMode::InOut,
            FunctionArgMode::Table => ArgumentMode::Table,
        },
        ty: spec(&arg.ty),
    });
    let signature = Signature {
        name: schema.name.clone(),
        args: args.collect(),
        returns: match &schema.returns {
            FunctionReturns::One(ty) if ty.is("void") => Returns::Void,
            FunctionReturns::One(ty) if ty.is("trigger") => Returns::Trigger,
            FunctionReturns::One(ty) => Returns::One(spec(ty)),
            FunctionReturns::SetOf(ty) => Returns::SetOf(spec(ty)),
        },
    };
    match schema.language.as_str() {
        "sql" => plpgsql::parse_sql_function(signature, &schema.body),
        _ => plpgsql::parse_function(signature, &schema.body),
    }
}

// ---- The catalog

impl Session {
    pub(super) fn functions(&self) -> SqlResult<Arc<Functions>> {
        // Live queries have to know that they depend on the functions.
        let version = match self.has_catalog_version() && !self.is_tracking_reads() {
            true => Some(match &self.tx {
                Some(tx) => tx.cat_ver,
                None => self.statement_snapshot()?.1,
            }),
            false => None,
        };
        if let Some((known, functions)) = &*self.functions_cache.borrow()
            && version.is_some()
            && *known == version
        {
            return Ok(Arc::clone(functions));
        }
        let entries = self.with_view(|v| v.kv_scan_prefix(PREFIX_CAT_FUNCTION))?;
        let mut cache = self.functions_cache.borrow_mut();
        if let Some((known, functions)) = &mut *cache
            && functions.entries == entries
        {
            // Keep what is compiled.
            *known = version;
            return Ok(Arc::clone(functions));
        }
        let mut by_name: HashMap<String, Vec<_>> = HashMap::new();
        for (_, entry) in &entries {
            let function = UserFunction::new(from_json(entry)?);
            let same_name = by_name.entry(function.schema.name.clone()).or_default();
            same_name.push(Arc::new(function));
        }
        let functions = Arc::new(Functions { entries, by_name });
        *cache = Some((version, Arc::clone(&functions)));
        Ok(functions)
    }

    /// All functions that a name can mean, those of the first schema in the search path first.
    fn functions_named(&self, name: &str) -> SqlResult<Vec<Arc<UserFunction>>> {
        let functions = self.functions()?;
        let (schemas, name) = match name.split_once('.') {
            Some((schema, name)) => (vec![schema.to_string()], name),
            None => (self.search_path(), name),
        };
        let Some(same_name) = functions.by_name.get(name) else {
            return Ok(Vec::new());
        };
        let in_schema = |s: &String| {
            let is_in = |f: &&Arc<UserFunction>| f.schema.schema.eq_ignore_ascii_case(s);
            same_name.iter().filter(is_in).cloned().collect::<Vec<_>>()
        };
        Ok(schemas.iter().flat_map(in_schema).collect())
    }

    fn undefined_function(name: &str, given: &[Given]) -> SqlError {
        let ty = |g: &Given| (g.ty.as_ref()).map_or("unknown".into(), DataType::pg_display_name);
        let types: Vec<String> = given.iter().map(ty).collect();
        SqlError::Pg {
            code: "42883",
            message: format!("function {name}({}) does not exist", types.join(", ")),
        }
        .with_hint(
            "No function matches the given name and argument types. You might need to add explicit \
             type casts.",
        )
    }

    /// The function that a call with such arguments means.
    fn find_function(&self, name: &str, given: &[Given]) -> SqlResult<Match> {
        let mut best: Option<(Match, (u32, bool, usize))> = None;
        let mut is_tie = false;
        for function in self.functions_named(name)? {
            let Some((sources, score)) = function.matches(given) else {
                continue;
            };
            if let Some((known, known_score)) = &best {
                let same_schema = known.function.schema.schema == function.schema.schema;
                if score <= *known_score {
                    is_tie |= score == *known_score && same_schema;
                    continue;
                }
            }
            is_tie = false;
            best = Some((Match { function, sources }, score));
        }
        match best {
            None => Err(Self::undefined_function(name, given)),
            Some(_) if is_tie => {
                let e = Self::undefined_function(name, given).to_string();
                Err(SqlError::Pg {
                    code: "42725",
                    message: e.replace("does not exist", "is not unique"),
                }
                .with_hint(
                    "Could not choose a best candidate function. You might need to add explicit \
                     type casts.",
                ))
            }
            Some((found, _)) => Ok(found),
        }
    }

    /// Find out what an argument, a result or a column is.
    fn resolve_function_type(&self, ty: &mut FunctionType) -> SqlResult<()> {
        if let Some(parts) = ty.column.take() {
            let (table, schema) = match &parts[..] {
                [table, _] => (table, None),
                [schema, table, _] => (table, Some(schema.as_str())),
                _ => return Err(SqlError::syntax("%TYPE needs the column of a table")),
            };
            let found = self
                .resolve_table_cached(schema, table)?
                .ok_or_else(|| SqlError::undefined_table(table))?;
            let column = &parts[parts.len() - 1];
            let i = (found.col_index(column))
                .ok_or_else(|| SqlError::undefined_column_of(table, column))?;
            let col = &found.columns[i];
            let is_array = matches!(ty.data_type, DataType::Array(_));
            ty.data_type = match is_array && !matches!(col.data_type, DataType::Array(_)) {
                true => DataType::Array(Box::new(col.data_type.clone())),
                false => col.data_type.clone(),
            };
            ty.name.clone_from(&col.type_display);
            let is_enum = match &ty.name {
                Some(name) => self.enum_named(name)?,
                None => false,
            };
            if !is_enum {
                ty.name = None;
            }
            return Ok(());
        }
        let Some(name) = &ty.name else { return Ok(()) };
        if ["record", "void", "trigger"].contains(&name.as_str()) {
            ty.data_type = match name.as_str() {
                "record" => DataType::Jsonb,
                _ => DataType::Text,
            };
            return Ok(());
        }
        if self.enum_named(name)? {
            return Ok(());
        }
        let (schema, base) = split_name(name);
        if self.columns_of_relation(schema, base)?.is_some() {
            ty.data_type = match ty.data_type {
                DataType::Array(_) => DataType::Array(Box::new(DataType::Jsonb)),
                _ => DataType::Jsonb,
            };
            return Ok(());
        }
        Err(undefined_object("42704", "type", name))
    }

    fn enum_named(&self, name: &str) -> SqlResult<bool> {
        let (schema, base) = split_name(name);
        Ok(self.lookup_enum(schema, base)?.is_some())
    }

    /// The columns of a table or view.
    fn columns_of_relation(
        &self,
        schema: Option<&str>,
        name: &str,
    ) -> SqlResult<Option<Vec<ColumnInfo>>> {
        if let Some(table) = self.resolve_table_cached(schema, name)? {
            let info = |c: &ColumnDef| ColumnInfo {
                name: c.name.clone(),
                data_type: c.data_type.clone(),
            };
            return Ok(Some(table.columns.iter().map(info).collect()));
        }
        let schemas = self.schemas_of(schema);
        let view = self.with_view(|v| {
            for s in &schemas {
                if let Some(view) = load_view_in_schema(v, s, name)? {
                    return Ok(Some(view));
                }
            }
            Ok(None)
        })?;
        Ok(view.map(|view| self.describe(&Statement::Query(view.query), &[])))
    }

    pub(super) fn exec_create_function(
        &mut self,
        create: &CreateFunctionStmt,
    ) -> SqlResult<QueryResult> {
        let name = &create.name;
        match create.language.as_str() {
            "sql" | "plpgsql" => {}
            "c" | "internal" => {
                return Err(SqlError::feature_not_supported(format!(
                    "functions in language \"{}\"",
                    create.language
                )));
            }
            other => return Err(undefined_object("42704", "language", other)),
        }
        if is_builtin(name) {
            // A call would always mean the other one.
            let message = format!("a function with the name \"{name}\", which is built in");
            return Err(SqlError::feature_not_supported(message).with_hint("Use another name."));
        }
        let mut effects = Effects::default();
        let schema = self.schema_for_new(create.schema.as_deref(), &mut effects)?;
        let mut args = create.args.clone();
        for arg in &mut args {
            self.resolve_function_type(&mut arg.ty)?;
            if arg.ty.is("void") || arg.ty.is("trigger") || (arg.ty.is("record") && arg.is_input())
            {
                let message = format!(
                    "functions cannot accept type {}",
                    function_type_name(&arg.ty)
                );
                return Err(invalid_definition(message));
            }
        }
        check_arguments(&args)?;
        let returns = self.result_of(create, &args)?;
        if returns.ty().is("trigger") {
            if create.language == "sql" {
                let message = "SQL functions cannot return type trigger";
                return Err(invalid_definition(message));
            }
            if !args.is_empty() {
                let e = invalid_definition("trigger functions cannot have declared arguments");
                return Err(e.with_hint(
                    "The arguments of the trigger can be accessed through TG_NARGS and TG_ARGV \
                     instead.",
                ));
            }
        }
        let mut function = FunctionSchema {
            id: 0,
            schema: schema.clone(),
            name: name.clone(),
            args,
            returns,
            language: create.language.clone(),
            body: create.body.clone(),
            options: create.options.clone(),
        };
        compile(&function)?;

        let key = function.key();
        let old = self.with_view(|v| v.kv_get(&key))?;
        let old: Option<FunctionSchema> = old.map(|raw| from_json(&raw)).transpose()?;
        let mut wb = WriteBatch::new(&self.branch).with_message(format!("CREATE FUNCTION {name}"));
        match old {
            Some(old) => {
                if !create.or_replace {
                    return Err(SqlError::Pg {
                        code: "42723",
                        message: format!(
                            "function \"{name}\" already exists with same argument types"
                        ),
                    });
                }
                check_replacement(&old, &function)?;
                function.id = old.id;
            }
            None => function.id = self.alloc_object_id(&mut wb, 1)?,
        }
        wb.put(key.clone(), to_json(&function)?);
        effects.catalog.push(key);
        self.commit_or_stage(wb, effects)?;
        Ok(QueryResult::empty("CREATE FUNCTION"))
    }

    /// What a function returns, which `OUT` arguments may tell.
    fn result_of(
        &self,
        create: &CreateFunctionStmt,
        args: &[FunctionArg],
    ) -> SqlResult<FunctionReturns> {
        let mut returns = create.returns.clone();
        if let Some(FunctionReturns::One(ty) | FunctionReturns::SetOf(ty)) = &mut returns {
            self.resolve_function_type(ty)?;
        }
        let outputs: Vec<&FunctionArg> = args.iter().filter(|a| a.is_output()).collect();
        if outputs
            .first()
            .is_none_or(|a| a.mode == FunctionArgMode::Table)
        {
            return returns
                .ok_or_else(|| invalid_definition("function result type must be specified"));
        }
        let ty = match outputs[..] {
            [only] => only.ty.clone(),
            _ => FunctionType {
                data_type: DataType::Jsonb,
                name: Some("record".into()),
                column: None,
            },
        };
        match returns {
            None => Ok(FunctionReturns::One(ty)),
            Some(given) if *given.ty() == ty => Ok(given),
            Some(_) => Err(invalid_definition(format!(
                "function result type must be {} because of OUT parameters",
                function_type_name(&ty)
            ))),
        }
    }

    pub(super) fn exec_drop_functions(
        &mut self,
        functions: &[FunctionRef],
        if_exists: bool,
        cascade: bool,
    ) -> SqlResult<QueryResult> {
        self.run_atomic_stmt("DROP FUNCTION", |sess| {
            for function in functions {
                sess.drop_named_function(function, if_exists, cascade)?;
            }
            Ok(())
        })?;
        Ok(QueryResult::empty("DROP FUNCTION"))
    }

    fn drop_named_function(
        &mut self,
        function: &FunctionRef,
        if_exists: bool,
        cascade: bool,
    ) -> SqlResult<()> {
        let name = &function.name;
        let full_name = match &function.schema {
            Some(schema) => format!("{schema}.{name}"),
            None => name.clone(),
        };
        let mut found = self.functions_named(&full_name)?;
        if let Some(args) = &function.args {
            let mut wanted = Vec::new();
            for arg in args.iter().filter(|a| a.is_input()) {
                let mut ty = arg.ty.clone();
                match self.resolve_function_type(&mut ty) {
                    // A function with this type can't be there.
                    Err(_) if if_exists => return Ok(()),
                    result => result?,
                }
                wanted.push(function_type_name(&ty));
            }
            found.retain(|f| {
                f.schema
                    .inputs()
                    .map(|a| function_type_name(&a.ty))
                    .eq(wanted.iter().cloned())
            });
            if found.is_empty() && !if_exists {
                return Err(SqlError::Pg {
                    code: "42883",
                    message: format!("function {name}({}) does not exist", wanted.join(", ")),
                });
            }
            found.truncate(1);
        }
        let function = match &found[..] {
            [] if if_exists => return Ok(()),
            [] => {
                return Err(SqlError::Pg {
                    code: "42883",
                    message: format!("could not find a function named \"{name}\""),
                });
            }
            [only] => &only.schema,
            _ => {
                return Err(SqlError::Pg {
                    code: "42725",
                    message: format!("function name \"{name}\" is not unique"),
                }
                .with_hint("Specify the argument list to select the function unambiguously."));
            }
        };
        self.drop_function(function, cascade)
    }

    pub(super) fn drop_function(&mut self, f: &FunctionSchema, cascade: bool) -> SqlResult<()> {
        if f.is_trigger() {
            let fires = |t: &TriggerSchema| t.function_schema == f.schema && t.function == f.name;
            self.drop_triggers_of_function(f, cascade, &fires)?;
        }
        // Another function with the same name may do for those that use it.
        if self
            .functions()?
            .by_name
            .get(&f.name)
            .is_none_or(|same_name| same_name.len() == 1)
        {
            self.drop_users_of_function(f, cascade)?;
        }
        let message = format!("DROP FUNCTION {}", f.name);
        let mut wb = WriteBatch::new(&self.branch).with_message(message);
        wb.delete(f.key());
        self.commit_or_stage(wb, Effects::default())
    }

    /// Column defaults and views that call a function.
    fn drop_users_of_function(&mut self, f: &FunctionSchema, cascade: bool) -> SqlResult<()> {
        let names = [f.name.clone(), format!("{}.{}", f.schema, f.name)];
        let in_condition =
            |t: &TriggerSchema| t.condition.as_ref().is_some_and(|e| calls(e, &names));
        self.drop_triggers_of_function(f, cascade, &in_condition)?;
        let (tables, views) = self.with_view(|v| Ok((list_tables(v)?, list_views(v)?)))?;
        let mut defaults = Vec::new();
        for t in &tables {
            for c in &t.columns {
                if c.default_expr.as_ref().is_some_and(|e| calls(e, &names)) {
                    defaults.push((t, c));
                }
            }
        }
        let uses = |v: &ViewSchema| {
            serde_json::to_value(&v.query).is_ok_and(|query| query_calls(&query, &names))
        };
        let views: Vec<&ViewSchema> = views.iter().filter(|v| uses(v)).collect();
        if !cascade && !(defaults.is_empty() && views.is_empty()) {
            let what = format!("function {}", f.signature());
            let of_table = |(t, c): &(&TableSchema, &ColumnDef)| {
                let (table, column) = (pg_quote_ident(&t.name), pg_quote_ident(&c.name));
                format!("default value for column {column} of table {table} depends on {what}")
            };
            let of_view =
                |v: &&ViewSchema| format!("view {} depends on {what}", pg_quote_ident(&v.name));
            let detail: Vec<String> = (defaults.iter().map(of_table))
                .chain(views.iter().map(of_view))
                .collect();
            return Err(SqlError::still_needed(what, detail.join("\n")));
        }
        for (t, c) in defaults {
            let drop = AlterTableAction::AlterColumnDropDefault(c.name.clone());
            self.exec_alter_table(Some(&t.schema), &t.name, &[drop], &[])?;
        }
        for v in views {
            self.exec_drop_view(Some(&v.schema), &v.name, true)?;
        }
        Ok(())
    }
}

/// Whether `expr` calls a function that is not built in.
pub(super) fn any_user_call(items: &[SelectItem]) -> bool {
    (items.iter()).any(|i| matches!(i, SelectItem::Expr { expr, .. } if has_user_call(expr)))
}

pub(super) fn has_user_call(expr: &Expr) -> bool {
    let mut found = matches!(expr, Expr::Function { name, .. } if !is_builtin(name));
    for_each_child(expr, &mut |e| found = found || has_user_call(e));
    found
}

fn calls(expr: &Expr, names: &[String]) -> bool {
    let mut found = matches!(expr, Expr::Function { name, .. } if names.contains(name));
    for_each_child(expr, &mut |e| found = found || calls(e, names));
    found
}

/// The same for a serialized query.
fn query_calls(node: &serde_json::Value, names: &[String]) -> bool {
    use serde_json::Value as Json;
    match node {
        Json::Array(items) => items.iter().any(|i| query_calls(i, names)),
        Json::Object(fields) => fields.iter().any(|(key, value)| {
            let name = value["name"].as_str().filter(|_| key == "Function");
            name.is_some_and(|name| names.iter().any(|n| n == name)) || query_calls(value, names)
        }),
        _ => false,
    }
}

fn check_arguments(args: &[FunctionArg]) -> SqlResult<()> {
    let mut has_default = false;
    let mut inputs = args.iter().filter(|a| a.is_input()).peekable();
    while let Some(arg) = inputs.next() {
        if arg.mode == FunctionArgMode::Variadic {
            if !matches!(arg.ty.data_type, DataType::Array(_)) {
                return Err(invalid_definition("VARIADIC parameter must be an array"));
            }
            if inputs.peek().is_some() {
                let message = "VARIADIC parameter must be the last input parameter";
                return Err(invalid_definition(message));
            }
        }
        if has_default && arg.default.is_none() {
            return Err(invalid_definition(
                "input parameters after one with a default value must also have defaults",
            ));
        }
        has_default |= arg.default.is_some();
        if let Some(default) = &arg.default {
            let mut columns = 0;
            for_each_column(default, &mut |_, _| columns += 1);
            if columns > 0 {
                return Err(SqlError::Pg {
                    code: "42P10",
                    message: "cannot use column references in parameter default value".into(),
                });
            }
        }
    }
    for (i, arg) in args.iter().enumerate() {
        if arg.default.is_some() && !arg.is_input() {
            let message = "only input parameters can have default values";
            return Err(invalid_definition(message));
        }
        if let Some(name) = &arg.name
            && args[..i].iter().any(|a| a.name.as_ref() == Some(name))
        {
            let message = format!("parameter name \"{name}\" used more than once");
            return Err(invalid_definition(message));
        }
    }
    Ok(())
}

/// Calls that exist already must still work the same way.
fn check_replacement(old: &FunctionSchema, new: &FunctionSchema) -> SqlResult<()> {
    let hint = format!("Use DROP FUNCTION {} first.", old.signature());
    let outputs = |f: &FunctionSchema| -> Vec<_> {
        let outputs = f.args.iter().filter(|a| a.is_output());
        outputs.map(|a| (a.name.clone(), a.ty.clone())).collect()
    };
    if old.returns != new.returns || outputs(old) != outputs(new) {
        let e = invalid_definition("cannot change return type of existing function");
        return Err(e.with_hint(hint));
    }
    for (old, new) in old.inputs().zip(new.inputs()) {
        if let Some(name) = &old.name
            && new.name.as_ref() != Some(name)
        {
            let message = format!("cannot change name of input parameter \"{name}\"");
            return Err(invalid_definition(message).with_hint(hint));
        }
        if old.default.is_some() && new.default.is_none() {
            let message = "cannot remove parameter defaults from existing function";
            return Err(invalid_definition(message).with_hint(hint));
        }
    }
    Ok(())
}

// ---- Functions that describe a function

impl Session {
    /// `pg_get_function_result(oid)` and the like. NULL if there is no such function.
    pub(super) fn function_text(&self, what: &str, oid: Option<&Value>) -> SqlResult<Value> {
        let Some(oid) = oid.map(Value::as_i64).transpose()?.flatten() else {
            return Ok(Value::Null);
        };
        let functions = self.functions()?;
        let mut all = functions.by_name.values().flatten();
        let Some(function) = all.find(|f| function_oid(f.schema.id) == oid) else {
            return Ok(Value::Null);
        };
        let f = &function.schema;
        let has_defaults = what != "pg_get_function_identity_arguments";
        Ok(Value::Text(match what {
            "pg_get_function_result" => result_text(f),
            "pg_get_functiondef" => definition(f),
            _ => arguments_text(f, has_defaults),
        }))
    }
}

fn argument_text(arg: &FunctionArg, has_default: bool) -> String {
    let mut out = String::from(match arg.mode {
        FunctionArgMode::Out => "OUT ",
        FunctionArgMode::InOut => "INOUT ",
        FunctionArgMode::Variadic => "VARIADIC ",
        FunctionArgMode::In | FunctionArgMode::Table => "",
    });
    if let Some(name) = &arg.name {
        out.push_str(&pg_quote_ident(name));
        out.push(' ');
    }
    out.push_str(&function_type_name(&arg.ty));
    if let Some(default) = arg.default.as_ref().filter(|_| has_default) {
        out.push_str(" DEFAULT ");
        out.push_str(&format_expr_sql(default));
        if matches!(default, Expr::Literal(Value::Text(_))) {
            out.push_str("::");
            out.push_str(&function_type_name(&arg.ty));
        }
    }
    out
}

fn arguments_text(f: &FunctionSchema, has_defaults: bool) -> String {
    let args = f.args.iter().filter(|a| a.mode != FunctionArgMode::Table);
    let args: Vec<String> = args.map(|a| argument_text(a, has_defaults)).collect();
    args.join(", ")
}

fn result_text(f: &FunctionSchema) -> String {
    let columns = f.args.iter().filter(|a| a.mode == FunctionArgMode::Table);
    let columns: Vec<String> = columns.map(|a| argument_text(a, false)).collect();
    match &f.returns {
        _ if !columns.is_empty() => format!("TABLE({})", columns.join(", ")),
        FunctionReturns::One(ty) => function_type_name(ty),
        FunctionReturns::SetOf(ty) => format!("SETOF {}", function_type_name(ty)),
    }
}

/// The command that makes the function.
fn definition(f: &FunctionSchema) -> String {
    let mut out = format!(
        "CREATE OR REPLACE FUNCTION {}.{}({})\n RETURNS {}\n LANGUAGE {}\n",
        pg_quote_ident(&f.schema),
        pg_quote_ident(&f.name),
        arguments_text(f, true),
        result_text(f),
        f.language
    );
    let options = &f.options;
    let words = [
        (options.volatility == Volatility::Immutable, "IMMUTABLE"),
        (options.volatility == Volatility::Stable, "STABLE"),
        (options.parallel == ParallelSafety::Safe, "PARALLEL SAFE"),
        (
            options.parallel == ParallelSafety::Restricted,
            "PARALLEL RESTRICTED",
        ),
        (options.strict, "STRICT"),
        (options.security_definer, "SECURITY DEFINER"),
        (options.leakproof, "LEAKPROOF"),
    ];
    let words: Vec<&str> = words
        .iter()
        .filter(|(is_set, _)| *is_set)
        .map(|(_, w)| *w)
        .collect();
    if !words.is_empty() {
        out.push_str(&format!(" {}\n", words.join(" ")));
    }
    for (name, value) in &options.settings {
        out.push_str(&format!(" SET {name} TO {}\n", quote_literal(value)));
    }
    let mut tag = String::from("function");
    while f.body.contains(&format!("${tag}$")) {
        tag.push('x');
    }
    out.push_str(&format!("AS ${tag}${}${tag}$\n", f.body));
    out
}

// ---- Types

impl UserFunctions for Session {
    fn result_type(
        &self,
        name: &str,
        args: &[Expr],
        types: &[Option<DataType>],
    ) -> Option<DataType> {
        let found = self
            .find_function(name, &given(args, types.iter().cloned()))
            .ok()?;
        Some(found.function.schema.returns.ty().data_type.clone())
    }

    fn argument_types(
        &self,
        name: &str,
        args: &[Expr],
        types: &[Option<DataType>],
    ) -> Vec<Option<DataType>> {
        let Ok(found) = self.find_function(name, &given(args, types.iter().cloned())) else {
            return Vec::new();
        };
        let mut out = vec![None; args.len()];
        for (source, arg) in found.sources.iter().zip(found.function.schema.inputs()) {
            match (source, &arg.ty.data_type) {
                (Source::Given(i), ty) => out[*i] = Some(ty.clone()),
                (Source::Rest(i), DataType::Array(item)) => {
                    out[*i..].fill(Some((**item).clone()));
                }
                _ => {}
            }
        }
        out
    }
}

impl Session {
    /// Fails if there is no such function, before any row needs it. Also notes that the statement
    /// may write.
    pub(super) fn check_function(
        &self,
        name: &str,
        args: &[Expr],
        types: Vec<Option<DataType>>,
    ) -> SqlResult<()> {
        let found = self.find_function(name, &given(args, types))?;
        // Without a transaction, there is a record of what a live query has read.
        if self.tx.is_none()
            && !self.is_tracking_reads()
            && self.may_write(&found.function, &mut Vec::new())?
        {
            self.function_may_write.set(true);
        }
        Ok(())
    }

    /// Whether the function, or one that it calls, may write.
    fn may_write(&self, function: &UserFunction, seen: &mut Vec<u32>) -> SqlResult<bool> {
        let needs_fork = |(name, value): &(String, String)| {
            name != "search_path" || self.needs_search_path(value)
        };
        if function.may_write || function.schema.options.settings.iter().any(needs_fork) {
            return Ok(true);
        }
        if seen.contains(&function.schema.id) {
            return Ok(false);
        }
        seen.push(function.schema.id);
        for name in &function.calls {
            for called in self.functions_named(name)? {
                if self.may_write(&called, seen)? {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    /// The same for all calls in an expression.
    pub(super) fn check_functions(&self, expr: &Expr) -> SqlResult<()> {
        if let Expr::Function { name, args, .. } = expr
            && !is_builtin(name)
        {
            self.check_function(name, args, vec![None; args.len()])?;
        }
        let mut result = Ok(());
        for_each_child(expr, &mut |e| {
            if result.is_ok() {
                result = self.check_functions(e);
            }
        });
        result
    }

    /// The columns of a function in `FROM`, and their types.
    pub(super) fn function_columns(
        &self,
        name: &str,
        args: &[Expr],
        types: Vec<Option<DataType>>,
        (alias, col_aliases): (&Option<String>, &[String]),
        with_ordinality: bool,
    ) -> SqlResult<Columns> {
        let found = self.find_function(name, &given(args, types))?;
        let table = alias.as_deref().unwrap_or_else(|| base_name(name));
        let mut columns = self.columns_of_function(&found.function.schema, table)?;
        if with_ordinality {
            columns.push(ColumnInfo {
                name: "ordinality".into(),
                data_type: DataType::Int8,
            });
        }
        for (column, name) in columns.iter_mut().zip(col_aliases) {
            column.name.clone_from(name);
        }
        let column = |c: ColumnInfo| ((Some(table.to_string()), c.name), c.data_type);
        Ok(columns.into_iter().map(column).unzip())
    }

    /// `table` is the name of the column if there is none.
    fn columns_of_function(
        &self,
        function: &FunctionSchema,
        table: &str,
    ) -> SqlResult<Vec<ColumnInfo>> {
        let outputs = function.args.iter().filter(|a| a.is_output());
        let column = |(i, arg): (usize, &FunctionArg)| ColumnInfo {
            name: arg
                .name
                .clone()
                .unwrap_or_else(|| format!("column{}", i + 1)),
            data_type: arg.ty.data_type.clone(),
        };
        let outputs: Vec<ColumnInfo> = outputs.enumerate().map(column).collect();
        if !outputs.is_empty() {
            return Ok(outputs);
        }
        let ty = function.returns.ty();
        if ty.is("record") {
            return Err(SqlError::syntax(
                "a column definition list is required for functions returning \"record\"",
            )
            .with_hint("Use RETURNS TABLE (...) or OUT parameters."));
        }
        if let Some(name) = &ty.name
            && ty.data_type == DataType::Jsonb
        {
            let (schema, base) = split_name(name);
            return (self.columns_of_relation(schema, base)?)
                .ok_or_else(|| undefined_object("42704", "type", name));
        }
        Ok(vec![ColumnInfo {
            name: table.into(),
            data_type: ty.data_type.clone(),
        }])
    }
}

// ---- Calls

/// Evaluates expressions for calls.
type Eval<'a> = &'a dyn Fn(&Expr) -> SqlResult<Value>;

impl Session {
    /// The function that a call means, and the values to pass. These are `None` if it is `STRICT`
    /// and gets a NULL.
    fn bind_call(
        &self,
        name: &str,
        args: &[Expr],
        types: impl FnOnce() -> Vec<Option<DataType>>,
        eval: Eval<'_>,
    ) -> SqlResult<(Arc<UserFunction>, Option<Vec<Value>>)> {
        // Finding out the types takes time, and only matters if there is a choice.
        let types = match self.functions_named(name)?.len() {
            0 | 1 => vec![None; args.len()],
            _ => types(),
        };
        let found = self.find_function(name, &given(args, types))?;
        let mut given = Vec::with_capacity(args.len());
        for arg in args {
            given.push(eval(argument_value(arg))?);
        }
        let mut values = Vec::with_capacity(found.sources.len());
        for source in &found.sources {
            values.push(match source {
                Source::Given(i) => given[*i].clone(),
                Source::Rest(i) => Value::array(given[*i..].to_vec())?,
                Source::Default(e) => self.eval_apart(e, &Params::default())?,
            });
        }
        let is_null = found.function.schema.options.strict && values.iter().any(Value::is_null);
        Ok((found.function, (!is_null).then_some(values)))
    }

    fn bind_call_in(
        &self,
        name: &str,
        args: &[Expr],
        env: &RowEnv<'_>,
        ctes: &CteMap,
    ) -> SqlResult<(Arc<UserFunction>, Option<Vec<Value>>)> {
        let types = || {
            self.with_types(env.col_names, env.types, ctes, |types| {
                args.iter().map(|a| static_type(a, types)).collect()
            })
        };
        self.bind_call(name, args, types, &|e| self.eval_expr_full(e, env, ctes))
    }

    /// The value of a call in an expression.
    pub(super) fn call_function(
        &self,
        name: &str,
        args: &[Expr],
        env: &RowEnv<'_>,
        ctes: &CteMap,
    ) -> SqlResult<Value> {
        let (function, values) = self.bind_call_in(name, args, env, ctes)?;
        reject_set(&function)?;
        match values {
            Some(values) => call(Target::Shared(self), &function, values)?.into_value(),
            None => Ok(Value::Null),
        }
    }

    /// The columns and rows of a function in `FROM`.
    #[allow(clippy::type_complexity)]
    pub(super) fn scan_function(
        &self,
        name: &str,
        args: &[Expr],
        names: (&Option<String>, &[String]),
        with_ordinality: bool,
        params: &[Value],
        ctes: &CteMap,
    ) -> SqlResult<(
        Vec<(Option<String>, String)>,
        Vec<DataType>,
        Vec<Vec<Value>>,
    )> {
        let args = (args.iter())
            .map(|e| Ok(self.resolve_expr(e, &[], &[], ctes)?.into_owned()))
            .collect::<SqlResult<Vec<_>>>()?;
        let outer = self.outer();
        let env = RowEnv {
            outer: &outer,
            ..RowEnv::empty(params, &self.branch)
        };
        let types = self.with_types(&[], &[], ctes, |types| {
            args.iter().map(|a| static_type(a, types)).collect()
        });
        let (names, types) = self.function_columns(name, &args, types, names, with_ordinality)?;
        let width = names.len() - usize::from(with_ordinality);
        let (function, values) = self.bind_call_in(name, &args, &env, ctes)?;
        let returns_set = function.schema.returns_set();
        let mut rows = match values {
            Some(values) => match call(Target::Shared(self), &function, values)? {
                Returned::Rows(rows) => rows,
                Returned::Record(record) => {
                    vec![record.values.unwrap_or_else(|| vec![Value::Null; width])]
                }
                // A row that is NULL.
                Returned::Value(Value::Null) => vec![vec![Value::Null; width]],
                other => vec![vec![other.into_value()?]],
            },
            None if returns_set => Vec::new(),
            None => vec![vec![Value::Null; width]],
        };
        for (i, row) in rows.iter_mut().enumerate() {
            self.interrupt.tick()?;
            if row.len() != width {
                return Err(SqlError::Pg {
                    code: "42804",
                    message: "function return row and query-specified return row do not match"
                        .into(),
                });
            }
            if with_ordinality {
                row.push(Value::Int64(i as i64 + 1));
            }
        }
        Ok((names, types, rows))
    }

    /// Run a trigger function, which is found by its name. The result is the row to go on with, or
    /// `None` for NULL: a `BEFORE` trigger then skips the row. What the function writes belongs to
    /// the running statement, like for any other function.
    ///
    /// Nothing else happens in the session meanwhile, so it does not need a fork.
    #[inline(never)]
    pub fn execute_trigger_function(
        &mut self,
        schema: Option<&str>,
        name: &str,
        trigger: TriggerCall,
    ) -> SqlResult<Option<Vec<Value>>> {
        let full_name = match schema {
            Some(schema) => format!("{schema}.{name}"),
            None => name.to_string(),
        };
        let found = self.functions_named(&full_name)?;
        let function = (found.iter().find(|f| f.schema.args.is_empty()))
            .ok_or_else(|| Self::undefined_function(&full_name, &[]))?;
        let body = function.compiled()?;
        self.check_stack()?;
        // What functions in expressions have done comes first.
        self.end_functions(Ok(()))?;
        let budget = self.budget();
        // A statement may change any number of rows, so the limit is for each of them.
        budget.restart_if_idle();
        let settings = &function.schema.options.settings;
        self.interrupted(|s| {
            let mut host = Host::start(Target::Fork(s), settings)?;
            let result = body.fire(&mut host, trigger, &budget);
            host.finish(result)
        })
    }

    /// Run other statements in the middle of the running one, which then goes on.
    fn interrupted<T>(&mut self, f: impl FnOnce(&mut Self) -> SqlResult<T>) -> SqlResult<T> {
        let settings = &self.settings;
        let tx = (self.tx.as_mut())
            .ok_or_else(|| SqlError::internal("a trigger without a transaction"))?;
        let mut statement = self.statement.take();
        statement
            .before_functions
            .get_or_insert_with(|| BeforeFunctions {
                channel_actions: tx.channel_actions.clone(),
                local_settings: tx.local_settings.clone(),
                rollback_settings: tx.rollback_settings.clone(),
                settings: settings.clone(),
            });
        // It notes what `f` replaces.
        let savepoint = tx.savepoint(String::new(), Vec::new());
        tx.savepoints.push(savepoint);
        // `f` may move on to newer commits, but the statement has already read its rows.
        let snapshot = (Arc::clone(&tx.snapshot), tx.cat_ver);
        let outer = self.outer_scope.take();
        let types = self.param_types.take();
        let subqueries = self.subqueries.take();
        let index_use = self.index_use.take();
        let (needs_ctid, where_done) = (self.needs_ctid.get(), self.where_done.take());
        let ctid_use = self.set_ctid_use(CtidUse::default());
        let inserting = self.inserting.take();
        let depth = self.trigger_depth.get();
        self.trigger_depth.set(depth + 1);

        let result = f(self);

        let done = self.tx.as_mut().and_then(|tx| {
            (tx.snapshot, tx.cat_ver) = snapshot;
            tx.savepoints.pop()
        });
        self.trigger_depth.set(depth);
        self.inserting.set(inserting);
        self.set_ctid_use(ctid_use);
        self.needs_ctid.set(needs_ctid);
        self.where_done.set(where_done);
        self.index_use.set(index_use);
        self.subqueries.replace(subqueries);
        self.param_types.replace(types);
        self.outer_scope.replace(outer);
        if let Some(done) = done {
            statement.replaced.extend(done.undo.into_replaced());
        }
        statement
            .new_deps
            .append(&mut self.statement.get_mut().new_deps);
        self.statement.replace(statement);
        result
    }

    /// What the functions of a statement may do together.
    fn budget(&self) -> Budget {
        let mut budget = self.function_budget.borrow_mut();
        budget.get_or_insert_with(Budget::default).clone()
    }

    pub(super) fn check_stack(&self) -> SqlResult<()> {
        let used = match self.stack_start.get() {
            0 => 0,
            start => start.abs_diff(stack_position()),
        };
        if used < MAX_STACK {
            return Ok(());
        }
        Err(SqlError::Pg {
            code: "54001",
            message: "stack depth limit exceeded".into(),
        }
        .with_hint("The function may call itself without an end."))
    }

    /// The function for a new trigger.
    pub(super) fn trigger_function(
        &self,
        schema: Option<&str>,
        name: &str,
    ) -> SqlResult<FunctionSchema> {
        let full_name = match schema {
            Some(schema) => format!("{schema}.{name}"),
            None => name.to_string(),
        };
        let found = self.functions_named(&full_name)?;
        let function = (found.iter().find(|f| f.schema.args.is_empty()))
            .ok_or_else(|| Self::undefined_function(&full_name, &[]))?;
        if !function.schema.is_trigger() {
            return Err(SqlError::Pg {
                code: "42P17",
                message: format!("function {name} must return type trigger"),
            });
        }
        Ok(function.schema.clone())
    }

    /// Messages of `RAISE NOTICE` and the like since the last call, also of a statement that failed.
    pub fn take_notices(&mut self) -> Vec<Notice> {
        std::mem::take(&mut *self.notices.lock().unwrap_or_else(PoisonError::into_inner))
    }

    pub(super) fn notice_count(&self) -> usize {
        (self.notices.lock().unwrap_or_else(PoisonError::into_inner)).len()
    }

    /// Those after `count` are from an attempt to run a statement that did not work out.
    pub(super) fn forget_notices(&self, count: usize) {
        (self.notices.lock().unwrap_or_else(PoisonError::into_inner)).truncate(count);
    }

    fn wants_notice(&self, severity: Severity) -> bool {
        let level = self.setting("client_min_messages").unwrap_or("notice");
        let least = match level.trim_matches('\'').to_ascii_lowercase().as_str() {
            "debug" | "debug1" | "debug2" | "debug3" | "debug4" | "debug5" => Severity::Debug,
            "log" => Severity::Log,
            "warning" => Severity::Warning,
            "error" | "fatal" | "panic" => Severity::Exception,
            _ => Severity::Notice,
        };
        severity == Severity::Info || severity >= least
    }
}

/// An address on the stack.
#[inline(never)]
pub(super) fn stack_position() -> usize {
    let here = 0u8;
    std::ptr::from_ref(std::hint::black_box(&here)) as usize
}

fn reject_set(function: &UserFunction) -> SqlResult<()> {
    if !function.schema.returns_set() {
        return Ok(());
    }
    Err(SqlError::feature_not_supported(
        "set-valued function called in context that cannot accept a set",
    )
    .with_hint("Call the function in FROM."))
}

fn call(target: Target<'_>, function: &UserFunction, values: Vec<Value>) -> SqlResult<Returned> {
    let body = function.compiled()?;
    let session = target.session();
    session.check_stack()?;
    let budget = session.budget();
    let is_volatile = function.schema.options.volatility == Volatility::Volatile;
    if is_volatile {
        count_volatile_call();
    }
    // It sees what the running statement has written so far. Others see what the statement sees.
    let before = match (&target, is_volatile) {
        (Target::Shared(session), true) => session.statement.borrow_mut().before.take(),
        _ => None,
    };
    let shared = match (&target, &before) {
        (Target::Shared(session), Some(_)) => Some(*session),
        _ => None,
    };
    // Only the trigger function itself can read its transition tables.
    let transitions = session.transitions.take();
    let mut target = target;
    let result = (|| {
        let target = match &mut target {
            Target::Shared(session) => Target::Shared(session),
            Target::Fork(session) => Target::Fork(session),
        };
        let mut host = Host::start(target, &function.schema.options.settings)?;
        host.may_write = is_volatile;
        let result = body.call(&mut host, values, &budget);
        host.finish(result)
    })();
    target.session().transitions.replace(transitions);
    if let Some(session) = shared {
        session.statement.borrow_mut().before = before;
    }
    result
}

impl Returned {
    /// As SQL sees it in an expression.
    fn into_value(self) -> SqlResult<Value> {
        match self {
            Self::Void => Ok(Value::Text(String::new())),
            Self::Value(v) => Ok(v),
            Self::Record(record) => record.to_json(),
            Self::Rows(_) => Err(SqlError::internal("unexpected set of rows")),
        }
    }
}

/// `name(...)`, if a query does nothing else.
fn only_call(q: &Query) -> Option<(&str, &[Expr], Option<&String>)> {
    let SetExpr::Select(sel) = &q.body else {
        return None;
    };
    let is_plain = q.with.is_empty()
        && q.order_by.is_empty()
        && q.limit.is_none()
        && q.offset.is_none()
        && q.locking.is_none()
        && sel.from.is_empty()
        && sel.joins.is_empty()
        && sel.where_clause.is_none()
        && sel.group_by.is_empty()
        && sel.having.is_none()
        && sel.distinct_on.is_empty();
    match &sel.projection[..] {
        [SelectItem::Expr { expr, alias }] if is_plain => {
            user_call(expr).map(|(name, args)| (name, args, alias.as_ref()))
        }
        _ => None,
    }
}

fn user_call(expr: &Expr) -> Option<(&str, &[Expr])> {
    match expr {
        Expr::Function {
            name,
            args,
            distinct: false,
            over: None,
            filter: None,
            order_by,
        } if order_by.is_empty() && !is_builtin(name) => Some((name, args)),
        _ => None,
    }
}

// ---- Calls after sorting

/// Calls in a select list that wait until the rows are sorted, limited and locked: a function may
/// write, so it must not run for rows that are left out.
pub(super) struct LateCalls {
    /// The expressions, with the columns below as arguments.
    items: Vec<SelectItem>,
    /// Names in the result of the query that hold their place.
    places: Vec<String>,
    /// Names of the columns that they need.
    arguments: Vec<String>,
}

/// The query that does the rest, if there are such calls.
pub(super) fn take_late_calls(query: &Query) -> Option<(Query, LateCalls)> {
    let SetExpr::Select(sel) = &query.body else {
        return None;
    };
    let keeps_all = query.order_by.is_empty()
        && query.limit.is_none()
        && query.offset.is_none()
        && query.locking.is_none();
    if keeps_all
        || !any_user_call(&sel.projection)
        || sel.distinct
        || !sel.distinct_on.is_empty()
        || !sel.group_by.is_empty()
        || sel.having.is_some()
    {
        return None;
    }
    let is_special = |item: &SelectItem| {
        matches!(item, SelectItem::Expr { expr, .. }
            if contains_aggregate(expr) || contains_window(expr))
    };
    if sel.projection.iter().any(is_special) {
        return None;
    }
    let plan = OutputPlan::new(&query.body, &query.order_by).ok()?;
    if plan.hidden.iter().any(has_user_call) {
        return None;
    }
    let mut calls = LateCalls {
        items: Vec::new(),
        places: Vec::new(),
        arguments: Vec::new(),
    };
    let mut inner = query.clone();
    let SetExpr::Select(sel) = &mut inner.body else {
        return None;
    };
    let mut arguments = Vec::new();
    for key in &plan.sort {
        if matches!(key, SortKey::Column(i) if *i >= sel.projection.len()) {
            return None;
        }
    }
    for (i, item) in sel.projection.iter_mut().enumerate() {
        let name = item_name(item);
        let SelectItem::Expr { expr, alias } = item else {
            continue;
        };
        if !has_user_call(expr)
            || !can_wait(expr, false)
            || contains_srf(expr)
            || plan.sort.contains(&SortKey::Column(i))
        {
            continue;
        }
        let place = format!("\0call{}", calls.places.len());
        *alias = Some(place.clone());
        let mut call = std::mem::replace(expr, Expr::Literal(Value::Null));
        take_arguments(&mut call, &mut arguments);
        calls.places.push(place);
        calls.items.push(SelectItem::Expr {
            expr: call,
            alias: name,
        });
    }
    if calls.items.is_empty() {
        return None;
    }
    for (i, expr) in arguments.into_iter().enumerate() {
        let name = argument_name(i);
        calls.arguments.push(name.clone());
        sel.projection.push(SelectItem::Expr {
            expr,
            alias: Some(name),
        });
    }
    Some((inner, calls))
}

fn argument_name(i: usize) -> String {
    format!("\0argument{i}")
}

/// Whether an expression with calls gives the same when only the columns and subqueries in it are
/// evaluated earlier. A subquery behind a condition may not be needed at all.
fn can_wait(expr: &Expr, is_conditional: bool) -> bool {
    let is_conditional = match expr {
        Expr::Subquery(_) | Expr::Exists { .. } => return !is_conditional,
        Expr::InSubquery { .. } => return !is_conditional && !has_user_call(expr),
        // Not a single value.
        Expr::AnyAll { .. } if has_real_subquery(expr) => return false,
        Expr::Function { name, .. } if has_real_subquery(expr) && is_builtin(name) => true,
        Expr::Case { .. } => true,
        Expr::Binary { op, .. } => is_conditional || matches!(op, BinaryOp::And | BinaryOp::Or),
        _ => is_conditional,
    };
    let mut all = true;
    for_each_child(expr, &mut |e| all = all && can_wait(e, is_conditional));
    all
}

/// Replace the columns and subqueries in `expr` by the names of columns that have their values.
/// Everything else waits, too: it could fail for rows that are left out, or never be needed.
fn take_arguments(expr: &mut Expr, taken: &mut Vec<Expr>) {
    let is_column = |e: &Expr| matches!(e, Expr::Identifier(_) | Expr::CompoundIdent(_));
    let is_constant = |e: &Expr| match e {
        Expr::Literal(_) | Expr::Param(_) => true,
        Expr::Cast { expr, .. } => matches!(**expr, Expr::Literal(_)),
        _ => false,
    };
    let is_plain = |e: &Expr| is_column(e) || is_constant(e);
    let is_taken = match &*expr {
        Expr::Subquery(_) | Expr::InSubquery { .. } | Expr::Exists { .. } => true,
        // Only next to its table does the column of an enum have an order.
        Expr::Binary { left, op, right } => {
            is_plain(left)
                && is_plain(right)
                && (is_column(left) || is_column(right))
                && matches!(
                    op,
                    BinaryOp::Lt | BinaryOp::Lte | BinaryOp::Gt | BinaryOp::Gte
                )
        }
        Expr::Between {
            expr, low, high, ..
        } => is_column(expr) && is_plain(low) && is_plain(high),
        e => is_column(e),
    };
    if is_taken {
        let name = Expr::Identifier(argument_name(taken.len()));
        taken.push(std::mem::replace(expr, name));
        return;
    }
    match expr {
        // The other one is a name.
        Expr::Function { name, args, .. } if name == NAMED_ARG => {
            if let Some(value) = args.last_mut() {
                take_arguments(value, taken);
            }
        }
        _ => for_each_child_mut(expr, &mut |e| take_arguments(e, taken)),
    }
}

impl Session {
    pub(super) fn run_late_calls(
        &self,
        calls: &LateCalls,
        mut result: QueryResult,
        params: &[Value],
        ctes: &CteMap,
    ) -> SqlResult<QueryResult> {
        let position = |name: &String| {
            (result.columns.iter().position(|c| c.name == *name))
                .ok_or_else(|| SqlError::internal("an argument is missing"))
        };
        let places = (calls.places.iter().map(position)).collect::<SqlResult<Vec<_>>>()?;
        let arguments = (calls.arguments.iter().map(position)).collect::<SqlResult<Vec<_>>>()?;
        let names: Vec<_> = calls.arguments.iter().map(|n| (None, n.clone())).collect();
        let types: Vec<DataType> = (arguments.iter())
            .map(|&i| result.columns[i].data_type.clone())
            .collect();
        let rows: Vec<Vec<Value>> = (result.rows.iter())
            .map(|row| arguments.iter().map(|&i| row[i].clone()).collect())
            .collect();
        let items = self.resolve_items(&calls.items, &names, &types, ctes)?;
        let (columns, values) = self.project_rows(&items, &names, &types, &rows, params, ctes)?;
        for (&i, column) in places.iter().zip(columns) {
            result.columns[i] = column;
        }
        let width = result.columns.len() - arguments.len();
        result.columns.truncate(width);
        for (row, values) in result.rows.iter_mut().zip(values) {
            for (&i, value) in places.iter().zip(values) {
                row[i] = value;
            }
            row.truncate(width);
        }
        Ok(result)
    }
}

// ---- Running the SQL of a function

/// The session that runs a function.
enum Target<'a> {
    /// It evaluates an expression right now.
    Shared(&'a Session),
    /// A fork that does nothing else.
    Fork(&'a mut Session),
}

impl Target<'_> {
    fn session(&self) -> &Session {
        match self {
            Self::Shared(session) => session,
            Self::Fork(session) => session,
        }
    }
}

struct Host<'a> {
    target: Target<'a>,
    /// Settings to go back to after the function.
    settings: Vec<(String, Option<String>)>,
    /// Only `VOLATILE` functions may.
    may_write: bool,
}

impl<'a> Host<'a> {
    fn start(target: Target<'a>, settings: &[(String, String)]) -> SqlResult<Self> {
        let mut host = Self {
            target,
            settings: Vec::new(),
            may_write: true,
        };
        for (name, value) in settings {
            if name == "search_path" && !host.target.session().needs_search_path(value) {
                continue;
            }
            let old = host.change(|fork| {
                let old = fork.settings.insert(name.clone(), value.clone());
                fork.schema_cache.get_mut().1.clear();
                Ok(old)
            })?;
            host.settings.push((name.clone(), old));
        }
        Ok(host)
    }

    fn finish<T>(mut self, result: SqlResult<T>) -> SqlResult<T> {
        let settings = std::mem::take(&mut self.settings);
        if !settings.is_empty() {
            self.change(|fork| {
                fork.restore_setting_entries(settings);
                Ok(())
            })?;
        }
        result
    }

    /// Do something that needs a session of its own.
    fn change<T>(&mut self, f: impl FnOnce(&mut Session) -> SqlResult<T>) -> SqlResult<T> {
        match &mut self.target {
            Target::Fork(session) => f(session),
            Target::Shared(session) => {
                let mut fork = match session.fork.take() {
                    Some(fork) => fork,
                    None => session.new_fork()?,
                };
                session.lend_to(&mut fork)?;
                let result = f(&mut fork);
                session.keep_fork(fork);
                result
            }
        }
    }

    /// Do something that only reads.
    fn read<T>(
        &mut self,
        shared: impl FnOnce(&Session) -> SqlResult<T>,
        fork: impl FnOnce(&mut Session) -> SqlResult<T>,
    ) -> SqlResult<T> {
        match &self.target {
            Target::Shared(session) if session.fork.borrow().is_none() => shared(session),
            _ => self.change(fork),
        }
    }
}

impl PlPgSqlHost for Host<'_> {
    fn eval(&mut self, expr: &Expr, params: &Params) -> SqlResult<Value> {
        self.read(
            |session| session.eval_apart(expr, params),
            |fork| {
                if let Some((name, args)) = user_call(expr)
                    && let Some(value) = fork.call_in_fork(name, args, params)?
                {
                    return Ok(value);
                }
                fork.nested(|s| s.eval_apart(expr, params))
            },
        )
    }

    fn execute(
        &mut self,
        stmt: &Statement,
        params: &Params,
        max_rows: Option<usize>,
    ) -> SqlResult<QueryResult> {
        if !self.may_write
            && let Some(what) = written_by(stmt)
        {
            let message = format!("{what} is not allowed in a non-volatile function");
            return Err(SqlError::Pg {
                code: "0A000",
                message,
            });
        }
        if let Statement::Query(q) = stmt
            && q.with.iter().all(|c| matches!(c.body, CteBody::Query(_)))
        {
            return self.read(
                |session| session.query_apart(stmt, q, params, max_rows),
                |fork| {
                    if let Some((name, args, alias)) = only_call(q)
                        && let Some(value) = fork.call_in_fork(name, args, params)?
                    {
                        let column = ColumnInfo {
                            name: alias.map_or_else(|| base_name(name).into(), String::clone),
                            data_type: value.data_type(),
                        };
                        return Ok(QueryResult::rows(vec![column], vec![vec![value]]));
                    }
                    fork.nested(|s| s.query_apart(stmt, q, params, max_rows))
                },
            );
        }
        self.change(|fork| {
            *fork.param_types.get_mut() = params.types.clone();
            fork.nested(|s| s.execute_inner(stmt, &params.values))
        })
    }

    fn table_columns(
        &mut self,
        schema: Option<&str>,
        table: &str,
    ) -> SqlResult<Option<Arc<[ColumnInfo]>>> {
        let find = |session: &Session| {
            let Some(function) = table.strip_suffix("()") else {
                return session.columns_of_relation(schema, table);
            };
            // Stands for the columns of a function in `FROM`.
            let mut columns = Vec::new();
            for f in session.functions_named(function)? {
                let own = session.columns_of_function(&f.schema, base_name(function));
                columns.extend(own.unwrap_or_default());
            }
            Ok(Some(columns))
        };
        let columns = self.read(find, |fork| find(fork))?;
        Ok(columns.map(Into::into))
    }

    fn begin_subtransaction(&mut self) -> SqlResult<()> {
        self.change(|fork| {
            let advisory_locks = fork.store.advisory_locks_of_xact(fork.lock_owner);
            let savepoint = fork.own_tx()?.savepoint(String::new(), advisory_locks);
            fork.own_tx()?.savepoints.push(savepoint);
            Ok(())
        })
    }

    fn commit_subtransaction(&mut self) -> SqlResult<()> {
        self.change(|fork| {
            let savepoints = &mut fork.own_tx()?.savepoints;
            if let Some(done) = savepoints.pop()
                && let Some(outer) = savepoints.last_mut()
            {
                outer.undo.absorb(done.undo);
            }
            Ok(())
        })
    }

    fn rollback_subtransaction(&mut self) -> SqlResult<()> {
        self.change(|fork| {
            let tx = fork.own_tx()?;
            let Some(sp) = tx.savepoints.pop() else {
                return Err(SqlError::internal("no subtransaction to roll back"));
            };
            sp.undo.undo(&mut tx.overlay);
            tx.staged.truncate(sp.staged);
            tx.held_locks.release_since(sp.locks);
            tx.channel_actions.truncate(sp.channel_actions);
            tx.read_only = sp.read_only;
            tx.local_settings = sp.local_settings;
            tx.aborted = false;
            let settings = tx.rollback_settings.split_off(sp.rollback_settings_len);
            (fork.store).advisory_unlock_xact(fork.lock_owner, &sp.advisory_locks);
            fork.restore_setting_entries(settings);
            Ok(())
        })
    }

    fn must_end(&self, _: &SqlError) -> bool {
        self.target.session().retry.get()
    }

    fn notice(&mut self, notice: Notice) {
        let session = self.target.session();
        if session.wants_notice(notice.severity) {
            let mut notices = session
                .notices
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            // Nobody reads more, and not every client reads them at all.
            if notices.len() < MAX_NOTICES {
                notices.push(notice);
            }
        }
    }

    fn check_interrupt(&mut self) -> SqlResult<()> {
        self.target.session().interrupt.check()
    }
}

impl TxState {
    fn savepoint(&mut self, name: String, advisory_locks: Vec<(AdvisoryKey, u32)>) -> Savepoint {
        Savepoint {
            name,
            undo: UndoLog::default(),
            staged: self.staged.len(),
            locks: self.held_locks.mark(),
            advisory_locks,
            local_settings: self.local_settings.clone(),
            rollback_settings_len: self.rollback_settings.len(),
            as_of_commit: self.as_of_commit,
            track_reads: self.track_reads,
            read_only: self.read_only,
            channel_actions: self.channel_actions.len(),
        }
    }

    /// The same transaction for a fork.
    fn fork(&self) -> Self {
        let snapshot = (Arc::clone(&self.snapshot), self.cat_ver);
        Self {
            started_us: self.started_us,
            used: true,
            as_of_commit: self.as_of_commit,
            local_settings: self.local_settings.clone(),
            rollback_settings: self.rollback_settings.clone(),
            overlay: self.overlay.clone(),
            schema_deps: self.schema_deps.clone(),
            held_locks: self.held_locks.share(),
            channel_actions: self.channel_actions.clone(),
            ..Self::new(self.isolation, self.read_only, snapshot, self.track_reads)
        }
    }
}

impl Session {
    /// Whether names could mean something else with this `search_path`. An empty one is there to
    /// be sure that they do not, so it does not have to hide the tables.
    fn needs_search_path(&self, value: &str) -> bool {
        let names = value.split(',').map(|s| s.trim().trim_matches(['"', '\'']));
        let names: Vec<String> = names
            .filter(|s| !matches!(*s, "" | "$user" | "pg_catalog" | "pg_temp"))
            .map(str::to_ascii_lowercase)
            .collect();
        !names.is_empty() && names != self.search_path()
    }

    fn own_tx(&mut self) -> SqlResult<&mut TxState> {
        (self.tx.as_mut()).ok_or_else(|| SqlError::internal("a fork without a transaction"))
    }

    /// Run `f` as if no statement was running, and go back to that one.
    fn apart<T>(&self, params: &Params, f: impl FnOnce() -> SqlResult<T>) -> SqlResult<T> {
        let outer = self.outer_scope.take();
        let types = self.param_types.replace(params.types.clone());
        let subqueries = self.subqueries.take();
        let index_use = self.index_use.take();
        let (needs_ctid, where_done) = (self.needs_ctid.get(), self.where_done.take());
        let ctid_use = self.set_ctid_use(CtidUse::default());
        let result = f();
        self.outer_scope.replace(outer);
        self.param_types.replace(types);
        self.subqueries.replace(subqueries);
        self.index_use.set(index_use);
        self.set_ctid_use(ctid_use);
        self.needs_ctid.set(needs_ctid);
        self.where_done.set(where_done);
        result
    }

    /// The value of `SELECT expr`.
    fn eval_apart(&self, expr: &Expr, params: &Params) -> SqlResult<Value> {
        self.apart(params, || {
            let ctes = self.initial_ctes();
            if contains_aggregate(expr) || contains_window(expr) || contains_srf(expr) {
                let q = select_expr(expr.clone());
                let result = self.exec_query_with_ctes(&q, &params.values, &ctes)?;
                let row = result.rows.into_iter().next();
                return Ok(row.and_then(|mut r| r.pop()).unwrap_or(Value::Null));
            }
            let expr = self.resolve_expr(expr, &[], &[], &ctes)?;
            let env = RowEnv::empty(&params.values, &self.branch);
            self.eval_expr_full(&expr, &env, &ctes)
        })
    }

    fn query_apart(
        &self,
        stmt: &Statement,
        q: &Query,
        params: &Params,
        max_rows: Option<usize>,
    ) -> SqlResult<QueryResult> {
        self.apart(params, || {
            self.check_statement(stmt)?;
            self.set_ctid_use(query_uses_ctid(q));
            let is_plain = q.with.is_empty()
                && q.locking.is_none()
                && q.order_by.is_empty()
                && q.limit.is_none()
                && q.offset.is_none();
            let ctes = self.initial_ctes();
            if is_plain
                && ctes.is_empty()
                && !self.is_as_of_pinned()
                && !self.is_tracking_reads()
                && let Some(result) = self.try_fast_pk_select(q, &params.values)?
            {
                return Ok(result);
            }
            let limited;
            let q = match max_rows.and_then(|n| i64::try_from(n).ok()) {
                // With `FOR UPDATE`, all rows are locked.
                Some(n) if q.limit.is_none() && q.locking.is_none() => {
                    limited = Query {
                        limit: Some(Expr::Literal(Value::Int64(n))),
                        ..q.clone()
                    };
                    &limited
                }
                _ => q,
            };
            self.exec_query_with_ctes(q, &params.values, &ctes)
        })
    }

    /// Run one statement or expression of a function in a fork, like `run_statement`, but without
    /// running it again: only the statement that called the function can do that.
    fn nested<T>(&mut self, f: impl FnOnce(&mut Self) -> SqlResult<T>) -> SqlResult<T> {
        self.outer_scope.take();
        self.subqueries.get_mut().clear();
        self.index_use.take();
        self.set_ctid_use(CtidUse::default());
        // Earlier statements of the function could have changed them.
        let _trgm_guard = trgm::use_session(
            trgm::Limits::from_settings(|n| self.setting(n)),
            self.interrupt.clone(),
        );
        self.start_nested();
        let result = f(self);
        self.keep_pending_locks(result.is_ok());
        let mut result = self.end_functions(result);
        for (name, value, is_local) in self.pending_settings.take() {
            if result.is_ok()
                && let Err(e) = self.apply_set_config(&name, value.as_deref(), is_local)
            {
                result = Err(e);
            }
        }
        let done = self.start_nested();
        if let Some(sp) = self.tx.as_mut().and_then(|tx| tx.savepoints.last_mut()) {
            sp.undo.record(done.replaced);
        }
        result
    }

    /// Forget the state of a statement, except for what the one around it has to take back.
    fn start_nested(&mut self) -> StatementState {
        let statement = self.statement.get_mut();
        let new_deps = std::mem::take(&mut statement.new_deps);
        std::mem::replace(
            statement,
            StatementState {
                new_deps,
                ..StatementState::default()
            },
        )
    }

    /// Call a function without another fork, if it is a function with a single result.
    fn call_in_fork(
        &mut self,
        name: &str,
        args: &[Expr],
        params: &Params,
    ) -> SqlResult<Option<Value>> {
        let (function, values) = self.nested(|s| {
            let types = || {
                s.with_types(&[], &[], &s.initial_ctes(), |types| {
                    args.iter().map(|a| static_type(a, types)).collect()
                })
            };
            s.bind_call(name, args, types, &|e| s.eval_apart(e, params))
        })?;
        reject_set(&function)?;
        let Some(values) = values else {
            return Ok(Some(Value::Null));
        };
        call(Target::Fork(self), &function, values)?
            .into_value()
            .map(Some)
    }

    /// A session that can write while this one evaluates an expression.
    fn new_fork(&self) -> SqlResult<Box<Session>> {
        let Some(tx) = &self.tx else {
            if self.is_tracking_reads() {
                return Err(SqlError::feature_not_supported(
                    "a function that writes in a live query",
                ));
            }
            // The statement runs again, this time in a transaction.
            self.function_may_write.set(true);
            self.retry.set(true);
            return Err(SqlError::serialization_failure());
        };
        let mut tx = tx.fork();
        tx.held_locks
            .extend(self.pending_locks.borrow().guards.share());
        let savepoint = tx.savepoint(String::new(), Vec::new());
        tx.savepoints.push(savepoint);
        Ok(Box::new(Session {
            store: self.store.clone(),
            branch: self.branch.clone(),
            branch_id: self.branch_id,
            catalog: self.catalog.clone(),
            checked_deletes: self.checked_deletes.clone(),
            database: self.database.clone(),
            db_prefix: self.db_prefix.clone(),
            tx: Some(tx),
            as_of_commit: self.as_of_commit,
            track_reads: self.track_reads,
            last_commit_id: self.last_commit_id,
            channel_actions: Vec::new(),
            last_read_set: RefCell::new(None),
            settings: self.settings.clone(),
            startup_settings: self.startup_settings.clone(),
            pending_settings: RefCell::default(),
            schema_cache: self.schema_cache.clone(),
            virtual_columns: RefCell::default(),
            directory: self.directory.clone(),
            references_cache: self.references_cache.clone(),
            outer_scope: RefCell::default(),
            in_statement: true,
            statement: RefCell::default(),
            param_types: RefCell::default(),
            statement_locks: LockSet::default(),
            earlier_locks: RefCell::default(),
            retry: Cell::new(false),
            view_depth: self.view_depth.clone(),
            enums_of_views: RefCell::default(),
            subqueries: RefCell::default(),
            index_use: Cell::default(),
            pending_locks: RefCell::default(),
            needs_ctid: Cell::new(false),
            ctid_use: RefCell::default(),
            where_done: Cell::new(false),
            read_all_columns: self.read_all_columns.clone(),
            changed_session_locks: Cell::new(false),
            #[cfg(test)]
            forget_column: self.forget_column.clone(),
            #[cfg(test)]
            missed_column: RefCell::default(),
            lock_owner: self.lock_owner,
            used_sequences: RefCell::default(),
            inserting: Cell::default(),
            interrupt: Arc::clone(&self.interrupt),
            transitions: RefCell::default(),
            trigger_depth: self.trigger_depth.clone(),
            functions_cache: self.functions_cache.clone(),
            function_budget: RefCell::new(Some(self.budget())),
            function_may_write: Cell::new(false),
            stack_start: self.stack_start.clone(),
            fork: RefCell::default(),
            is_fork: true,
            notices: Arc::clone(&self.notices),
        }))
    }

    /// Lend a fork what only one session can have at a time, until `keep_fork`.
    fn lend_to(&self, fork: &mut Session) -> SqlResult<()> {
        // `set_config()` in the statement, before this call.
        let (own, pending): (Vec<_>, Vec<_>) = (self.pending_settings.take().into_iter())
            .partition(|(name, ..)| name.starts_with("kvist."));
        self.pending_settings.replace(own);
        for (name, value, is_local) in pending {
            fork.apply_set_config(&name, value.as_deref(), is_local)?;
        }
        fork.used_sequences.swap(&self.used_sequences);
        fork.earlier_locks.swap(&self.earlier_locks);
        Ok(())
    }

    /// Put a fork back after it was used.
    fn keep_fork(&self, fork: Box<Session>) {
        fork.used_sequences.swap(&self.used_sequences);
        fork.earlier_locks.swap(&self.earlier_locks);
        self.retry.set(self.retry.get() || fork.retry.get());
        if fork.changed_session_locks.get() {
            self.changed_session_locks.set(true);
        }
        self.fork.replace(Some(fork));
    }

    /// Take over what functions have done in a fork, or forget it if the statement failed.
    pub(super) fn end_functions<T>(&mut self, result: SqlResult<T>) -> SqlResult<T> {
        let Some(mut fork) = self.fork.get_mut().take() else {
            return result;
        };
        self.retry.set(self.retry.get() || fork.retry.get());
        if result.is_err()
            && self.retry.get()
            && let (Some(tx), Some(done)) = (&mut self.tx, &mut fork.tx)
        {
            // The next attempt needs them again.
            tx.held_locks
                .extend_new(std::mem::take(&mut done.held_locks));
        }
        let result = result?;
        let (Some(tx), Some(done)) = (&mut self.tx, fork.tx.take()) else {
            return Err(SqlError::internal("a fork without a transaction"));
        };
        let statement = self.statement.get_mut();
        for sp in done.savepoints {
            statement.replaced.extend(sp.undo.into_replaced());
        }
        for (key, seen) in done.schema_deps {
            if let std::collections::btree_map::Entry::Vacant(e) = tx.schema_deps.entry(key) {
                statement.new_deps.push(e.key().clone());
                e.insert(seen);
            }
        }
        tx.overlay = done.overlay;
        tx.staged.extend(done.staged);
        tx.held_locks.extend_new(done.held_locks);
        tx.read_keys.get_mut().extend(done.read_keys.into_inner());
        tx.read_ranges
            .get_mut()
            .extend(done.read_ranges.into_inner());
        (tx.full_table_scans.get_mut()).extend(done.full_table_scans.into_inner());
        let before = BeforeFunctions {
            channel_actions: std::mem::replace(&mut tx.channel_actions, done.channel_actions),
            local_settings: std::mem::replace(&mut tx.local_settings, done.local_settings),
            rollback_settings: std::mem::replace(&mut tx.rollback_settings, done.rollback_settings),
            settings: std::mem::replace(&mut self.settings, std::mem::take(&mut fork.settings)),
        };
        if self.settings != before.settings {
            self.schema_cache.get_mut().1.clear();
        }
        // Another attempt to run the statement starts from there.
        statement.before_functions.get_or_insert(before);
        Ok(result)
    }

    /// The same before the statement goes on to change `rows`, which it found without seeing what
    /// its functions wrote. From here on, it sees that.
    pub(super) fn end_functions_on(
        &mut self,
        table: &TableSchema,
        rows: &[(Vec<u8>, Vec<Value>)],
    ) -> SqlResult<()> {
        if let Some(changes) = self.changed_by_functions() {
            let is_changed =
                |key: &[u8]| changes.contains_key(&[&self.db_prefix[..], key].concat());
            if is_changed(&table.catalog_key()) {
                return Err(table_changed_by_function());
            }
            if rows.iter().any(|(key, _)| is_changed(key)) {
                return Err(modified_by_function());
            }
        }
        self.end_functions(Ok(()))
    }

    /// What functions have changed in a fork, with the new values.
    fn changed_by_functions(&self) -> Option<BTreeMap<Vec<u8>, Option<Vec<u8>>>> {
        let fork = self.fork.borrow();
        let tx = fork.as_ref()?.tx.as_ref()?;
        let keys = (tx.savepoints.iter())
            .flat_map(|sp| sp.undo.added.iter().chain(sp.undo.replaced.keys()))
            .filter(|key| !is_counter_key(strip_db_namespace(key)));
        let value = |key: &Vec<u8>| {
            tx.overlay
                .get(key)
                .and_then(|v| v.as_deref().map(<[u8]>::to_vec))
        };
        Some(keys.map(|key| (key.clone(), value(key))).collect())
    }

    /// The same before the statement writes `batch`. Most statements have called their functions
    /// before they looked for conflicts. The others, such as `ON CONFLICT DO UPDATE SET n = f()`,
    /// can't go on if a function changed something that they rely on.
    pub(super) fn end_functions_before(
        &mut self,
        batch: &WriteBatch,
        effects: &Effects,
        db_prefix: &[u8],
    ) -> SqlResult<()> {
        let changes = self.changed_by_functions().unwrap_or_default();
        if !changes.is_empty() {
            let is_written = (batch.ops().iter()).any(|op| {
                let (KvOp::Put { key, .. } | KvOp::Delete { key }) = op;
                changes.contains_key(key)
            });
            let changed_in = |prefix: &Vec<u8>, is_gone: bool| {
                let prefix = [db_prefix, prefix].concat();
                (changes.range(prefix.clone()..))
                    .take_while(|(key, _)| key.starts_with(&prefix))
                    .any(|(_, value)| !is_gone || value.is_none())
            };
            // It has used the tables as they were.
            if effects.catalog.iter().any(|key| changed_in(key, false)) {
                return Err(table_changed_by_function());
            }
            let mut is_related = is_written
                || effects.unique.iter().any(|p| changed_in(p, false))
                || effects.parents.iter().any(|p| changed_in(p, true));
            for (key, value) in &changes {
                if is_related || (effects.children.is_empty() && effects.scanned.is_empty()) {
                    break;
                }
                let Some(table) = key.strip_prefix(db_prefix).and_then(row_key_table_id) else {
                    continue;
                };
                is_related = effects.scanned.contains(&table);
                if let Some(value) = value
                    && effects.children.iter().any(|c| c.table_id == table)
                {
                    let row = crate::types::decode_row(value)?;
                    let mut children = effects.children.iter().filter(|c| c.table_id == table);
                    is_related |= children.any(|c| c.matches(&row));
                }
            }
            if is_related {
                return Err(modified_by_function());
            }
        }
        self.end_functions(Ok(()))
    }

    /// Whether functions that ran in a fork hold this lock.
    pub(super) fn fork_holds_lock(&self, key: &[u8]) -> bool {
        (self.fork.borrow().as_ref()).is_some_and(|fork| fork.holds_lock(key))
    }
}

fn select_expr(expr: Expr) -> Query {
    Query {
        with: Vec::new(),
        recursive: false,
        body: SetExpr::Select(Box::new(SelectStmt {
            distinct: false,
            distinct_on: Vec::new(),
            projection: vec![SelectItem::Expr { expr, alias: None }],
            from: Vec::new(),
            joins: Vec::new(),
            where_clause: None,
            group_by: Vec::new(),
            having: None,
        })),
        order_by: Vec::new(),
        limit: None,
        offset: None,
        locking: None,
        id: QueryId::default(),
    }
}

pub(super) fn table_changed_by_function() -> SqlError {
    SqlError::Pg {
        code: "55006",
        message: "a function cannot change a table that is being used by the statement that calls \
                  it"
        .into(),
    }
}

pub(super) fn modified_by_function() -> SqlError {
    SqlError::Pg {
        code: "27000",
        message: "tuple to be updated was already modified by an operation triggered by the \
                  current command"
            .into(),
    }
}

/// What a statement does that only a `VOLATILE` function may do.
fn written_by(stmt: &Statement) -> Option<&'static str> {
    Some(match stmt {
        Statement::Query(q) => {
            let body = |c: &Cte| match c.body {
                CteBody::Insert(_) => Some("INSERT"),
                CteBody::Update(_) => Some("UPDATE"),
                CteBody::Delete(_) => Some("DELETE"),
                CteBody::Query(_) => None,
            };
            let locks = || q.locking.as_ref().map(|_| "SELECT FOR UPDATE");
            return q.with.iter().find_map(body).or_else(locks);
        }
        Statement::Insert(_) => "INSERT",
        Statement::Update(_) => "UPDATE",
        Statement::Delete(_) => "DELETE",
        Statement::Show { .. } | Statement::Explain { .. } => return None,
        _ => "this command",
    })
}

/// State of a transaction before a statement took over what its functions did.
pub(super) struct BeforeFunctions {
    channel_actions: Vec<ChannelAction>,
    local_settings: Vec<(String, Option<String>)>,
    rollback_settings: Vec<(String, Option<String>)>,
    settings: HashMap<String, String>,
}

impl Session {
    /// For another attempt to run a statement in the open transaction.
    pub(super) fn undo_functions(&mut self) {
        if let Some(before) = self.statement.get_mut().before_functions.take()
            && let Some(tx) = &mut self.tx
        {
            tx.channel_actions = before.channel_actions;
            tx.local_settings = before.local_settings;
            tx.rollback_settings = before.rollback_settings;
            self.settings = before.settings;
            self.schema_cache.get_mut().1.clear();
        }
    }

    /// Tell the fork that this session has taken more locks, as they have the same owner.
    pub(super) fn share_locks(&self, locks: &LockSet) {
        if let Some(fork) = &mut *self.fork.borrow_mut()
            && let Some(tx) = &mut fork.tx
        {
            tx.held_locks.extend_new(locks.share());
        }
    }
}

/// Where a session keeps its notices, which its forks share.
pub(super) type Notices = Arc<Mutex<Vec<Notice>>>;
