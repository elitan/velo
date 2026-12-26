//! PL/pgSQL functions, run by a host that passes their SQL to a session. Expected values and errors
//! are those of PostgreSQL, unless a comment says otherwise.

mod common;

use std::sync::Arc;

use common::{q, run, sess, store};
use kvist_sql::ast::{Expr, SelectItem, SetExpr, Statement};
use kvist_sql::plpgsql::*;
use kvist_sql::{
    ColumnInfo, DataType, QueryResult, Session, SqlError, SqlResult, Value, parse_one,
};

/// Runs functions in a transaction of a session.
struct Db {
    session: Session,
    notices: Vec<Notice>,
    /// `begin`, `commit` and `rollback` of subtransactions.
    log: Vec<&'static str>,
    open: usize,
    executed: usize,
    checks: u64,
    /// Report a cancelled statement at this check.
    cancel_at: Option<u64>,
}

impl PlPgSqlHost for Db {
    fn eval(&mut self, expr: &Expr, params: &Params) -> SqlResult<Value> {
        let mut stmt = parse_one("SELECT 1")?;
        if let Statement::Query(q) = &mut stmt
            && let SetExpr::Select(s) = &mut q.body
        {
            s.projection = vec![SelectItem::Expr {
                expr: expr.clone(),
                alias: None,
            }];
        }
        let mut result = self.execute(&stmt, params, None)?;
        Ok(result.rows.remove(0).remove(0))
    }

    fn execute(
        &mut self,
        stmt: &Statement,
        params: &Params,
        _max_rows: Option<usize>,
    ) -> SqlResult<QueryResult> {
        self.executed += 1;
        (self.session).execute_typed(stmt, &params.values, params.types.clone())
    }

    fn table_columns(
        &mut self,
        schema: Option<&str>,
        table: &str,
    ) -> SqlResult<Option<Arc<[ColumnInfo]>>> {
        let table = self.session.resolve_table_cached(schema, table)?;
        let column = |c: &kvist_sql::ast::ColumnDef| ColumnInfo {
            name: c.name.clone(),
            data_type: c.data_type.clone(),
        };
        Ok(table.map(|t| t.columns.iter().map(column).collect()))
    }

    fn begin_subtransaction(&mut self) -> SqlResult<()> {
        self.log.push("begin");
        self.open += 1;
        let sql = format!("SAVEPOINT plpgsql_{}", self.open);
        self.session.execute_sql(&sql).map(|_| ())
    }

    fn commit_subtransaction(&mut self) -> SqlResult<()> {
        self.log.push("commit");
        let sql = format!("RELEASE SAVEPOINT plpgsql_{}", self.open);
        self.open -= 1;
        self.session.execute_sql(&sql).map(|_| ())
    }

    fn rollback_subtransaction(&mut self) -> SqlResult<()> {
        self.log.push("rollback");
        let name = format!("plpgsql_{}", self.open);
        self.open -= 1;
        let sql = format!("ROLLBACK TO SAVEPOINT {name}; RELEASE SAVEPOINT {name}");
        self.session.execute_sql(&sql).map(|_| ())
    }

    fn notice(&mut self, notice: Notice) {
        self.notices.push(notice);
    }

    fn check_interrupt(&mut self) -> SqlResult<()> {
        self.checks += 1;
        match self.cancel_at {
            Some(at) if self.checks >= at => Err(SqlError::Pg {
                code: "57014",
                message: "canceling statement due to user request".into(),
            }),
            _ => Ok(()),
        }
    }
}

impl Db {
    fn new(setup: &str) -> Self {
        let mut session = sess(&store());
        run(&mut session, setup);
        run(&mut session, "BEGIN");
        Self {
            session,
            notices: Vec::new(),
            log: Vec::new(),
            open: 0,
            executed: 0,
            checks: 0,
            cancel_at: None,
        }
    }

    /// Run a `DO` block. Gives its notices, or `SQLSTATE: message`.
    fn run_do(&mut self, code: &str) -> String {
        self.notices.clear();
        let result =
            parse_do_block(code).and_then(|f| f.call(self, Vec::new(), &Budget::default()));
        assert_eq!(self.open, 0, "a subtransaction is still open after {code}");
        let mut lines: Vec<_> = self.notices.iter().map(|n| n.message.clone()).collect();
        if let Err(e) = result {
            lines.push(show_error(&e));
        }
        lines.join("\n")
    }

    fn call(&mut self, function: &Function, args: Vec<Value>) -> SqlResult<Returned> {
        function.call(self, args, &Budget::default())
    }

    /// Fire a trigger function for a row of table `t`.
    fn fire(
        &mut self,
        function: &Function,
        event: TriggerEvent,
        old: Option<Vec<Value>>,
        new: Option<Vec<Value>>,
    ) -> SqlResult<Option<Vec<Value>>> {
        let trigger = TriggerCall {
            name: "my_trigger".into(),
            event,
            time: TriggerTime::Before,
            level: TriggerLevel::Row,
            table_schema: "public".into(),
            table_name: "t".into(),
            table_oid: 16_384,
            args: vec!["first".into(), "second".into()],
            columns: self.table_columns(None, "t")?.unwrap(),
            new,
            old,
        };
        function.fire(self, trigger, &Budget::default())
    }
}

fn show_error(e: &SqlError) -> String {
    format!("{}: {e}", e.sqlstate())
}

fn arg(name: &str, mode: ArgumentMode, ty: &str) -> Argument {
    Argument {
        name: Some(name.into()),
        mode,
        ty: parse_type(ty).unwrap(),
    }
}

fn input(name: &str, ty: &str) -> Argument {
    arg(name, ArgumentMode::In, ty)
}

fn try_function(args: Vec<Argument>, returns: Returns, body: &str) -> SqlResult<Function> {
    let signature = Signature {
        name: "f".into(),
        args,
        returns,
    };
    parse_function(signature, body)
}

fn function(args: Vec<Argument>, returns: &str, body: &str) -> Function {
    let returns = match returns.strip_prefix("setof ") {
        Some(ty) => Returns::SetOf(parse_type(ty).unwrap()),
        None if returns == "void" => Returns::Void,
        None if returns == "trigger" => Returns::Trigger,
        None => Returns::One(parse_type(returns).unwrap()),
    };
    try_function(args, returns, body).unwrap_or_else(|e| panic!("{body}: {e}"))
}

fn text(s: &str) -> Value {
    Value::Text(s.into())
}

fn int(i: i64) -> Value {
    Value::Int64(i)
}

/// Rows as `a|b;c|d`, where NULL is empty.
fn show(returned: SqlResult<Returned>) -> String {
    let row = |r: &Vec<Value>| {
        r.iter()
            .map(Value::to_pg_text)
            .collect::<Vec<_>>()
            .join("|")
    };
    match returned {
        Ok(Returned::Void) => "void".into(),
        Ok(Returned::Value(v)) => v.to_pg_text(),
        Ok(Returned::Record(r)) => row(&r.values.unwrap()),
        Ok(Returned::Rows(rows)) => rows.iter().map(row).collect::<Vec<_>>().join(";"),
        Err(e) => show_error(&e),
    }
}

/// Check many blocks: the code, and its notices or error.
fn check(cases: &[(&str, &str)]) {
    let mut db = Db::new("CREATE TABLE t (id INT PRIMARY KEY, name TEXT, tags TEXT[])");
    for (code, expected) in cases {
        run(&mut db.session, "ROLLBACK; BEGIN");
        run(
            &mut db.session,
            "INSERT INTO t VALUES (1, 'a', '{x,y}'), (2, 'b', NULL)",
        );
        assert_eq!(db.run_do(code), *expected, "{code}");
    }
}

// ---- Triggers

const T: &str = "CREATE TABLE t (id INT PRIMARY KEY, name TEXT, updated_at TIMESTAMPTZ);
    CREATE TABLE audit (op TEXT, id INT, name TEXT, data JSONB)";

#[test]
fn updated_at_trigger() {
    let mut db = Db::new(T);
    let f = function(
        vec![],
        "trigger",
        "
        BEGIN
            NEW.updated_at := now();
            NEW.name = upper(NEW.name);
            RETURN NEW;
        END;
        ",
    );
    let old = vec![int(1), text("a"), Value::Null];
    let new = vec![int(1), text("b"), Value::Null];
    let row = db.fire(&f, TriggerEvent::Update, Some(old), Some(new));
    let row = row.unwrap().unwrap();
    assert_eq!(row[..2], [int(1), text("B")]);
    assert!(matches!(row[2], Value::Timestamp(us) if us > 0));
    // The function can be kept and used by other threads.
    fn is_shareable<T: Send + Sync>(_: &T) {}
    is_shareable(&f);
}

#[test]
fn audit_trigger_for_all_events() {
    let mut db = Db::new(T);
    let f = function(
        vec![],
        "trigger",
        "
        BEGIN
            IF TG_OP = 'DELETE' THEN
                INSERT INTO audit (op, id, name, data)
                VALUES (TG_OP, OLD.id, OLD.name, to_jsonb(OLD));
                RETURN OLD;
            ELSIF (TG_OP = 'UPDATE') THEN
                -- Only if something is different.
                IF NEW.* IS DISTINCT FROM OLD.* THEN
                    INSERT INTO audit SELECT TG_OP, NEW.id, NEW.name;
                END IF;
                RETURN NEW;
            ELSIF TG_OP = 'INSERT' THEN
                INSERT INTO audit (op, id, name) VALUES (TG_OP, NEW.id, NEW.name);
                RETURN NEW;
            END IF;
            RETURN NULL;
        END
        ",
    );
    let a = || vec![int(1), text("a"), Value::Null];
    let b = || vec![int(1), text("b"), Value::Null];
    use TriggerEvent::*;
    assert_eq!(db.fire(&f, Insert, None, Some(a())).unwrap(), Some(a()));
    assert_eq!(
        db.fire(&f, Update, Some(a()), Some(a())).unwrap(),
        Some(a())
    );
    assert_eq!(
        db.fire(&f, Update, Some(a()), Some(b())).unwrap(),
        Some(b())
    );
    assert_eq!(db.fire(&f, Delete, Some(b()), None).unwrap(), Some(b()));
    assert_eq!(
        q(
            &mut db.session,
            "SELECT op, id, name, data->>'name' FROM audit"
        ),
        "INSERT|1|a|NULL;UPDATE|1|b|NULL;DELETE|1|b|b"
    );
}

#[test]
fn trigger_variables() {
    let mut db = Db::new(T);
    let mut fire = |body: &str, event, old, new| {
        let f = function(vec![], "trigger", body);
        db.notices.clear();
        let row = db.fire(&f, event, old, new);
        let mut out: Vec<_> = db.notices.iter().map(|n| n.message.clone()).collect();
        out.push(match row {
            Ok(Some(row)) => show(Ok(Returned::Rows(vec![row]))),
            Ok(None) => "skip".into(),
            Err(e) => show_error(&e),
        });
        out.join("\n")
    };
    let row = || Some(vec![int(7), text("x, y"), Value::Null]);
    use TriggerEvent::*;
    assert_eq!(
        fire(
            "BEGIN
                RAISE NOTICE '% % % % % %', TG_NAME, TG_WHEN, TG_LEVEL, TG_OP, TG_TABLE_SCHEMA,
                    TG_TABLE_NAME;
                -- This array starts at 0.
                RAISE NOTICE '% % % % %', TG_NARGS, TG_ARGV[0], TG_ARGV[TG_NARGS - 1], TG_ARGV[2],
                    TG_ARGV;
                RAISE NOTICE '% % %', OLD, OLD.id, NEW;
                RETURN NULL;
            END",
            Insert,
            None,
            row()
        ),
        "my_trigger BEFORE ROW INSERT public t\n2 first second <NULL> {first,second}\n\
         <NULL> <NULL> (7,\"x, y\",)\nskip"
    );
    // The row that is missing reads as NULL, so a condition on it is fine.
    assert_eq!(
        fire(
            "BEGIN IF NEW.id = 7 OR NEW IS NULL THEN RETURN OLD; END IF; END",
            Delete,
            row(),
            None
        ),
        "7|x, y|"
    );
    // A row of another shape is only fine if the columns fit.
    assert_eq!(
        fire(
            "DECLARE r t; BEGIN r := NEW; r.id := r.id + 1; RETURN r; END",
            Insert,
            None,
            row()
        ),
        "8|x, y|"
    );
    assert_eq!(
        fire("BEGIN RETURN ROW(1, 'a'); END", Insert, None, row()),
        "42804: returned row structure does not match the structure of the triggering table"
    );
    assert_eq!(
        fire("BEGIN RETURN 1; END", Insert, None, row()),
        "42804: cannot return non-composite value from function returning composite type"
    );
    assert_eq!(
        fire("BEGIN PERFORM 1; END", Insert, None, row()),
        "2F005: control reached end of trigger procedure without RETURN"
    );
    assert_eq!(
        fire("BEGIN NEW.nope := 1; RETURN NEW; END", Insert, None, row()),
        "42703: record \"new\" has no field \"nope\""
    );
    assert_eq!(
        fire(
            "BEGIN NEW.id := 'abc'; RETURN NEW; END",
            Insert,
            None,
            row()
        ),
        "22P02: invalid input syntax for type integer: \"abc\""
    );
    // Unlike in PostgreSQL, where it changes nothing.
    let e = try_function(
        vec![],
        Returns::Trigger,
        "BEGIN OLD.id := 1; RETURN OLD; END",
    );
    assert_eq!(
        show_error(&e.unwrap_err()),
        "22005: variable \"old\" is declared CONSTANT"
    );
    // Only a trigger has these.
    let e = function(vec![], "int", "BEGIN RETURN NEW.id; END");
    assert!(show(db.call(&e, vec![])).starts_with("42"));
}

#[test]
fn whole_rows_in_triggers() {
    let mut db = Db::new(T);
    let f = function(
        vec![],
        "trigger",
        "
        DECLARE
            copy audit%ROWTYPE;
        BEGIN
            CREATE TABLE log (id INT, name TEXT, updated_at TIMESTAMPTZ);
            INSERT INTO log VALUES (NEW.*);
            INSERT INTO log SELECT (NEW).*;
            EXECUTE 'INSERT INTO log VALUES ($1.*)' USING NEW;
            EXECUTE 'INSERT INTO log (id, name) SELECT $1.id + $2, ($1).name' USING NEW, 10;
            SELECT 'x', (NEW).id, NEW.name INTO copy;
            INSERT INTO audit VALUES (copy.*);
            RETURN NEW;
        END
        ",
    );
    db.fire(
        &f,
        TriggerEvent::Insert,
        None,
        Some(vec![int(1), text("a"), Value::Null]),
    )
    .unwrap();
    assert_eq!(
        q(&mut db.session, "SELECT id, name FROM log"),
        "1|a;1|a;1|a;11|a"
    );
    assert_eq!(q(&mut db.session, "SELECT * FROM audit"), "x|1|a|NULL");
}

/// SQL gives rows as JSON objects, whose keys are sorted.
#[test]
fn rows_from_expressions_keep_their_columns() {
    let mut db =
        Db::new("CREATE TABLE t (id INT, name TEXT, age INT); CREATE TABLE log (data JSONB)");
    let row = |id, name: &str, age| vec![int(id), text(name), int(age)];
    let new = row(1, "a", 30);
    for body in [
        "DECLARE r record; BEGIN r := COALESCE(NEW, OLD); RETURN r; END",
        "DECLARE r record := COALESCE(NEW, OLD); BEGIN RETURN r; END",
        "DECLARE r t; BEGIN r := COALESCE(NEW, OLD); RETURN r; END",
        "BEGIN RETURN COALESCE(NEW.*, OLD.*); END",
        "DECLARE r record; s t; BEGIN r := COALESCE(OLD, NEW); s := r; RETURN s; END",
        // Not a row of any variable, so only the names are known.
        "DECLARE r record; BEGIN r := jsonb_build_object('name', 'a', 'age', 30, 'id', 1); RETURN r; END",
    ] {
        let f = function(vec![], "trigger", body);
        let result = db.fire(&f, TriggerEvent::Insert, None, Some(new.clone()));
        assert_eq!(result.unwrap(), Some(new.clone()), "{body}");
    }
    let f = function(
        vec![],
        "trigger",
        "DECLARE r record; BEGIN
            r := COALESCE(NEW, OLD);
            INSERT INTO t VALUES (r.*);
            INSERT INTO log VALUES (to_jsonb(NEW.*));
            RETURN NULL;
        END",
    );
    db.fire(&f, TriggerEvent::Insert, None, Some(new)).unwrap();
    assert_eq!(q(&mut db.session, "SELECT * FROM t"), "1|a|30");
    assert_eq!(
        q(
            &mut db.session,
            "SELECT data->>'id', data->>'name', data->>'age' FROM log"
        ),
        "1|a|30"
    );
    // Without an order, this can't work.
    assert_eq!(
        db.run_do("DECLARE r record; BEGIN r := jsonb_build_object('name', 'a', 'id', 1); INSERT INTO t VALUES (r.*); END"),
        "0A000: the order of the columns of this record is not known"
    );
}

// ---- Functions

#[test]
fn arguments_by_name_and_position() {
    let mut db = Db::new("");
    let args = || vec![input("a", "int"), input("b", "text")];
    let f = function(
        args(),
        "text",
        "DECLARE c ALIAS FOR $2; BEGIN $1 := $1 + 1; RETURN f.a || b || c || $2; END",
    );
    assert_eq!(show(db.call(&f, vec![int(1), text("x")])), "2xxx");
    // The value is cast to the type of the argument.
    assert_eq!(show(db.call(&f, vec![text("41"), text("")])), "42");
    assert_eq!(show(db.call(&f, vec![int(1), Value::Null])), "");
    let e = db.call(&f, vec![text("q"), Value::Null]).unwrap_err();
    assert_eq!(e.sqlstate(), "22P02");
    let e = try_function(args(), Returns::Void, "BEGIN PERFORM $3; END").unwrap_err();
    assert_eq!(show_error(&e), "42P02: there is no parameter $3");
}

#[test]
fn nanoid_with_a_loop() {
    let mut db = Db::new("");
    let f = function(
        vec![input("size", "int"), input("alphabet", "text")],
        "text",
        "
        DECLARE
            id_builder text := '';
            counter int := 0;
            alphabet_length CONSTANT int := length(alphabet);
        BEGIN
            WHILE counter < size LOOP
                id_builder := id_builder
                    || substr(alphabet, 1 + floor(random() * alphabet_length)::int, 1);
                counter := counter + 1;
            END LOOP;
            RETURN id_builder;
        END
        ",
    );
    let mut id = || show(db.call(&f, vec![int(21), text("0123456789abcdef")]));
    let (a, b) = (id(), id());
    assert_eq!(a.len(), 21);
    assert!(a.bytes().all(|c| c.is_ascii_hexdigit()));
    assert_ne!(a, b);
}

#[test]
fn out_arguments() {
    let mut db = Db::new("");
    use ArgumentMode::*;
    let one = || vec![arg("a", InOut, "int")];
    let two = || {
        vec![
            input("x", "int"),
            arg("a", Out, "int"),
            arg("b", Out, "text"),
        ]
    };
    let record = "record";
    let f = function(one(), record, "BEGIN a := a * 2; END");
    assert_eq!(show(db.call(&f, vec![int(4)])), "8");
    let f = function(
        two(),
        record,
        "BEGIN a := x; IF x > 1 THEN RETURN; END IF; b := 'b'; END",
    );
    assert_eq!(show(db.call(&f, vec![int(1)])), "1|b");
    assert_eq!(show(db.call(&f, vec![int(2)])), "2|");
    let e = try_function(one(), Returns::Void, "BEGIN RETURN 1; END").unwrap_err();
    assert_eq!(e.sqlstate(), "42804");
}

#[test]
fn return_types() {
    let mut db = Db::new("CREATE TABLE t (id INT, name TEXT)");
    let mut returned = |ty: &str, body: &str| {
        let f = function(vec![], ty, body);
        show(db.call(&f, vec![]))
    };
    assert_eq!(returned("int", "BEGIN RETURN '12'; END"), "12");
    assert_eq!(returned("numeric(5,1)", "BEGIN RETURN 1.25; END"), "1.3");
    assert_eq!(returned("int", "BEGIN RETURN NULL; END"), "");
    assert_eq!(returned("void", "BEGIN RETURN; END"), "void");
    assert_eq!(returned("void", "BEGIN END"), "void");
    assert_eq!(
        returned("t", "DECLARE r t; BEGIN r.id := 1; RETURN r; END"),
        "1|"
    );
    assert_eq!(returned("t", "DECLARE r t; BEGIN RETURN r; END"), "");
    assert_eq!(returned("t", "BEGIN RETURN (1, 'x'); END"), "1|x");
    assert_eq!(
        returned("int", "BEGIN END"),
        "2F005: control reached end of function without RETURN"
    );
    // Leaving the block is not enough.
    assert_eq!(
        returned("int", "<<b>> BEGIN EXIT b; RETURN 1; END"),
        "2F005: control reached end of function without RETURN"
    );
    let error = |returns: Returns, body: &str| {
        show_error(&try_function(vec![], returns, body).unwrap_err())
    };
    let int = || parse_type("int").unwrap();
    assert_eq!(
        error(Returns::Void, "BEGIN RETURN 1; END"),
        "42804: RETURN cannot have a parameter in function returning void"
    );
    assert_eq!(
        error(Returns::SetOf(int()), "BEGIN RETURN 1; END"),
        "42804: RETURN cannot have a parameter in function returning set"
    );
    assert_eq!(
        error(Returns::One(int()), "BEGIN RETURN; END"),
        "42601: missing expression at or near \";\""
    );
    assert_eq!(
        error(Returns::One(int()), "BEGIN RETURN NEXT 1; END"),
        "42804: cannot use RETURN NEXT in a non-SETOF function"
    );
    assert_eq!(
        error(Returns::One(int()), "BEGIN RETURN QUERY SELECT 1; END"),
        "42804: cannot use RETURN QUERY in a non-SETOF function"
    );
}

#[test]
fn sets() {
    let mut db =
        Db::new("CREATE TABLE t (id INT, name TEXT); INSERT INTO t VALUES (1,'a'),(2,'b')");
    let mut returned = |args: Vec<Argument>, ty: &str, body: &str| {
        let f = function(args, ty, body);
        show(db.call(&f, vec![]))
    };
    let table = || {
        vec![
            arg("a", ArgumentMode::Table, "int"),
            arg("b", ArgumentMode::Table, "text"),
        ]
    };
    assert_eq!(
        returned(
            table(),
            "setof record",
            "BEGIN
                a := 0; b := 'x'; RETURN NEXT;
                RETURN QUERY SELECT id, name FROM t WHERE id > 1;
                RETURN QUERY EXECUTE 'SELECT id, name FROM t WHERE id = $1' USING 1;
                IF FOUND THEN RETURN NEXT; END IF;
                RETURN QUERY SELECT id, name FROM t WHERE false;
                IF FOUND THEN RETURN NEXT; END IF;
                RETURN;
            END"
        ),
        "0|x;2|b;1|a;0|x"
    );
    assert_eq!(
        returned(table(), "setof record", "BEGIN RETURN QUERY SELECT 1; END"),
        "42804: structure of query does not match function result type"
    );
    assert_eq!(
        returned(
            vec![],
            "setof int",
            "BEGIN FOR i IN 1..3 LOOP RETURN NEXT i * i; END LOOP; END"
        ),
        "1;4;9"
    );
    assert_eq!(
        returned(
            vec![],
            "setof int",
            "BEGIN RETURN QUERY SELECT unnest(ARRAY[3,4]); END"
        ),
        "3;4"
    );
    assert_eq!(
        returned(
            vec![],
            "setof t",
            "DECLARE r t%ROWTYPE; BEGIN
                FOR r IN SELECT * FROM t ORDER BY id LOOP r.id := r.id * 10; RETURN NEXT r; END LOOP;
            END"
        ),
        "10|a;20|b"
    );
    assert_eq!(
        returned(
            vec![],
            "setof t",
            "BEGIN RETURN QUERY UPDATE t SET id = 5 RETURNING *; END"
        ),
        "5|a;5|b"
    );
    assert_eq!(
        returned(
            vec![],
            "setof t",
            "BEGIN RETURN QUERY UPDATE t SET id = 5; END"
        ),
        "42P11: a command that returns no rows cannot be used as a query"
    );
    assert_eq!(returned(vec![], "setof t", "BEGIN END"), "");
    assert_eq!(
        returned(vec![], "setof t", "BEGIN RETURN NEXT 1; END"),
        "42804: cannot return non-composite value from function returning composite type"
    );
}

// ---- Declarations and assignments

#[test]
fn declarations() {
    check(&[
        (
            "DECLARE
                a int; b int = 2; c text DEFAULT 'c'; d CONSTANT int := b + 1; e int NOT NULL := 5;
                f text[] := ARRAY['p', 'q']; g t.id%TYPE := '6'; h c%TYPE := 7; i numeric(4,2) := 1;
                j double precision := 0.5; k timestamp with time zone; l t.tags%TYPE; m t.id%TYPE[];
            BEGIN
                RAISE NOTICE '% % % % % % % % % % % % %', a, b, c, d, e, f, g, h, i, j, k, l, m;
            END",
            "<NULL> 2 c 3 5 {p,q} 6 7 1.00 0.5 <NULL> <NULL> <NULL>",
        ),
        // Inner variables hide outer ones, which can be used with the label.
        (
            "<<o>> DECLARE x int := 1; BEGIN
                DECLARE x int := o.x + 10; y int := x; BEGIN
                    RAISE NOTICE '% % %', x, y, o.x; o.x := 5;
                END;
                RAISE NOTICE '%', x;
            END o",
            "11 11 1\n5",
        ),
        // A block starts again with new variables.
        (
            "BEGIN FOR i IN 1..2 LOOP DECLARE x int; BEGIN RAISE NOTICE '%', x; x := i; END; END LOOP; END",
            "<NULL>\n<NULL>",
        ),
        (
            "DECLARE x int; x int; BEGIN END",
            "42601: duplicate declaration at or near \"x\"",
        ),
        (
            "DECLARE x int NOT NULL; BEGIN END",
            "22004: variable \"x\" must have a default value, since it's declared NOT NULL",
        ),
        (
            "DECLARE x int NOT NULL := NULL; BEGIN END",
            "22004: null value cannot be assigned to variable \"x\" declared NOT NULL",
        ),
        (
            "DECLARE x int NOT NULL := 1; BEGIN x := NULL; END",
            "22004: null value cannot be assigned to variable \"x\" declared NOT NULL",
        ),
        (
            "DECLARE x CONSTANT int := 1; BEGIN x := 2; END",
            "22005: variable \"x\" is declared CONSTANT",
        ),
        (
            "DECLARE x CONSTANT int := 1; BEGIN SELECT 2 INTO x; END",
            "22005: variable \"x\" is declared CONSTANT",
        ),
        (
            "DECLARE x nope%ROWTYPE; BEGIN END",
            "42P01: relation \"nope\" does not exist",
        ),
        (
            "DECLARE x t.nope%TYPE; BEGIN END",
            "42703: column \"nope\" of relation \"t\" does not exist",
        ),
        (
            "DECLARE x y%TYPE; BEGIN END",
            "42704: variable \"y\" does not exist",
        ),
        (
            "DECLARE x CURSOR FOR SELECT 1; BEGIN END",
            "0A000: cursors are not supported in PL/pgSQL",
        ),
        (
            "DECLARE begin int; BEGIN END",
            "42601: syntax error at or near \"int\"",
        ),
        ("BEGIN x := 1; END", "42601: \"x\" is not a known variable"),
    ]);
}

#[test]
fn assignment_casts_to_the_type_of_the_variable() {
    check(&[
        (
            "DECLARE x int; BEGIN x := 2.5; RAISE NOTICE '%', x; x = '7'; RAISE NOTICE '%', x; END",
            "3\n7",
        ),
        (
            "DECLARE x int; BEGIN x := 'abc'; END",
            "22P02: invalid input syntax for type integer: \"abc\"",
        ),
        (
            "DECLARE x smallint; BEGIN x := 40000; END",
            "22003: smallint out of range",
        ),
        (
            "DECLARE x varchar(3); BEGIN x := 'abc  '; RAISE NOTICE '%', x; x := 'abcd'; END",
            "abc\n22001: value too long for type character varying(3)",
        ),
        (
            "DECLARE x int := 1; BEGIN x := (SELECT id FROM t WHERE false); RAISE NOTICE '%', x; END",
            "<NULL>",
        ),
        (
            "DECLARE x int; BEGIN x := id FROM t WHERE name = 'b'; RAISE NOTICE '%', x; END",
            "2",
        ),
        (
            "DECLARE x int; BEGIN x := count(*) FROM t; RAISE NOTICE '%', x; END",
            "2",
        ),
        (
            "DECLARE x int; BEGIN x := id FROM t; END",
            "21000: query returned more than one row",
        ),
        (
            "DECLARE x int; BEGIN x := 1, 2; END",
            "42601: query returned 2 columns",
        ),
        // Between numbers and booleans, the text counts.
        (
            "DECLARE x int; b bool; BEGIN b := 1; IF 0 THEN NULL; ELSE RAISE NOTICE '%', b; END IF; x := true; END",
            "t\n22P02: invalid input syntax for type integer: \"t\"",
        ),
        // Names that are keywords in other places.
        (
            "DECLARE return int; \"Get\" int; BEGIN return := 1; \"Get\" := return + 1; RAISE NOTICE '%', \"Get\"; END",
            "2",
        ),
        (
            "DECLARE x int; BEGIN x := ; END",
            "42601: missing expression at or near \";\"",
        ),
    ]);
}

#[test]
fn records() {
    check(&[
        (
            "DECLARE r record; BEGIN
                SELECT 1 AS a, 'x y' AS b, NULL AS c INTO r; r.a := r.a + 1;
                RAISE NOTICE '% % % %', r, r.a, r.b, r.c;
                r := ROW(5, 'z'); RAISE NOTICE '% %', r, r.f2;
            END",
            "(2,\"x y\",) 2 x y <NULL>\n(5,z) z",
        ),
        ("DECLARE r record; BEGIN RAISE NOTICE '%', r; RAISE NOTICE '%', r.x; END", "<NULL>\n55000: record \"r\" is not assigned yet"),
        ("DECLARE r record; BEGIN r.x := 1; END", "55000: record \"r\" is not assigned yet"),
        ("DECLARE r record; BEGIN SELECT 1 AS a INTO r; RAISE NOTICE '%', r.b; END", "42703: record \"r\" has no field \"b\""),
        ("DECLARE r record; BEGIN r := 1; END", "42804: cannot assign non-composite value to a record variable"),
        // Rows of a table can be filled one by one.
        (
            "DECLARE r t; s t%ROWTYPE; BEGIN
                r.id := 3; r.tags[1] := 'k'; s := r; s.name := 'n'; RAISE NOTICE '% %', r, s;
                INSERT INTO t VALUES (s.*); r.zz := 1;
            END",
            "(3,,{k}) (3,n,{k})\n42703: record \"r\" has no field \"zz\"",
        ),
        // Whether a row is NULL depends on all of its columns.
        (
            "DECLARE r t; BEGIN
                RAISE NOTICE '% %', r IS NULL, r IS NOT NULL;
                SELECT * INTO r FROM t WHERE id = 1; RAISE NOTICE '% %', r IS NULL, r IS NOT NULL;
                SELECT * INTO r FROM t WHERE id = 2; RAISE NOTICE '% %', r IS NULL, r IS NOT NULL;
                SELECT * INTO r FROM t WHERE id = 3; RAISE NOTICE '% %', r IS NULL, r IS NOT NULL;
            END",
            "t f\nf t\nf f\nt f",
        ),
        // No row gives a row of NULLs, which is not the same as NULL.
        (
            "DECLARE r record; s t; BEGIN RAISE NOTICE '%', s; SELECT * INTO r FROM t WHERE false; SELECT * INTO s FROM t WHERE false;
                RAISE NOTICE '% % %', r, r IS NULL, r.id; RAISE NOTICE '%', s; r := NULL; s := NULL; RAISE NOTICE '% %', r, s; PERFORM r.id; END",
            "<NULL>\n(,,) t <NULL>\n(,,)\n<NULL> <NULL>\n55000: record \"r\" is not assigned yet",
        ),
        ("DECLARE r t; n text; BEGIN SELECT * INTO r FROM t LIMIT 1; n := row_to_json(r)->>'name'; RAISE NOTICE '%', n; END", "a"),
        ("DECLARE a record; b int; BEGIN SELECT 1, 2 INTO a, b; END", "42601: record variable cannot be part of multiple-item INTO list"),
    ]);
}

#[test]
fn array_elements() {
    check(&[
        (
            "DECLARE a int[]; BEGIN a[1] := '5'; a[2] := a[1] + 1; a[1] := NULL; RAISE NOTICE '% %', a, array_length(a, 1); END",
            "{NULL,6} 2",
        ),
        (
            "DECLARE a int[] := '{1,2,3}'; i int := 1; BEGIN a[i + 1] := 9; RAISE NOTICE '%', a; END",
            "{1,9,3}",
        ),
        (
            "DECLARE a int[] := '{{1,2},{3,4}}'; BEGIN a[2][1] := 9; RAISE NOTICE '%', a; a[3][1] := 9; END",
            "{{1,2},{9,4}}\n2202E: array subscript out of range",
        ),
        (
            "DECLARE a int[] := '{1}'; BEGIN a[1][1] := 9; END",
            "2202E: wrong number of array subscripts",
        ),
        (
            "DECLARE a int[]; BEGIN a[NULL] := 9; END",
            "22004: array subscript in assignment must not be null",
        ),
        (
            "DECLARE a int[]; BEGIN a[1] := 'x'; END",
            "22P02: invalid input syntax for type integer: \"x\"",
        ),
        (
            "DECLARE a int; BEGIN a[1] := 1; END",
            "42804: cannot subscript type integer because it does not support subscripting",
        ),
        // Here, these are different from PostgreSQL.
        (
            "DECLARE a int[]; BEGIN a[3] := 7; RAISE NOTICE '%', a; a[0] := 1; END",
            "{NULL,NULL,7}\n2202E: array subscript out of range",
        ),
        (
            "DECLARE a int[]; BEGIN a[2000000000] := 1; END",
            "54000: array size exceeds the maximum allowed (10000000)",
        ),
        (
            "DECLARE a int[]; BEGIN a[1:2] := '{1,2}'; END",
            "0A000: assignment to a slice of an array",
        ),
    ]);
}

// ---- Control flow

#[test]
fn conditions() {
    check(&[
        (
            "BEGIN FOR i IN 1..4 LOOP
                IF i = 1 THEN RAISE NOTICE 'one'; ELSIF i = 2 THEN RAISE NOTICE 'two';
                ELSEIF i = 3 THEN NULL; ELSE RAISE NOTICE 'more'; END IF;
            END LOOP; END",
            "one\ntwo\nmore",
        ),
        ("BEGIN IF NULL THEN RAISE NOTICE 'a'; END IF; IF NOT FOUND THEN RAISE NOTICE 'b'; END IF; END", "b"),
        // The `THEN` and `END` of an expression.
        ("BEGIN IF CASE WHEN true THEN 1 ELSE 2 END = 1 THEN RAISE NOTICE 'a'; END IF; END", "a"),
        (
            "BEGIN FOR i IN 1..4 LOOP CASE i WHEN 1, 2 THEN RAISE NOTICE 'low'; WHEN 1 + 2 THEN RAISE NOTICE '3';
                ELSE RAISE NOTICE 'high'; END CASE; END LOOP; END",
            "low\nlow\n3\nhigh",
        ),
        ("DECLARE x text := 'b'; BEGIN CASE x WHEN 'a' THEN NULL; WHEN 'b' THEN RAISE NOTICE 'b'; END CASE; END", "b"),
        ("DECLARE x int := 5; BEGIN CASE WHEN x < 3 THEN NULL; WHEN x < 6 THEN RAISE NOTICE 'mid'; END CASE; END", "mid"),
        ("BEGIN CASE 3 WHEN 1 THEN NULL; END CASE; END", "20000: case not found"),
        ("BEGIN CASE WHEN false THEN NULL; ELSE END CASE; END", ""),
        ("DECLARE x int; BEGIN CASE x + 1 WHEN 1 THEN NULL; ELSE RAISE NOTICE 'null'; END CASE; END", "null"),
        ("DECLARE r t; BEGIN r.id := 1; IF NOT(r).id = 2 THEN RAISE NOTICE 'not'; END IF; END", "not"),
    ]);
}

#[test]
fn loops() {
    check(&[
        (
            "DECLARE i int := 0; BEGIN LOOP i := i + 1; CONTINUE WHEN i = 2; EXIT WHEN i > 3; RAISE NOTICE '%', i; END LOOP; END",
            "1\n3",
        ),
        (
            "BEGIN <<o>> FOR i IN 1..3 LOOP FOR j IN 1..3 LOOP
                CONTINUE o WHEN j = 2; EXIT o WHEN i = 3; RAISE NOTICE '% %', i, j;
            END LOOP; END LOOP o; RAISE NOTICE 'end'; END",
            "1 1\n2 1\nend",
        ),
        (
            "<<b>> BEGIN LOOP EXIT b; END LOOP; RAISE NOTICE 'never'; END",
            "",
        ),
        (
            "BEGIN <<b>> BEGIN EXIT b; RAISE NOTICE 'never'; END b; RAISE NOTICE 'after'; END",
            "after",
        ),
        (
            "BEGIN FOR i IN REVERSE 5..1 BY 2 LOOP RAISE NOTICE '%', i; END LOOP; END",
            "5\n3\n1",
        ),
        // The variable belongs to the loop, and changing it has no effect on the next round.
        (
            "DECLARE i int := 9; BEGIN FOR i IN 1..2 LOOP i := i + 1; RAISE NOTICE '%', i; END LOOP; RAISE NOTICE '% %', i, FOUND; END",
            "2\n3\n9 t",
        ),
        (
            "BEGIN FOR i IN 2..1 LOOP NULL; END LOOP; RAISE NOTICE '%', FOUND; END",
            "f",
        ),
        (
            "DECLARE n int := 2; BEGIN FOR i IN n-1..n+1 LOOP RAISE NOTICE '%', i; END LOOP; END",
            "1\n2\n3",
        ),
        // The end of the range is the last integer.
        (
            "BEGIN FOR i IN 2147483646..2147483647 LOOP RAISE NOTICE '%', i; END LOOP; END",
            "2147483646\n2147483647",
        ),
        (
            "BEGIN FOR i IN 1..NULL LOOP END LOOP; END",
            "22004: upper bound of FOR loop cannot be null",
        ),
        (
            "BEGIN FOR i IN 1..2 BY 0 LOOP END LOOP; END",
            "22023: BY value of FOR loop must be greater than zero",
        ),
        (
            "BEGIN EXIT; END",
            "42601: EXIT cannot be used outside a loop, unless it has a label",
        ),
        (
            "BEGIN CONTINUE; END",
            "42601: CONTINUE cannot be used outside a loop",
        ),
        (
            "<<a>> BEGIN CONTINUE a; END",
            "42601: block label \"a\" cannot be used in CONTINUE",
        ),
        (
            "BEGIN LOOP EXIT zz; END LOOP; END",
            "42601: there is no label \"zz\" attached to any block or loop enclosing this statement",
        ),
        (
            "<<a>> BEGIN NULL; END b",
            "42601: end label \"b\" differs from block's label \"a\"",
        ),
        (
            "BEGIN LOOP EXIT; END LOOP b; END",
            "42601: end label \"b\" specified for unlabeled block",
        ),
    ]);
}

#[test]
fn loops_over_queries() {
    check(&[
        (
            "DECLARE rec record; BEGIN FOR rec IN SELECT id, upper(name) AS n FROM t ORDER BY id DESC LOOP
                RAISE NOTICE '% %', rec.id, rec.n; END LOOP; RAISE NOTICE '%', FOUND; END",
            "2 B\n1 A\nt",
        ),
        ("DECLARE a int; b text; BEGIN FOR a, b IN SELECT id, name FROM t LOOP RAISE NOTICE '% %', a, b; END LOOP; END", "1 a\n2 b"),
        (
            "DECLARE rec t; BEGIN FOR rec IN SELECT * FROM t WHERE false LOOP NULL; END LOOP; RAISE NOTICE '% %', FOUND, rec; END",
            "f (,,)",
        ),
        ("DECLARE r record; BEGIN FOR r IN EXECUTE 'SELECT id FROM t WHERE id > $1' USING 1 LOOP RAISE NOTICE '%', r; END LOOP; END", "(2)"),
        ("DECLARE x int; BEGIN FOR x IN SELECT unnest(ARRAY[4, 5]) LOOP RAISE NOTICE '%', x; END LOOP; END", "4\n5"),
        ("DECLARE x int; BEGIN FOR x IN UPDATE t SET name = 'q' RETURNING id LOOP RAISE NOTICE '%', x; END LOOP; END", "1\n2"),
        // The rows are those from before the loop.
        ("DECLARE r record; BEGIN FOR r IN SELECT id FROM t LOOP INSERT INTO t VALUES (r.id + 10); END LOOP; RAISE NOTICE '%', (SELECT count(*) FROM t); END", "4"),
        ("BEGIN FOR r IN SELECT 1 LOOP NULL; END LOOP; END", "42601: loop variable of loop over rows must be a record variable or list of scalar variables"),
        ("DECLARE r record; BEGIN FOR r IN c LOOP NULL; END LOOP; END", "0A000: cursors are not supported in PL/pgSQL"),
    ]);
}

#[test]
fn foreach() {
    check(&[
        (
            "DECLARE x int; BEGIN FOREACH x IN ARRAY ARRAY[1, NULL, 3] LOOP RAISE NOTICE '%', x; END LOOP; END",
            "1\n<NULL>\n3",
        ),
        (
            "DECLARE x int; BEGIN FOREACH x IN ARRAY ARRAY[[1,2],[3,4]] LOOP RAISE NOTICE '%', x; END LOOP; END",
            "1\n2\n3\n4",
        ),
        (
            "DECLARE x int[]; BEGIN FOREACH x SLICE 1 IN ARRAY ARRAY[[1,2],[3,4]] LOOP RAISE NOTICE '%', x; END LOOP; END",
            "{1,2}\n{3,4}",
        ),
        (
            "DECLARE x int[]; BEGIN FOREACH x SLICE 2 IN ARRAY ARRAY[[1,2],[3,4]] LOOP RAISE NOTICE '%', x; END LOOP; END",
            "{{1,2},{3,4}}",
        ),
        (
            "DECLARE x int[]; BEGIN FOREACH x SLICE 3 IN ARRAY ARRAY[[1,2],[3,4]] LOOP END LOOP; END",
            "2202E: slice dimension (3) is out of the valid range 0..2",
        ),
        (
            "DECLARE x int; BEGIN FOREACH x SLICE 1 IN ARRAY ARRAY[1] LOOP END LOOP; END",
            "42804: FOREACH ... SLICE loop variable must be of an array type",
        ),
        (
            "DECLARE x int[]; BEGIN FOREACH x IN ARRAY ARRAY[1] LOOP END LOOP; END",
            "42804: FOREACH loop variable must not be of an array type",
        ),
        (
            "DECLARE x int; BEGIN FOREACH x IN ARRAY NULL::int[] LOOP END LOOP; END",
            "22004: FOREACH expression must not be null",
        ),
        (
            "DECLARE x int; BEGIN FOREACH x IN ARRAY true LOOP END LOOP; END",
            "42804: FOREACH expression must yield an array, not type boolean",
        ),
        (
            "DECLARE x int; BEGIN FOREACH x IN ARRAY '{}'::int[] LOOP END LOOP; RAISE NOTICE '%', FOUND; END",
            "f",
        ),
        (
            "DECLARE r t; x text; BEGIN SELECT * INTO r FROM t WHERE id = 1; FOREACH x IN ARRAY r.tags LOOP RAISE NOTICE '%', x; END LOOP; END",
            "x\ny",
        ),
        (
            "BEGIN FOREACH x IN ARRAY ARRAY[1] LOOP END LOOP; END",
            "42601: loop variable of FOREACH must be a known variable or list of variables",
        ),
    ]);
}

// ---- SQL

#[test]
fn found_and_row_count() {
    check(&[(
        "DECLARE n int; m int; BEGIN
            RAISE NOTICE '%', FOUND;
            PERFORM 1 FROM t WHERE id = 1; IF FOUND THEN RAISE NOTICE 'perform'; END IF;
            PERFORM 1 FROM t WHERE id = 9; IF NOT FOUND THEN RAISE NOTICE 'nothing'; END IF;
            UPDATE t SET name = 'z'; GET DIAGNOSTICS n = ROW_COUNT; RAISE NOTICE 'update % %', FOUND, n;
            DELETE FROM t WHERE id = 9; GET CURRENT DIAGNOSTICS n := ROW_COUNT; RAISE NOTICE 'delete % %', FOUND, n;
            INSERT INTO t VALUES (5) ON CONFLICT DO NOTHING; RAISE NOTICE 'insert %', FOUND;
            INSERT INTO t VALUES (5) ON CONFLICT DO NOTHING; RAISE NOTICE 'insert %', FOUND;
            SELECT id INTO m FROM t WHERE id = 1; RAISE NOTICE 'into % %', FOUND, m;
            SELECT id INTO m FROM t WHERE id = 9; RAISE NOTICE 'into % %', FOUND, m;
            -- This one does not change it.
            EXECUTE 'UPDATE t SET id = id'; GET DIAGNOSTICS n = ROW_COUNT; RAISE NOTICE 'execute % %', FOUND, n;
            CREATE TABLE u (a INT); RAISE NOTICE 'create %', FOUND;
            WITH x AS (SELECT 5 AS id) DELETE FROM t WHERE t.id IN (SELECT x.id FROM x); RAISE NOTICE 'with %', FOUND;
            PERFORM unnest('{}'::int[]); RAISE NOTICE 'set %', FOUND;
        END",
        "f\nperform\nnothing\nupdate t 2\ndelete f 0\ninsert t\ninsert f\ninto t 1\ninto f <NULL>\n\
         execute f 3\ncreate f\nwith t\nset f",
    )]);
}

#[test]
fn select_into() {
    check(&[
        (
            "DECLARE a int; b text; BEGIN SELECT id, name INTO STRICT a, b FROM t WHERE id = 2; RAISE NOTICE '% %', a, b; END",
            "2 b",
        ),
        (
            "DECLARE a int; BEGIN SELECT id FROM t WHERE id = 2 INTO a; RAISE NOTICE '%', a; END",
            "2",
        ),
        (
            "DECLARE a int; BEGIN SELECT id INTO a FROM t ORDER BY id DESC; RAISE NOTICE '%', a; END",
            "2",
        ),
        // Fewer or more columns than variables.
        (
            "DECLARE a int := 7; b int := 7; BEGIN SELECT 1 INTO a, b; RAISE NOTICE '% %', a, b; SELECT 1, 2 INTO a; RAISE NOTICE '%', a; END",
            "1 <NULL>\n1",
        ),
        (
            "DECLARE a int; BEGIN SELECT id INTO STRICT a FROM t WHERE false; END",
            "P0002: query returned no rows",
        ),
        (
            "DECLARE a int; BEGIN SELECT id INTO STRICT a FROM t; END",
            "P0003: query returned more than one row",
        ),
        (
            "DECLARE a int; BEGIN INSERT INTO t VALUES (3, 'c') RETURNING id INTO a; RAISE NOTICE '%', a; END",
            "3",
        ),
        (
            "DECLARE r record; BEGIN DELETE FROM t WHERE id = 1 RETURNING * INTO r; RAISE NOTICE '%', r.name; END",
            "a",
        ),
        (
            "DECLARE a int := 1; BEGIN UPDATE t SET name = 'x' WHERE false RETURNING id INTO a; RAISE NOTICE '% %', a, FOUND; END",
            "<NULL> f",
        ),
        (
            "DECLARE a int; BEGIN UPDATE t SET name = 'x' WHERE false RETURNING id INTO STRICT a; END",
            "P0002: query returned no rows",
        ),
        // This fails even without `STRICT`.
        (
            "DECLARE a int; BEGIN UPDATE t SET name = 'x' RETURNING id INTO a; END",
            "P0003: query returned more than one row",
        ),
        (
            "DECLARE a int; BEGIN UPDATE t SET name = 'x' INTO a; END",
            "42601: INTO used with a command that cannot return data",
        ),
        (
            "DECLARE a int; BEGIN SELECT 1 INTO a INTO a; END",
            "42601: INTO specified more than once",
        ),
        (
            "BEGIN SELECT 1 INTO nope; END",
            "42601: \"nope\" is not a known variable",
        ),
        (
            "BEGIN SELECT 1; END",
            "42601: query has no destination for result data",
        ),
        (
            "BEGIN INSERT INTO t VALUES (3) RETURNING id; END",
            "42601: query has no destination for result data",
        ),
    ]);
}

#[test]
fn variables_in_sql() {
    check(&[
        // Not everything that is called like a variable is one.
        (
            "DECLARE id int := 5; name text := 'n'; t text := 'table'; BEGIN
                INSERT INTO t (id, name) VALUES (id, name);
                RAISE NOTICE '%', (SELECT x.name FROM t AS x WHERE x.id = 5);
            END",
            "n",
        ),
        (
            "DECLARE v int := 1; w text := 'new'; BEGIN
                UPDATE t SET name = w || v WHERE t.id = v;
                RAISE NOTICE '%', (SELECT string_agg(t.name, ',' ORDER BY t.id) FROM t WHERE t.id BETWEEN v AND v + 1);
            END",
            "new1,b",
        ),
        (
            "DECLARE v int := 2; r record; BEGIN
                SELECT v, v + 1 AS next, count(*) INTO r FROM t WHERE t.id IN (SELECT v) GROUP BY v ORDER BY v;
                RAISE NOTICE '% % %', r.v, r.next, r;
                SELECT CASE WHEN EXISTS (SELECT 1 FROM t x WHERE x.id = v) THEN ARRAY[v] END AS a INTO r; RAISE NOTICE '%', r;
            END",
            "2 3 (2,3,1)\n({2})",
        ),
        (
            "DECLARE lim int := 1; BEGIN WITH c AS (SELECT * FROM t LIMIT lim) UPDATE t SET name = lim::text FROM c WHERE c.id = t.id;
                RAISE NOTICE '%', (SELECT string_agg(name, ',' ORDER BY id) FROM t); END",
            "1,b",
        ),
        // The table of `INSERT` is only visible in some parts of it.
        (
            "DECLARE v int := 2; BEGIN INSERT INTO t AS q (id, name) VALUES (v, 'c')
                ON CONFLICT (id) DO UPDATE SET name = excluded.name || q.name || v;
                RAISE NOTICE '%', (SELECT t.name FROM t WHERE t.id = v); END",
            "cb2",
        ),
        (
            "DECLARE v int := 1; r record; BEGIN
                SELECT t.id, row_number() OVER (ORDER BY t.id DESC) AS rn, sum(t.id) FILTER (WHERE t.id >= v) OVER () AS s
                INTO r FROM t WHERE t.id = v; RAISE NOTICE '%', r; END",
            "(1,1,1)",
        ),
        ("DECLARE x int := 0; BEGIN x := x + i FROM generate_series(1,1) AS i; RAISE NOTICE '%', x; END", "1"),
        ("DECLARE q t; r record; BEGIN SELECT * INTO q FROM t WHERE id = 2; SELECT q.* INTO r; RAISE NOTICE '% %', r, r.id; END", "(2,b,) 2"),
        // In strings and comments, names are just text.
        ("DECLARE v int := 1; BEGIN RAISE NOTICE '%', 'v' /* v ; ' */ || $q$ v; $q$ -- v ;\n || E'\\'v;\\''; END", "v v; 'v;'"),
    ]);
}

#[test]
fn ambiguous_names() {
    const WHICH: &str = "42702: column reference \"id\" is ambiguous";
    check(&[
        // It would delete everything if this were the variable.
        (
            "DECLARE id int := 1; BEGIN DELETE FROM t WHERE id = id; END",
            WHICH,
        ),
        ("DECLARE id int := 1; BEGIN PERFORM id FROM t; END", WHICH),
        (
            "DECLARE id int := 1; BEGIN UPDATE t SET name = 'x' WHERE id = 1; END",
            WHICH,
        ),
        (
            "DECLARE id int := 1; BEGIN PERFORM 1 FROM (SELECT * FROM t) x WHERE id = 1; END",
            WHICH,
        ),
        (
            "DECLARE id int := 1; BEGIN PERFORM id FROM (SELECT 1 AS id) x; END",
            WHICH,
        ),
        (
            "DECLARE id int := 1; BEGIN WITH x AS (SELECT t.id FROM t) SELECT count(*) INTO id FROM x WHERE id = 1; END",
            WHICH,
        ),
        (
            "DECLARE id int := 1; BEGIN WITH x(id) AS (SELECT 1) SELECT count(*) INTO id FROM x WHERE id = 1; END",
            WHICH,
        ),
        (
            "DECLARE id int := 1; BEGIN PERFORM 1 FROM t WHERE EXISTS (SELECT id); END",
            WHICH,
        ),
        (
            "DECLARE id int := 1; BEGIN PERFORM 1 FROM t JOIN t u ON t.id = id; END",
            WHICH,
        ),
        (
            "DECLARE id int := 1; BEGIN PERFORM id FROM unnest(ARRAY[1]) AS id; END",
            WHICH,
        ),
        (
            "DECLARE id int := 1; BEGIN PERFORM 1 FROM (t JOIN t u ON true) WHERE id = 1; END",
            WHICH,
        ),
        (
            "DECLARE id int := 1; BEGIN INSERT INTO t VALUES (1) ON CONFLICT (id) DO UPDATE SET name = id; END",
            WHICH,
        ),
        (
            "DECLARE t t; BEGIN SELECT * INTO t FROM t LIMIT 1; PERFORM t.id FROM t; END",
            "42702: column reference \"t.id\" is ambiguous",
        ),
        (
            "DECLARE name text := 'n'; BEGIN INSERT INTO t (id, name) SELECT t.id + 10, name FROM t; END",
            "42702: column reference \"name\" is ambiguous",
        ),
        (
            "DECLARE name text := 'n'; BEGIN INSERT INTO t (id, name) VALUES (9, name) RETURNING name INTO name; END",
            "42702: column reference \"name\" is ambiguous",
        ),
        (
            "DECLARE n int := 1; BEGIN WITH RECURSIVE q AS (SELECT 1 AS n UNION ALL SELECT n + 1 FROM q WHERE n < 3) SELECT count(*) INTO n FROM q; END",
            "42702: column reference \"n\" is ambiguous",
        ),
        (
            "DECLARE column1 int := 1; BEGIN PERFORM 1 FROM (VALUES (1)) v WHERE column1 = 1; END",
            "42702: column reference \"column1\" is ambiguous",
        ),
        // These are clear.
        (
            "DECLARE name text := 'n'; BEGIN INSERT INTO t (id, name) SELECT 7, name; RAISE NOTICE '%', (SELECT t.name FROM t WHERE t.id = 7); END",
            "n",
        ),
        (
            "DECLARE column1 int := 1; BEGIN PERFORM 1 FROM (VALUES (1)) v(z) WHERE column1 = 1; RAISE NOTICE '%', FOUND; END",
            "t",
        ),
        (
            "DECLARE id int := 1; BEGIN PERFORM 1 FROM (SELECT t.name FROM t) x WHERE id = 1; RAISE NOTICE '%', FOUND; END",
            "t",
        ),
        (
            "DECLARE id int := 1; BEGIN PERFORM 1 FROM (SELECT 1 AS a) x WHERE a IN (SELECT id); RAISE NOTICE '%', FOUND; END",
            "t",
        ),
        (
            "DECLARE id int := 1; BEGIN PERFORM t.id AS id FROM t ORDER BY id; RAISE NOTICE '%', FOUND; END",
            "t",
        ),
        (
            "DECLARE tags int := 8; BEGIN INSERT INTO t (id) VALUES (tags) ON CONFLICT (id) DO NOTHING; RAISE NOTICE '%', FOUND; END",
            "t",
        ),
        (
            "<<b>> DECLARE id int := 2; BEGIN DELETE FROM t WHERE t.id = b.id; RAISE NOTICE '%', (SELECT max(t.id) FROM t); END",
            "1",
        ),
        // Unless the function says what it wants.
        (
            "#variable_conflict use_variable\nDECLARE id int := 1; BEGIN DELETE FROM t WHERE id = 1; RAISE NOTICE '%', (SELECT count(*) FROM t); END",
            "0",
        ),
        (
            "#variable_conflict use_column\nDECLARE id int := 9; v int := 1; BEGIN DELETE FROM t WHERE id = v; RAISE NOTICE '% %', id, (SELECT count(*) FROM t); END",
            "9 1",
        ),
        (
            "#variable_conflict maybe\nBEGIN END",
            "42601: syntax error at or near \"maybe\"",
        ),
    ]);
}

#[test]
fn result_columns_come_first_in_order_by() {
    check(&[
        (
            "DECLARE id int := 5; r record; BEGIN FOR r IN SELECT * FROM t UNION ALL SELECT 0, 'z', NULL ORDER BY id LOOP RAISE NOTICE '%', r.id; END LOOP; END",
            "0\n1\n2",
        ),
        (
            "DECLARE id int := 5; r record; BEGIN FOR r IN SELECT * FROM t ORDER BY id DESC LOOP RAISE NOTICE '%', r.id; END LOOP; END",
            "2\n1",
        ),
        (
            "#variable_conflict use_variable\nDECLARE id int := 5; r record; BEGIN FOR r IN SELECT * FROM t ORDER BY id DESC LOOP RAISE NOTICE '%', r.id; END LOOP; END",
            "2\n1",
        ),
        (
            "DECLARE id int := 5; r record; BEGIN FOR r IN SELECT DISTINCT ON (id) * FROM t ORDER BY id LOOP RAISE NOTICE '%', r.id; END LOOP; END",
            "1\n2",
        ),
        // The variable is only hidden if there is such a column.
        (
            "DECLARE v int := 5; r record; BEGIN FOR r IN SELECT * FROM t ORDER BY v, t.id LOOP RAISE NOTICE '%', r.id; END LOOP; END",
            "1\n2",
        ),
        (
            "DECLARE id int := 5; BEGIN PERFORM name FROM t ORDER BY id; END",
            "42702: column reference \"id\" is ambiguous",
        ),
        (
            "DECLARE id int := 5; BEGIN PERFORM * FROM t ORDER BY id + 1; END",
            "42702: column reference \"id\" is ambiguous",
        ),
    ]);
}

#[test]
fn arguments_in_from_only_see_what_is_before_them() {
    check(&[
        (
            "DECLARE n int := 3; BEGIN PERFORM 1 FROM generate_series(1, n) AS n; GET DIAGNOSTICS n = ROW_COUNT; RAISE NOTICE '%', n; END",
            "3",
        ),
        (
            "DECLARE ids int[] := '{1,2}'; n int; BEGIN SELECT count(*) INTO n FROM unnest(ids) AS ids; RAISE NOTICE '%', n; END",
            "2",
        ),
        (
            "DECLARE id int[] := '{1,2,3}'; n int; BEGIN SELECT count(*) INTO n FROM unnest(id) x JOIN t ON t.id = x; RAISE NOTICE '%', n; END",
            "2",
        ),
        (
            "DECLARE tags text[] := '{a}'; BEGIN PERFORM 1 FROM t, unnest(tags) x; END",
            "42702: column reference \"tags\" is ambiguous",
        ),
    ]);
}

#[test]
fn many_joined_ctes_need_little_memory() {
    let mut sql = String::from("WITH c0 AS (SELECT * FROM t a, t b)");
    for i in 1..60 {
        let last = i - 1;
        sql += &format!(", c{i} AS (SELECT * FROM c{last} a, c{last} b)");
    }
    parse_do_block(&format!("DECLARE id int; BEGIN {sql} DELETE FROM t; END")).unwrap();
    // Names that are there twice still count after a rename.
    check(&[(
        "DECLARE id int := 1; BEGIN WITH c(a) AS (SELECT * FROM (SELECT 1 AS id) x, (SELECT 2 AS id) y) SELECT count(*) INTO id FROM c WHERE id = 2; END",
        "42702: column reference \"id\" is ambiguous",
    )]);
}

#[test]
fn execute() {
    check(&[
        (
            "DECLARE x int; BEGIN EXECUTE 'SELECT $1 + $2' INTO x USING 4, 5; RAISE NOTICE '%', x; END",
            "9",
        ),
        (
            "DECLARE x int; BEGIN EXECUTE 'SELECT $1 + 1' USING 4 INTO STRICT x; RAISE NOTICE '%', x; END",
            "5",
        ),
        (
            "DECLARE r record; BEGIN EXECUTE 'SELECT * FROM ' || quote_ident('t') || ' WHERE id = ' || 1 INTO r; RAISE NOTICE '%', r.name; END",
            "a",
        ),
        (
            "DECLARE x int; BEGIN EXECUTE 'SELECT 1; SELECT 2' INTO x; RAISE NOTICE '%', x; END",
            "2",
        ),
        (
            "DECLARE x int; BEGIN EXECUTE 'SELECT id FROM t' INTO x; RAISE NOTICE '%', x; END",
            "1",
        ),
        (
            "DECLARE x int; BEGIN EXECUTE 'SELECT id FROM t' INTO STRICT x; END",
            "P0003: query returned more than one row",
        ),
        (
            "DECLARE x int; BEGIN EXECUTE 'SELECT id FROM t WHERE false' INTO STRICT x; END",
            "P0002: query returned no rows",
        ),
        (
            "DECLARE x int; BEGIN EXECUTE 'UPDATE t SET id = id' INTO x; END",
            "42601: INTO used with a command that cannot return data",
        ),
        // Unlike without EXECUTE, all rows count.
        (
            "DECLARE x int; n int; BEGIN EXECUTE 'UPDATE t SET name = $1 RETURNING id' INTO x USING 'z'; GET DIAGNOSTICS n = ROW_COUNT; RAISE NOTICE '%', n; END",
            "2",
        ),
        (
            "DECLARE x int; n int; BEGIN EXECUTE 'SELECT id FROM t' INTO x; GET DIAGNOSTICS n = ROW_COUNT; RAISE NOTICE '%', n; END",
            "2",
        ),
        (
            "DECLARE r t; n int; x int; BEGIN SELECT * INTO r FROM t LIMIT 1; EXECUTE 'SELECT $1.id + coalesce($2, 1)' INTO x USING r, n; RAISE NOTICE '%', x; END",
            "2",
        ),
        // Its text does not see the variables.
        (
            "DECLARE x int; BEGIN EXECUTE 'SELECT x'; END",
            "42703: column \"x\" does not exist",
        ),
        (
            "BEGIN EXECUTE NULL; END",
            "22004: query string argument of EXECUTE is null",
        ),
        (
            "BEGIN EXECUTE 'COMMIT'; END",
            "0A000: EXECUTE of transaction commands is not implemented",
        ),
        (
            "BEGIN EXECUTE 'SELECT 1; BEGIN'; END",
            "0A000: EXECUTE of transaction commands is not implemented",
        ),
        (
            "BEGIN COMMIT; END",
            "2D000: invalid transaction termination",
        ),
        (
            "BEGIN SAVEPOINT a; END",
            "0A000: unsupported transaction command in PL/pgSQL",
        ),
    ]);
}

// ---- Errors

#[test]
fn exceptions_undo_the_block() {
    let mut db = Db::new("CREATE TABLE t (id INT PRIMARY KEY, name TEXT NOT NULL)");
    let f = function(
        vec![input("a", "int"), input("b", "text")],
        "text",
        "
        DECLARE
            step text := 'start';
        BEGIN
            BEGIN
                INSERT INTO t VALUES (a + 100, 'undone if the next one fails');
                step := 'first';
                INSERT INTO t VALUES (a, b);
                RETURN 'new';
            EXCEPTION
                WHEN foreign_key_violation OR check_violation THEN
                    RETURN 'never';
                WHEN unique_violation THEN
                    -- Variables keep their values.
                    UPDATE t SET name = b WHERE id = a;
                    RETURN step || ' ' || SQLSTATE || ' ' || SQLERRM;
            END;
        END
        ",
    );
    assert_eq!(show(db.call(&f, vec![int(1), text("x")])), "new");
    assert_eq!(db.log, ["begin", "commit"]);
    run(&mut db.session, "DELETE FROM t WHERE id > 100");
    db.log.clear();
    assert_eq!(
        show(db.call(&f, vec![int(1), text("y")])),
        "first 23505 duplicate key value violates unique constraint \"t_pkey\""
    );
    assert_eq!(db.log, ["begin", "rollback"]);
    assert_eq!(q(&mut db.session, "SELECT * FROM t"), "1|y");
    // No handler fits. The subtransaction ends, and the error goes on.
    db.log.clear();
    let e = db.call(&f, vec![int(2), Value::Null]).unwrap_err();
    assert_eq!(e.sqlstate(), "23502");
    assert_eq!(e.fields().unwrap().column.as_deref(), Some("name"));
    assert_eq!(db.log, ["begin", "rollback"]);
}

#[test]
fn handlers() {
    check(&[
        ("BEGIN PERFORM 1 / 0; EXCEPTION WHEN division_by_zero THEN RAISE NOTICE '% %', SQLSTATE, SQLERRM; END", "22012 division by zero"),
        ("BEGIN PERFORM 1 / 0; EXCEPTION WHEN SQLSTATE '22012' THEN RAISE NOTICE 'a'; END", "a"),
        // A whole class.
        ("BEGIN PERFORM 1 / 0; EXCEPTION WHEN data_exception THEN RAISE NOTICE 'a'; END", "a"),
        // The first that fits.
        ("BEGIN RAISE EXCEPTION 'x'; EXCEPTION WHEN raise_exception THEN RAISE NOTICE 'a'; WHEN OTHERS THEN RAISE NOTICE 'b'; END", "a"),
        ("DECLARE a int; BEGIN SELECT 1 INTO STRICT a FROM t WHERE false; EXCEPTION WHEN no_data_found THEN RAISE NOTICE 'none'; WHEN too_many_rows THEN RAISE NOTICE 'many'; END", "none"),
        ("DECLARE a int; BEGIN SELECT 1 INTO STRICT a FROM t; EXCEPTION WHEN no_data_found THEN RAISE NOTICE 'none'; WHEN too_many_rows THEN RAISE NOTICE 'many'; END", "many"),
        // Loops can be left from a block with handlers.
        (
            "DECLARE n int := 0; BEGIN FOR i IN 1..5 LOOP BEGIN
                n := n + 1; CONTINUE WHEN i = 1; EXIT WHEN i = 4; PERFORM 1 / (i - 2);
            EXCEPTION WHEN OTHERS THEN RAISE NOTICE 'round %', i; END; END LOOP; RAISE NOTICE '%', n; END",
            "round 2\n4",
        ),
        // Errors in a handler or in a declaration are for the block around it.
        (
            "BEGIN BEGIN PERFORM 1 / 0; EXCEPTION WHEN OTHERS THEN RAISE EXCEPTION 'second'; WHEN raise_exception THEN RAISE NOTICE 'no'; END;
            EXCEPTION WHEN OTHERS THEN RAISE NOTICE 'outer %', SQLERRM; END",
            "outer second",
        ),
        ("BEGIN DECLARE x int := 1 / 0; BEGIN NULL; EXCEPTION WHEN OTHERS THEN RAISE NOTICE 'inner'; END; EXCEPTION WHEN OTHERS THEN RAISE NOTICE 'outer'; END", "outer"),
        // Each block with handlers undoes only itself.
        (
            "BEGIN BEGIN
                INSERT INTO t VALUES (10);
                BEGIN INSERT INTO t VALUES (11); PERFORM 1/0; EXCEPTION WHEN OTHERS THEN INSERT INTO t VALUES (12); END;
            END; RAISE NOTICE '%', (SELECT string_agg(id::text, ',' ORDER BY id) FROM t); END",
            "1,2,10,12",
        ),
        (
            "BEGIN BEGIN
                BEGIN INSERT INTO t VALUES (10); EXCEPTION WHEN OTHERS THEN NULL; END;
                INSERT INTO t VALUES (11); PERFORM 1/0;
            EXCEPTION WHEN OTHERS THEN NULL; END; RAISE NOTICE '%', (SELECT string_agg(id::text, ',' ORDER BY id) FROM t); END",
            "1,2",
        ),
        // After an inner handler is done, the outer error is back.
        (
            "BEGIN RAISE EXCEPTION 'one' USING ERRCODE = 'AB123'; EXCEPTION WHEN OTHERS THEN
                BEGIN PERFORM 1 / 0; EXCEPTION WHEN OTHERS THEN RAISE NOTICE '%', SQLSTATE; END;
                RAISE NOTICE '%', SQLSTATE; RAISE; END",
            "22012\nAB123\nAB123: one",
        ),
        // `OTHERS` leaves out two errors.
        ("BEGIN ASSERT false; EXCEPTION WHEN OTHERS THEN RAISE NOTICE 'a'; END", "P0004: assertion failed"),
        ("BEGIN ASSERT 1 = 2, 'no ' || 'way'; EXCEPTION WHEN assert_failure THEN RAISE NOTICE '%', SQLERRM; END", "no way"),
        ("BEGIN RAISE NOTICE '%', SQLERRM; END", "42703: column \"sqlerrm\" does not exist"),
        ("BEGIN RAISE; END", "0Z002: RAISE without parameters cannot be used outside an exception handler"),
        ("BEGIN NULL; EXCEPTION WHEN nope THEN NULL; END", "42704: unrecognized exception condition \"nope\""),
        ("BEGIN NULL; EXCEPTION WHEN SQLSTATE 'abc' THEN NULL; END", "42601: invalid SQLSTATE code at or near \"'abc'\""),
        ("BEGIN NULL; EXCEPTION END", "42601: syntax error at or near \"END\""),
    ]);
}

#[test]
fn raise() {
    check(&[
        (
            "BEGIN RAISE NOTICE '%% % % %', NULL, true, 1.50; END",
            "% <NULL> t 1.50",
        ),
        (
            "BEGIN RAISE NOTICE $$it's %$$, 'x'; RAISE INFO E'a\\tb'; END",
            "it's x\na\tb",
        ),
        ("BEGIN RAISE 'plain %', 1; END", "P0001: plain 1"),
        ("BEGIN RAISE 'x' USING ERRCODE = '00000'; END", "P0001: x"),
        (
            "BEGIN RAISE EXCEPTION 'x' USING ERRCODE = 'unique_violation'; END",
            "23505: x",
        ),
        (
            "BEGIN RAISE unique_violation; END",
            "23505: unique_violation",
        ),
        (
            "BEGIN RAISE unique_violation USING MESSAGE = 'dup ' || 1; END",
            "23505: dup 1",
        ),
        ("BEGIN RAISE SQLSTATE '22012'; END", "22012: 22012"),
        ("BEGIN RAISE EXCEPTION USING MESSAGE = 'm'; END", "P0001: m"),
        (
            "BEGIN RAISE WARNING USING ERRCODE = 'unique_violation'; END",
            "unique_violation",
        ),
        (
            "BEGIN RAISE EXCEPTION 'x' USING ERRCODE = 'nope'; END",
            "42704: unrecognized exception condition \"nope\"",
        ),
        (
            "BEGIN RAISE EXCEPTION 'x' USING ERRCODE = NULL; END",
            "22004: RAISE statement option cannot be null",
        ),
        (
            "BEGIN RAISE EXCEPTION 'x' USING MESSAGE = 'y'; END",
            "42601: RAISE option already specified: MESSAGE",
        ),
        (
            "BEGIN RAISE unique_violation USING ERRCODE = '23505'; END",
            "42601: RAISE option already specified: ERRCODE",
        ),
        (
            "BEGIN RAISE NOTICE 'a % b', 1, 2; END",
            "42601: too many parameters specified for RAISE",
        ),
        (
            "BEGIN RAISE NOTICE 'a % b %', 1; END",
            "42601: too few parameters specified for RAISE",
        ),
        (
            "BEGIN RAISE NOTICE 'x' USING NOPE = 1; END",
            "42601: unrecognized RAISE statement option at or near \"NOPE\"",
        ),
    ]);
}

#[test]
fn error_fields() {
    let mut db = Db::new("");
    db.run_do(
        "BEGIN
            RAISE WARNING 'careful' USING HINT = 'h';
            RAISE LOG 'l'; RAISE DEBUG 'd'; RAISE INFO 'i';
        END",
    );
    let seen: Vec<_> = db.notices.iter().map(|n| (n.severity, n.code)).collect();
    use Severity::*;
    assert_eq!(
        seen,
        [
            (Warning, "01000"),
            (Log, "00000"),
            (Debug, "00000"),
            (Info, "00000")
        ]
    );
    assert_eq!(db.notices[0].fields.hint.as_deref(), Some("h"));

    let f = function(
        vec![input("x", "int")],
        "int",
        "
        BEGIN
            RAISE EXCEPTION 'Nonexistent ID --> %', x
                USING HINT = 'Please check your user ID', ERRCODE = 'KV404', DETAIL = 'd',
                COLUMN = 'c', CONSTRAINT = 'k', TABLE = 't', SCHEMA = 's', DATATYPE = 'dt';
        END",
    );
    let e = db.call(&f, vec![int(7)]).unwrap_err();
    assert_eq!(show_error(&e), "KV404: Nonexistent ID --> 7");
    let fields = e.fields().unwrap();
    assert_eq!(fields.hint.as_deref(), Some("Please check your user ID"));
    assert_eq!(fields.detail.as_deref(), Some("d"));
    assert_eq!(fields.column.as_deref(), Some("c"));
    assert_eq!(fields.constraint.as_deref(), Some("k"));
    assert_eq!(fields.table.as_deref(), Some("t"));
    assert_eq!(fields.schema.as_deref(), Some("s"));
    let context = "PL/pgSQL function f(integer) line 3 at RAISE";
    assert_eq!(fields.context.as_deref(), Some(context));
}

#[test]
fn context_and_stacked_diagnostics() {
    let mut db = Db::new("");
    assert_eq!(
        db.run_do(
            "DECLARE a text; b text; c text; d text; e text; BEGIN
                RAISE EXCEPTION 'm' USING DETAIL = 'd';
            EXCEPTION WHEN OTHERS THEN
                GET STACKED DIAGNOSTICS a = RETURNED_SQLSTATE, b = MESSAGE_TEXT,
                    c = PG_EXCEPTION_DETAIL, d = PG_EXCEPTION_HINT, e = PG_EXCEPTION_CONTEXT;
                RAISE NOTICE '% % % [%] %', a, b, c, d, e;
            END"
        ),
        "P0001 m d [] PL/pgSQL function inline_code_block line 2 at RAISE"
    );
    assert_eq!(
        db.run_do("DECLARE a text; BEGIN GET STACKED DIAGNOSTICS a = MESSAGE_TEXT; END"),
        "0Z002: GET STACKED DIAGNOSTICS cannot be used outside an exception handler"
    );
    let context = |db: &mut Db, code: &str| {
        run(&mut db.session, "ROLLBACK; BEGIN");
        let result = parse_do_block(code).and_then(|f| db.call(&f, vec![]));
        result
            .unwrap_err()
            .fields()
            .unwrap()
            .context
            .clone()
            .unwrap()
    };
    // The innermost statement counts.
    assert_eq!(
        context(
            &mut db,
            "BEGIN\n IF true THEN\n PERFORM 1 / 0;\n END IF;\n END"
        ),
        "PL/pgSQL function inline_code_block line 3 at PERFORM"
    );
    assert_eq!(
        context(&mut db, "DECLARE\n x int := 1 / 0; BEGIN END"),
        "PL/pgSQL function inline_code_block line 2 during statement block local variable \
         initialization"
    );
    // An error that is thrown again keeps its place, and one that was handled leaves no trace.
    assert_eq!(
        context(
            &mut db,
            "BEGIN\n PERFORM 1 / 0;\n EXCEPTION WHEN OTHERS THEN\n RAISE; END"
        ),
        "PL/pgSQL function inline_code_block line 2 at PERFORM"
    );
    assert_eq!(
        context(
            &mut db,
            "BEGIN\n BEGIN PERFORM 1 / 0; EXCEPTION WHEN OTHERS THEN NULL; END;\n PERFORM 2 / 0;\n END"
        ),
        "PL/pgSQL function inline_code_block line 3 at PERFORM"
    );
    assert_eq!(
        context(&mut db, "BEGIN\n\n x := 1; END"),
        "compilation of PL/pgSQL function \"inline_code_block\" near line 3"
    );
}

#[test]
fn syntax_errors() {
    check(&[
        ("", "42601: syntax error at end of input"),
        ("BEGIN", "42601: syntax error at end of input"),
        ("BEGIN NULL END", "42601: syntax error at or near \"END\""),
        (
            "BEGIN END; SELECT 1;",
            "42601: syntax error at or near \"SELECT\"",
        ),
        (
            "BEGIN IF true RAISE NOTICE 'x'; END IF; END",
            "42601: missing \"THEN\" at end of SQL expression",
        ),
        (
            "BEGIN WHILE true; END",
            "42601: missing \"LOOP\" at end of SQL expression",
        ),
        ("BEGIN PERFORM (1; END", "42601: mismatched parentheses"),
        ("BEGIN PERFORM 1); END", "42601: mismatched parentheses"),
        ("BEGIN PERFORM 'x; END", "42601: unterminated quoted string"),
        (
            "BEGIN PERFORM $a$x; END",
            "42601: unterminated dollar-quoted string",
        ),
        ("BEGIN /* /* */ END", "42601: unterminated /* comment"),
        ("BEGIN ELSE END", "42601: syntax error at or near \"ELSE\""),
        (
            "BEGIN OPEN c; END",
            "0A000: cursors are not supported in PL/pgSQL",
        ),
    ]);
    // SQL is checked too, even if it would never run.
    for code in [
        "SELECT 1 FROM",
        "PERFORM 1 +",
        "x := 1 1",
        "NONSENSE 1",
        "INSERT t",
    ] {
        let code = format!("DECLARE x int; BEGIN IF false THEN {code}; END IF; END");
        assert_eq!(
            parse_do_block(&code).unwrap_err().sqlstate(),
            "42601",
            "{code}"
        );
    }
}

#[test]
fn types() {
    let scalar = |text: &str| match parse_type(text).unwrap() {
        TypeSpec::Scalar(ty) => ty,
        other => panic!("{text}: {other:?}"),
    };
    let array = |ty| DataType::Array(Box::new(ty));
    for (text, ty) in [
        ("int", DataType::Int4),
        ("BIGINT", DataType::Int8),
        ("text[]", array(DataType::Text)),
        ("int[][]", array(DataType::Int4)),
        ("timestamp without time zone", DataType::Timestamp),
        ("timestamptz(3)", DataType::Timestamptz),
        ("double precision", DataType::Float8),
        ("pg_catalog.jsonb", DataType::Jsonb),
        ("uuid", DataType::Uuid),
    ] {
        let parsed = scalar(text);
        assert_eq!((parsed.data_type, parsed.name), (ty, None), "{text}");
    }
    let numeric = scalar("numeric(10, 2)");
    assert_eq!((numeric.precision, numeric.scale), (Some(10), Some(2)));
    assert_eq!(scalar("varchar(12)").precision, Some(12));
    assert_eq!(scalar("mood").name.as_deref(), Some("mood"));
    assert_eq!(parse_type("record").unwrap(), TypeSpec::Record);
    let row = TypeSpec::RowOf {
        schema: Some("s".into()),
        table: "Tab".into(),
    };
    assert_eq!(parse_type("s.\"Tab\"%ROWTYPE").unwrap(), row);
    let column = TypeSpec::ColumnOf {
        schema: None,
        table: "t".into(),
        column: "c".into(),
        array: true,
    };
    assert_eq!(parse_type("t.c%TYPE[]").unwrap(), column);
    for bad in [
        "",
        "int,",
        "t%",
        "t%NOPE",
        ".t%ROWTYPE",
        "a.b.c.d%TYPE",
        "int) , (1",
    ] {
        assert!(parse_type(bad).is_err(), "{bad}");
    }
}

#[test]
fn enums() {
    let mut db = Db::new("CREATE TYPE mood AS ENUM ('sad', 'ok'); CREATE TABLE p (m mood)");
    let code = |v: &str| {
        format!("DECLARE m mood := '{v}'; BEGIN INSERT INTO p VALUES (m); RAISE NOTICE '%', m; END")
    };
    assert_eq!(db.run_do(&code("ok")), "ok");
    assert!(db.run_do(&code("great")).starts_with("22P02"));
}

// ---- Limits

#[test]
fn endless_loops_fail() {
    let mut db = Db::new("");
    let limits = Limits {
        max_steps: 1_000,
        max_depth: 3,
        ..Limits::default()
    };
    for code in [
        "BEGIN LOOP END LOOP; END",
        "BEGIN LOOP NULL; END LOOP; END",
        "BEGIN WHILE true LOOP CONTINUE; END LOOP; END",
        "BEGIN FOR i IN 1..2000000000 LOOP END LOOP; END",
        // No handler can go on after this.
        "BEGIN LOOP BEGIN LOOP NULL; END LOOP; EXCEPTION WHEN OTHERS THEN NULL; END; END LOOP; END",
        "BEGIN BEGIN LOOP NULL; END LOOP; EXCEPTION WHEN OTHERS THEN END; END",
        "BEGIN LOOP NULL; END LOOP; EXCEPTION WHEN program_limit_exceeded THEN END",
    ] {
        let budget = Budget::new(limits);
        let f = parse_do_block(code).unwrap();
        let e = f.call(&mut db, vec![], &budget).unwrap_err();
        assert_eq!(
            show_error(&e),
            "54000: PL/pgSQL statement limit exceeded (1000 steps)"
        );
        assert!(e.fields().unwrap().hint.is_some());
        assert!(budget.is_used_up());
        assert_eq!(db.open, 0);
    }
    // Calls with the same budget are limited together.
    let budget = Budget::new(limits);
    let f = parse_do_block("BEGIN FOR i IN 1..200 LOOP NULL; END LOOP; END").unwrap();
    assert!(f.call(&mut db, vec![], &budget).is_ok());
    assert_eq!(budget.steps(), 402);
    assert!(f.call(&mut db, vec![], &budget).is_ok());
    assert!(f.call(&mut db, vec![], &budget).is_err());
    // Triggers that fire one after the other are not.
    budget.restart_if_idle();
    assert!(f.call(&mut db, vec![], &budget).is_ok());
}

#[test]
fn a_cancelled_statement_stops() {
    let mut db = Db::new("");
    db.cancel_at = Some(3);
    assert_eq!(
        db.run_do("BEGIN LOOP NULL; END LOOP; EXCEPTION WHEN OTHERS THEN RAISE NOTICE 'no'; END"),
        "57014: canceling statement due to user request"
    );
    assert_eq!(db.log, ["begin", "rollback"]);
}

/// Calls the function again for every command, and fails with an error of its choice.
struct Recursive {
    function: Arc<Function>,
    budget: Budget,
    depth: usize,
    deepest: usize,
}

impl PlPgSqlHost for Recursive {
    fn eval(&mut self, _: &Expr, _: &Params) -> SqlResult<Value> {
        Ok(Value::Bool(true))
    }

    fn execute(&mut self, _: &Statement, _: &Params, _: Option<usize>) -> SqlResult<QueryResult> {
        self.depth += 1;
        self.deepest = self.deepest.max(self.depth);
        let (function, budget) = (self.function.clone(), self.budget.clone());
        let result = function.call(self, vec![], &budget);
        self.depth -= 1;
        result.map(|_| QueryResult::empty("SELECT 0"))
    }

    fn table_columns(&mut self, _: Option<&str>, _: &str) -> SqlResult<Option<Arc<[ColumnInfo]>>> {
        Ok(None)
    }

    fn begin_subtransaction(&mut self) -> SqlResult<()> {
        Ok(())
    }

    fn commit_subtransaction(&mut self) -> SqlResult<()> {
        Ok(())
    }

    fn rollback_subtransaction(&mut self) -> SqlResult<()> {
        Ok(())
    }

    fn notice(&mut self, _: Notice) {}

    fn check_interrupt(&mut self) -> SqlResult<()> {
        Ok(())
    }
}

#[test]
fn endless_recursion_fails() {
    let recurse = |body: &str| {
        let mut host = Recursive {
            function: Arc::new(function(vec![], "void", body)),
            budget: Budget::new(Limits {
                max_steps: 10_000,
                max_depth: 16,
                ..Limits::default()
            }),
            depth: 0,
            deepest: 0,
        };
        let (function, budget) = (host.function.clone(), host.budget.clone());
        let result = function.call(&mut host, vec![], &budget);
        assert_eq!(host.deepest, 16);
        show(result)
    };
    let message = "54001: PL/pgSQL functions are nested too deeply (limit 16)";
    assert_eq!(recurse("BEGIN PERFORM f(); END"), message);
    // This error can be handled, but trying again and again ends too.
    assert_eq!(
        recurse("BEGIN PERFORM f(); EXCEPTION WHEN OTHERS THEN NULL; END"),
        "void"
    );
    assert!(
        recurse(
            "BEGIN LOOP BEGIN PERFORM f(); EXCEPTION WHEN OTHERS THEN NULL; END; END LOOP; END"
        )
        .starts_with("54000")
    );
}

#[test]
fn calls_and_declarations_are_steps() {
    // Otherwise, recursion in declarations would never end.
    let f = parse_do_block("DECLARE a int := 1; b int; BEGIN NULL; END").unwrap();
    let budget = Budget::default();
    f.call(&mut Db::new(""), vec![], &budget).unwrap();
    assert_eq!(budget.steps(), 4);
}

#[test]
fn recursion_in_nested_code_does_not_overflow_the_stack() {
    let body = format!(
        "BEGIN {} PERFORM f(); {} END",
        "IF true THEN ".repeat(40),
        "END IF; ".repeat(40)
    );
    let budget = Budget::default();
    let mut host = Recursive {
        function: Arc::new(function(vec![], "void", &body)),
        budget: budget.clone(),
        depth: 0,
        deepest: 0,
    };
    let function = host.function.clone();
    let e = function.call(&mut host, vec![], &budget).unwrap_err();
    assert!(show_error(&e).starts_with("54001: PL/pgSQL statements are nested too deeply"));
}

#[test]
fn deeply_nested_code_does_not_overflow_the_stack() {
    let mut db = Db::new("");
    for (open, close) in [
        ("BEGIN ", "END; "),
        ("IF true THEN ", "END IF; "),
        ("LOOP EXIT; ", "END LOOP; "),
        ("CASE WHEN true THEN ", "END CASE; "),
        ("BEGIN ", "EXCEPTION WHEN OTHERS THEN NULL; END; "),
    ] {
        let nested = |n: usize| format!("BEGIN {} NULL; {} END", open.repeat(n), close.repeat(n));
        assert_eq!(db.run_do(&nested(45)), "");
        assert_eq!(
            parse_do_block(&nested(5_000)).unwrap_err().sqlstate(),
            "54001"
        );
    }
}

#[test]
fn simple_statements_need_no_sql() {
    let mut db = Db::new("");
    db.run_do("DECLARE a int := 1; b int; r record; BEGIN b := a; IF FOUND THEN NULL; END IF; END");
    assert_eq!(db.executed, 0);
}

#[test]
fn garbage_never_panics() {
    use rand::{Rng, SeedableRng};
    let words = [
        "BEGIN",
        "END",
        "END IF",
        "END LOOP",
        ";",
        ";",
        "IF",
        "THEN",
        "ELSE",
        "LOOP",
        "WHILE",
        "FOR",
        "x",
        "IN",
        "1",
        "..",
        "SELECT",
        "INTO",
        "r",
        ".",
        "a",
        ":=",
        "=",
        "(",
        ")",
        "[",
        "]",
        "CASE",
        "WHEN",
        "EXCEPTION",
        "OTHERS",
        "RAISE",
        "NOTICE",
        "'%'",
        ",",
        "DECLARE",
        "int",
        "record",
        "RETURN",
        "EXECUTE",
        "USING",
        "<<",
        "l",
        ">>",
        "EXIT",
        "$1",
        "%",
        "TYPE",
        "FOREACH",
        "ARRAY",
        "NULL",
        "PERFORM",
        "é",
        "\"",
        "'",
        "$$",
        "/*",
        "--\n",
        "+",
        "-",
        "#",
    ];
    let mut rng = rand::rngs::StdRng::seed_from_u64(7);
    let mut parsed = 0;
    for _ in 0..20_000 {
        let len = rng.random_range(1..12);
        let mut code = String::from("DECLARE x int; r record; BEGIN ");
        for _ in 0..len {
            code.push_str(words[rng.random_range(0..words.len())]);
            code.push(' ');
        }
        code.push_str("; END");
        parsed += usize::from(parse_do_block(&code).is_ok());
    }
    assert!(parsed > 0);
}
