//! PL/pgSQL: a parser and an interpreter for functions, triggers and `DO` blocks. Functions in
//! `LANGUAGE sql` run here, too: their statements are those of a body without control flow.
//!
//! [`parse_function`] turns the body of a function into a [`Function`], which checks its syntax and
//! resolves its variables. [`Function::call`] and [`Function::fire`] run it. All SQL in it, down to
//! `x + 1`, is run by a [`PlPgSqlHost`], so nothing in here knows about sessions, tables or
//! transactions.
//!
//! Names, SQLSTATEs and messages follow PostgreSQL. Differences:
//! - Cursors and procedures (`COMMIT` in a function) are not supported.
//! - `OLD` can't be assigned.
//! - Arrays start at 1, so assigning to `a[3]` of an empty array gives `{NULL,NULL,x}`.
//! - `TG_ARGV[0]` is the first argument of a trigger, but a copy of `TG_ARGV` starts at 1 as well.
//! - A `RECORD` made from a JSON object of unknown origin can't be used where the order of its
//!   columns matters, like in `VALUES (rec.*)`. PostgreSQL has no such records.
//! - `rec.*` and whole records are JSON objects in SQL, except in `VALUES (NEW.*)`, `ROW(NEW.*)` and `SELECT NEW.*`.
//! - `%TYPE` takes the type of a column, but not its length (`varchar(10)`) or precision.
//! - `USING DATATYPE` of `RAISE` is accepted, but errors have no place for it.

mod ast;
mod bind;
mod conditions;
mod host;
mod interpreter;
mod lexer;
mod parser;
mod value;

pub use ast::*;
pub use bind::Sql;
pub use host::{Budget, Limits, Notice, Params, PlPgSqlHost};
pub use interpreter::{Returned, TriggerCall, TriggerEvent, TriggerLevel, TriggerTime};
pub use parser::{parse_do_block, parse_function, parse_sql_function, parse_type};
pub use value::Record;
