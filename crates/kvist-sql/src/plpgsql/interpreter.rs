//! Runs a function statement by statement.

use std::collections::{BTreeSet, HashMap};
use std::ops::{ControlFlow, Deref};
use std::rc::Rc;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use super::ast::*;
use super::bind::{
    Bound, LateBinding, Named, Plan, Reference, Scope, Scopes, Sql, SqlKind, sql_text,
};
use super::conditions::{intern_state, is_state, state_of};
use super::host::{Budget, Notice, Params, PlPgSqlHost};
use super::lexer::tokenize;
use super::parser::{array_of, unknown_condition};
use super::value::{
    Columns, Datum, Record, Type, assign_cast, cannot_subscript, dimensions, parts_at, row_by_name,
    set_element,
};
use crate::ast::{Expr, Statement};
use crate::catalog::ColumnInfo;
use crate::error::{DetailedError, ErrorFields, SqlError, SqlResult};
use crate::executor::QueryResult;
use crate::parser::{parse_one, parse_sql};
use crate::types::{DataType, Value};

/// How many steps are made between two looks at whether the statement was cancelled.
const CHECK_EVERY: u64 = 64;

/// What a function returns.
#[derive(Debug, Clone)]
pub enum Returned {
    /// The function returns `void`.
    Void,
    Value(Value),
    /// A row, also of several `OUT` arguments.
    Record(Record),
    /// The rows of a function that returns a set. If it is a set of single values, each row has one.
    Rows(Vec<Vec<Value>>),
}

/// Why a trigger function runs, and for which row.
#[derive(Debug, Clone)]
pub struct TriggerCall {
    pub name: String,
    pub event: TriggerEvent,
    pub time: TriggerTime,
    pub level: TriggerLevel,
    pub table_schema: String,
    pub table_name: String,
    /// `TG_RELID`
    pub table_oid: i64,
    /// Those of `CREATE TRIGGER`.
    pub args: Vec<String>,
    pub columns: Arc<[ColumnInfo]>,
    /// The new row of `INSERT` and `UPDATE`.
    pub new: Option<Vec<Value>>,
    /// The old row of `UPDATE` and `DELETE`.
    pub old: Option<Vec<Value>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriggerEvent {
    Insert,
    Update,
    Delete,
    Truncate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TriggerTime {
    Before,
    After,
    InsteadOf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TriggerLevel {
    Row,
    Statement,
}

impl Function {
    /// Run the function with values for its `IN` and `INOUT` arguments.
    pub fn call(
        &self,
        host: &mut dyn PlPgSqlHost,
        args: Vec<Value>,
        budget: &Budget,
    ) -> SqlResult<Returned> {
        if self.trigger.is_some() {
            return Err(SqlError::feature_not_supported(
                "trigger functions can only be called as triggers",
            ));
        }
        if args.len() != self.inputs.len() {
            return Err(SqlError::internal(format!(
                "function {} takes {} arguments, not {}",
                self.signature,
                self.inputs.len(),
                args.len()
            )));
        }
        let _call = budget.enter()?;
        let mut frame = Frame::new(self, host, budget);
        let result = frame.call(args);
        result.map_err(|e| frame.add_context(e))
    }

    /// Run the trigger function. `None` means that it returned NULL, so a `BEFORE` trigger skips the
    /// row. For all others, the result does not matter.
    pub fn fire(
        &self,
        host: &mut dyn PlPgSqlHost,
        trigger: TriggerCall,
        budget: &Budget,
    ) -> SqlResult<Option<Vec<Value>>> {
        let Some(variables) = &self.trigger else {
            return Err(SqlError::Pg {
                code: "42P17",
                message: format!("function {} must return type trigger", self.name),
            });
        };
        let _call = budget.enter()?;
        let mut frame = Frame::new(self, host, budget);
        let result = frame.fire(variables, trigger);
        result.map_err(|e| frame.add_context(e))
    }
}

/// How a statement ends, if there is no error.
enum Flow<'a> {
    Next,
    /// Leave the innermost loop, or the block or loop with this label.
    Exit(Option<&'a str>),
    Continue(Option<&'a str>),
    Return,
}

struct Slot {
    ty: Type,
    value: Datum,
}

/// Where an error comes from.
enum Fault {
    At(usize, &'static str),
    /// The error says so already.
    Known,
}

/// The error that a handler deals with.
struct Caught {
    code: &'static str,
    message: String,
    fields: ErrorFields,
}

/// What the rows of a function that returns a set look like.
enum RowType {
    /// The values of `OUT` arguments.
    Args(Vec<Type>),
    One(Type),
}

/// SQL that can run as it is.
enum Binding<'a> {
    Static(&'a Bound),
    Late(Rc<Bound>),
}

impl Deref for Binding<'_> {
    type Target = Bound;

    fn deref(&self) -> &Bound {
        match self {
            Self::Static(bound) => bound,
            Self::Late(bound) => bound,
        }
    }
}

/// One call of a function.
struct Frame<'a, 'h> {
    function: &'a Function,
    host: &'h mut dyn PlPgSqlHost,
    budget: &'h Budget,
    slots: Vec<Slot>,
    result: Datum,
    rows: Vec<Vec<Value>>,
    row_type: Option<RowType>,
    row_count: u64,
    /// Innermost last.
    caught: Vec<Caught>,
    fault: Option<Fault>,
    /// For SQL whose conflicts were checked: the references that are columns after all.
    checked: HashMap<usize, BTreeSet<usize>>,
    /// SQL that was bound again, and the columns that its records had then.
    bindings: HashMap<usize, (Vec<Columns>, Rc<Bound>)>,
}

impl<'a, 'h> Frame<'a, 'h> {
    fn new(function: &'a Function, host: &'h mut dyn PlPgSqlHost, budget: &'h Budget) -> Self {
        let slot = |v: &Variable| Slot {
            ty: match &v.ty {
                TypeSpec::Scalar(ty) => Type::Scalar(ty.clone()),
                // Others are looked up when their block starts.
                _ => Type::Record,
            },
            value: Datum::Value(Value::Null),
        };
        Self {
            function,
            host,
            budget,
            slots: function.variables.iter().map(slot).collect(),
            result: Datum::Unassigned,
            rows: Vec::new(),
            row_type: None,
            row_count: 0,
            caught: Vec::new(),
            fault: None,
            checked: HashMap::new(),
            bindings: HashMap::new(),
        }
    }

    // ---- Start and end

    fn call(&mut self, args: Vec<Value>) -> SqlResult<Returned> {
        self.step()?;
        let function = self.function;
        for variable in function.inputs.iter().chain(&function.outputs) {
            self.reset(*variable)?;
        }
        for (variable, value) in function.inputs.iter().zip(args) {
            self.set(*variable, Datum::Value(value))?;
        }
        self.set_found(false);
        if let Returns::SetOf(ty) = &function.returns {
            self.row_type = Some(match function.outputs.is_empty() {
                true => RowType::One(self.resolve_type(ty)?),
                false => {
                    let types = function.outputs.iter().map(|v| self.slots[*v].ty.clone());
                    RowType::Args(types.collect())
                }
            });
        }
        let returned = matches!(self.block(&function.body)?, Flow::Return);
        match &function.returns {
            Returns::SetOf(_) => return Ok(Returned::Rows(std::mem::take(&mut self.rows))),
            Returns::Void if function.outputs.is_empty() => return Ok(Returned::Void),
            _ => {}
        }
        if let [variable] = function.outputs[..] {
            return Ok(self.slots[variable].value.clone().into());
        }
        if !function.outputs.is_empty() {
            return self.output_record().map(Returned::Record);
        }
        if !returned {
            return Err(no_return("function"));
        }
        let Returns::One(ty) = &function.returns else {
            return Err(SqlError::internal("unexpected return type"));
        };
        let ty = self.resolve_type(ty)?;
        let result = std::mem::replace(&mut self.result, Datum::Unassigned);
        Ok(coerce(self.host, result, &ty)?.into())
    }

    /// All `OUT` arguments as one row.
    fn output_record(&self) -> SqlResult<Record> {
        let mut columns = Vec::new();
        let mut values = Vec::new();
        for variable in &self.function.outputs {
            let slot = &self.slots[*variable];
            columns.push(ColumnInfo {
                name: self.function.variables[*variable].name.clone(),
                data_type: slot.ty.data_type().unwrap_or(DataType::Text),
            });
            values.push(slot.value.clone().into_value(false)?);
        }
        Ok(Record::new(columns.into(), Some(values)))
    }

    fn fire(
        &mut self,
        variables: &TriggerVariables,
        trigger: TriggerCall,
    ) -> SqlResult<Option<Vec<Value>>> {
        self.step()?;
        self.set_found(false);
        let columns = trigger.columns;
        for (variable, values) in [(variables.new, trigger.new), (variables.old, trigger.old)] {
            let columns = columns.clone();
            self.slots[variable] = Slot {
                ty: Type::Row(columns.clone()),
                value: Datum::Record(Record::new(columns, values)),
            };
        }
        let event = match trigger.event {
            TriggerEvent::Insert => "INSERT",
            TriggerEvent::Update => "UPDATE",
            TriggerEvent::Delete => "DELETE",
            TriggerEvent::Truncate => "TRUNCATE",
        };
        let time = match trigger.time {
            TriggerTime::Before => "BEFORE",
            TriggerTime::After => "AFTER",
            TriggerTime::InsteadOf => "INSTEAD OF",
        };
        let level = match trigger.level {
            TriggerLevel::Row => "ROW",
            TriggerLevel::Statement => "STATEMENT",
        };
        let nargs = trigger.args.len() as i64;
        let args: Vec<_> = trigger.args.into_iter().map(Value::Text).collect();
        let values = [
            (variables.op, Value::Text(event.into())),
            (variables.when, Value::Text(time.into())),
            (variables.level, Value::Text(level.into())),
            (variables.name, Value::Text(trigger.name)),
            (variables.relid, Value::Int64(trigger.table_oid)),
            (variables.relname, Value::Text(trigger.table_name.clone())),
            (variables.table_name, Value::Text(trigger.table_name)),
            (variables.table_schema, Value::Text(trigger.table_schema)),
            (variables.nargs, Value::Int64(nargs)),
            (variables.argv, Value::Array(args)),
        ];
        for (variable, value) in values {
            self.slots[variable].value = Datum::Value(value);
        }
        if !matches!(self.block(&self.function.body)?, Flow::Return) {
            return Err(no_return("trigger procedure"));
        }
        if trigger.level == TriggerLevel::Statement {
            return Ok(None);
        }
        let result = std::mem::replace(&mut self.result, Datum::Unassigned);
        let Datum::Record(record) = result else {
            return Ok(None);
        };
        if record.values.is_some() {
            check_width(
                record.columns.len(),
                columns.len(),
                "returned row structure does not match the structure of the triggering table",
            )?;
        }
        record.into_row(&columns)
    }

    fn add_context(&mut self, e: SqlError) -> SqlError {
        match self.fault.take() {
            Some(Fault::Known) => e,
            fault => {
                let place = self.place_text(fault.as_ref());
                e.in_context(|context| push_line(context, &place))
            }
        }
    }

    fn place_text(&self, fault: Option<&Fault>) -> String {
        let name = &self.function.signature;
        if self.function.is_sql {
            return match fault {
                Some(Fault::At(statement, _)) => {
                    format!("SQL function \"{name}\" statement {statement}")
                }
                _ => format!("SQL function \"{name}\""),
            };
        }
        match fault {
            Some(Fault::At(line, what)) => format!("PL/pgSQL function {name} line {line} {what}"),
            _ => format!("PL/pgSQL function {name}"),
        }
    }

    // ---- Variables

    fn resolve_type(&mut self, ty: &TypeSpec) -> SqlResult<Type> {
        Ok(match ty {
            TypeSpec::Record => Type::Record,
            TypeSpec::Scalar(ty) => {
                // The name of a table stands for its rows.
                let columns = match &ty.name {
                    Some(name) if !matches!(ty.data_type, DataType::Array(_)) => {
                        let (schema, table) = match name.split_once('.') {
                            Some((schema, table)) => (Some(schema), table),
                            None => (None, name.as_str()),
                        };
                        self.host.table_columns(schema, table)?
                    }
                    _ => None,
                };
                match columns {
                    Some(columns) => Type::Row(columns),
                    None => Type::Scalar(ty.clone()),
                }
            }
            TypeSpec::RowOf { schema, table } => Type::Row(self.columns_of(schema, table)?),
            TypeSpec::ColumnOf {
                schema,
                table,
                column,
                array,
            } => {
                let columns = self.columns_of(schema, table)?;
                let column = (columns.iter().find(|c| c.name == *column))
                    .ok_or_else(|| SqlError::undefined_column_of(table, column))?;
                let data_type = column.data_type.clone();
                let data_type = if *array {
                    array_of(data_type)
                } else {
                    data_type
                };
                Type::Scalar(data_type.into())
            }
        })
    }

    fn columns_of(&mut self, schema: &Option<String>, table: &str) -> SqlResult<Columns> {
        let columns = self.host.table_columns(schema.as_deref(), table)?;
        columns.ok_or_else(|| match schema {
            Some(schema) => SqlError::undefined_table(&format!("{schema}.{table}")),
            None => SqlError::undefined_table(table),
        })
    }

    /// Give a variable its type and make it NULL.
    fn reset(&mut self, variable: usize) -> SqlResult<()> {
        let ty = &self.function.variables[variable].ty;
        if !matches!(ty, TypeSpec::Scalar(ScalarType { name: None, .. })) {
            self.slots[variable].ty = self.resolve_type(ty)?;
        }
        let slot = &mut self.slots[variable];
        slot.value = coerce(self.host, Datum::Value(Value::Null), &slot.ty)?;
        Ok(())
    }

    fn set(&mut self, variable: usize, value: Datum) -> SqlResult<()> {
        let slot = &mut self.slots[variable];
        let value = coerce(self.host, value, &slot.ty)?;
        let known = &self.function.variables[variable];
        if known.not_null && value.is_null() {
            return Err(SqlError::Pg {
                code: "22004",
                message: format!(
                    "null value cannot be assigned to variable \"{}\" declared NOT NULL",
                    known.name
                ),
            });
        }
        slot.value = value;
        Ok(())
    }

    fn set_found(&mut self, found: bool) {
        self.slots[self.function.found].value = Datum::Value(Value::Bool(found));
    }

    fn assign(&mut self, place: &'a Place, value: Datum) -> SqlResult<()> {
        if place.field.is_none() && place.subscripts.is_empty() {
            return self.set(place.variable, value);
        }
        let mut subscripts = Vec::with_capacity(place.subscripts.len());
        for sql in &place.subscripts {
            let i = self
                .eval(sql)?
                .into_value(false)?
                .cast_to(&DataType::Int4)?;
            subscripts.push(i.as_i64()?.ok_or_else(|| SqlError::Pg {
                code: "22004",
                message: "array subscript in assignment must not be null".into(),
            })?);
        }
        let name = &self.function.variables[place.variable].name;
        let slot = &mut self.slots[place.variable];
        // The type of the variable or field.
        let (index, ty) = match (&place.field, &slot.value) {
            (None, _) => match &slot.ty {
                Type::Scalar(ty) => (0, ty.clone()),
                _ => return Err(cannot_subscript(&DataType::Jsonb)),
            },
            (Some(field), Datum::Record(record)) => {
                let index = record.columns.iter().position(|c| c.name == *field);
                let index = index.ok_or_else(|| no_field(name, field))?;
                (index, record.columns[index].data_type.clone().into())
            }
            (Some(_), Datum::Unassigned) => return Err(not_assigned(name)),
            (Some(field), Datum::Value(_)) => {
                return Err(SqlError::undefined_column_in(name, field));
            }
        };
        let value_type = match (&ty.data_type, subscripts.is_empty()) {
            (_, true) => ty,
            (DataType::Array(element), false) => ScalarType {
                data_type: (**element).clone(),
                ..ty
            },
            (other, false) => return Err(cannot_subscript(other)),
        };
        let value = coerce(self.host, value, &Type::Scalar(value_type))?.into_value(false)?;
        let current = match &mut slot.value {
            Datum::Record(record) => {
                let width = record.columns.len();
                let values = (record.values).get_or_insert_with(|| vec![Value::Null; width]);
                values.resize(width, Value::Null);
                &mut values[index]
            }
            Datum::Value(v) => v,
            Datum::Unassigned => return Err(not_assigned(name)),
        };
        if subscripts.is_empty() {
            *current = value;
            return Ok(());
        }
        current.loaded()?;
        let was_null = current.is_null();
        let result = set_element(current, &subscripts, value);
        if result.is_err() && was_null {
            *current = Value::Null;
        }
        result
    }

    /// Assign a row of a query, or NULL to all columns if there is none.
    fn assign_row(
        &mut self,
        target: &'a Target,
        columns: &Columns,
        row: Option<Vec<Value>>,
    ) -> SqlResult<()> {
        if let [place] = &target[..]
            && place.field.is_none()
            && !matches!(self.slots[place.variable].ty, Type::Scalar(_))
        {
            // Not a NULL row, but one of NULLs. That matters for `RETURN rec` in a trigger.
            let values = row.unwrap_or_else(|| vec![Value::Null; columns.len()]);
            let value = Record::new(columns.clone(), Some(values));
            return self.set(place.variable, Datum::Record(value));
        }
        let mut values = row.unwrap_or_default().into_iter();
        for place in target {
            let value = values.next().unwrap_or(Value::Null);
            self.assign(place, Datum::Value(value))?;
        }
        Ok(())
    }

    // ---- SQL

    /// The SQL with parameters, after checking that its names are not ambiguous.
    fn binding(&mut self, sql: &'a Sql) -> SqlResult<Binding<'a>> {
        if !sql.conflicts.is_empty() && !self.checked.contains_key(&sql.id) {
            let mut are_columns = BTreeSet::new();
            for conflict in &sql.conflicts {
                if self.has_column(&conflict.outputs, &conflict.column)? {
                    are_columns.insert(conflict.reference);
                    continue;
                }
                if !conflict.certain && !self.has_column(&conflict.tables, &conflict.column)? {
                    continue;
                }
                // Only `#variable_conflict use_column` decides this later.
                if sql.late.as_ref().is_none_or(|l| !l.prefers_columns) {
                    return Err(ambiguous(&conflict.name));
                }
                are_columns.insert(conflict.reference);
            }
            self.checked.insert(sql.id, are_columns);
        }
        let Some(late) = &sql.late else {
            return Ok(Binding::Static(&sql.bound));
        };
        let columns = late.columns(&self.slots, &|v| self.function.variables[v].name.clone())?;
        let same = |known: &[Columns]| known.iter().zip(&columns).all(|(a, b)| Arc::ptr_eq(a, b));
        if let Some((known, bound)) = self.bindings.get(&sql.id)
            && same(known)
        {
            return Ok(Binding::Late(bound.clone()));
        }
        let none = BTreeSet::new();
        let not_variables = self.checked.get(&sql.id).unwrap_or(&none);
        let by_variable = late.records.iter().copied().zip(columns.iter().cloned());
        let bound = Rc::new(late.bind(&by_variable.collect(), not_variables)?);
        self.bindings.insert(sql.id, (columns, bound.clone()));
        Ok(Binding::Late(bound))
    }

    /// Whether one of `tables` has this column.
    fn has_column(&mut self, tables: &[(Option<String>, String)], column: &str) -> SqlResult<bool> {
        for (schema, table) in tables {
            let columns = self.host.table_columns(schema.as_deref(), table)?;
            if columns.is_some_and(|c| c.iter().any(|c| c.name == column)) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn params(&self, bound: &Bound) -> SqlResult<Params> {
        params(&self.slots, &bound.params, &|v| {
            self.function.variables[v].name.clone()
        })
    }

    fn eval(&mut self, sql: &'a Sql) -> SqlResult<Datum> {
        self.eval_typed(sql).map(|(value, _)| value)
    }

    /// The value of an expression for a variable or result of type `ty`.
    fn eval_for(&mut self, sql: &'a Sql, ty: &Type) -> SqlResult<Datum> {
        let value = self.eval(sql)?;
        let (Type::Record, Datum::Value(Value::Jsonb(serde_json::Value::Object(object)))) =
            (ty, &value)
        else {
            return Ok(value);
        };
        // SQL gives rows as JSON objects, which have neither types nor an order. If it is a row of
        // a variable in there, like in `coalesce(NEW, OLD)`, both are known.
        for reference in &sql.bound.params {
            if let Reference::Whole(variable) = reference
                && let Datum::Record(Record { columns, .. }) = &self.slots[*variable].value
                && columns.len() == object.len()
                && columns.iter().all(|c| object.contains_key(&c.name))
                && let Ok(values) = row_by_name(object, columns)
            {
                return Ok(Datum::Record(Record::new(columns.clone(), Some(values))));
            }
        }
        Ok(value)
    }

    /// The value of an expression, and its type if that is known.
    fn eval_typed(&mut self, sql: &'a Sql) -> SqlResult<(Datum, Option<DataType>)> {
        let bound = self.binding(sql)?;
        let value = match &bound.plan {
            Plan::Constant(v) => v.clone(),
            Plan::Variable(Reference::Whole(variable)) => {
                let slot = &self.slots[*variable];
                return Ok((slot.value.clone(), slot.ty.data_type()));
            }
            Plan::Variable(_) => {
                let mut params = self.params(&bound)?;
                let value = params.values.pop().unwrap_or(Value::Null);
                return Ok((Datum::Value(value), params.types.pop().flatten()));
            }
            Plan::Row(fields) => {
                let params = self.params(&bound)?;
                let mut values = Vec::with_capacity(fields.len());
                for field in fields {
                    values.push(self.host.eval(field, &params)?);
                }
                let column = |(i, v): (usize, &Value)| ColumnInfo {
                    name: format!("f{}", i + 1),
                    data_type: v.data_type(),
                };
                let columns = values.iter().enumerate().map(column).collect();
                return Ok((Datum::Record(Record::new(columns, Some(values))), None));
            }
            Plan::Expr(expr) => {
                let params = self.params(&bound)?;
                self.host.eval(expr, &params)?
            }
            Plan::Statement(stmt) => {
                let params = self.params(&bound)?;
                let mut result = self.host.execute(stmt, &params, Some(2))?;
                if result.columns.len() != 1 {
                    return Err(SqlError::syntax(format!(
                        "query returned {} columns",
                        result.columns.len()
                    )));
                }
                if result.rows.len() > 1 {
                    return Err(SqlError::Pg {
                        code: "21000",
                        message: "query returned more than one row".into(),
                    });
                }
                let row = result.rows.pop();
                row.and_then(|mut r| r.pop()).unwrap_or(Value::Null)
            }
        };
        let is_known = !matches!(value, Value::Null | Value::Text(_));
        let ty = is_known.then(|| value.data_type());
        Ok((Datum::Value(value), ty))
    }

    /// NULL counts as false.
    fn is_true(&mut self, sql: &'a Sql) -> SqlResult<bool> {
        let value = self.eval(sql)?.into_value(false)?;
        let value = assign_cast(value, &DataType::Bool.into())?;
        Ok(value.as_bool()? == Some(true))
    }

    /// The value as text, or `None` for NULL.
    fn eval_text(&mut self, sql: &'a Sql) -> SqlResult<Option<String>> {
        let (value, ty) = self.eval_typed(sql)?;
        let value = value.into_value(true)?;
        let ty = ty.unwrap_or_else(|| value.data_type());
        Ok(match value.loaded()? {
            Value::Null => None,
            Value::Text(_) => value.as_str().map(str::to_string),
            _ => Some(value.to_column_text(&ty)),
        })
    }

    /// Run a command as it is written.
    fn run(&mut self, sql: &'a Sql, max_rows: Option<usize>) -> SqlResult<QueryResult> {
        let bound = self.binding(sql)?;
        let Plan::Statement(stmt) = &bound.plan else {
            return Err(SqlError::internal("expected an SQL command"));
        };
        check_command(stmt, false)?;
        let params = self.params(&bound)?;
        self.host.execute(stmt, &params, max_rows)
    }

    /// Run the text of `EXECUTE`. This gives the result of the last command in it, or the error
    /// `no_rows` if that is a command without rows.
    fn run_dynamic(
        &mut self,
        dynamic: &'a Dynamic,
        no_rows: Option<fn() -> SqlError>,
    ) -> SqlResult<QueryResult> {
        let text = self
            .eval_text(&dynamic.command)?
            .ok_or_else(|| SqlError::Pg {
                code: "22004",
                message: "query string argument of EXECUTE is null".into(),
            })?;
        let mut args = Vec::with_capacity(dynamic.using.len());
        for sql in &dynamic.using {
            let (value, ty) = self.eval_typed(sql)?;
            let ty = match &value {
                Datum::Record(r) => Type::Row(r.columns.clone()),
                Datum::Unassigned => Type::Record,
                Datum::Value(Value::Null | Value::Text(_)) => Type::Unknown,
                Datum::Value(_) => ty.map_or(Type::Unknown, |ty| Type::Scalar(ty.into())),
            };
            args.push(Slot { ty, value });
        }
        let has_record = args.iter().any(|s| matches!(s.value, Datum::Record(_)));
        let (stmts, params) = if has_record {
            let bound = bind_records(&text, &args)?;
            let params = params(&args, &bound.params, &|v| format!("${}", v + 1))?;
            match bound.plan {
                Plan::Statement(stmt) => (vec![*stmt], params),
                _ => return Err(SqlError::internal("expected an SQL command")),
            }
        } else if args.is_empty() {
            (parse_sql(&text)?, Params::default())
        } else {
            let mut params = Params::default();
            for slot in args {
                params.types.push(slot.ty.data_type());
                params.values.push(slot.value.into_value(false)?);
            }
            (vec![parse_one(&text)?], params)
        };
        stmts.iter().try_for_each(|s| check_command(s, true))?;
        if let Some(no_rows) = no_rows
            && !stmts.last().is_some_and(returns_rows)
        {
            return Err(no_rows());
        }
        let mut result = QueryResult::empty("");
        for stmt in &stmts {
            result = self.host.execute(stmt, &params, None)?;
        }
        // Unlike without `EXECUTE`, all rows count, even if `INTO` takes only the first.
        self.row_count = result.count(None);
        Ok(result)
    }

    /// Put the first row of a result into variables.
    fn store(
        &mut self,
        into: &'a Destination,
        result: QueryResult,
        only_one: bool,
    ) -> SqlResult<()> {
        if result.rows.is_empty() && into.strict {
            return Err(SqlError::Pg {
                code: "P0002",
                message: "query returned no rows".into(),
            });
        }
        if result.rows.len() > 1 && only_one {
            return Err(SqlError::Pg {
                code: "P0003",
                message: "query returned more than one row".into(),
            }
            .with_hint("Make sure the query returns a single row, or use LIMIT 1."));
        }
        let row = result.rows.into_iter().next();
        self.assign_row(&into.target, &result.columns.into(), row)
    }

    // ---- Statements

    fn block(&mut self, block: &'a Block) -> SqlResult<Flow<'a>> {
        for d in &block.declarations {
            let result = self.step().and_then(|()| self.initialize(d));
            if result.is_err() && self.fault.is_none() {
                let what = "during statement block local variable initialization";
                self.fault = Some(Fault::At(d.line, what));
            }
            result?;
        }
        let flow = match &block.exceptions {
            None => self.statements(&block.body)?,
            Some(exceptions) => self.guarded(&block.body, exceptions)?,
        };
        Ok(match flow {
            Flow::Exit(Some(label)) if block.label.as_deref() == Some(label) => Flow::Next,
            flow => flow,
        })
    }

    fn initialize(&mut self, d: &'a Declaration) -> SqlResult<()> {
        self.reset(d.variable)?;
        match &d.default {
            Some(sql) => {
                let ty = self.slots[d.variable].ty.clone();
                let value = self.eval_for(sql, &ty)?;
                self.set(d.variable, value)
            }
            None => Ok(()),
        }
    }

    /// The statements of a block with exception handlers.
    fn guarded(&mut self, body: &'a [Stmt], exceptions: &'a Exceptions) -> SqlResult<Flow<'a>> {
        self.host.begin_subtransaction()?;
        let result = self.statements(body).and_then(|flow| {
            self.host.commit_subtransaction()?;
            Ok(flow)
        });
        let e = match result {
            Ok(flow) => return Ok(flow),
            Err(e) => e,
        };
        self.host.rollback_subtransaction()?;
        let code = e.sqlstate();
        let matches = |h: &&Handler| h.conditions.iter().any(|c| c.includes(code));
        let handler = exceptions.handlers.iter().find(matches);
        let Some(handler) = handler.filter(|_| !self.is_fatal(&e)) else {
            return Err(e);
        };
        let mut fields = e.fields().cloned().unwrap_or_default();
        match self.fault.take() {
            Some(Fault::Known) => {}
            fault => push_line(&mut fields.context, &self.place_text(fault.as_ref())),
        }
        let message = e.to_string();
        self.slots[exceptions.sqlstate].value = Datum::Value(Value::Text(code.into()));
        self.slots[exceptions.sqlerrm].value = Datum::Value(Value::Text(message.clone()));
        self.caught.push(Caught {
            code,
            message,
            fields,
        });
        let result = self.statements(&handler.body);
        self.caught.pop();
        result
    }

    /// Whether no handler may see an error, because the whole statement has to end.
    fn is_fatal(&self, e: &SqlError) -> bool {
        self.budget.is_used_up()
            || self.host.must_end(e)
            // The statement is run again with all columns.
            || matches!(e, SqlError::ColumnNotRead { .. })
            // The connection is going away.
            || e.sqlstate().starts_with("57P")
    }

    fn step(&mut self) -> SqlResult<()> {
        if self.budget.step()? % CHECK_EVERY == 0 {
            self.host.check_interrupt()?;
        }
        Ok(())
    }

    fn statements(&mut self, stmts: &'a [Stmt]) -> SqlResult<Flow<'a>> {
        let budget = self.budget;
        let _level = budget.nest()?;
        for stmt in stmts {
            let result = self.step().and_then(|()| self.statement(&stmt.kind));
            if result.is_err() && self.fault.is_none() {
                self.fault = Some(Fault::At(stmt.line, stmt.kind.place()));
            }
            match result? {
                Flow::Next => {}
                flow => return Ok(flow),
            }
        }
        Ok(Flow::Next)
    }

    fn statement(&mut self, stmt: &'a StmtKind) -> SqlResult<Flow<'a>> {
        match stmt {
            StmtKind::Block(block) => return self.block(block),
            StmtKind::If {
                branches,
                otherwise,
            } => {
                for (condition, body) in branches {
                    if self.is_true(condition)? {
                        return self.statements(body);
                    }
                }
                return self.statements(otherwise);
            }
            StmtKind::Case {
                operand,
                branches,
                otherwise,
            } => return self.case(operand.as_ref(), branches, otherwise.as_ref()),
            StmtKind::Loop(repeat) => loop {
                if let ControlFlow::Break(flow) = self.iterate(repeat)? {
                    return Ok(flow);
                }
            },
            StmtKind::While { condition, repeat } => {
                while self.is_true(condition)? {
                    if let ControlFlow::Break(flow) = self.iterate(repeat)? {
                        return Ok(flow);
                    }
                }
            }
            StmtKind::ForRange(range) => return self.for_range(range),
            StmtKind::ForQuery {
                target,
                query,
                repeat,
            } => return self.for_query(target, query, repeat),
            StmtKind::ForEach {
                target,
                slice,
                array,
                repeat,
            } => return self.for_each(target, *slice, array, repeat),
            StmtKind::Exit(jump) => {
                if self.is_taken(jump)? {
                    return Ok(Flow::Exit(jump.label.as_deref()));
                }
            }
            StmtKind::Continue(jump) => {
                if self.is_taken(jump)? {
                    return Ok(Flow::Continue(jump.label.as_deref()));
                }
            }
            StmtKind::SqlStep { command, is_last } => {
                self.sql_step(command, *is_last)?;
                if *is_last {
                    return Ok(Flow::Return);
                }
            }
            StmtKind::Return(value) => {
                if let Some(value) = value {
                    self.return_value(value)?;
                }
                return Ok(Flow::Return);
            }
            _ => self.simple_statement(stmt)?,
        }
        Ok(Flow::Next)
    }

    /// A statement that contains no others and does not change where to go on. This is apart from
    /// `statement` because that one calls itself, so it should not need much stack.
    #[inline(never)]
    fn simple_statement(&mut self, stmt: &'a StmtKind) -> SqlResult<()> {
        match stmt {
            StmtKind::Assign { target, value } => {
                let value = match target.field {
                    None => {
                        let ty = self.slots[target.variable].ty.clone();
                        self.eval_for(value, &ty)?
                    }
                    Some(_) => self.eval(value)?,
                };
                self.assign(target, value)?;
            }
            StmtKind::Perform(sql) => {
                let result = self.run(sql, None)?;
                self.row_count = result.count(None);
                self.set_found(self.row_count > 0);
            }
            StmtKind::Sql { command, into } => self.command(command, into.as_ref())?,
            StmtKind::Dynamic { command, into } => {
                let no_rows = into.as_ref().map(|_| no_result as fn() -> SqlError);
                let strict = into.as_ref().is_some_and(|i| i.strict);
                let result = self.run_dynamic(command, no_rows)?;
                if let Some(into) = into {
                    self.store(into, result, strict)?;
                }
            }
            StmtKind::ReturnNext(value) => {
                let row = match value {
                    None => {
                        let outputs = self.function.outputs.iter();
                        let value = |v: &usize| self.slots[*v].value.clone().into_value(false);
                        outputs.map(value).collect::<SqlResult<_>>()?
                    }
                    Some(value) => {
                        let value = match self.row_type {
                            Some(RowType::One(Type::Record)) => {
                                self.eval_for(value, &Type::Record)?
                            }
                            _ => self.eval(value)?,
                        };
                        self.next_row(value)?
                    }
                };
                self.rows.push(row);
            }
            StmtKind::ReturnQuery(query) => {
                let result = self.query(query)?;
                self.row_count = result.count(None);
                self.set_found(self.row_count > 0);
                self.return_rows(result)?;
            }
            StmtKind::Raise(raise) => self.raise(raise)?,
            StmtKind::Assert { condition, message } => {
                if !self.is_true(condition)? {
                    let message = match message {
                        Some(sql) => self.eval_text(sql)?,
                        None => None,
                    };
                    return Err(SqlError::Pg {
                        code: "P0004",
                        message: message.unwrap_or_else(|| "assertion failed".into()),
                    });
                }
            }
            StmtKind::GetDiagnostics { stacked, items } => self.diagnostics(*stacked, items)?,
            // Those are in `statement`.
            _ => {}
        }
        Ok(())
    }

    /// `RETURN value`
    fn return_value(&mut self, sql: &'a Sql) -> SqlResult<()> {
        self.result = match self.function.returns {
            Returns::One(TypeSpec::Record) => self.eval_for(sql, &Type::Record)?,
            _ => self.eval(sql)?,
        };
        if let Some(trigger) = &self.function.trigger
            && let Datum::Value(v) = &self.result
            && !v.is_null()
        {
            // SQL gives rows as JSON.
            let result = coerce(self.host, self.result.clone(), &self.slots[trigger.new].ty);
            self.result = result.map_err(|_| not_a_row())?;
        }
        Ok(())
    }

    fn case(
        &mut self,
        operand: Option<&'a (usize, Sql)>,
        branches: &'a [(Sql, Vec<Stmt>)],
        otherwise: Option<&'a Vec<Stmt>>,
    ) -> SqlResult<Flow<'a>> {
        if let Some((variable, sql)) = operand {
            let (value, ty) = self.eval_typed(sql)?;
            self.slots[*variable] = Slot {
                ty: ty.map_or(Type::Unknown, |ty| Type::Scalar(ty.into())),
                value: Datum::Value(value.into_value(false)?),
            };
        }
        for (condition, body) in branches {
            if self.is_true(condition)? {
                return self.statements(body);
            }
        }
        match otherwise {
            Some(body) => self.statements(body),
            None => Err(SqlError::Pg {
                code: "20000",
                message: "case not found".into(),
            }
            .with_hint("CASE statement is missing ELSE part.")),
        }
    }

    /// Run the body of a loop once. Breaks with how the loop ends.
    fn iterate(&mut self, repeat: &'a Loop) -> SqlResult<ControlFlow<Flow<'a>>> {
        self.step()?;
        let flow = self.statements(&repeat.body)?;
        let is_this = |label: &str| repeat.label.as_deref() == Some(label);
        Ok(match flow {
            Flow::Next | Flow::Continue(None) => ControlFlow::Continue(()),
            Flow::Continue(Some(label)) if is_this(label) => ControlFlow::Continue(()),
            Flow::Exit(None) => ControlFlow::Break(Flow::Next),
            Flow::Exit(Some(label)) if is_this(label) => ControlFlow::Break(Flow::Next),
            flow => ControlFlow::Break(flow),
        })
    }

    fn for_range(&mut self, range: &'a ForRange) -> SqlResult<Flow<'a>> {
        let mut bound = |sql, what: &str| {
            let value = self.eval(sql)?.into_value(false)?;
            let value = value.cast_to(&DataType::Int4)?.as_i64()?;
            value.ok_or_else(|| SqlError::Pg {
                code: "22004",
                message: format!("{what} of FOR loop cannot be null"),
            })
        };
        let from = bound(&range.from, "lower bound")?;
        let to = bound(&range.to, "upper bound")?;
        let step = match &range.step {
            Some(sql) => bound(sql, "BY value")?,
            None => 1,
        };
        if step <= 0 {
            return Err(SqlError::Pg {
                code: "22023",
                message: "BY value of FOR loop must be greater than zero".into(),
            });
        }
        let mut flow = Flow::Next;
        let mut found = false;
        // The body may change the variable, but that does not change how often it runs.
        let mut i = from;
        while if range.reverse { i >= to } else { i <= to } {
            found = true;
            self.slots[range.variable].value = Datum::Value(Value::Int64(i));
            if let ControlFlow::Break(end) = self.iterate(&range.repeat)? {
                flow = end;
                break;
            }
            i += if range.reverse { -step } else { step };
        }
        self.set_found(found);
        Ok(flow)
    }

    fn for_query(
        &mut self,
        target: &'a Target,
        query: &'a Query,
        repeat: &'a Loop,
    ) -> SqlResult<Flow<'a>> {
        let result = self.query(query)?;
        let columns = result.columns.into();
        let found = !result.rows.is_empty();
        if !found {
            self.assign_row(target, &columns, None)?;
        }
        let mut flow = Flow::Next;
        for row in result.rows {
            self.assign_row(target, &columns, Some(row))?;
            if let ControlFlow::Break(end) = self.iterate(repeat)? {
                flow = end;
                break;
            }
        }
        self.set_found(found);
        Ok(flow)
    }

    /// All rows of a query in a loop or in `RETURN QUERY`.
    fn query(&mut self, query: &'a Query) -> SqlResult<QueryResult> {
        match query {
            Query::Static(sql) => match &sql.bound.plan {
                Plan::Statement(stmt) if returns_rows(stmt) => self.run(sql, None),
                _ => Err(not_a_query()),
            },
            Query::Dynamic(dynamic) => self.run_dynamic(dynamic, Some(not_a_query)),
        }
    }

    fn for_each(
        &mut self,
        target: &'a Place,
        slice: usize,
        array: &'a Sql,
        repeat: &'a Loop,
    ) -> SqlResult<Flow<'a>> {
        let mismatch = |message: String| SqlError::Pg {
            code: "42804",
            message,
        };
        let items = match self.eval(array)?.into_value(false)? {
            Value::Array(items) => items,
            Value::Null => {
                return Err(SqlError::Pg {
                    code: "22004",
                    message: "FOREACH expression must not be null".into(),
                });
            }
            other => {
                return Err(mismatch(format!(
                    "FOREACH expression must yield an array, not type {}",
                    other.data_type().pg_display_name()
                )));
            }
        };
        let dimensions = dimensions(&items);
        if slice > dimensions {
            return Err(SqlError::Pg {
                code: "2202E",
                message: format!(
                    "slice dimension ({slice}) is out of the valid range 0..{dimensions}"
                ),
            });
        }
        if target.field.is_none()
            && let Type::Scalar(ty) = &self.slots[target.variable].ty
        {
            match (matches!(ty.data_type, DataType::Array(_)), slice) {
                (true, 0) => {
                    let message = "FOREACH loop variable must not be of an array type";
                    return Err(mismatch(message.into()));
                }
                (false, 1..) => {
                    let message = "FOREACH ... SLICE loop variable must be of an array type";
                    return Err(mismatch(message.into()));
                }
                _ => {}
            }
        }
        let mut parts = Vec::new();
        match dimensions.checked_sub(slice + 1) {
            Some(depth) => parts_at(items, depth, &mut parts),
            None if items.is_empty() => {}
            None => parts.push(Value::Array(items)),
        }
        let found = !parts.is_empty();
        let mut flow = Flow::Next;
        for part in parts {
            self.assign(target, Datum::Value(part))?;
            if let ControlFlow::Break(end) = self.iterate(repeat)? {
                flow = end;
                break;
            }
        }
        self.set_found(found);
        Ok(flow)
    }

    fn is_taken(&mut self, jump: &'a Jump) -> SqlResult<bool> {
        match &jump.when {
            Some(condition) => self.is_true(condition),
            None => Ok(true),
        }
    }

    fn command(&mut self, sql: &'a Sql, into: Option<&'a Destination>) -> SqlResult<()> {
        let Plan::Statement(stmt) = &sql.bound.plan else {
            return Err(SqlError::internal("expected an SQL command"));
        };
        let is_query = matches!(**stmt, Statement::Query(_));
        if into.is_some() && !returns_rows(stmt) {
            check_command(stmt, false)?;
            return Err(no_result());
        }
        if into.is_none() && returns_rows(stmt) {
            let e = SqlError::syntax("query has no destination for result data");
            return Err(match is_query {
                true => e.with_hint(
                    "If you want to discard the results of a SELECT, use PERFORM instead.",
                ),
                false => e,
            });
        }
        // A command that changes rows must not change more than one, even without `STRICT`.
        let only_one = into.is_some_and(|i| i.strict) || !is_query;
        let max_rows = is_query.then_some(if only_one { 2 } else { 1 });
        let result = self.run(sql, max_rows)?;
        self.row_count = result.count(max_rows);
        let changes_rows = matches!(
            **stmt,
            Statement::Insert(_) | Statement::Update(_) | Statement::Delete(_)
        );
        if into.is_some() || changes_rows {
            self.set_found(self.row_count > 0);
        }
        match into {
            Some(into) => self.store(into, result, only_one),
            None => Ok(()),
        }
    }

    /// A statement of a function in `LANGUAGE sql`.
    #[inline(never)]
    fn sql_step(&mut self, sql: &'a Sql, is_last: bool) -> SqlResult<()> {
        let returns = &self.function.returns;
        let is_void = matches!(returns, Returns::Void) && self.function.outputs.is_empty();
        if !is_last || is_void {
            return self.run(sql, None).map(drop);
        }
        let Plan::Statement(stmt) = &sql.bound.plan else {
            // A single value.
            let value = self.eval(sql)?;
            match self.function.outputs[..] {
                [variable] => self.set(variable, value)?,
                _ => self.result = value,
            }
            return Ok(());
        };
        if let Returns::SetOf(_) = returns {
            let result = self.run(sql, None)?;
            return self.return_rows(result);
        }
        let is_query = matches!(**stmt, Statement::Query(_));
        let result = self.run(sql, is_query.then_some(1))?;
        let columns: Columns = result.columns.into();
        let row = result.rows.into_iter().next();
        if !self.function.outputs.is_empty() {
            check_width(
                columns.len(),
                self.function.outputs.len(),
                "return type mismatch in function",
            )?;
            for (variable, value) in self.function.outputs.iter().zip(row.into_iter().flatten()) {
                self.set(*variable, Datum::Value(value))?;
            }
            return Ok(());
        }
        let ty = match returns {
            Returns::One(ty) => self.resolve_type(ty)?,
            _ => return Err(SqlError::internal("unexpected return type")),
        };
        // `SELECT p FROM people p` gives a row as a single value.
        let is_value = match (&ty, &row) {
            (Type::Scalar(_), _) => {
                check_width(columns.len(), 1, "return type mismatch in function")?;
                true
            }
            (Type::Row(wanted), _) => {
                columns.len() == 1
                    && wanted
                        .first()
                        .is_none_or(|c| wanted.len() > 1 || c.data_type != columns[0].data_type)
            }
            (_, Some(row)) => matches!(row[..], [Value::Jsonb(_)]),
            _ => false,
        };
        self.result = match row {
            None => Datum::Value(Value::Null),
            Some(mut row) if is_value => Datum::Value(row.pop().unwrap_or(Value::Null)),
            Some(row) => Datum::Record(Record::new(columns, Some(row))),
        };
        Ok(())
    }

    // ---- Returned rows

    fn next_row(&mut self, value: Datum) -> SqlResult<Vec<Value>> {
        let Some(RowType::One(ty)) = &self.row_type else {
            return Err(SqlError::internal("RETURN NEXT in a function without rows"));
        };
        if let Type::Scalar(_) = ty {
            return Ok(vec![coerce(self.host, value, ty)?.into_value(false)?]);
        }
        let width = match &value {
            Datum::Record(r) => Some(r.columns.len()),
            _ => None,
        };
        if let (Some(width), Type::Row(expected)) = (width, ty) {
            check_width(
                width,
                expected.len(),
                "wrong record type supplied in RETURN NEXT",
            )?;
        }
        let is_value = matches!(&value, Datum::Value(v) if !v.is_null());
        match coerce(self.host, value, ty) {
            Ok(Datum::Record(r)) => {
                r.check_order()?;
                let width = r.columns.len();
                Ok(r.values.unwrap_or_else(|| vec![Value::Null; width]))
            }
            Err(_) if is_value => Err(not_a_row()),
            Err(e) => Err(e),
            Ok(_) => Err(not_assigned("the returned record")),
        }
    }

    fn return_rows(&mut self, result: QueryResult) -> SqlResult<()> {
        let types: Vec<Type> = match &self.row_type {
            Some(RowType::Args(types)) => types.clone(),
            Some(RowType::One(Type::Row(columns))) => {
                let types = columns.iter().map(|c| c.data_type.clone());
                types.map(|t| Type::Scalar(t.into())).collect()
            }
            Some(RowType::One(ty @ Type::Scalar(_))) => vec![ty.clone()],
            Some(RowType::One(Type::Record | Type::Unknown)) | None => {
                self.rows.extend(result.rows);
                return Ok(());
            }
        };
        check_width(
            result.columns.len(),
            types.len(),
            "structure of query does not match function result type",
        )?;
        for row in result.rows {
            let mut out = Vec::with_capacity(types.len());
            for (value, ty) in row.into_iter().zip(&types) {
                out.push(coerce(self.host, Datum::Value(value), ty)?.into_value(false)?);
            }
            self.rows.push(out);
        }
        Ok(())
    }

    // ---- Errors and messages

    fn raise(&mut self, raise: &'a Raise) -> SqlResult<()> {
        let mut code = None;
        // What to say if there is no message.
        let mut condition = None;
        let mut message = None;
        match &raise.message {
            RaiseMessage::None => {}
            RaiseMessage::Again => {
                let Some(caught) = self.caught.last() else {
                    return Err(outside_handler("RAISE without parameters"));
                };
                self.fault = Some(Fault::Known);
                return Err(error(
                    caught.code,
                    caught.message.clone(),
                    caught.fields.clone(),
                ));
            }
            RaiseMessage::Condition { name, state } => {
                code = Some(*state);
                condition = Some(name.clone());
            }
            RaiseMessage::Format { texts, args } => {
                let mut text = texts.first().cloned().unwrap_or_default();
                for (arg, after) in args.iter().zip(&texts[1..]) {
                    let arg = self.eval_text(arg)?;
                    text.push_str(arg.as_deref().unwrap_or("<NULL>"));
                    text.push_str(after);
                }
                message = Some(text);
            }
        }
        let mut fields = ErrorFields::default();
        let mut datatype = None;
        for (option, sql) in &raise.options {
            let text = self.eval_text(sql)?.ok_or_else(|| SqlError::Pg {
                code: "22004",
                message: "RAISE statement option cannot be null".into(),
            })?;
            let (slot, name) = match option {
                RaiseOption::Errcode => {
                    if code.is_some() {
                        return Err(given_twice("ERRCODE"));
                    }
                    let known = state_of(&text);
                    code = Some(match known {
                        Some(state) => state,
                        None if is_state(&text) => intern_state(&text)?,
                        None => return Err(unknown_condition(&text)),
                    });
                    condition = Some(text);
                    continue;
                }
                RaiseOption::Message => (&mut message, "MESSAGE"),
                RaiseOption::Detail => (&mut fields.detail, "DETAIL"),
                RaiseOption::Hint => (&mut fields.hint, "HINT"),
                RaiseOption::Column => (&mut fields.column, "COLUMN"),
                RaiseOption::Constraint => (&mut fields.constraint, "CONSTRAINT"),
                RaiseOption::Table => (&mut fields.table, "TABLE"),
                RaiseOption::Schema => (&mut fields.schema, "SCHEMA"),
                // Errors have no place for this one.
                RaiseOption::Datatype => (&mut datatype, "DATATYPE"),
            };
            if slot.replace(text).is_some() {
                return Err(given_twice(name));
            }
        }
        let is_error = raise.severity == Severity::Exception;
        // An error can't have the code for success.
        let code = code.filter(|c| !is_error || *c != "00000");
        let code = code.unwrap_or(match raise.severity {
            Severity::Exception => "P0001",
            Severity::Warning => "01000",
            _ => "00000",
        });
        let message = (message.or(condition)).unwrap_or_else(|| code.to_string());
        if is_error {
            return Err(error(code, message, fields));
        }
        self.host.notice(Notice {
            severity: raise.severity,
            code,
            message,
            fields,
        });
        Ok(())
    }

    fn diagnostics(&mut self, stacked: bool, items: &'a [(Place, Diagnostic)]) -> SqlResult<()> {
        if stacked && self.caught.is_empty() {
            return Err(outside_handler("GET STACKED DIAGNOSTICS"));
        }
        for (place, item) in items {
            let none = ErrorFields::default();
            let (code, message, fields) = match self.caught.last() {
                Some(e) => (e.code, e.message.as_str(), &e.fields),
                None => ("", "", &none),
            };
            let text = |field: &Option<String>| field.clone().unwrap_or_default();
            let text = match item {
                Diagnostic::RowCount => {
                    let count = Value::Int64(i64::try_from(self.row_count).unwrap_or(i64::MAX));
                    self.assign(place, Datum::Value(count))?;
                    continue;
                }
                Diagnostic::Context => self.place_text(None),
                Diagnostic::ReturnedSqlstate => code.to_string(),
                Diagnostic::MessageText => message.to_string(),
                Diagnostic::Detail => text(&fields.detail),
                Diagnostic::Hint => text(&fields.hint),
                Diagnostic::ExceptionContext => text(&fields.context),
                Diagnostic::ColumnName => text(&fields.column),
                Diagnostic::ConstraintName => text(&fields.constraint),
                Diagnostic::DatatypeName => String::new(),
                Diagnostic::TableName => text(&fields.table),
                Diagnostic::SchemaName => text(&fields.schema),
            };
            self.assign(place, Datum::Value(Value::Text(text)))?;
        }
        Ok(())
    }
}

impl From<Datum> for Returned {
    fn from(value: Datum) -> Self {
        match value {
            Datum::Record(r) if r.values.is_some() => Self::Record(r),
            Datum::Value(v) => Self::Value(v),
            Datum::Record(_) | Datum::Unassigned => Self::Value(Value::Null),
        }
    }
}

impl Type {
    /// What SQL sees, if it is known.
    fn data_type(&self) -> Option<DataType> {
        match self {
            Self::Scalar(ty) => Some(ty.data_type.clone()),
            Self::Record | Self::Row(_) => Some(DataType::Jsonb),
            Self::Unknown => None,
        }
    }
}

impl LateBinding {
    /// The current columns of the records in `rec.*`.
    fn columns(&self, slots: &[Slot], name: &dyn Fn(usize) -> String) -> SqlResult<Vec<Columns>> {
        let columns = |v: &usize| match &slots[*v].value {
            Datum::Record(r) => r.check_order().map(|()| r.columns.clone()),
            Datum::Unassigned => Err(not_assigned(&name(*v))),
            Datum::Value(_) => Err(SqlError::Pg {
                code: "42804",
                message: format!("variable \"{}\" is not a record", name(*v)),
            }),
        };
        self.records.iter().map(columns).collect()
    }
}

impl Condition {
    fn includes(&self, code: &str) -> bool {
        match self {
            Self::Others => !matches!(code, "57014" | "P0004"),
            Self::State(state) => {
                state == code || (state.ends_with("000") && state.get(..2) == code.get(..2))
            }
        }
    }
}

impl StmtKind {
    /// How PostgreSQL calls the statement in the context of an error.
    fn place(&self) -> &'static str {
        match self {
            Self::Null => "at NULL",
            Self::Block(_) => "at statement block",
            Self::Assign { .. } => "at assignment",
            Self::If { .. } => "at IF",
            Self::Case { .. } => "at CASE",
            Self::Loop(_) => "at LOOP",
            Self::While { .. } => "at WHILE",
            Self::ForRange(_) => "at FOR with integer loop variable",
            Self::ForQuery { query, .. } => match query {
                Query::Static(_) => "at FOR over SELECT rows",
                Query::Dynamic(_) => "at FOR over EXECUTE statement",
            },
            Self::ForEach { .. } => "at FOREACH over array",
            Self::Exit(_) => "at EXIT",
            Self::Continue(_) => "at CONTINUE",
            Self::Perform(_) => "at PERFORM",
            Self::Sql { .. } => "at SQL statement",
            Self::SqlStep { .. } => "at SQL statement",
            Self::Dynamic { .. } => "at EXECUTE",
            Self::Return(_) => "at RETURN",
            Self::ReturnNext(_) => "at RETURN NEXT",
            Self::ReturnQuery(_) => "at RETURN QUERY",
            Self::Raise(_) => "at RAISE",
            Self::Assert { .. } => "at ASSERT",
            Self::GetDiagnostics { stacked: false, .. } => "at GET DIAGNOSTICS",
            Self::GetDiagnostics { stacked: true, .. } => "at GET STACKED DIAGNOSTICS",
        }
    }
}

trait Count {
    /// How many rows a command gave or changed, if it stopped at `max_rows`.
    fn count(&self, max_rows: Option<usize>) -> u64;
}

impl Count for QueryResult {
    fn count(&self, max_rows: Option<usize>) -> u64 {
        let count = self.rows_affected.max(self.rows.len() as u64);
        max_rows.map_or(count, |max| count.min(max as u64))
    }
}

/// Convert a value for a variable of type `ty`.
fn coerce(host: &mut dyn PlPgSqlHost, value: Datum, ty: &Type) -> SqlResult<Datum> {
    let not_composite = || SqlError::Pg {
        code: "42804",
        message: "cannot assign non-composite value to a record variable".into(),
    };
    Ok(match (ty, value) {
        (Type::Scalar(ty), value) => {
            let value = value.into_value(ty.data_type == DataType::Text)?;
            value.loaded()?;
            Datum::Value(match (&ty.name, value) {
                (_, Value::Null) => Value::Null,
                // Only the database knows what the values of an enum are.
                (Some(name), value) => {
                    let cast = Expr::Cast {
                        expr: Box::new(Expr::Param(1)),
                        data_type: ty.data_type.clone(),
                        numeric_precision: ty.precision,
                        numeric_scale: ty.scale,
                        type_name: Some(name.clone()),
                    };
                    let params = Params {
                        values: vec![value],
                        types: vec![None],
                    };
                    host.eval(&cast, &params)?
                }
                (None, value) => assign_cast(value, ty)?,
            })
        }
        (Type::Record, Datum::Value(Value::Null)) => Datum::Unassigned,
        (Type::Record, Datum::Value(Value::Jsonb(serde_json::Value::Object(object)))) => {
            Datum::Record(record_of(object))
        }
        (Type::Record, Datum::Value(_)) => return Err(not_composite()),
        (Type::Record, value) | (Type::Unknown, value) => value,
        (Type::Row(columns), value) => {
            let values = match value {
                Datum::Record(r) => r.into_row(columns)?,
                Datum::Unassigned | Datum::Value(Value::Null) => None,
                Datum::Value(Value::Jsonb(serde_json::Value::Object(object))) => {
                    Some(row_by_name(&object, columns)?)
                }
                Datum::Value(_) => return Err(not_composite()),
            };
            Datum::Record(Record::new(columns.clone(), values))
        }
    })
}

/// A row that SQL gave as a JSON object, without knowing the types of its columns.
fn record_of(object: serde_json::Map<String, serde_json::Value>) -> Record {
    use serde_json::Value as Json;
    let mut columns = Vec::new();
    let mut values = Vec::new();
    for (name, json) in object {
        let value = match json {
            Json::Null => Value::Null,
            Json::Bool(b) => Value::Bool(b),
            Json::String(s) => Value::Text(s),
            Json::Number(ref n) if n.is_i64() => Value::Int64(n.as_i64().unwrap_or_default()),
            other => Value::Jsonb(other),
        };
        columns.push(ColumnInfo {
            name,
            data_type: value.data_type(),
        });
        values.push(value);
    }
    Record {
        unordered: true,
        ..Record::new(columns.into(), Some(values))
    }
}

/// The current values of `references`.
fn params(
    slots: &[Slot],
    references: &[Reference],
    name: &dyn Fn(usize) -> String,
) -> SqlResult<Params> {
    let mut params = Params::default();
    for reference in references {
        let (value, ty) = match reference {
            Reference::Whole(v) => {
                let slot = &slots[*v];
                let value = match &slot.value {
                    Datum::Value(v) => v.clone(),
                    Datum::Record(r) => r.to_json()?,
                    Datum::Unassigned => Value::Null,
                };
                (value, slot.ty.data_type())
            }
            Reference::Field(v, field) => match &slots[*v].value {
                Datum::Record(r) => {
                    let index = r.columns.iter().position(|c| c.name == *field);
                    let index = index.ok_or_else(|| no_field(&name(*v), field))?;
                    let value = r.get(field).unwrap_or(&Value::Null).loaded()?.clone();
                    (value, Some(r.columns[index].data_type.clone()))
                }
                Datum::Unassigned => return Err(not_assigned(&name(*v))),
                Datum::Value(_) => return Err(SqlError::undefined_column_in(&name(*v), field)),
            },
            Reference::IsNull(v, negated) => {
                let is = match &slots[*v].value {
                    Datum::Record(Record {
                        values: Some(values),
                        ..
                    }) => {
                        // Neither is true for a row where only some columns are NULL.
                        for value in values {
                            value.loaded()?;
                        }
                        values.iter().all(|v| v.is_null() != *negated)
                    }
                    value => value.is_null() != *negated,
                };
                (Value::Bool(is), Some(DataType::Bool))
            }
        };
        params.values.push(value);
        params.types.push(ty);
    }
    Ok(params)
}

/// Bind the parameters of a dynamic command if some are records, for `$1.*` and `($1).column`.
fn bind_records(text: &str, args: &[Slot]) -> SqlResult<Bound> {
    let names = (0..args.len()).map(|variable| {
        let named = Named {
            variable,
            maybe_record: matches!(args[variable].ty, Type::Record | Type::Row(_)),
        };
        (format!("${}", variable + 1), named)
    });
    let scopes = Scopes {
        levels: vec![Scope {
            label: None,
            names: names.collect(),
        }],
        ..Scopes::default()
    };
    let tokens = tokenize(text).map_err(|(_, e)| e)?;
    let is_variable = |name: &str| scopes.resolve(&[name.to_string()]).is_some();
    let source = sql_text(text, &tokens, is_variable);
    let sql = Sql::new(0, source, SqlKind::Command, &scopes)?;
    let Some(late) = &sql.late else {
        return Ok(*sql.bound);
    };
    let columns = late.columns(args, &|v| format!("${}", v + 1))?;
    let by_variable = late.records.iter().copied().zip(columns);
    late.bind(&by_variable.collect(), &BTreeSet::new())
}

pub(super) fn returns_rows(stmt: &Statement) -> bool {
    match stmt {
        Statement::Query(_) | Statement::Show { .. } | Statement::Explain { .. } => true,
        Statement::Insert(s) => !s.returning.is_empty(),
        Statement::Update(s) => !s.returning.is_empty(),
        Statement::Delete(s) => !s.returning.is_empty(),
        _ => false,
    }
}

/// Commands that a function can't run.
fn check_command(stmt: &Statement, is_dynamic: bool) -> SqlResult<()> {
    match stmt {
        Statement::Commit | Statement::Rollback { to_savepoint: None } if !is_dynamic => {
            Err(SqlError::Pg {
                code: "2D000",
                message: "invalid transaction termination".into(),
            })
        }
        Statement::Begin { .. }
        | Statement::Commit
        | Statement::Rollback { .. }
        | Statement::Savepoint(_)
        | Statement::ReleaseSavepoint(_) => {
            Err(SqlError::feature_not_supported(match is_dynamic {
                true => "EXECUTE of transaction commands is not implemented",
                false => "unsupported transaction command in PL/pgSQL",
            }))
        }
        Statement::CopyFromStdin { .. } | Statement::CopyToStdout { .. } => Err(
            SqlError::feature_not_supported("cannot COPY to/from client in PL/pgSQL"),
        ),
        _ => Ok(()),
    }
}

fn check_width(actual: usize, expected: usize, problem: &str) -> SqlResult<()> {
    if actual == expected {
        return Ok(());
    }
    Err(SqlError::Pg {
        code: "42804",
        message: problem.into(),
    }
    .with_detail(format!(
        "Number of returned columns ({actual}) does not match expected column count ({expected})."
    )))
}

fn push_line(context: &mut Option<String>, line: &str) {
    match context {
        Some(context) => {
            context.push('\n');
            context.push_str(line);
        }
        None => *context = Some(line.to_string()),
    }
}

fn error(code: &'static str, message: String, fields: ErrorFields) -> SqlError {
    match fields == ErrorFields::default() {
        true => SqlError::Pg { code, message },
        false => SqlError::Detailed(Box::new(DetailedError {
            code,
            message,
            fields,
        })),
    }
}

fn ambiguous(name: &str) -> SqlError {
    SqlError::Pg {
        code: "42702",
        message: format!("column reference \"{name}\" is ambiguous"),
    }
    .with_detail("It could refer to either a PL/pgSQL variable or a table column.")
}

fn no_field(record: &str, field: &str) -> SqlError {
    SqlError::Pg {
        code: "42703",
        message: format!("record \"{record}\" has no field \"{field}\""),
    }
}

fn not_assigned(record: &str) -> SqlError {
    SqlError::Pg {
        code: "55000",
        message: format!("record \"{record}\" is not assigned yet"),
    }
    .with_detail("The tuple structure of a not-yet-assigned record is indeterminate.")
}

fn not_a_row() -> SqlError {
    SqlError::Pg {
        code: "42804",
        message: "cannot return non-composite value from function returning composite type".into(),
    }
}

fn no_return(what: &str) -> SqlError {
    SqlError::Pg {
        code: "2F005",
        message: format!("control reached end of {what} without RETURN"),
    }
}

fn not_a_query() -> SqlError {
    SqlError::Pg {
        code: "42P11",
        message: "a command that returns no rows cannot be used as a query".into(),
    }
}

fn no_result() -> SqlError {
    SqlError::syntax("INTO used with a command that cannot return data")
}

fn outside_handler(statement: &str) -> SqlError {
    SqlError::Pg {
        code: "0Z002",
        message: format!("{statement} cannot be used outside an exception handler"),
    }
}

fn given_twice(option: &str) -> SqlError {
    SqlError::syntax(format!("RAISE option already specified: {option}"))
}
