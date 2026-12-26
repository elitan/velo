//! Records, and assigning values to variables of a type.

use std::sync::Arc;

use super::ast::ScalarType;
use crate::catalog::ColumnInfo;
use crate::error::{SqlError, SqlResult};
use crate::eval::{eval_cast, value_to_json};
use crate::types::{DataType, Value};

/// The most elements that assigning to `a[i]` may give an array.
const MAX_ARRAY_LEN: usize = 10_000_000;

pub(super) type Columns = Arc<[ColumnInfo]>;

/// A row with the names and types of its columns.
#[derive(Debug, Clone)]
pub struct Record {
    pub columns: Arc<[ColumnInfo]>,
    /// `None` if the whole row is NULL. Its fields are then NULL as well.
    pub values: Option<Vec<Value>>,
    /// The order of the columns is not known, because the row was a JSON object in SQL.
    pub(super) unordered: bool,
}

/// What an expression gives, or a variable holds.
#[derive(Debug, Clone)]
pub(super) enum Datum {
    Value(Value),
    Record(Record),
    /// A `RECORD` that nothing was assigned to, so its columns are not known.
    Unassigned,
}

/// The type of a variable, after looking up the tables it depends on.
#[derive(Debug, Clone)]
pub(super) enum Type {
    Scalar(ScalarType),
    /// Any row.
    Record,
    /// A row with these columns.
    Row(Columns),
    /// Some value that is not a row. SQL finds out what it can be.
    Unknown,
}

impl Record {
    pub(super) fn new(columns: Columns, values: Option<Vec<Value>>) -> Self {
        Self {
            columns,
            values,
            unordered: false,
        }
    }

    /// Its values for a row with `columns`.
    pub(super) fn into_row(self, columns: &Columns) -> SqlResult<Option<Vec<Value>>> {
        let Some(mut values) = self.values else {
            return Ok(None);
        };
        if Arc::ptr_eq(&self.columns, columns) {
            return Ok(Some(values));
        }
        if !self.unordered {
            return row_by_position(values, columns).map(Some);
        }
        let get = |c: &ColumnInfo| {
            let i = self.columns.iter().position(|known| known.name == c.name);
            let i = i.ok_or_else(|| SqlError::Pg {
                code: "42804",
                message: format!("the assigned row has no column \"{}\"", c.name),
            })?;
            match std::mem::replace(&mut values[i], Value::Null) {
                Value::Jsonb(json) => from_json(&json, &c.data_type),
                Value::Text(s) => Value::Text(s).into_type(&c.data_type),
                other => other.cast_to(&c.data_type),
            }
        };
        columns.iter().map(get).collect::<SqlResult<_>>().map(Some)
    }

    /// For places that go by the order of the columns.
    pub(super) fn check_order(&self) -> SqlResult<()> {
        if !self.unordered || self.columns.len() < 2 {
            return Ok(());
        }
        Err(
            SqlError::feature_not_supported("the order of the columns of this record is not known")
                .with_hint("Use a variable with the row type of a table instead of a RECORD."),
        )
    }

    pub fn get(&self, column: &str) -> Option<&Value> {
        let i = self.columns.iter().position(|c| c.name == column)?;
        Some(match &self.values {
            Some(values) => values.get(i).unwrap_or(&Value::Null),
            None => &Value::Null,
        })
    }

    /// As a JSON object, which is how SQL sees rows here.
    pub(crate) fn to_json(&self) -> SqlResult<Value> {
        let Some(values) = &self.values else {
            return Ok(Value::Null);
        };
        let mut object = serde_json::Map::new();
        for (c, v) in self.columns.iter().zip(values) {
            object.insert(c.name.clone(), value_to_json(v.loaded()?.clone()));
        }
        Value::jsonb(object.into())
    }

    /// Like `(1,"a b",)`.
    fn to_text(&self) -> SqlResult<Value> {
        let Some(values) = &self.values else {
            return Ok(Value::Null);
        };
        let mut out = String::from("(");
        for (i, (c, v)) in self.columns.iter().zip(values).enumerate() {
            if i > 0 {
                out.push(',');
            }
            if v.loaded()?.is_null() {
                continue;
            }
            let text = v.to_column_text(&c.data_type);
            let special = |c: char| c.is_whitespace() || "(),\"\\".contains(c);
            if !text.is_empty() && !text.contains(special) {
                out.push_str(&text);
                continue;
            }
            out.push('"');
            for c in text.chars() {
                if matches!(c, '"' | '\\') {
                    out.push(c);
                }
                out.push(c);
            }
            out.push('"');
        }
        out.push(')');
        Ok(Value::Text(out))
    }
}

impl Datum {
    pub fn is_null(&self) -> bool {
        match self {
            Self::Value(v) => v.is_null(),
            Self::Record(r) => r.values.is_none(),
            Self::Unassigned => true,
        }
    }

    /// As a single value. `text` is for places that take text rather than SQL.
    pub fn into_value(self, text: bool) -> SqlResult<Value> {
        match self {
            Self::Value(v) => Ok(v),
            Self::Record(r) if text => r.to_text(),
            Self::Record(r) => r.to_json(),
            Self::Unassigned => Ok(Value::Null),
        }
    }
}

/// Cast for an assignment. Unlike an explicit cast, this does not cut off text that is too long.
/// Names of types are up to the caller.
pub(super) fn assign_cast(value: Value, ty: &ScalarType) -> SqlResult<Value> {
    use DataType::{Bool, Float4, Float8, Int2, Int4, Int8, Numeric};
    // There is no such cast for assignments, so PostgreSQL goes by the text: 1 is true, but true is
    // not a number.
    let value = match (&value, &ty.data_type) {
        (Value::Bool(_), Int2 | Int4 | Int8 | Float4 | Float8 | Numeric)
        | (Value::Int64(_) | Value::Float64(_) | Value::Numeric(_), Bool) => {
            Value::Text(value.to_pg_text())
        }
        _ => value,
    };
    let (Some(max), DataType::Text) = (ty.precision, &ty.data_type) else {
        return match (&ty.data_type, value) {
            (DataType::Array(element), Value::Jsonb(json)) if json.is_array() => {
                from_json(&json, &DataType::Array(element.clone()))
            }
            (data_type, value) => eval_cast(value, data_type, ty.precision, ty.scale),
        };
    };
    let text = value.into_type(&DataType::Text)?;
    if let Value::Text(s) = &text
        && let Some((end, _)) = s.char_indices().nth(max.into())
    {
        if s[end..].contains(|c| c != ' ') {
            return Err(SqlError::Pg {
                code: "22001",
                message: format!("value too long for type character varying({max})"),
            });
        }
        return Ok(Value::Text(s[..end].to_string()));
    }
    Ok(text)
}

/// Values for `columns` in their order. Columns that `row` lacks become NULL.
pub(super) fn row_by_position(row: Vec<Value>, columns: &Columns) -> SqlResult<Vec<Value>> {
    let mut row = row.into_iter();
    let cast = |c: &ColumnInfo| match row.next() {
        Some(v) => {
            v.loaded()?;
            v.into_type(&c.data_type)
        }
        None => Ok(Value::Null),
    };
    columns.iter().map(cast).collect()
}

/// Values for `columns` from a JSON object with their names.
pub(super) fn row_by_name(
    object: &serde_json::Map<String, serde_json::Value>,
    columns: &Columns,
) -> SqlResult<Vec<Value>> {
    let get = |c: &ColumnInfo| match object.get(&c.name) {
        Some(json) => from_json(json, &c.data_type),
        None => Ok(Value::Null),
    };
    columns.iter().map(get).collect()
}

fn from_json(json: &serde_json::Value, ty: &DataType) -> SqlResult<Value> {
    use serde_json::Value as Json;
    match (json, ty) {
        (Json::Null, _) => Ok(Value::Null),
        (_, DataType::Jsonb) => Ok(Value::Jsonb(json.clone())),
        (Json::Array(items), DataType::Array(element)) => {
            let item = |j: &Json| match j {
                Json::Array(_) => from_json(j, ty),
                _ => from_json(j, element),
            };
            Ok(Value::Array(
                items.iter().map(item).collect::<SqlResult<_>>()?,
            ))
        }
        (Json::String(s), _) => Value::Text(s.clone()).into_type(ty),
        _ => Value::Jsonb(json.clone()).cast_to(ty),
    }
}

/// `array[subscripts] := value`. NULL is an empty array here.
pub(super) fn set_element(array: &mut Value, subscripts: &[i64], value: Value) -> SqlResult<()> {
    if array.is_null() {
        *array = Value::Array(Vec::new());
    }
    let Value::Array(items) = array else {
        return Err(cannot_subscript(&array.data_type()));
    };
    let Some((first, rest)) = subscripts.split_first() else {
        return Ok(());
    };
    let is_nested = matches!(items.first(), Some(Value::Array(_)));
    if !items.is_empty() && is_nested == rest.is_empty() {
        return Err(bad_subscript("wrong number of array subscripts"));
    }
    let index = first.checked_sub(1).and_then(|i| usize::try_from(i).ok());
    let index = index.ok_or_else(|| bad_subscript(OUT_OF_RANGE))?;
    if index >= MAX_ARRAY_LEN {
        return Err(SqlError::Pg {
            code: "54000",
            message: format!("array size exceeds the maximum allowed ({MAX_ARRAY_LEN})"),
        });
    }
    if rest.is_empty() {
        if index >= items.len() {
            items.resize(index + 1, Value::Null);
        }
        items[index] = value;
        return Ok(());
    }
    // All parts of an array with several dimensions have the same length, so it can't grow.
    let is_empty = items.is_empty();
    match items.get_mut(index) {
        Some(part) => set_existing(part, rest, value),
        None if is_empty && subscripts.iter().all(|i| *i == 1) => {
            let mut part = Value::Null;
            set_element(&mut part, rest, value)?;
            items.push(part);
            Ok(())
        }
        None => Err(bad_subscript(OUT_OF_RANGE)),
    }
}

/// The same, but the element must be there.
fn set_existing(array: &mut Value, subscripts: &[i64], value: Value) -> SqlResult<()> {
    let is_there = match (&*array, subscripts.first()) {
        (Value::Array(items), Some(i)) => usize::try_from(*i).is_ok_and(|i| i <= items.len()),
        _ => true,
    };
    match is_there {
        true => set_element(array, subscripts, value),
        false => Err(bad_subscript(OUT_OF_RANGE)),
    }
}

const OUT_OF_RANGE: &str = "array subscript out of range";

fn bad_subscript(message: &str) -> SqlError {
    SqlError::Pg {
        code: "2202E",
        message: message.into(),
    }
}

pub(super) fn cannot_subscript(ty: &DataType) -> SqlError {
    let name = ty.pg_display_name();
    match ty {
        DataType::Jsonb => {
            SqlError::feature_not_supported("subscripted assignment to a variable of type jsonb")
        }
        _ => SqlError::Pg {
            code: "42804",
            message: format!(
                "cannot subscript type {name} because it does not support subscripting"
            ),
        },
    }
}

/// How many dimensions an array has.
pub(super) fn dimensions(items: &[Value]) -> usize {
    match items.first() {
        None => 0,
        Some(Value::Array(inner)) => 1 + dimensions(inner).max(1),
        Some(_) => 1,
    }
}

/// The parts of an array that are `depth` levels down, in order.
pub(super) fn parts_at(items: Vec<Value>, depth: usize, out: &mut Vec<Value>) {
    if depth == 0 {
        out.extend(items);
        return;
    }
    for item in items {
        match item {
            Value::Array(inner) => parts_at(inner, depth - 1, out),
            other => out.push(other),
        }
    }
}
