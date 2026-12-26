//! Leaving out rows of `pg_catalog` and `information_schema` tables before they are made.
//!
//! Most queries about the catalog want one table out of all, by name or by oid. The conditions that
//! only need such columns are checked first, and nothing else of the other tables is decoded.
//! `WHERE` still runs on the rows that are left, so anything unclear here just keeps a row.

use std::collections::HashSet;
use std::sync::Arc;

use crate::catalog::{
    ColumnInfo, IndexHead, KvView, SequenceSchema, TableHead, TableSchema, ViewSchema,
};
use crate::catalog_lookup::CatalogLookup;
use crate::compiled::CompiledExpr;
use crate::error::SqlResult;
use crate::pg_catalog::{ViewColumns, pk_index_oid, sec_index_oid};
use crate::types::Value;

#[cfg(test)]
thread_local! {
    /// Lets tests compare with a catalog that is always read as a whole.
    pub(crate) static READ_EVERYTHING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// A condition on the rows of a catalog table.
#[derive(Clone)]
pub(crate) enum Condition {
    Expr(CompiledExpr),
    /// This column equals one of the values.
    OneOf(usize, Arc<Keys>),
}

/// Integers and texts to look for in the column of a catalog table.
#[derive(Default)]
pub(crate) struct Keys {
    ints: HashSet<i64>,
    texts: HashSet<String>,
}

impl Keys {
    /// `None` if there are other values than integers and texts. NULLs equal nothing.
    pub(crate) fn of<'v>(values: impl IntoIterator<Item = &'v Value>) -> Option<Self> {
        let mut keys = Self::default();
        for v in values {
            match v {
                Value::Int64(n) => _ = keys.ints.insert(*n),
                Value::Text(s) if !keys.texts.contains(s) => _ = keys.texts.insert(s.clone()),
                Value::Text(_) | Value::Null => {}
                _ => return None,
            }
        }
        Some(keys)
    }

    fn may_equal(&self, v: &Value) -> bool {
        match v {
            Value::Null => false,
            Value::Int64(n) => self.ints.contains(n) || !self.texts.is_empty(),
            Value::Text(s) => self.texts.contains(s) || !self.ints.is_empty(),
            _ => true,
        }
    }
}

impl Condition {
    fn mark_columns(&self, used: &mut [bool]) {
        match self {
            Self::Expr(e) => e.mark_cols(used),
            Self::OneOf(column, _) => used[*column] = true,
        }
    }

    pub(crate) fn may_pass(&self, row: &[Value]) -> bool {
        match self {
            Self::Expr(e) => e.eval_bool(row).unwrap_or(true),
            Self::OneOf(column, keys) => keys.may_equal(&row[*column]),
        }
    }
}

/// What a query wants of a catalog table.
pub(crate) struct Wanted<'a> {
    /// The conditions on the rows, given the columns of the table.
    pub conditions: &'a dyn Fn(&[ColumnInfo]) -> Vec<Condition>,
    /// Does it use this column?
    pub uses: &'a dyn Fn(&str) -> bool,
}

/// Where the rows of a catalog table come from.
pub(crate) struct CatalogReader<'a> {
    /// The database of the session
    pub view: &'a dyn KvView,
    /// All databases
    pub root: &'a dyn KvView,
    pub catalog: &'a CatalogLookup,
    pub view_columns: ViewColumns<'a>,
    /// `None` if only the names and types of the columns are of interest.
    pub wanted: Option<Wanted<'a>>,
}

impl CatalogReader<'_> {
    pub(crate) fn uses(&self, column: &str) -> bool {
        #[cfg(test)]
        if READ_EVERYTHING.get() {
            return true;
        }
        self.wanted.as_ref().is_some_and(|w| (w.uses)(column))
    }

    /// The conditions that need no other columns than `known`.
    pub(crate) fn filter(&self, columns: &[ColumnInfo], known: &[&str]) -> RowFilter {
        let place = |name: &&str| columns.iter().position(|c| c.name == *name);
        let known: Vec<usize> = known.iter().filter_map(place).collect();
        let mut filter = RowFilter {
            is_used: vec![false; known.len()],
            conditions: Vec::new(),
            row: vec![Value::Null; columns.len()],
            nothing: self.wanted.is_none(),
            known,
        };
        #[cfg(test)]
        if READ_EVERYTHING.get() {
            return filter;
        }
        for c in (self.wanted.iter()).flat_map(|w| (w.conditions)(columns)) {
            let mut used = vec![false; columns.len()];
            c.mark_columns(&mut used);
            let is_known = |(i, used): (usize, &bool)| !used || filter.known.contains(&i);
            if used.iter().enumerate().all(is_known) {
                for (is_used, i) in filter.is_used.iter_mut().zip(&filter.known) {
                    *is_used |= used[*i];
                }
                filter.conditions.push(c);
            }
        }
        filter
    }

    /// The tables with a row that `filter` may want. `value` gives a known column of a row, and
    /// `rows` how many a table has.
    pub(crate) fn tables(
        &self,
        mut filter: RowFilter,
        rows: impl Fn(&TableHead) -> usize,
        value: impl Fn(&TableHead, usize, usize) -> Value,
    ) -> SqlResult<Vec<Arc<TableSchema>>> {
        if filter.nothing {
            return Ok(Vec::new());
        }
        if filter.conditions.is_empty() {
            return self.all_tables();
        }
        self.catalog.tables_where(self.view, |t| {
            (0..rows(t)).any(|row| filter.may_pass(|column| value(t, row, column)))
        })
    }

    pub(crate) fn all_tables(&self) -> SqlResult<Vec<Arc<TableSchema>>> {
        match self.wanted {
            Some(_) => Ok(self.catalog.tables(self.view)?.to_vec()),
            None => Ok(Vec::new()),
        }
    }

    pub(crate) fn heads(&self) -> SqlResult<&[TableHead]> {
        match self.wanted {
            Some(_) => self.catalog.heads(self.view),
            None => Ok(&[]),
        }
    }

    pub(crate) fn sequences(&self) -> SqlResult<&[SequenceSchema]> {
        match self.wanted {
            Some(_) => self.catalog.sequences(self.view),
            None => Ok(&[]),
        }
    }

    pub(crate) fn views(&self) -> SqlResult<&[ViewSchema]> {
        match self.wanted {
            Some(_) => self.catalog.views(self.view),
            None => Ok(&[]),
        }
    }
}

/// The conditions that need no other than some known columns.
pub(crate) struct RowFilter {
    /// Places of the known columns in the row
    known: Vec<usize>,
    /// Which of them the conditions use
    is_used: Vec<bool>,
    conditions: Vec<Condition>,
    /// A row where only the used columns are filled in
    row: Vec<Value>,
    nothing: bool,
}

impl RowFilter {
    /// `false` if `WHERE` is sure to leave out the row. `value` gives a known column by its number.
    pub(crate) fn may_pass(&mut self, value: impl Fn(usize) -> Value) -> bool {
        if self.nothing {
            return false;
        }
        for (i, place) in self.known.iter().enumerate() {
            if self.is_used[i] {
                self.row[*place] = value(i);
            }
        }
        self.conditions.iter().all(|c| c.may_pass(&self.row))
    }
}

/// The oid and the name of the indexes of a table, with that of the primary key first.
pub(crate) fn index_names(
    t: &TableHead,
) -> impl Iterator<Item = (i64, String, Option<&IndexHead>)> {
    let primary = (t.primary_key_name()).map(|name| (pk_index_oid(t.id), name, None));
    let indexes = (t.indexes.iter()).map(|i| (sec_index_oid(t.id, i.id), i.name.clone(), Some(i)));
    primary.into_iter().chain(indexes)
}

/// How many rows a table has in a catalog table with one for each index.
pub(crate) fn count_indexes(t: &TableHead) -> usize {
    usize::from(t.primary_key > 0) + t.indexes.len()
}

/// Oid of the index that [`index_names`] gives at `row`.
pub(crate) fn index_oid(t: &TableHead, row: usize) -> i64 {
    match row.checked_sub(usize::from(t.primary_key > 0)) {
        None => pk_index_oid(t.id),
        Some(i) => sec_index_oid(t.id, t.indexes[i].id),
    }
}

/// Name of the index that [`index_names`] gives at `row`.
pub(crate) fn index_name(t: &TableHead, row: usize) -> String {
    match row.checked_sub(usize::from(t.primary_key > 0)) {
        None => t.primary_key_name().unwrap_or_default(),
        Some(i) => t.indexes[i].name.clone(),
    }
}
