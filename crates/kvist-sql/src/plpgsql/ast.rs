//! A parsed function. Names are resolved: a variable is its position in [`Function::variables`].

use super::bind::Sql;
use crate::types::DataType;

/// A PL/pgSQL function, trigger function or `DO` block that is ready to run. It does not depend on
/// a session, so it can be kept and shared.
#[derive(Debug, Clone)]
pub struct Function {
    pub name: String,
    /// The name with the types of the arguments, as it is shown in errors.
    pub(super) signature: String,
    pub returns: Returns,
    /// It is in `LANGUAGE sql`.
    pub(super) is_sql: bool,
    /// All variables of all blocks. The first are the arguments.
    pub variables: Vec<Variable>,
    /// Variables of the arguments that a caller passes.
    pub(super) inputs: Vec<usize>,
    /// Variables of `OUT`, `INOUT` and `TABLE` arguments.
    pub(super) outputs: Vec<usize>,
    pub(super) found: usize,
    pub(super) trigger: Option<TriggerVariables>,
    pub body: Block,
}

/// What `CREATE FUNCTION` says about a function besides its body.
#[derive(Debug, Clone)]
pub struct Signature {
    pub name: String,
    pub args: Vec<Argument>,
    pub returns: Returns,
}

#[derive(Debug, Clone)]
pub struct Argument {
    pub name: Option<String>,
    pub mode: ArgumentMode,
    pub ty: TypeSpec,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArgumentMode {
    /// Also `VARIADIC`: the caller passes the values as one array.
    In,
    Out,
    InOut,
    /// A column of `RETURNS TABLE (...)`.
    Table,
}

#[derive(Debug, Clone)]
pub enum Returns {
    Void,
    Trigger,
    /// A single value or row. If there are `OUT` arguments, their values are returned instead, and
    /// the type does not matter.
    One(TypeSpec),
    /// Any number of values or rows. As above, `OUT` and `TABLE` arguments go first.
    SetOf(TypeSpec),
}

/// A type as it is written. Those that refer to a table are looked up when the function runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TypeSpec {
    Scalar(ScalarType),
    /// `RECORD`: takes the columns of whatever is assigned.
    Record,
    /// `table%ROWTYPE`
    RowOf {
        schema: Option<String>,
        table: String,
    },
    /// `table.column%TYPE`, or an array of these.
    ColumnOf {
        schema: Option<String>,
        table: String,
        column: String,
        array: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScalarType {
    pub data_type: DataType,
    /// Also the length of `varchar(n)`.
    pub precision: Option<u16>,
    pub scale: Option<u16>,
    /// The name of a type that is not built in: an enum, or a table whose rows are meant.
    pub name: Option<String>,
}

impl From<DataType> for ScalarType {
    fn from(data_type: DataType) -> Self {
        Self {
            data_type,
            precision: None,
            scale: None,
            name: None,
        }
    }
}

impl From<DataType> for TypeSpec {
    fn from(data_type: DataType) -> Self {
        Self::Scalar(data_type.into())
    }
}

#[derive(Debug, Clone)]
pub struct Variable {
    pub name: String,
    pub ty: TypeSpec,
    pub constant: bool,
    pub not_null: bool,
}

/// Where the variables of a trigger function are.
#[derive(Debug, Clone)]
pub(super) struct TriggerVariables {
    pub new: usize,
    pub old: usize,
    pub op: usize,
    pub when: usize,
    pub level: usize,
    pub name: usize,
    pub relid: usize,
    pub table_name: usize,
    /// The old name of `TG_TABLE_NAME`.
    pub relname: usize,
    pub table_schema: usize,
    pub nargs: usize,
    pub argv: usize,
}

#[derive(Debug, Clone)]
pub struct Block {
    pub label: Option<String>,
    /// Variables that get their value when the block starts.
    pub declarations: Vec<Declaration>,
    pub body: Vec<Stmt>,
    pub exceptions: Option<Exceptions>,
}

#[derive(Debug, Clone)]
pub struct Declaration {
    pub variable: usize,
    pub default: Option<Sql>,
    pub line: usize,
}

#[derive(Debug, Clone)]
pub struct Exceptions {
    pub(super) sqlstate: usize,
    pub(super) sqlerrm: usize,
    pub handlers: Vec<Handler>,
}

#[derive(Debug, Clone)]
pub struct Handler {
    pub conditions: Vec<Condition>,
    pub body: Vec<Stmt>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Condition {
    /// Everything but a cancelled statement and a failed `ASSERT`.
    Others,
    /// A SQLSTATE. One that ends with `000` stands for its whole class.
    State(String),
}

#[derive(Debug, Clone)]
pub struct Stmt {
    /// In the body of the function, starting at 1.
    pub line: usize,
    pub kind: StmtKind,
}

#[derive(Debug, Clone)]
pub enum StmtKind {
    Null,
    Block(Box<Block>),
    Assign {
        target: Place,
        value: Sql,
    },
    If {
        /// `IF` and every `ELSIF`.
        branches: Vec<(Sql, Vec<Stmt>)>,
        otherwise: Vec<Stmt>,
    },
    Case {
        /// The value after `CASE`, and the hidden variable that the conditions compare with.
        operand: Option<(usize, Sql)>,
        branches: Vec<(Sql, Vec<Stmt>)>,
        otherwise: Option<Vec<Stmt>>,
    },
    Loop(Loop),
    While {
        condition: Sql,
        repeat: Loop,
    },
    ForRange(Box<ForRange>),
    ForQuery {
        target: Target,
        query: Query,
        repeat: Loop,
    },
    ForEach {
        target: Place,
        /// The number of dimensions of the parts, or 0 for the elements.
        slice: usize,
        array: Sql,
        repeat: Loop,
    },
    Exit(Jump),
    Continue(Jump),
    Perform(Sql),
    /// Any SQL command, as it is written.
    Sql {
        command: Sql,
        into: Option<Destination>,
    },
    /// A statement of a function in `LANGUAGE sql`. The result of the last one is that of the
    /// function.
    SqlStep {
        command: Sql,
        is_last: bool,
    },
    /// `EXECUTE`
    Dynamic {
        command: Dynamic,
        into: Option<Destination>,
    },
    Return(Option<Sql>),
    ReturnNext(Option<Sql>),
    ReturnQuery(Query),
    Raise(Box<Raise>),
    Assert {
        condition: Sql,
        message: Option<Sql>,
    },
    GetDiagnostics {
        stacked: bool,
        items: Vec<(Place, Diagnostic)>,
    },
}

#[derive(Debug, Clone)]
pub struct Loop {
    pub label: Option<String>,
    pub body: Vec<Stmt>,
}

#[derive(Debug, Clone)]
pub struct ForRange {
    pub variable: usize,
    pub reverse: bool,
    pub from: Sql,
    pub to: Sql,
    pub step: Option<Sql>,
    pub repeat: Loop,
}

/// `EXIT` or `CONTINUE`.
#[derive(Debug, Clone)]
pub struct Jump {
    pub label: Option<String>,
    pub when: Option<Sql>,
}

#[derive(Debug, Clone)]
pub enum Query {
    Static(Sql),
    Dynamic(Dynamic),
}

/// `EXECUTE command USING values`
#[derive(Debug, Clone)]
pub struct Dynamic {
    pub command: Sql,
    pub using: Vec<Sql>,
}

/// `INTO [STRICT] ...`
#[derive(Debug, Clone)]
pub struct Destination {
    pub strict: bool,
    pub target: Target,
}

/// Takes a row: a record variable, or a list of variables for the columns.
pub type Target = Vec<Place>;

/// Something that can be assigned: `x`, `rec.field`, `x[1]` or `rec.field[1][2]`.
#[derive(Debug, Clone)]
pub struct Place {
    pub variable: usize,
    pub field: Option<String>,
    pub subscripts: Vec<Sql>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Severity {
    Debug,
    Log,
    Info,
    Notice,
    Warning,
    Exception,
}

#[derive(Debug, Clone)]
pub struct Raise {
    pub severity: Severity,
    pub message: RaiseMessage,
    pub options: Vec<(RaiseOption, Sql)>,
}

#[derive(Debug, Clone)]
pub enum RaiseMessage {
    /// `RAISE;` throws the error that is being handled again.
    Again,
    /// Only options.
    None,
    /// The text around the arguments, so there is one more of these.
    Format { texts: Vec<String>, args: Vec<Sql> },
    /// A condition name, or a SQLSTATE, which is also the message.
    Condition { name: String, state: &'static str },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RaiseOption {
    Message,
    Errcode,
    Detail,
    Hint,
    Column,
    Constraint,
    Datatype,
    Table,
    Schema,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Diagnostic {
    RowCount,
    Context,
    ReturnedSqlstate,
    MessageText,
    Detail,
    Hint,
    ExceptionContext,
    ColumnName,
    ConstraintName,
    DatatypeName,
    TableName,
    SchemaName,
}
