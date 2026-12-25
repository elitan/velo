use kvist_store::MergeStrategy;
use serde::{Deserialize, Serialize};

use crate::types::{DataType, Value};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum IsolationLevel {
    #[default]
    ReadCommitted,
    RepeatableRead,
    Serializable,
}

#[derive(Debug, Clone)]
pub enum Statement {
    Query(Query),
    CreateTable(CreateTableStmt),
    DropTables {
        names: Vec<String>,
        if_exists: bool,
        cascade: bool,
    },
    Truncate {
        tables: Vec<String>,
        cascade: bool,
    },
    CopyFromStdin {
        table: String,
        columns: Option<Vec<String>>,
        delimiter: char,
    },
    Vacuum,
    Analyze,
    AlterTable {
        name: String,
        action: AlterTableAction,
    },
    CreateIndex(CreateIndexStmt),
    DropIndex {
        name: String,
        if_exists: bool,
    },
    CreateView {
        name: String,
        or_replace: bool,
        query: Box<Query>,
    },
    DropView {
        name: String,
        if_exists: bool,
    },
    CreateEnum {
        name: String,
        variants: Vec<String>,
    },
    DropType {
        name: String,
        if_exists: bool,
    },
    Insert(InsertStmt),
    Update(UpdateStmt),
    Delete(DeleteStmt),
    Begin {
        isolation: Option<IsolationLevel>,
    },
    BeginSpeculative,
    Commit,
    CommitMerge,
    Rollback {
        to_savepoint: Option<String>,
    },
    Savepoint(String),
    ReleaseSavepoint(String),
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
    // ---- Native Git-for-Data SQL ----
    CreateBranch {
        name: String,
        from: Option<String>,
        as_of: Option<String>,
        if_not_exists: bool,
    },
    DropBranch {
        name: String,
        if_exists: bool,
    },
    ResetBranch {
        name: String,
        target: Option<String>,
    },
    UseBranch {
        name: String,
    },
    ShowBranches,
    CreateSnapshot {
        name: String,
        from_branch: Option<String>,
    },
    DropSnapshot {
        name: String,
        if_exists: bool,
    },
    RestoreSnapshot {
        name: String,
        target_branch: Option<String>,
    },
    ShowSnapshots,
    DiffBranch {
        branch_a: String,
        branch_b: String,
        table: Option<String>,
    },
    MergeBranch {
        source: String,
        target: String,
        strategy: MergeStrategy,
    },
    ShowCommits {
        branch: Option<String>,
        limit: Option<usize>,
    },
    /// Ephemeral/speculative branch check: no-op placeholder or explicit command.
    Empty,
}

#[derive(Debug, Clone)]
pub struct CreateTableStmt {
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
    pub auto_increment: bool,
    pub default_expr: Option<Expr>,
    pub check_expr: Option<Expr>,
    pub references: Option<ForeignKeyRef>,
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
    PrimaryKey(Vec<String>),
    Unique {
        name: Option<String>,
        columns: Vec<String>,
    },
    ForeignKey {
        name: Option<String>,
        columns: Vec<String>,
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
        column: ColumnDef,
        if_not_exists: bool,
    },
    AddConstraint(TableConstraint),
    DropColumn {
        name: String,
        if_exists: bool,
    },
    RenameColumn {
        old: String,
        new: String,
    },
    RenameTable(String),
    AddPrimaryKey(Vec<String>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum IndexMethod {
    BTree,
    Gin,
    Bm25,
    Hnsw,
}

#[derive(Debug, Clone)]
pub struct CreateIndexStmt {
    pub name: String,
    pub table: String,
    pub columns: Vec<String>,
    pub unique: bool,
    pub if_not_exists: bool,
    pub method: IndexMethod,
}

#[derive(Debug, Clone)]
pub struct InsertStmt {
    pub table: String,
    pub columns: Option<Vec<String>>,
    pub source: InsertSource,
    pub on_conflict: Option<OnConflict>,
    pub returning: Vec<SelectItem>,
}

#[derive(Debug, Clone)]
pub enum InsertSource {
    Values(Vec<Vec<Expr>>),
    Query(Box<Query>),
    DefaultValues,
}

#[derive(Debug, Clone)]
pub struct OnConflict {
    pub target: ConflictTarget,
    pub action: OnConflictAction,
}

/// Which unique key `ON CONFLICT` applies to. A conflict on any other one is still an error.
#[derive(Debug, Clone)]
pub enum ConflictTarget {
    Any,
    Columns(Vec<String>),
    Constraint(String),
}

#[derive(Debug, Clone)]
pub enum OnConflictAction {
    DoNothing,
    DoUpdate {
        assignments: Vec<(String, Expr)>,
        where_clause: Option<Expr>,
    },
}

#[derive(Debug, Clone)]
pub struct UpdateStmt {
    pub table: String,
    pub alias: Option<String>,
    pub assignments: Vec<(String, Expr)>,
    pub where_clause: Option<Expr>,
    pub returning: Vec<SelectItem>,
}

#[derive(Debug, Clone)]
pub struct DeleteStmt {
    pub table: String,
    pub alias: Option<String>,
    pub where_clause: Option<Expr>,
    pub returning: Vec<SelectItem>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Cte {
    pub name: String,
    pub columns: Vec<String>,
    pub query: Box<Query>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Query {
    pub with: Vec<Cte>,
    pub body: SetExpr,
    pub order_by: Vec<OrderByExpr>,
    pub limit: Option<Expr>,
    pub offset: Option<Expr>,
    #[serde(default)]
    pub locking: Option<Locking>,
    #[serde(skip)]
    pub id: QueryId,
}

/// Unique per parsed query. Copies share it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct QueryId(u64);

impl Default for QueryId {
    fn default() -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        Self(NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
    }
}

/// `FOR UPDATE` and weaker forms. All of them take the same exclusive row lock.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Locking {
    /// Tables named by `OF`, or empty for all.
    pub of: Vec<String>,
    pub wait: LockWait,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LockWait {
    Wait,
    NoWait,
    SkipLocked,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum SetExpr {
    Select(Box<SelectStmt>),
    Union {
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
        branch: Option<String>,
        as_of: Option<String>,
        alias: Option<String>,
    },
    Subquery {
        query: Box<Query>,
        alias: Option<String>,
    },
    GenerateSeries {
        start: Expr,
        stop: Expr,
        step: Option<Expr>,
        alias: Option<String>,
    },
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
    JsonContains,   // @>
    VecL2,          // <->
    VecCosine,      // <=>
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum UnaryOp {
    Not,
    Neg,
    Plus,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WindowSpec {
    pub partition_by: Vec<Expr>,
    pub order_by: Vec<OrderByExpr>,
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
    Exists {
        subquery: Box<Query>,
        negated: bool,
    },
    Subquery(Box<Query>),
    Cast {
        expr: Box<Expr>,
        data_type: DataType,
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
    },
    ArrayLiteral(Vec<Expr>),
    Wildcard,
}
