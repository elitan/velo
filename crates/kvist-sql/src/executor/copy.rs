//! `COPY ... FROM STDIN` and `COPY ... TO STDOUT`, in parts so that large tables fit.

use super::columns::RowRules;
use super::*;
use crate::copy::{CopyReader, Field, Record};

/// Rows to read at once where that cannot stop after so many bytes.
const ROWS_AT_ONCE: usize = 64;

/// A running `COPY ... FROM STDIN`.
pub struct CopyIn {
    schema: Option<String>,
    table: String,
    /// The names of the columns to fill.
    columns: Vec<String>,
    reader: CopyReader,
    /// What is wrong with the input after the complete rows.
    failed: Option<SqlError>,
}

impl CopyIn {
    pub fn column_count(&self) -> usize {
        self.columns.len()
    }

    fn at(&self, line: u64, e: SqlError) -> SqlError {
        let table = &self.table;
        e.in_context(|context| {
            *context = Some(match context {
                Some(place) => format!("COPY {table}, {place}"),
                None => format!("COPY {table}, line {line}"),
            });
        })
    }

    /// The same for an error about a whole line.
    fn at_record(&self, record: &Record, e: SqlError) -> SqlError {
        let line = record.bytes(self.reader.records().1);
        if line.contains(&0) || std::str::from_utf8(line).is_err() {
            return self.at(record.line, e);
        }
        let e = e.in_context(|context| {
            context.get_or_insert_with(|| format!("line {}: {}", record.line, shown(line)));
        });
        self.at(record.line, e)
    }

    /// Bytes of the rows that `copy_rows` would insert now, or `None` if it has to run because the
    /// rest of the input is not valid.
    pub fn ready_bytes(&self) -> Option<usize> {
        (self.failed.is_none()).then(|| self.reader.ready_bytes())
    }

    /// Add a part of the input.
    pub fn push(&mut self, data: &[u8]) {
        if self.failed.is_none() {
            self.failed = self.reader.push(data).err().map(|e| self.at(0, e));
        }
    }

    pub fn finish(&mut self) {
        if self.failed.is_none() {
            self.failed = self.reader.finish().err().map(|e| self.at(0, e));
        }
    }

    fn check_header(&mut self) -> SqlResult<()> {
        let Some((CopyHeader::Match, record)) = self.reader.take_header() else {
            return Ok(());
        };
        let (_, buf) = self.reader.records();
        let names =
            (record.fields(buf, self.reader.format())).map_err(|e| self.at_record(&record, e))?;
        let mismatch = |message: String| {
            let e = SqlError::Pg {
                code: "22P04",
                message,
            };
            self.at_record(&record, e)
        };
        let (got, expected) = (names.len(), self.columns.len());
        if got != expected {
            return Err(mismatch(format!(
                "wrong number of fields in header line: got {got}, expected {expected}"
            )));
        }
        for (i, (name, column)) in names.iter().zip(&self.columns).enumerate() {
            let got = match name {
                Field::Text(name) if name == column => continue,
                Field::Text(name) => format!("\"{name}\""),
                _ => format!("null value (\"{}\")", self.reader.format().null),
            };
            return Err(mismatch(format!(
                "column name mismatch in header line field {}: got {got}, expected \"{column}\"",
                i + 1
            )));
        }
        Ok(())
    }
}

/// A running `COPY ... TO STDOUT`.
pub struct CopyOut {
    pub columns: Vec<ColumnInfo>,
    pub format: CopyFormat,
    rows: CopyRows,
}

enum CopyRows {
    /// Some rows, and what comes after them.
    Query(Vec<Vec<Value>>, Option<Box<RowStream>>),
    Table {
        decoder: RowDecoder,
        /// Positions of the columns.
        columns: Vec<usize>,
        /// Unless the rows of the transaction itself are among them.
        snapshot: Option<Arc<ReadSnapshot>>,
        /// Keys that are left.
        range: Option<EncodedRange>,
    },
}

/// The columns that `COPY` reads or writes: without a list, all but the generated ones.
fn copy_columns(schema: &TableSchema, names: Option<&[String]>) -> SqlResult<Vec<usize>> {
    let is_generated = |c: usize| schema.columns[c].generated_expr.is_some();
    let Some(names) = names else {
        return Ok((0..schema.columns.len())
            .filter(|&c| !is_generated(c))
            .collect());
    };
    let columns = insert_columns(schema, names)?;
    if let Some(&c) = columns.iter().find(|&&c| is_generated(c)) {
        return Err(SqlError::Pg {
            code: "42P10",
            message: format!(
                "column \"{}\" is a generated column",
                schema.columns[c].name
            ),
        }
        .with_detail("Generated columns cannot be used in COPY."));
    }
    Ok(columns)
}

/// The columns of `FORCE_...` have to be among those that are copied.
fn check_choice(choice: &ColumnChoice, option: &str, columns: &[String]) -> SqlResult<()> {
    let ColumnChoice::Only(names) = choice else {
        return Ok(());
    };
    match names.iter().find(|n| !columns.contains(n)) {
        None => Ok(()),
        Some(name) => Err(SqlError::Pg {
            code: "42P10",
            message: format!("{option} column \"{name}\" not referenced by COPY"),
        }),
    }
}

impl Session {
    fn copy_table(
        &self,
        schema: Option<&str>,
        table: &str,
        direction: &str,
    ) -> SqlResult<Arc<TableSchema>> {
        if let Some(found) = self.resolve_table_cached(schema, table)? {
            return Ok(found);
        }
        let mut kind = None;
        for s in self.schemas_of(schema) {
            if self.with_view(|v| Ok(load_view_in_schema(v, &s, table)?.is_some()))? {
                kind = Some("view");
            } else if self.with_view(|v| Ok(load_sequence(v, &s, table)?.is_some()))? {
                kind = Some("sequence");
            }
        }
        let Some(kind) = kind else {
            return Err(SqlError::undefined_table(table));
        };
        let e = SqlError::Pg {
            code: "42809",
            message: format!("cannot copy {direction} {kind} \"{table}\""),
        };
        Err(match (kind, direction) {
            ("view", "from") => e.with_hint("Try the COPY (SELECT ...) TO variant."),
            ("view", _) => {
                e.with_hint("To enable copying to a view, provide an INSTEAD OF INSERT trigger.")
            }
            _ => e,
        })
    }

    pub fn begin_copy_in(&self, stmt: &Statement) -> SqlResult<CopyIn> {
        let Statement::CopyFromStdin {
            schema,
            table,
            columns,
            format,
        } = stmt
        else {
            return Err(SqlError::internal("not a COPY FROM statement"));
        };
        self.check_not_aborted()?;
        let found = self.copy_table(schema.as_deref(), table, "to");
        let found = self.on_own_branch(found)?;
        if self.is_as_of_pinned() || self.is_read_only_tx() {
            return Err(SqlError::Pg {
                code: "25006",
                message: "cannot execute COPY FROM in a read-only transaction".into(),
            });
        }
        let columns: Vec<String> = copy_columns(&found, columns.as_deref())?
            .into_iter()
            .map(|c| found.columns[c].name.clone())
            .collect();
        if let Some(csv) = &format.csv {
            for (choice, option) in [
                (&csv.force_not_null, "FORCE_NOT_NULL"),
                (&csv.force_null, "FORCE_NULL"),
            ] {
                if let ColumnChoice::Only(names) = choice {
                    insert_columns(&found, names)?;
                }
                check_choice(choice, option, &columns)?;
            }
        }
        Ok(CopyIn {
            schema: schema.clone(),
            table: table.clone(),
            columns,
            reader: CopyReader::new(format.clone()),
            failed: None,
        })
    }

    /// Insert the rows that are complete. Returns how many there were.
    pub fn copy_rows(&mut self, copy: &mut CopyIn) -> SqlResult<u64> {
        copy.check_header()?;
        let mut rows = 0;
        if !copy.reader.records().0.is_empty() {
            rows = self.run_statement(|s| s.insert_copied(copy))?;
            copy.reader.clear();
        }
        copy.failed.take().map_or(Ok(rows), Err)
    }

    fn insert_copied(&mut self, copy: &CopyIn) -> SqlResult<u64> {
        let schema = self
            .resolve_table_cached(copy.schema.as_deref(), &copy.table)?
            .ok_or_else(|| SqlError::undefined_table(&copy.table))?;
        if !schema.triggers.is_empty() && self.tx.is_none() {
            return self.run_atomic_stmt("COPY", |s| s.insert_copied(copy));
        }
        let target_cols = insert_columns(&schema, &copy.columns)?;
        let rules = self.row_rules(&schema)?;
        let (records, buf) = copy.reader.records();
        let mut rows = Vec::with_capacity(records.len());
        let mut defaults = HashSet::new();
        for (i, record) in records.iter().enumerate() {
            let target = (&*schema, &target_cols[..], &rules);
            let row = copied_row(copy, target, (record, buf), |column| {
                defaults.insert((i, column));
            });
            rows.push(row.map_err(|e| copy.at_record(record, e))?);
        }
        let ins = InsertStmt {
            overriding: Some(Overriding::System),
            with: Vec::new(),
            recursive: false,
            schema: copy.schema.clone(),
            table: copy.table.clone(),
            alias: None,
            columns: None,
            source: InsertSource::Values(Vec::new()),
            on_conflict: None,
            returning: Vec::new(),
        };
        let none = CteMap::new();
        self.inserting.set(None);
        let res = self
            .insert_rows(&ins, &schema, &target_cols, rows, &defaults, &[], &none)
            .and_then(|res| self.fire_waiting().map(|()| res));
        match res {
            Ok(res) => Ok(res.rows_affected),
            Err(e) => Err(match self.inserting.take().and_then(|i| records.get(i)) {
                // PostgreSQL finds these after it has read more lines.
                Some(record) if e.sqlstate() == "23505" => copy.at(record.line, e),
                Some(record) => copy.at_record(record, e),
                None => e,
            }),
        }
    }

    /// `COPY <table> [(cols)] FROM STDIN` in the text format, for data that is there already.
    pub fn exec_copy_from_text(
        &mut self,
        table: &str,
        columns: Option<&[String]>,
        delimiter: char,
        text_data: &str,
    ) -> SqlResult<u64> {
        let delimiter = u8::try_from(delimiter)
            .map_err(|_| SqlError::invalid_value("COPY delimiter must be a single byte"))?;
        let mut copy = self.begin_copy_in(&Statement::CopyFromStdin {
            schema: None,
            table: table.to_string(),
            columns: columns.map(<[_]>::to_vec),
            format: CopyFormat {
                delimiter,
                null: "\\N".into(),
                default: None,
                header: CopyHeader::None,
                csv: None,
            },
        })?;
        copy.push(text_data.as_bytes());
        copy.finish();
        self.copy_rows(&mut copy)
    }

    pub fn begin_copy_out(&mut self, stmt: &Statement) -> SqlResult<CopyOut> {
        let Statement::CopyToStdout { source, format } = stmt else {
            return Err(SqlError::internal("not a COPY TO statement"));
        };
        let (columns, rows) = self.run_statement(|s| match source {
            CopySource::Query(q) => {
                s.set_ctid_use(query_uses_ctid(q));
                s.check_statement(&Statement::Query((**q).clone()))?;
                let (first, rest) = match s.can_stream_query(q) {
                    true => s.read_first_part(q, &[], |s| s.exec_query(q, &[]))?,
                    false => (s.exec_query(q, &[])?, None),
                };
                Ok((
                    first.columns,
                    CopyRows::Query(first.rows, rest.map(Box::new)),
                ))
            }
            CopySource::Table {
                schema,
                table,
                columns,
            } => s.copy_out_table(schema.as_deref(), table, columns.as_deref()),
        })?;
        let names: Vec<String> = columns.iter().map(|c| c.name.clone()).collect();
        if let Some(csv) = &format.csv {
            check_choice(&csv.force_quote, "FORCE_QUOTE", &names)?;
        }
        Ok(CopyOut {
            columns,
            format: format.clone(),
            rows,
        })
    }

    fn copy_out_table(
        &mut self,
        schema: Option<&str>,
        table: &str,
        columns: Option<&[String]>,
    ) -> SqlResult<(Vec<ColumnInfo>, CopyRows)> {
        let found = self.copy_table(schema, table, "from")?;
        let positions = copy_columns(&found, columns)?;
        let infos = (positions.iter())
            .map(|&c| ColumnInfo {
                name: found.columns[c].name.clone(),
                data_type: found.columns[c].data_type.clone(),
            })
            .collect();
        if self.is_tracking_reads() {
            // A plain query knows how to do that.
            let quote = crate::eval::pg_quote_ident;
            let names: Vec<String> = (positions.iter())
                .map(|&c| quote(&found.columns[c].name))
                .collect();
            let (names, schema, table) = (names.join(", "), quote(&found.schema), &found.name);
            let sql = format!("SELECT {names} FROM {schema}.{}", quote(table));
            if let Statement::Query(q) = crate::parse_one(&sql)? {
                let rows = self.exec_query(&q, &[])?.rows;
                return Ok((infos, CopyRows::Query(rows, None)));
            }
        }
        let start = [&self.db_prefix[..], &row_prefix(found.id)].concat();
        let end = next_prefix(&start);
        let rows = CopyRows::Table {
            decoder: RowDecoder::new(&found),
            columns: positions,
            snapshot: self.plain_snapshot(Some(&start), end.as_deref())?,
            range: Some((Some(start), end)),
        };
        Ok((infos, rows))
    }

    /// The next rows of the output, or `None` after the last ones.
    pub fn copy_out_rows(&self, copy: &mut CopyOut) -> SqlResult<Option<Vec<Vec<Value>>>> {
        let (decoder, columns, snapshot, range) = match &mut copy.rows {
            CopyRows::Query(first, rest) => {
                let mut rows = std::mem::take(first);
                while let (true, Some(stream)) = (rows.is_empty(), rest.as_mut()) {
                    rows = self.next_rows(stream)?;
                    if stream.is_done() {
                        *rest = None;
                    }
                }
                return Ok((!rows.is_empty()).then_some(rows));
            }
            CopyRows::Table {
                decoder,
                columns,
                snapshot,
                range,
            } => (decoder, columns, snapshot, range),
        };
        let Some((mut start, end)) = range.take() else {
            return Ok(None);
        };
        let max_bytes = PART_BYTES.load(std::sync::atomic::Ordering::Relaxed);
        let (mut rows, mut bytes, mut last) = (Vec::new(), 0, None);
        let mut read = |key: &[u8], raw: &[u8]| -> SqlResult<bool> {
            let row = decoder.decode(raw)?;
            rows.push(columns.iter().map(|&c| row[c].clone()).collect());
            bytes += raw.len();
            if bytes >= max_bytes {
                last = Some([key, &[0]].concat());
            }
            Ok(last.is_none())
        };
        match (snapshot, &self.tx) {
            (Some(snapshot), _) => (snapshot)
                .for_each_in_range((start.as_deref(), end.as_deref()), false, None, read)
                .map_err(stream::scan_error)?,
            (None, Some(tx)) => loop {
                let view = tx.view();
                let entries =
                    view.kv_range_limit(start.as_deref(), end.as_deref(), Some(ROWS_AT_ONCE))?;
                let mut goes_on = entries.len() == ROWS_AT_ONCE;
                for (key, raw) in &entries {
                    if !read(key, raw)? {
                        goes_on = false;
                        break;
                    }
                }
                match entries.last() {
                    Some((key, _)) if goes_on => start = Some([&key[..], &[0]].concat()),
                    _ => break,
                }
            },
            (None, None) => return Err(SqlError::internal("COPY lost its transaction")),
        }
        *range = last.map(|next| (Some(next), end));
        Ok((!rows.is_empty()).then_some(rows))
    }
}

/// Up to 100 bytes of the input, in quotes.
fn shown(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let end = text.floor_char_boundary(100);
    let dots = if end < text.len() { "..." } else { "" };
    format!("\"{}{dots}\"", &text[..end])
}

/// The values of a record. Calls `use_default` for those that are the default of their column.
fn copied_row(
    copy: &CopyIn,
    (schema, target_cols, rules): (&TableSchema, &[usize], &RowRules),
    (record, buf): (&Record, &[u8]),
    mut use_default: impl FnMut(usize),
) -> SqlResult<Vec<Value>> {
    let format = copy.reader.format();
    let fields = record.fields(buf, format)?;
    let wrong = |message: String| SqlError::Pg {
        code: "22P04",
        message,
    };
    if fields.len() > target_cols.len() {
        return Err(wrong("extra data after last expected column".into()));
    }
    let mut row = Vec::with_capacity(fields.len());
    for (i, (&c, field)) in target_cols.iter().zip(fields).enumerate() {
        let column = &schema.columns[c];
        let forced = |choice: fn(&CsvFormat) -> &ColumnChoice| {
            (format.csv.as_ref()).is_some_and(|csv| choice(csv).includes(&column.name))
        };
        let text = match field {
            Field::Default => {
                if column.default_expr.is_none() && !column.auto_increment {
                    return Err(wrong("unexpected default marker in COPY data".into())
                        .with_detail(format!("Column \"{}\" has no default value.", column.name)));
                }
                use_default(i);
                row.push(Value::Null);
                continue;
            }
            Field::Null if forced(|csv| &csv.force_not_null) => format.null.clone().into(),
            Field::Text(s) if s == format.null && forced(|csv| &csv.force_null) => {
                row.push(Value::Null);
                continue;
            }
            Field::Null => {
                row.push(Value::Null);
                continue;
            }
            Field::Text(s) => s,
        };
        let value = Value::Text(text.to_string())
            .into_type(&column.data_type)
            .and_then(|v| coerce_column_value(v, column))
            .and_then(|v| rules.check(c, &v).map(|()| v));
        row.push(value.map_err(|e| {
            let (line, value) = (record.line, shown(text.as_bytes()));
            e.in_context(|context| {
                *context = Some(format!("line {line}, column {}: {value}", column.name));
            })
        })?);
    }
    match target_cols.get(row.len()) {
        None => Ok(row),
        Some(&missing) => Err(wrong(format!(
            "missing data for column \"{}\"",
            schema.columns[missing].name
        ))),
    }
}
