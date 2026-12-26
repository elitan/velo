//! What a function needs from the database that runs it.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use super::ast::Severity;
use crate::ast::{Expr, Statement};
use crate::catalog::ColumnInfo;
use crate::error::{ErrorFields, SqlError, SqlResult};
use crate::executor::QueryResult;
use crate::types::{DataType, Value};

/// Runs the SQL of a function. The interpreter keeps variables, control flow and error handling to
/// itself, and passes everything else on.
pub trait PlPgSqlHost {
    /// The value of `SELECT expr`, which has no `FROM`. Subqueries and calls are possible.
    fn eval(&mut self, expr: &Expr, params: &Params) -> SqlResult<Value>;

    /// Run a command. If `max_rows` is set, the caller does not look at more rows than that, so a
    /// query may stop early.
    ///
    /// For a command that changes rows, `rows_affected` must be their number.
    fn execute(
        &mut self,
        stmt: &Statement,
        params: &Params,
        max_rows: Option<usize>,
    ) -> SqlResult<QueryResult>;

    /// The columns of a table or view, in order, or `None` if there is no such one. This is asked
    /// often: it finds names that could be a variable as well as a column.
    fn table_columns(
        &mut self,
        schema: Option<&str>,
        table: &str,
    ) -> SqlResult<Option<Arc<[ColumnInfo]>>>;

    /// Start a subtransaction, like `SAVEPOINT`. They are nested, and every one ends with one of the
    /// next two functions.
    fn begin_subtransaction(&mut self) -> SqlResult<()>;

    /// Keep what the innermost subtransaction has done, like `RELEASE SAVEPOINT`. If this fails, it
    /// is still open, and `rollback_subtransaction` follows.
    fn commit_subtransaction(&mut self) -> SqlResult<()>;

    /// Undo what the innermost subtransaction has done and end it, like `ROLLBACK TO SAVEPOINT` and
    /// then `RELEASE SAVEPOINT`. This follows an error, so it must work in a failed transaction.
    fn rollback_subtransaction(&mut self) -> SqlResult<()>;

    /// Whether the whole statement has to end because of an error, so that no handler may see it.
    fn must_end(&self, error: &SqlError) -> bool {
        let _ = error;
        false
    }

    /// Pass on a message of `RAISE NOTICE` and the like. The host decides which levels it sends.
    fn notice(&mut self, notice: Notice);

    /// Fail if the statement was cancelled or has run for too long. Called again and again while a
    /// function runs, also when it runs no SQL.
    fn check_interrupt(&mut self) -> SqlResult<()>;
}

/// The values for `$1`, `$2`, ... with their types, as far as these are known.
#[derive(Debug, Clone, Default)]
pub struct Params {
    pub values: Vec<Value>,
    pub types: Vec<Option<DataType>>,
}

/// A message that does not stop the function.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    pub severity: Severity,
    pub code: &'static str,
    pub message: String,
    pub fields: ErrorFields,
}

/// How much a function may do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// Calls, declarations, statements and loop iterations.
    pub max_steps: u64,
    /// Calls of functions inside of each other.
    pub max_depth: usize,
    /// Blocks, loops and the like inside of each other, in all calls that have not ended. Each
    /// needs about 4 KB of stack, and four times as much in a debug build.
    pub max_nesting: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_steps: 10_000_000,
            max_depth: if cfg!(debug_assertions) { 16 } else { 64 },
            max_nesting: if cfg!(debug_assertions) { 64 } else { 256 },
        }
    }
}

/// What is left of the [`Limits`]. Calls that share a budget are limited together, so pass on the
/// same one (or a clone) when the SQL of a function calls a function again.
#[derive(Debug, Clone, Default)]
pub struct Budget(Arc<Shared>);

#[derive(Debug, Default)]
struct Shared {
    limits: Limits,
    steps: AtomicU64,
    depth: AtomicUsize,
    nesting: AtomicUsize,
}

impl Budget {
    pub fn new(limits: Limits) -> Self {
        Self(Arc::new(Shared {
            limits,
            ..Shared::default()
        }))
    }

    /// Steps that were made so far.
    pub fn steps(&self) -> u64 {
        self.0.steps.load(Ordering::Relaxed)
    }

    /// Allow all steps again, unless a function is running.
    pub fn restart_if_idle(&self) {
        if self.0.depth.load(Ordering::Relaxed) == 0 {
            self.0.steps.store(0, Ordering::Relaxed);
        }
    }

    /// Whether there are no steps left. No function with this budget can go on.
    pub fn is_used_up(&self) -> bool {
        self.steps() > self.0.limits.max_steps
    }

    /// Count one step, and return how many there were.
    pub(super) fn step(&self) -> SqlResult<u64> {
        let steps = 1 + self.0.steps.fetch_add(1, Ordering::Relaxed);
        let max = self.0.limits.max_steps;
        if steps > max {
            return Err(SqlError::Pg {
                code: "54000",
                message: format!("PL/pgSQL statement limit exceeded ({max} steps)"),
            }
            .with_hint("The function may contain an infinite loop."));
        }
        Ok(steps)
    }

    /// Start a call, which ends when the result is dropped.
    pub(super) fn enter(&self) -> SqlResult<Call> {
        let call = Call(self.clone());
        let depth = 1 + self.0.depth.fetch_add(1, Ordering::Relaxed);
        let max = self.0.limits.max_depth;
        if depth > max {
            return Err(SqlError::Pg {
                code: "54001",
                message: format!("PL/pgSQL functions are nested too deeply (limit {max})"),
            }
            .with_hint("The function may call itself without an end."));
        }
        Ok(call)
    }

    /// Start a list of statements, which ends when the result is dropped.
    pub(super) fn nest(&self) -> SqlResult<Level<'_>> {
        let level = Level(self);
        let nesting = 1 + self.0.nesting.fetch_add(1, Ordering::Relaxed);
        let max = self.0.limits.max_nesting;
        if nesting > max {
            return Err(SqlError::Pg {
                code: "54001",
                message: format!("PL/pgSQL statements are nested too deeply (limit {max})"),
            }
            .with_hint("The function may call itself without an end."));
        }
        Ok(level)
    }
}

pub(super) struct Call(Budget);

impl Drop for Call {
    fn drop(&mut self) {
        self.0.0.depth.fetch_sub(1, Ordering::Relaxed);
    }
}

pub(super) struct Level<'a>(&'a Budget);

impl Drop for Level<'_> {
    fn drop(&mut self) {
        self.0.0.nesting.fetch_sub(1, Ordering::Relaxed);
    }
}
