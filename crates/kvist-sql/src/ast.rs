use serde::{Deserialize, Serialize};

use crate::builtins::is_builtin;
use crate::multimodal::VectorMetric;
use crate::plpgsql::{TriggerEvent, TriggerLevel, TriggerTime};
use crate::types::{DataType, Value};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum IsolationLevel {
    #[default]
    ReadCommitted,
    RepeatableRead,
    Serializable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RowLockMode {
    Update,
    NoKeyUpdate,
    Share,
    KeyShare,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LockWaitPolicy {
    Wait,
    NoWait,
    SkipLocked,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LockClause {
    pub mode: RowLockMode,
    pub of_tables: Vec<String>,
    pub wait: LockWaitPolicy,
}

#[derive(Debug, Clone)]
pub enum Statement {
    Query(Query),
    CreateDatabase {
        name: String,
        if_not_exists: bool,
        template: Option<String>,
    },
    DropDatabase {
        name: String,
        if_exists: bool,
    },
    CreateSchema {
        name: String,
        if_not_exists: bool,
    },
    DropSchema {
        name: String,
        if_exists: bool,
        cascade: bool,
    },
    CreateTable(CreateTableStmt),
    DropTables {
        names: Vec<(Option<String>, String)>,
        if_exists: bool,
        cascade: bool,
    },
    Truncate {
        tables: Vec<(Option<String>, String)>,
        cascade: bool,
        restart_identity: bool,
    },
    CopyFromStdin {
        schema: Option<String>,
        table: String,
        columns: Option<Vec<String>>,
        format: CopyFormat,
    },
    CopyToStdout {
        source: CopySource,
        format: CopyFormat,
    },
    CreateSequence {
        schema: Option<String>,
        name: String,
        if_not_exists: bool,
        options: SequenceOptions,
    },
    AlterSequence {
        schema: Option<String>,
        name: String,
        if_exists: bool,
        action: AlterSequenceAction,
    },
    DropSequences {
        names: Vec<(Option<String>, String)>,
        if_exists: bool,
        cascade: bool,
    },
    AlterEnum {
        schema: Option<String>,
        name: String,
        action: AlterEnumAction,
    },
    Vacuum,
    Analyze,
    /// Forget a prepared statement, or all of them.
    Deallocate(Option<String>),
    ResetAll,
    DiscardAll,
    AlterTable {
        schema: Option<String>,
        name: String,
        actions: Vec<AlterTableAction>,
    },
    CreateIndex(CreateIndexStmt),
    DropIndex {
        schema: Option<String>,
        name: String,
        if_exists: bool,
    },
    CreateView {
        schema: Option<String>,
        name: String,
        or_replace: bool,
        query: Box<Query>,
    },
    DropView {
        schema: Option<String>,
        name: String,
        if_exists: bool,
    },
    CreateEnum {
        schema: Option<String>,
        name: String,
        variants: Vec<String>,
    },
    DropType {
        schema: Option<String>,
        name: String,
        if_exists: bool,
        cascade: bool,
    },
    CreateFunction(Box<CreateFunctionStmt>),
    CreateTrigger(Box<CreateTriggerStmt>),
    DropTrigger {
        name: String,
        schema: Option<String>,
        table: String,
        if_exists: bool,
    },
    DropFunctions {
        functions: Vec<FunctionRef>,
        if_exists: bool,
        cascade: bool,
    },
    Insert(InsertStmt),
    Update(UpdateStmt),
    Delete(DeleteStmt),
    Begin {
        isolation: Option<IsolationLevel>,
        read_only: Option<bool>,
    },
    Commit,
    Rollback {
        to_savepoint: Option<String>,
    },
    Savepoint(String),
    ReleaseSavepoint(String),
    CreateExtensions {
        names: Vec<String>,
        if_not_exists: bool,
        schema: Option<String>,
        version: Option<String>,
    },
    DropExtensions {
        names: Vec<String>,
        if_exists: bool,
        cascade: bool,
    },
    Set {
        name: String,
        value: String,
        is_local: bool,
    },
    Show {
        name: String,
    },
    Listen {
        channel: String,
    },
    Unlisten {
        channel: Option<String>,
    },
    Notify {
        channel: String,
        payload: Option<String>,
    },
    Explain {
        analyze: bool,
        inner: Box<Statement>,
    },
    Empty,
}

/// `CREATE [OR REPLACE] FUNCTION`
#[derive(Debug, Clone)]
pub struct CreateFunctionStmt {
    pub schema: Option<String>,
    pub name: String,
    pub or_replace: bool,
    pub args: Vec<FunctionArg>,
    /// `None` if it follows from the `OUT` arguments.
    pub returns: Option<FunctionReturns>,
    pub language: String,
    pub body: String,
    pub options: FunctionOptions,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FunctionArg {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub mode: FunctionArgMode,
    pub ty: FunctionType,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<Expr>,
}

impl FunctionArg {
    /// Whether a caller passes a value for it.
    pub fn is_input(&self) -> bool {
        !matches!(self.mode, FunctionArgMode::Out | FunctionArgMode::Table)
    }

    pub fn is_output(&self) -> bool {
        !matches!(self.mode, FunctionArgMode::In | FunctionArgMode::Variadic)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum FunctionArgMode {
    #[default]
    In,
    Out,
    InOut,
    /// The last one, an array of all further values.
    Variadic,
    /// A column of `RETURNS TABLE (...)`.
    Table,
}

/// The type of an argument or a result. As in PostgreSQL, `varchar(10)` has no length here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FunctionType {
    pub data_type: DataType,
    /// The name of a type that is not built in: an enum, a table whose rows are meant, `record`,
    /// `void` or `trigger`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// `[schema.]table.column%TYPE`, until the function is created.
    #[serde(skip)]
    pub column: Option<Vec<String>>,
}

impl FunctionType {
    pub fn is(&self, name: &str) -> bool {
        self.name.as_deref() == Some(name)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum FunctionReturns {
    One(FunctionType),
    /// Also `RETURNS TABLE (...)`, whose columns are arguments.
    SetOf(FunctionType),
}

impl FunctionReturns {
    pub fn ty(&self) -> &FunctionType {
        match self {
            Self::One(ty) | Self::SetOf(ty) => ty,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FunctionOptions {
    #[serde(default)]
    pub volatility: Volatility,
    /// `STRICT`: the result is NULL if any argument is.
    #[serde(default)]
    pub strict: bool,
    #[serde(default)]
    pub security_definer: bool,
    #[serde(default)]
    pub leakproof: bool,
    #[serde(default)]
    pub parallel: ParallelSafety,
    /// `SET name = value`: settings while the function runs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub settings: Vec<(String, String)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum Volatility {
    #[default]
    Volatile,
    Stable,
    Immutable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum ParallelSafety {
    #[default]
    Unsafe,
    Restricted,
    Safe,
}

#[derive(Debug, Clone)]
pub struct CreateTriggerStmt {
    pub name: String,
    pub or_replace: bool,
    /// The table or view.
    pub schema: Option<String>,
    pub table: String,
    pub time: TriggerTime,
    pub level: TriggerLevel,
    pub events: TriggerEvents,
    /// The names in `REFERENCING OLD TABLE AS a NEW TABLE AS b`.
    pub old_table: Option<String>,
    pub new_table: Option<String>,
    /// `WHEN (...)`
    pub condition: Option<Expr>,
    pub function_schema: Option<String>,
    pub function: String,
    pub args: Vec<String>,
}

/// What a trigger waits for.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TriggerEvents {
    #[serde(default)]
    pub insert: bool,
    #[serde(default)]
    pub update: bool,
    #[serde(default)]
    pub delete: bool,
    #[serde(default)]
    pub truncate: bool,
    /// `UPDATE OF a, b`. Empty for all columns.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub columns: Vec<String>,
}

impl TriggerEvents {
    pub fn includes(&self, event: TriggerEvent) -> bool {
        match event {
            TriggerEvent::Insert => self.insert,
            TriggerEvent::Update => self.update,
            TriggerEvent::Delete => self.delete,
            TriggerEvent::Truncate => self.truncate,
        }
    }
}

/// A function that `DROP FUNCTION` names.
#[derive(Debug, Clone)]
pub struct FunctionRef {
    pub schema: Option<String>,
    pub name: String,
    /// `None` without parentheses. Then there must be only one with this name.
    pub args: Option<Vec<FunctionArg>>,
}

/// What `COPY ... TO STDOUT` sends.
#[derive(Debug, Clone)]
pub enum CopySource {
    Table {
        schema: Option<String>,
        table: String,
        columns: Option<Vec<String>>,
    },
    Query(Box<Query>),
}

/// The options of `COPY`. All special characters are ASCII.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CopyFormat {
    pub delimiter: u8,
    /// Stands for `NULL`.
    pub null: String,
    /// Stands for the default of a column.
    pub default: Option<String>,
    pub header: CopyHeader,
    /// `None` for the text format.
    pub csv: Option<CsvFormat>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CopyHeader {
    #[default]
    None,
    Present,
    /// The names have to be those of the columns.
    Match,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CsvFormat {
    pub quote: u8,
    pub escape: u8,
    pub force_quote: ColumnChoice,
    pub force_not_null: ColumnChoice,
    pub force_null: ColumnChoice,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ColumnChoice {
    All,
    Only(Vec<String>),
}

impl ColumnChoice {
    pub fn includes(&self, name: &str) -> bool {
        match self {
            Self::All => true,
            Self::Only(names) => names.iter().any(|n| n.eq_ignore_ascii_case(name)),
        }
    }
}

/// The options of `CREATE SEQUENCE` and `ALTER SEQUENCE` that are given.
#[derive(Debug, Clone, Default)]
pub struct SequenceOptions {
    pub data_type: Option<DataType>,
    pub start: Option<i64>,
    /// `RESTART` without a value is `Some(None)`.
    pub restart: Option<Option<i64>>,
    pub increment: Option<i64>,
    /// `NO MINVALUE` is `Some(None)`.
    pub min_value: Option<Option<i64>>,
    pub max_value: Option<Option<i64>>,
    pub cycle: Option<bool>,
    pub cache: Option<i64>,
    /// `OWNED BY NONE` is `Some(None)`.
    pub owned_by: Option<Option<SequenceOwner>>,
    /// `SEQUENCE NAME` of an identity column.
    pub name: Option<(Option<String>, String)>,
}

#[derive(Debug, Clone)]
pub struct SequenceOwner {
    pub schema: Option<String>,
    pub table: String,
    pub column: String,
}

#[derive(Debug, Clone)]
pub enum AlterSequenceAction {
    Set(Box<SequenceOptions>),
    Rename(String),
    SetSchema(String),
}

#[derive(Debug, Clone)]
pub enum AlterEnumAction {
    AddValue {
        value: String,
        if_not_exists: bool,
        position: Option<EnumPosition>,
    },
    RenameValue {
        from: String,
        to: String,
    },
    Rename(String),
    /// Nothing that has a meaning here, like a new owner.
    Nothing,
}

#[derive(Debug, Clone)]
pub enum EnumPosition {
    Before(String),
    After(String),
}

impl Statement {
    /// True if running this can never change data, schema, settings of others, locks or the live
    /// queries of clients. Data-modifying CTEs are only allowed at the top level of a query.
    pub fn is_read_only(&self) -> bool {
        match self {
            Self::Query(q) => {
                q.with.iter().all(|c| matches!(c.body, CteBody::Query(_)))
                    // Going through the serialized form reaches every nested expression and query,
                    // also in parts of the syntax tree that are added later.
                    && serde_json::to_value(q).is_ok_and(|q| !has_side_effect(&q))
            }
            Self::CopyToStdout {
                source: CopySource::Query(q),
                ..
            } => Self::Query((**q).clone()).is_read_only(),
            Self::CopyToStdout { .. } => true,
            Self::Explain { inner, .. } => inner.is_read_only(),
            Self::Show { .. } | Self::Deallocate(_) | Self::Empty => true,
            _ => false,
        }
    }
}

/// Whether a serialized query locks rows, or calls a function that changes shared state.
fn has_side_effect(node: &serde_json::Value) -> bool {
    use serde_json::Value;
    match node {
        Value::Array(items) => items.iter().any(has_side_effect),
        Value::Object(fields) => fields.iter().any(|(key, value)| {
            let here = match key.as_str() {
                "locking" => !value.is_null(),
                "Function" => value["name"].as_str().is_some_and(|name| {
                    let name = name.to_ascii_lowercase();
                    let name = name.rsplit('.').next().unwrap_or_default();
                    name.contains("advisory_")
                        || name.starts_with("kvist_register_")
                        || name.starts_with("kvist_unregister_")
                        || matches!(name, "nextval" | "setval" | "set_config" | "set_limit")
                        // Only the catalog could tell.
                        || !is_builtin(name)
                }),
                _ => false,
            };
            here || has_side_effect(value)
        }),
        _ => false,
    }
}

#[derive(Debug, Clone)]
pub struct CreateTableStmt {
    pub schema: Option<String>,
    pub name: String,
    pub if_not_exists: bool,
    pub columns: Vec<ColumnDef>,
    pub table_constraints: Vec<TableConstraint>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ColumnDef {
    pub name: String,
    pub data_type: DataType,
    pub nullable: bool,
    pub primary_key: bool,
    pub unique: bool,
    /// `SERIAL` or identity. A stored column only has this if it was created before there were
    /// sequences: its values then come from a counter of the table.
    pub auto_increment: bool,
    pub default_expr: Option<Expr>,
    pub check_expr: Option<Expr>,
    pub references: Option<ForeignKeyRef>,
    /// Also the length of `varchar(n)`.
    #[serde(default)]
    pub numeric_precision: Option<u16>,
    #[serde(default)]
    pub numeric_scale: Option<u16>,
    #[serde(default)]
    pub type_display: Option<String>,
    #[serde(default)]
    pub char_max_length: Option<u32>,
    /// `GENERATED ALWAYS AS (...) STORED`
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generated_expr: Option<Expr>,
    /// Whether this is an identity column. Its default is then the next value of its sequence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<Identity>,
    /// Options of the sequence to create for a new `SERIAL` or identity column.
    #[serde(skip)]
    pub sequence_options: Option<Box<SequenceOptions>>,
}

/// `GENERATED ... AS IDENTITY`
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Identity {
    Always,
    ByDefault,
}

/// `INSERT ... OVERRIDING ... VALUE`
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Overriding {
    /// Take the given values, even for `GENERATED ALWAYS`.
    System,
    /// Ignore the given values of identity columns.
    User,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum ForeignKeyAction {
    #[default]
    NoAction,
    Restrict,
    Cascade,
    SetNull,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ForeignKeyRef {
    #[serde(default)]
    pub schema: Option<String>,
    pub table: String,
    /// `None` is the primary key of `table`.
    pub column: Option<String>,
    #[serde(default)]
    pub on_delete: ForeignKeyAction,
    #[serde(default)]
    pub on_update: ForeignKeyAction,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum TableConstraint {
    PrimaryKey {
        name: Option<String>,
        columns: Vec<String>,
        /// The columns of `INCLUDE`.
        #[serde(default)]
        include: Vec<String>,
    },
    Unique {
        name: Option<String>,
        columns: Vec<String>,
        #[serde(default)]
        include: Vec<String>,
    },
    ForeignKey {
        name: Option<String>,
        columns: Vec<String>,
        #[serde(default)]
        ref_schema: Option<String>,
        ref_table: String,
        ref_columns: Vec<String>,
        #[serde(default)]
        on_delete: ForeignKeyAction,
        #[serde(default)]
        on_update: ForeignKeyAction,
    },
    Check {
        name: Option<String>,
        expr: Expr,
    },
}

#[derive(Debug, Clone)]
#[allow(clippy::large_enum_variant)]
pub enum AlterTableAction {
    AddColumn {
        col: ColumnDef,
        /// Those of the column that `col` can't hold, because they have a name.
        constraints: Vec<TableConstraint>,
        if_not_exists: bool,
    },
    DropColumn {
        name: String,
        if_exists: bool,
        cascade: bool,
    },
    RenameColumn {
        old: String,
        new: String,
    },
    RenameTable(String),
    AddPrimaryKey(Vec<String>),
    AlterColumnSetNotNull(String),
    AlterColumnDropNotNull(String),
    AlterColumnSetDefault {
        name: String,
        expr: Expr,
    },
    AlterColumnDropDefault(String),
    /// `ADD GENERATED ... AS IDENTITY`
    AlterColumnAddIdentity {
        name: String,
        identity: Identity,
        options: Box<SequenceOptions>,
    },
    /// `SET GENERATED ...`, `SET <sequence option>` and `RESTART`
    AlterColumnSetIdentity {
        name: String,
        identity: Option<Identity>,
        options: Box<SequenceOptions>,
    },
    AlterColumnDropIdentity {
        name: String,
        if_exists: bool,
    },
    /// `SET EXPRESSION AS (...)`
    AlterColumnSetExpression {
        name: String,
        expr: Expr,
    },
    AlterColumnDropExpression {
        name: String,
        if_exists: bool,
    },
    /// Nothing that has a meaning here, like a new owner.
    Nothing,
    AlterColumnType {
        name: String,
        data_type: DataType,
        numeric_precision: Option<u16>,
        numeric_scale: Option<u16>,
        type_display: Option<String>,
        char_max_length: Option<u32>,
        using: Option<Expr>,
    },
    AddConstraint(TableConstraint),
    DropConstraint {
        name: String,
        if_exists: bool,
        cascade: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum IndexMethod {
    BTree,
    Gin,
    Bm25,
    Hnsw,
    /// Over spatial types. It has no entries, and queries do not use it.
    Gist,
}

#[derive(Debug, Clone)]
pub struct CreateIndexStmt {
    pub schema: Option<String>,
    pub name: String,
    pub table: String,
    pub columns: Vec<String>,
    pub expressions: Vec<Expr>,
    /// The columns of `INCLUDE`.
    pub include: Vec<String>,
    pub where_clause: Option<Expr>,
    pub unique: bool,
    pub if_not_exists: bool,
    pub method: IndexMethod,
    /// Distance an HNSW index is built for.
    pub metric: VectorMetric,
    /// See [`crate::catalog::IndexSchema::access_method`].
    pub access_method: Option<String>,
    /// See [`crate::catalog::IndexSchema::operator_classes`].
    pub operator_classes: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InsertStmt {
    #[serde(default)]
    pub with: Vec<Cte>,
    #[serde(default)]
    pub recursive: bool,
    #[serde(default)]
    pub schema: Option<String>,
    pub table: String,
    #[serde(default)]
    pub alias: Option<String>,
    pub columns: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overriding: Option<Overriding>,
    pub source: InsertSource,
    pub on_conflict: Option<OnConflict>,
    pub returning: Vec<SelectItem>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum InsertSource {
    Values(Vec<Vec<Expr>>),
    Query(Box<Query>),
    DefaultValues,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OnConflict {
    #[serde(default)]
    pub constraint_name: Option<String>,
    pub target_columns: Vec<String>,
    #[serde(default)]
    pub target_where: Option<Expr>,
    pub action: OnConflictAction,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum OnConflictAction {
    DoNothing,
    DoUpdate {
        assignments: Vec<(String, Expr)>,
        where_clause: Option<Expr>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdateStmt {
    #[serde(default)]
    pub with: Vec<Cte>,
    #[serde(default)]
    pub recursive: bool,
    #[serde(default)]
    pub schema: Option<String>,
    pub table: String,
    pub alias: Option<String>,
    pub assignments: Vec<(String, Expr)>,
    #[serde(default)]
    pub from: Vec<TableFactor>,
    #[serde(default)]
    pub from_joins: Vec<Join>,
    pub where_clause: Option<Expr>,
    pub returning: Vec<SelectItem>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeleteStmt {
    #[serde(default)]
    pub with: Vec<Cte>,
    #[serde(default)]
    pub recursive: bool,
    #[serde(default)]
    pub schema: Option<String>,
    pub table: String,
    pub alias: Option<String>,
    #[serde(default)]
    pub using: Vec<TableFactor>,
    #[serde(default)]
    pub using_joins: Vec<Join>,
    pub where_clause: Option<Expr>,
    pub returning: Vec<SelectItem>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum CteBody {
    Query(Box<Query>),
    Insert(Box<InsertStmt>),
    Update(Box<UpdateStmt>),
    Delete(Box<DeleteStmt>),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(try_from = "StoredCte")]
pub struct Cte {
    pub name: String,
    pub columns: Vec<String>,
    pub body: CteBody,
}

/// A CTE in a view. Before it could write, it had a `query` in place of the `body`.
#[derive(Deserialize)]
struct StoredCte {
    name: String,
    columns: Vec<String>,
    body: Option<CteBody>,
    query: Option<Box<Query>>,
}

impl TryFrom<StoredCte> for Cte {
    type Error = &'static str;

    fn try_from(cte: StoredCte) -> Result<Self, Self::Error> {
        let old = || cte.query.map(CteBody::Query);
        Ok(Self {
            body: cte.body.or_else(old).ok_or("a CTE without a body")?,
            name: cte.name,
            columns: cte.columns,
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Query {
    pub with: Vec<Cte>,
    #[serde(default)]
    pub recursive: bool,
    pub body: SetExpr,
    pub order_by: Vec<OrderByExpr>,
    pub limit: Option<Expr>,
    pub offset: Option<Expr>,
    #[serde(default)]
    pub locking: Option<LockClause>,
    #[serde(skip)]
    pub id: QueryId,
}

/// Unique per parsed query, and higher than those of queries parsed before. Copies share it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct QueryId(u64);

impl Default for QueryId {
    fn default() -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        Self(NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum SetExpr {
    Select(Box<SelectStmt>),
    Query(Box<Query>),
    Union {
        left: Box<SetExpr>,
        right: Box<SetExpr>,
        all: bool,
    },
    Intersect {
        left: Box<SetExpr>,
        right: Box<SetExpr>,
        all: bool,
    },
    Except {
        left: Box<SetExpr>,
        right: Box<SetExpr>,
        all: bool,
    },
    Values(Vec<Vec<Expr>>),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SelectStmt {
    pub distinct: bool,
    pub distinct_on: Vec<Expr>,
    pub projection: Vec<SelectItem>,
    pub from: Vec<TableFactor>,
    pub joins: Vec<Join>,
    pub where_clause: Option<Expr>,
    pub group_by: Vec<Expr>,
    pub having: Option<Expr>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum SelectItem {
    Wildcard,
    QualifiedWildcard(String),
    Expr { expr: Expr, alias: Option<String> },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[allow(clippy::large_enum_variant)]
pub enum TableFactor {
    Table {
        schema: Option<String>,
        name: String,
        as_of: Option<String>,
        alias: Option<String>,
    },
    Subquery {
        query: Box<Query>,
        alias: Option<String>,
        #[serde(default)]
        col_aliases: Vec<String>,
        #[serde(default)]
        lateral: bool,
    },
    GenerateSeries {
        start: Expr,
        stop: Expr,
        step: Option<Expr>,
        alias: Option<String>,
        /// Name of the column, if it is not that of the table.
        #[serde(default)]
        column: Option<String>,
        #[serde(default)]
        lateral: bool,
    },
    Unnest {
        exprs: Vec<Expr>,
        /// The only expression is a call that gives the rows, of a function that is not built in.
        #[serde(default)]
        is_call: bool,
        /// Written as `f(x)`, not as `unnest(f(x))`.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        without_unnest: bool,
        #[serde(default)]
        with_ordinality: bool,
        alias: Option<String>,
        #[serde(default)]
        col_aliases: Vec<String>,
        #[serde(default)]
        lateral: bool,
    },
}

impl TableFactor {
    /// The tables of `(a JOIN b ON ...)`, whose names can be used outside of the parentheses.
    pub fn as_joins(&self) -> Option<(&[TableFactor], &[Join])> {
        let TableFactor::Subquery {
            query, alias: None, ..
        } = self
        else {
            return None;
        };
        let SetExpr::Select(sel) = &query.body else {
            return None;
        };
        let is_plain = query.with.is_empty()
            && query.order_by.is_empty()
            && query.limit.is_none()
            && query.offset.is_none()
            && query.locking.is_none()
            && !sel.joins.is_empty()
            && !sel.distinct
            && sel.where_clause.is_none()
            && sel.group_by.is_empty()
            && sel.having.is_none()
            && matches!(sel.projection[..], [SelectItem::Wildcard]);
        is_plain.then_some((&sel.from, &sel.joins))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum JoinType {
    Inner,
    Left,
    Right,
    Full,
    Cross,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Join {
    pub join_type: JoinType,
    pub right: TableFactor,
    pub on: Option<Expr>,
    #[serde(default)]
    pub using: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OrderByExpr {
    pub expr: Expr,
    pub asc: bool,
    pub nulls_first: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum BinaryOp {
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    BitAnd,
    BitOr,
    Eq,
    Neq,
    Lt,
    Lte,
    Gt,
    Gte,
    And,
    Or,
    Concat,
    Like,
    ILike,
    RegexMatch,     // ~
    RegexIMatch,    // ~*
    RegexNotMatch,  // !~
    RegexNotIMatch, // !~*
    JsonGet,        // ->
    JsonGetText,    // ->>
    JsonPath,       // #>
    JsonPathText,   // #>>
    JsonContains,   // @>
    ContainedBy,    // <@
    ArrayOverlap,   // &&
    JsonKeyExists,  // ?
    JsonKeyAny,     // ?|
    JsonKeyAll,     // ?&
    VecL2,          // <->
    VecCosine,      // <=>
    VecIp,          // <#>
    TsMatch,        // @@
    /// `%` between texts. The parser can't tell it from `Mod`.
    Similar,
    WordSimilar,          // <%
    HasSimilarWord,       // %>
    StrictWordSimilar,    // <<%
    HasStrictSimilarWord, // %>>
}

impl BinaryOp {
    pub fn symbol(self) -> &'static str {
        match self {
            Self::Add => "+",
            Self::Sub => "-",
            Self::Mul => "*",
            Self::Div => "/",
            Self::Mod => "%",
            Self::BitAnd => "&",
            Self::BitOr => "|",
            Self::Eq => "=",
            Self::Neq => "<>",
            Self::Lt => "<",
            Self::Lte => "<=",
            Self::Gt => ">",
            Self::Gte => ">=",
            Self::And => "AND",
            Self::Or => "OR",
            Self::Concat => "||",
            Self::Like => "LIKE",
            Self::ILike => "ILIKE",
            Self::RegexMatch => "~",
            Self::RegexIMatch => "~*",
            Self::RegexNotMatch => "!~",
            Self::RegexNotIMatch => "!~*",
            Self::JsonGet => "->",
            Self::JsonGetText => "->>",
            Self::JsonPath => "#>",
            Self::JsonPathText => "#>>",
            Self::JsonContains => "@>",
            Self::ContainedBy => "<@",
            Self::ArrayOverlap => "&&",
            Self::JsonKeyExists => "?",
            Self::JsonKeyAny => "?|",
            Self::JsonKeyAll => "?&",
            Self::VecL2 => "<->",
            Self::VecCosine => "<=>",
            Self::VecIp => "<#>",
            Self::TsMatch => "@@",
            Self::Similar => "%",
            Self::WordSimilar => "<%",
            Self::HasSimilarWord => "%>",
            Self::StrictWordSimilar => "<<%",
            Self::HasStrictSimilarWord => "%>>",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum UnaryOp {
    Not,
    Neg,
    Plus,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WindowSpec {
    /// The `WINDOW` that this one extends. Only set while parsing.
    #[serde(default)]
    pub name: Option<String>,
    pub partition_by: Vec<Expr>,
    pub order_by: Vec<OrderByExpr>,
    #[serde(default)]
    pub frame: Option<Box<WindowFrame>>,
}

/// `ROWS BETWEEN start AND end`, or `RANGE`, where rows that sort the same belong together.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WindowFrame {
    pub by_rows: bool,
    /// `GROUPS`: like `RANGE`, but offsets count groups of rows that sort the same.
    #[serde(default)]
    pub by_groups: bool,
    pub start: FrameBound,
    pub end: FrameBound,
    #[serde(default)]
    pub exclude: FrameExclusion,
}

/// Rows that are left out of a window frame.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum FrameExclusion {
    #[default]
    NoOthers,
    CurrentRow,
    /// The current row and those that sort the same.
    Group,
    /// Those that sort the same as the current row, but not that one.
    Ties,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum FrameBound {
    UnboundedPreceding,
    Preceding(Box<Expr>),
    CurrentRow,
    Following(Box<Expr>),
    UnboundedFollowing,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Expr {
    Literal(Value),
    Param(usize), // 1-based $1, $2 ...
    Identifier(String),
    CompoundIdent(Vec<String>),
    Binary {
        left: Box<Expr>,
        op: BinaryOp,
        right: Box<Expr>,
    },
    Unary {
        op: UnaryOp,
        expr: Box<Expr>,
    },
    IsNull {
        expr: Box<Expr>,
        negated: bool,
    },
    Between {
        expr: Box<Expr>,
        low: Box<Expr>,
        high: Box<Expr>,
        negated: bool,
    },
    InList {
        expr: Box<Expr>,
        list: Vec<Expr>,
        negated: bool,
    },
    InSubquery {
        expr: Box<Expr>,
        subquery: Box<Query>,
        negated: bool,
    },
    AnyAll {
        expr: Box<Expr>,
        op: BinaryOp,
        all: bool,
        right: Box<Expr>,
    },
    Subscript {
        expr: Box<Expr>,
        index: Box<Expr>,
    },
    Exists {
        subquery: Box<Query>,
        negated: bool,
    },
    Subquery(Box<Query>),
    Cast {
        expr: Box<Expr>,
        data_type: DataType,
        #[serde(default)]
        numeric_precision: Option<u16>,
        #[serde(default)]
        numeric_scale: Option<u16>,
        /// The name of a type that is not built in, so most likely an enum. Its values are text.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        type_name: Option<String>,
    },
    Case {
        operand: Option<Box<Expr>>,
        when_then: Vec<(Expr, Expr)>,
        else_expr: Option<Box<Expr>>,
    },
    Function {
        name: String,
        args: Vec<Expr>,
        distinct: bool,
        over: Option<WindowSpec>,
        #[serde(default)]
        filter: Option<Box<Expr>>,
        #[serde(default)]
        order_by: Vec<OrderByExpr>,
    },
    ArrayLiteral(Vec<Expr>),
    Wildcard,
    /// `DEFAULT` as an `INSERT ... VALUES` cell. The executor treats the column as omitted.
    Default,
}
