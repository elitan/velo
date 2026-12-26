//! `CREATE TRIGGER`, `DROP TRIGGER`, and the text of a trigger.

use super::ddl::uses_column;
use super::levels::for_each_column;
use super::*;
use crate::eval::{pg_quote_ident, without_outer_parens};
use crate::helpers::quote_literal;
use crate::pg_catalog::trigger_oid;
use crate::plpgsql::{TriggerLevel, TriggerTime};

/// What a trigger belongs to.
enum Owner {
    Table(Box<TableSchema>),
    View(Box<ViewSchema>),
}

impl Owner {
    fn triggers(&mut self) -> &mut Vec<TriggerSchema> {
        match self {
            Self::Table(table) => &mut table.triggers,
            Self::View(view) => &mut view.triggers,
        }
    }

    fn save(&self, wb: &mut WriteBatch) -> SqlResult<()> {
        match self {
            Self::Table(table) => {
                wb.put(table.catalog_key(), to_json(table)?);
            }
            Self::View(view) => {
                let key = view_catalog_key_in_schema(&view.schema, &view.name);
                wb.put(key, to_json(view)?);
            }
        }
        Ok(())
    }
}

fn error(code: &'static str, message: impl Into<String>) -> SqlError {
    SqlError::Pg {
        code,
        message: message.into(),
    }
}

fn invalid(message: impl Into<String>) -> SqlError {
    error("42P17", message)
}

/// Fails if the parts of a trigger do not go together, or not with a table or view.
fn check_kind(create: &CreateTriggerStmt, is_view: bool) -> SqlResult<()> {
    let unsupported = |what: &str| SqlError::feature_not_supported(what);
    let events = &create.events;
    let by_row = create.level == TriggerLevel::Row;
    let wrong_kind = |what: &str, detail: &str| {
        let e = error("42809", format!("\"{}\" is a {what}", create.table));
        Err(e.with_detail(detail))
    };
    if create.time == TriggerTime::InsteadOf {
        if !is_view {
            return wrong_kind("table", "Tables cannot have INSTEAD OF triggers.");
        }
        if !by_row {
            return Err(unsupported("INSTEAD OF triggers must be FOR EACH ROW"));
        }
        if create.condition.is_some() {
            return Err(unsupported(
                "INSTEAD OF triggers cannot have WHEN conditions",
            ));
        }
        if !events.columns.is_empty() {
            return Err(unsupported("INSTEAD OF triggers cannot have column lists"));
        }
    } else if is_view && by_row {
        let detail = "Views cannot have row-level BEFORE or AFTER triggers.";
        return wrong_kind("view", detail);
    }
    if events.truncate {
        if is_view {
            return wrong_kind("view", "Views cannot have TRUNCATE triggers.");
        }
        if by_row {
            return Err(unsupported(
                "TRUNCATE FOR EACH ROW triggers are not supported",
            ));
        }
    }
    if create.old_table.is_none() && create.new_table.is_none() {
        return Ok(());
    }
    if is_view {
        return wrong_kind("view", "Triggers on views cannot have transition tables.");
    }
    if create.time != TriggerTime::After {
        return Err(invalid(
            "transition table name can only be specified for an AFTER trigger",
        ));
    }
    if events.truncate {
        return Err(invalid(
            "TRUNCATE triggers with transition tables are not supported",
        ));
    }
    let count = [events.insert, events.update, events.delete];
    if count.iter().filter(|e| **e).count() > 1 {
        return Err(unsupported(
            "transition tables cannot be specified for triggers with more than one event",
        ));
    }
    if !events.columns.is_empty() {
        return Err(unsupported(
            "transition tables cannot be specified for triggers with column lists",
        ));
    }
    if create.new_table.is_some() && events.delete {
        return Err(invalid(
            "NEW TABLE can only be specified for an INSERT or UPDATE trigger",
        ));
    }
    if create.old_table.is_some() && events.insert {
        return Err(invalid(
            "OLD TABLE can only be specified for a DELETE or UPDATE trigger",
        ));
    }
    if create.old_table == create.new_table {
        return Err(invalid(
            "OLD TABLE name and NEW TABLE name cannot be the same",
        ));
    }
    Ok(())
}

/// Fails if `WHEN` uses a row that is not there.
fn check_rows(create: &CreateTriggerStmt, condition: &Expr, table: &TableSchema) -> SqlResult<()> {
    let mut result = Ok(());
    for_each_column(condition, &mut |qualifier, name| {
        // A row can also be used as a whole.
        let (row, column) = match qualifier {
            Some(row) => (row, Some(name)),
            None => (name, None),
        };
        let is_new = row.eq_ignore_ascii_case("new");
        let is_row = is_new || row.eq_ignore_ascii_case("old");
        let is_generated = || {
            let column = column.and_then(|c| table.col_index(c));
            column.is_some_and(|c| table.columns[c].generated_expr.is_some())
        };
        let problem = if !is_row {
            match column {
                Some(_) => SqlError::missing_from_clause(row),
                None => SqlError::undefined_column(name),
            }
        } else if create.level == TriggerLevel::Statement {
            invalid("statement trigger's WHEN condition cannot reference column values")
        } else if create.events.insert && !is_new {
            invalid("INSERT trigger's WHEN condition cannot reference OLD values")
        } else if create.events.delete && is_new {
            invalid("DELETE trigger's WHEN condition cannot reference NEW values")
        } else if create.time == TriggerTime::Before && is_new && is_generated() {
            invalid("BEFORE trigger's WHEN condition cannot reference NEW generated columns")
        } else {
            return;
        };
        if result.is_ok() {
            result = Err(problem);
        }
    });
    result
}

impl Session {
    #[inline(never)]
    pub(super) fn exec_create_trigger(
        &mut self,
        create: &CreateTriggerStmt,
    ) -> SqlResult<QueryResult> {
        let mut owner = self.trigger_owner(create.schema.as_deref(), &create.table)?;
        let table = match &owner {
            Owner::Table(table) => TableSchema::clone(table),
            Owner::View(view) => self.view_as_table(ViewSchema::clone(view)),
        };
        check_kind(create, matches!(owner, Owner::View(_)))?;
        for (i, name) in create.events.columns.iter().enumerate() {
            if table.col_index(name).is_none() {
                return Err(SqlError::undefined_column_of(&table.name, name));
            }
            let earlier = &create.events.columns[..i];
            if earlier.iter().any(|c| c.eq_ignore_ascii_case(name)) {
                return Err(SqlError::duplicate_column(name));
            }
        }
        let mut condition = create.condition.clone();
        if let Some(condition) = &mut condition {
            check_rows(create, condition, &table)?;
            let mut names = column_bindings(&table, "old");
            names.extend(column_bindings(&table, "new"));
            let types = [column_types(&table), column_types(&table)].concat();
            self.check_trigger_condition(condition, &(names, types))?;
            self.qualify_enums(condition)?;
            self.trigger_condition_with_enum_order(condition, &table)?;
        }
        let function =
            self.trigger_function(create.function_schema.as_deref(), &create.function)?;

        let name = &create.name;
        let mut wb = WriteBatch::new(&self.branch).with_message(format!("CREATE TRIGGER {name}"));
        let triggers = owner.triggers();
        let old = triggers.iter().position(|t| t.name == *name);
        let id = match old {
            Some(old) if create.or_replace => triggers.remove(old).id,
            Some(_) => {
                return Err(error(
                    "42710",
                    format!(
                        "trigger \"{name}\" for relation \"{}\" already exists",
                        table.name
                    ),
                ));
            }
            None => self.alloc_object_id(&mut wb, 1)?,
        };
        triggers.push(TriggerSchema {
            id,
            name: name.clone(),
            time: create.time,
            level: create.level,
            events: create.events.clone(),
            old_table: create.old_table.clone(),
            new_table: create.new_table.clone(),
            condition,
            function_schema: function.schema.clone(),
            function: function.name.clone(),
            args: create.args.clone(),
        });
        triggers.sort_by(|a, b| a.name.cmp(&b.name));
        owner.save(&mut wb)?;
        let effects = Effects {
            // It may not be dropped meanwhile.
            catalog: vec![function.key()],
            ..Effects::default()
        };
        self.commit_or_stage(wb, effects)?;
        Ok(QueryResult::empty("CREATE TRIGGER"))
    }

    fn trigger_owner(&self, schema: Option<&str>, name: &str) -> SqlResult<Owner> {
        // In the same order as for the statements that fire the trigger.
        match self.require_table(schema, name) {
            Err(e) if e.sqlstate() == "42P01" => {
                let view = self.find_view(schema, name)?;
                view.map(|v| Owner::View(Box::new(v))).ok_or(e)
            }
            table => table.map(|t| Owner::Table(Box::new(t))),
        }
    }

    #[inline(never)]
    pub(super) fn exec_drop_trigger(
        &mut self,
        name: &str,
        (schema, table): (Option<&str>, &str),
        if_exists: bool,
    ) -> SqlResult<QueryResult> {
        let done = Ok(QueryResult::empty("DROP TRIGGER"));
        let mut owner = match self.trigger_owner(schema, table) {
            Err(e) if if_exists && e.sqlstate() == "42P01" => return done,
            owner => owner?,
        };
        let triggers = owner.triggers();
        let Some(i) = triggers.iter().position(|t| t.name == name) else {
            if if_exists {
                return done;
            }
            let message = format!("trigger \"{name}\" for table \"{table}\" does not exist");
            return Err(error("42704", message));
        };
        triggers.remove(i);
        let mut wb = WriteBatch::new(&self.branch).with_message(format!("DROP TRIGGER {name}"));
        owner.save(&mut wb)?;
        self.commit_or_stage(wb, Effects::default())?;
        done
    }

    /// Before a function is dropped that some triggers use.
    pub(super) fn drop_triggers_of_function(
        &mut self,
        f: &FunctionSchema,
        cascade: bool,
        uses: &dyn Fn(&TriggerSchema) -> bool,
    ) -> SqlResult<()> {
        let (tables, views) = self.with_view(|v| Ok((list_tables(v)?, list_views(v)?)))?;
        let owners = (tables.into_iter().map(|t| Owner::Table(Box::new(t))))
            .chain(views.into_iter().map(|v| Owner::View(Box::new(v))))
            .filter_map(|mut o| o.triggers().iter().any(uses).then_some(o));
        let mut owners: Vec<Owner> = owners.collect();
        if owners.is_empty() {
            return Ok(());
        }
        if !cascade {
            let what = format!("function {}", f.signature());
            let mut detail = Vec::new();
            for owner in &mut owners {
                let (kind, name) = match owner {
                    Owner::Table(table) => ("table", pg_quote_ident(&table.name)),
                    Owner::View(view) => ("view", pg_quote_ident(&view.name)),
                };
                detail.extend(owner.triggers().iter().filter(|t| uses(t)).map(|t| {
                    let trigger = pg_quote_ident(&t.name);
                    format!("trigger {trigger} on {kind} {name} depends on {what}")
                }));
            }
            return Err(SqlError::still_needed(what, detail.join("\n")));
        }
        let mut wb = WriteBatch::new(&self.branch).with_message("DROP TRIGGER");
        for owner in &mut owners {
            owner.triggers().retain(|t| !uses(t));
            owner.save(&mut wb)?;
        }
        self.commit_or_stage(wb, Effects::default())
    }

    /// `pg_get_triggerdef(oid [, pretty])`. NULL if there is no such trigger.
    pub(super) fn trigger_text(&self, args: &[Value]) -> SqlResult<Value> {
        let Some(oid) = args.first().map(Value::as_i64).transpose()?.flatten() else {
            return Ok(Value::Null);
        };
        let is_pretty = args.get(1) == Some(&Value::Bool(true));
        let (tables, views) = self.with_view(|v| Ok((list_tables(v)?, list_views(v)?)))?;
        let tables = tables.iter().map(|t| (&t.schema, &t.name, &t.triggers));
        let views = views.iter().map(|v| (&v.schema, &v.name, &v.triggers));
        for (schema, name, triggers) in tables.chain(views) {
            if let Some(trigger) = triggers.iter().find(|t| trigger_oid(t.id) == oid) {
                let path = self.search_path();
                return Ok(Value::Text(definition(
                    trigger,
                    (schema, name),
                    &path,
                    is_pretty,
                )));
            }
        }
        Ok(Value::Null)
    }
}

/// The command that makes a trigger.
fn definition(
    trigger: &TriggerSchema,
    (schema, table): (&str, &str),
    search_path: &[String],
    is_pretty: bool,
) -> String {
    let is_in_path = |schema: &str| search_path.iter().any(|s| s.eq_ignore_ascii_case(schema));
    let full_name = |schema: &str, name: &str, is_short: bool| match is_short {
        true => pg_quote_ident(name),
        false => format!("{}.{}", pg_quote_ident(schema), pg_quote_ident(name)),
    };
    let time = match trigger.time {
        TriggerTime::Before => "BEFORE",
        TriggerTime::After => "AFTER",
        TriggerTime::InsteadOf => "INSTEAD OF",
    };
    let columns: Vec<String> = (trigger.events.columns.iter())
        .map(|c| pg_quote_ident(c))
        .collect();
    let update = match columns.is_empty() {
        true => "UPDATE".to_string(),
        false => format!("UPDATE OF {}", columns.join(", ")),
    };
    let events: Vec<&str> = [
        (trigger.events.insert, "INSERT"),
        (trigger.events.delete, "DELETE"),
        (trigger.events.update, &*update),
        (trigger.events.truncate, "TRUNCATE"),
    ]
    .into_iter()
    .filter_map(|(is_set, word)| is_set.then_some(word))
    .collect();
    let mut out = format!(
        "CREATE TRIGGER {} {time} {} ON {} ",
        pg_quote_ident(&trigger.name),
        events.join(" OR "),
        full_name(schema, table, is_pretty && is_in_path(schema)),
    );
    if trigger.old_table.is_some() || trigger.new_table.is_some() {
        out.push_str("REFERENCING ");
        for (word, name) in [("OLD", &trigger.old_table), ("NEW", &trigger.new_table)] {
            if let Some(name) = name {
                out.push_str(&format!("{word} TABLE AS {} ", pg_quote_ident(name)));
            }
        }
    }
    out.push_str(match trigger.level {
        TriggerLevel::Row => "FOR EACH ROW ",
        TriggerLevel::Statement => "FOR EACH STATEMENT ",
    });
    if let Some(condition) = &trigger.condition {
        let mut text = format_expr_sql(condition);
        if is_pretty {
            text = without_outer_parens(text);
        }
        out.push_str(&format!("WHEN ({text}) "));
    }
    let args: Vec<String> = trigger.args.iter().map(|a| quote_literal(a)).collect();
    let function_schema = &trigger.function_schema;
    let function = full_name(
        function_schema,
        &trigger.function,
        is_in_path(function_schema),
    );
    out.push_str(&format!("EXECUTE FUNCTION {function}({})", args.join(", ")));
    out
}

// ---- Columns that a trigger names

/// A trigger that would not work without a column.
pub(super) fn trigger_using<'a>(table: &'a TableSchema, column: &str) -> Option<&'a TriggerSchema> {
    (table.triggers.iter()).find(|t| {
        (t.events.columns.iter()).any(|c| c.eq_ignore_ascii_case(column))
            || (t.condition.as_ref()).is_some_and(|e| uses_column(e, column))
    })
}

/// Before `column` is dropped.
pub(super) fn drop_triggers_using(
    table: &mut TableSchema,
    column: &str,
    cascade: bool,
    what: &str,
) -> SqlResult<()> {
    while let Some(trigger) = trigger_using(table, column) {
        if !cascade {
            let (trigger, name) = (pg_quote_ident(&trigger.name), pg_quote_ident(&table.name));
            let detail = format!("trigger {trigger} on table {name} depends on {what}");
            return Err(SqlError::still_needed(what, detail));
        }
        let id = trigger.id;
        table.triggers.retain(|t| t.id != id);
    }
    Ok(())
}
