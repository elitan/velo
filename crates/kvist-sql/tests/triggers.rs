//! `CREATE TRIGGER`, and what triggers do to the statements that fire them.

mod common;

use common::{code, run, sess, store};
use kvist_sql::{Session, SqlError, Value};
use kvist_store::KvistStore;

fn session() -> (KvistStore, Session) {
    let st = store();
    let s = sess(&st);
    (st, s)
}

#[track_caller]
fn fail(s: &mut Session, sql: &str) -> SqlError {
    match s.execute_sql(sql) {
        Ok(_) => panic!("no error: {sql}"),
        Err(e) => e,
    }
}

/// Rows as `a|b`, one per line.
#[track_caller]
fn q(s: &mut Session, sql: &str) -> String {
    let results = s.execute_sql(sql).unwrap_or_else(|e| panic!("{e}\n{sql}"));
    let text = |v: &Value| {
        if v.is_null() {
            "~".into()
        } else {
            v.to_pg_text()
        }
    };
    let rows = &results.last().unwrap().rows;
    let rows = rows
        .iter()
        .map(|r| r.iter().map(text).collect::<Vec<_>>().join("|"));
    rows.collect::<Vec<_>>().join("\n")
}

#[track_caller]
fn tag(s: &mut Session, sql: &str) -> String {
    let results = s.execute_sql(sql).unwrap_or_else(|e| panic!("{e}\n{sql}"));
    results.last().unwrap().command_tag.clone()
}

/// A trigger function that notes in `log` when it runs, and goes on with the row.
const LOG: &str = "
    CREATE TABLE log (id serial PRIMARY KEY, line text);
    CREATE FUNCTION note() RETURNS trigger LANGUAGE plpgsql AS $$
    BEGIN
      INSERT INTO log (line) VALUES (
        TG_NAME || ' ' || TG_WHEN || ' ' || TG_OP || ' ' || TG_LEVEL || ' ' || TG_TABLE_NAME);
      IF TG_OP = 'DELETE' THEN RETURN OLD; END IF;
      RETURN NEW;
    END $$;";

const LINES: &str = "SELECT line FROM log ORDER BY id";

#[test]
fn before_update_changes_the_row_in_order_of_names() {
    let (_d, mut s) = session();
    run(
        &mut s,
        "CREATE TABLE t (id int PRIMARY KEY, v text, updated_at timestamptz);
         CREATE FUNCTION touch() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN NEW.updated_at := now(); RETURN NEW; END $$;
         CREATE FUNCTION add_arg() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN NEW.v := NEW.v || TG_ARGV[0]; RETURN NEW; END $$;
         CREATE TRIGGER touch BEFORE UPDATE ON t FOR EACH ROW EXECUTE FUNCTION touch();
         CREATE TRIGGER b_second BEFORE UPDATE ON t FOR EACH ROW EXECUTE FUNCTION add_arg('b');
         CREATE TRIGGER a_first BEFORE UPDATE ON t FOR EACH ROW EXECUTE PROCEDURE add_arg('a');
         CREATE TRIGGER c_third BEFORE UPDATE ON t FOR EACH ROW EXECUTE FUNCTION add_arg('c');
         INSERT INTO t VALUES (1, 'x'), (2, 'y');",
    );
    assert_eq!(q(&mut s, "SELECT * FROM t"), "1|x|~\n2|y|~");
    let sql = "UPDATE t SET v = v || '-' WHERE id = 1 RETURNING v, updated_at = now()";
    assert_eq!(q(&mut s, sql), "x-abc|t");
    let sql = "SELECT id, v, updated_at IS NOT NULL FROM t ORDER BY id";
    assert_eq!(q(&mut s, sql), "1|x-abc|t\n2|y|f");
    run(&mut s, "DROP TRIGGER a_first ON t");
    assert_eq!(
        q(&mut s, "UPDATE t SET v = '' WHERE id = 2 RETURNING v"),
        "bc"
    );
}

#[test]
fn null_skips_the_row() {
    let (_d, mut s) = session();
    run(&mut s, LOG);
    run(
        &mut s,
        "CREATE TABLE t (id int PRIMARY KEY, v int);
         CREATE FUNCTION no_odd() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
           IF TG_OP = 'DELETE' THEN
             IF OLD.id % 2 = 1 THEN RETURN NULL; END IF;
             RETURN OLD;
           END IF;
           IF NEW.id % 2 = 1 THEN RETURN NULL; END IF;
           RETURN NEW;
         END $$;
         INSERT INTO t VALUES (1, 0), (3, 0);
         CREATE TRIGGER skip BEFORE INSERT OR UPDATE OR DELETE ON t
           FOR EACH ROW EXECUTE FUNCTION no_odd();
         CREATE TRIGGER later AFTER INSERT OR UPDATE OR DELETE ON t
           FOR EACH ROW EXECUTE FUNCTION note();
         CREATE FUNCTION counts() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
           INSERT INTO log (line) SELECT 'rows ' || count(*) FROM changed;
           RETURN NULL;
         END $$;
         CREATE TRIGGER tables AFTER INSERT ON t REFERENCING NEW TABLE AS changed
           FOR EACH STATEMENT EXECUTE FUNCTION counts();",
    );
    let sql = "INSERT INTO t VALUES (5, 0), (6, 0), (7, 0) RETURNING id";
    assert_eq!(q(&mut s, sql), "6");
    assert_eq!(tag(&mut s, "INSERT INTO t VALUES (9, 0)"), "INSERT 0 0");
    assert_eq!(tag(&mut s, "UPDATE t SET v = 1"), "UPDATE 1");
    assert_eq!(q(&mut s, "DELETE FROM t RETURNING id, v"), "6|1");
    assert_eq!(q(&mut s, "SELECT * FROM t ORDER BY id"), "1|0\n3|0");
    assert_eq!(
        q(&mut s, LINES),
        "later AFTER INSERT ROW t\nrows 1\nrows 0\nlater AFTER UPDATE ROW t\nlater AFTER DELETE ROW t"
    );
}

#[test]
fn constraints_see_the_final_row() {
    let (_d, mut s) = session();
    run(
        &mut s,
        "CREATE TABLE parent (id int PRIMARY KEY);
         INSERT INTO parent VALUES (1);
         CREATE TABLE t (
           id int PRIMARY KEY, price int NOT NULL CHECK (price < 1000), code text UNIQUE,
           parent int REFERENCES parent,
           total int GENERATED ALWAYS AS (price * 2) STORED);
         CREATE FUNCTION fix() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
           NEW.price := coalesce(NEW.price, 5) + 1;
           NEW.code := lower(NEW.code);
           IF NEW.parent = 7 THEN NEW.parent := 1; END IF;
           RETURN NEW;
         END $$;
         CREATE TRIGGER fix BEFORE INSERT OR UPDATE ON t FOR EACH ROW EXECUTE FUNCTION fix();",
    );
    let sql = "INSERT INTO t (id, price, code, parent) VALUES (1, NULL, 'A', 7) RETURNING *";
    assert_eq!(q(&mut s, sql), "1|6|a|1|12");
    assert_eq!(
        q(&mut s, "UPDATE t SET price = 10 RETURNING price, total"),
        "11|22"
    );
    assert_eq!(code(&mut s, "UPDATE t SET price = 999"), "23514");
    let sql = "INSERT INTO t (id, price, code) VALUES (2, 1, 'A')";
    assert_eq!(code(&mut s, sql), "23505");
    assert_eq!(code(&mut s, "UPDATE t SET parent = 8"), "23503");
    assert_eq!(q(&mut s, "SELECT * FROM t"), "1|11|a|1|22");
    assert_eq!(q(&mut s, "SELECT id FROM t WHERE code = 'a'"), "1");
}

#[test]
fn update_of_and_when() {
    let (_d, mut s) = session();
    run(&mut s, LOG);
    run(
        &mut s,
        "CREATE TABLE t (id int PRIMARY KEY, a int, b int, g int GENERATED ALWAYS AS (b + 1) STORED);
         INSERT INTO t VALUES (1, 1, 1), (2, 2, 2);
         CREATE TRIGGER of_a AFTER UPDATE OF a ON t FOR EACH ROW EXECUTE FUNCTION note();
         CREATE TRIGGER of_g AFTER UPDATE OF g ON t FOR EACH ROW EXECUTE FUNCTION note();
         CREATE TRIGGER when_a AFTER UPDATE ON t FOR EACH ROW
           WHEN (OLD.a IS DISTINCT FROM NEW.a) EXECUTE FUNCTION note();
         CREATE TRIGGER when_row AFTER UPDATE ON t FOR EACH ROW
           WHEN (OLD.* IS DISTINCT FROM NEW.*) EXECUTE FUNCTION note();
         UPDATE t SET a = a;",
    );
    let lines = |s: &mut Session| {
        let lines = q(s, "SELECT split_part(line, ' ', 1) FROM log ORDER BY id");
        run(s, "TRUNCATE log");
        lines.replace('\n', " ")
    };
    assert_eq!(lines(&mut s), "of_a of_a");
    run(&mut s, "UPDATE t SET a = 5 WHERE id = 1");
    assert_eq!(lines(&mut s), "of_a when_a when_row");
    run(&mut s, "UPDATE t SET b = 7 WHERE id = 1");
    assert_eq!(lines(&mut s), "of_g when_row");
    run(
        &mut s,
        "ALTER TABLE t RENAME COLUMN a TO c; UPDATE t SET c = 6 WHERE id = 1",
    );
    assert_eq!(lines(&mut s), "of_a when_a when_row");
}

#[test]
fn after_triggers_write_to_other_tables() {
    let (_d, mut s) = session();
    run(&mut s, LOG);
    run(
        &mut s,
        "CREATE TABLE t (id int PRIMARY KEY, body text);
         CREATE TABLE search (id int PRIMARY KEY, words tsvector);
         CREATE FUNCTION index_it() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
           IF TG_OP <> 'INSERT' THEN DELETE FROM search WHERE id = OLD.id; END IF;
           IF TG_OP <> 'DELETE' THEN
             INSERT INTO search VALUES (NEW.id, to_tsvector('simple', NEW.body));
             PERFORM 1 FROM t WHERE id = NEW.id AND body = NEW.body;
             IF NOT FOUND THEN RAISE EXCEPTION 'the row is not there yet'; END IF;
           END IF;
           RETURN NULL;
         END $$;
         CREATE TRIGGER sync AFTER INSERT OR UPDATE OR DELETE ON t
           FOR EACH ROW EXECUTE FUNCTION index_it();
         CREATE TRIGGER cascaded BEFORE INSERT OR DELETE ON search
           FOR EACH ROW EXECUTE FUNCTION note();
         INSERT INTO t VALUES (1, 'red fox'), (2, 'blue bird');
         UPDATE t SET body = 'green fox' WHERE id = 1;
         DELETE FROM t WHERE id = 2;",
    );
    let sql = "SELECT id FROM search WHERE words @@ to_tsquery('simple', 'green')";
    assert_eq!(q(&mut s, sql), "1");
    assert_eq!(q(&mut s, "SELECT count(*) FROM search"), "1");
    let sql = "SELECT string_agg(split_part(line, ' ', 3), ' ' ORDER BY id) FROM log";
    assert_eq!(q(&mut s, sql), "INSERT INSERT DELETE INSERT DELETE");
}

#[test]
fn endless_recursion_is_an_error() {
    let (_d, mut s) = session();
    run(
        &mut s,
        "CREATE TABLE t (id int);
         CREATE FUNCTION again() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN INSERT INTO t VALUES (NEW.id + 1); RETURN NEW; END $$;
         CREATE TRIGGER again AFTER INSERT ON t FOR EACH ROW EXECUTE FUNCTION again();",
    );
    assert_eq!(code(&mut s, "INSERT INTO t VALUES (1)"), "54001");
    assert_eq!(q(&mut s, "SELECT count(*) FROM t"), "0");
    // With an end, it is fine.
    run(
        &mut s,
        "CREATE OR REPLACE TRIGGER again AFTER INSERT ON t FOR EACH ROW
           WHEN (NEW.id < 4 AND pg_trigger_depth() < 10) EXECUTE FUNCTION again();
         INSERT INTO t VALUES (1)",
    );
    assert_eq!(
        q(
            &mut s,
            "SELECT string_agg(id::text, ',' ORDER BY id) FROM t"
        ),
        "1,2,3,4"
    );
    assert_eq!(q(&mut s, "SELECT pg_trigger_depth()"), "0");
}

#[test]
fn transition_tables() {
    let (_d, mut s) = session();
    run(
        &mut s,
        "CREATE TABLE t (id int PRIMARY KEY, v int);
         CREATE TABLE log (id serial, line text);
         INSERT INTO t VALUES (1, 10), (2, 20), (3, 30);
         CREATE FUNCTION compare() RETURNS trigger LANGUAGE plpgsql AS $$
         DECLARE r record; n int;
         BEGIN
           SELECT count(*) INTO n FROM old_rows;
           INSERT INTO log (line) VALUES ('n=' || n);
           INSERT INTO log (line)
             SELECT o.id || ':' || o.v || '->' || n.v FROM old_rows o JOIN new_rows n USING (id)
             WHERE n.v > (SELECT min(v) FROM new_rows) ORDER BY o.id;
           FOR r IN SELECT * FROM new_rows ORDER BY id LOOP
             n := n + r.v;
           END LOOP;
           INSERT INTO log (line) VALUES ('sum=' || n);
           RETURN NULL;
         END $$;
         CREATE TRIGGER compare AFTER UPDATE ON t
           REFERENCING OLD TABLE AS old_rows NEW TABLE AS new_rows
           FOR EACH STATEMENT EXECUTE FUNCTION compare();
         UPDATE t SET v = v + 1 WHERE id > 1;
         UPDATE t SET v = 0 WHERE id = 99;",
    );
    assert_eq!(q(&mut s, LINES), "n=2\n3:30->31\nsum=54\nn=0\nsum=0");
    // They are gone afterwards.
    assert_eq!(code(&mut s, "SELECT * FROM new_rows"), "42P01");
    run(
        &mut s,
        "TRUNCATE log;
         CREATE FUNCTION removed() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
           INSERT INTO log (line) SELECT TG_OP || ' ' || o.id || ' of ' || (SELECT count(*) FROM o)
             FROM o WHERE id = OLD.id;
           RETURN NULL;
         END $$;
         CREATE TRIGGER removed AFTER DELETE ON t REFERENCING OLD TABLE o
           FOR EACH ROW EXECUTE FUNCTION removed();
         DELETE FROM t WHERE id < 3",
    );
    assert_eq!(q(&mut s, LINES), "DELETE 1 of 2\nDELETE 2 of 2");
}

#[test]
fn statement_triggers() {
    let (_d, mut s) = session();
    run(&mut s, LOG);
    run(
        &mut s,
        "CREATE TABLE t (id int PRIMARY KEY, v int);
         CREATE TRIGGER a_before BEFORE INSERT OR UPDATE OR DELETE OR TRUNCATE ON t
           FOR EACH STATEMENT EXECUTE FUNCTION note();
         CREATE TRIGGER b_after AFTER INSERT OR UPDATE OR DELETE OR TRUNCATE ON t
           EXECUTE FUNCTION note();
         INSERT INTO t VALUES (1), (2);
         UPDATE t SET v = 1 WHERE false;
         DELETE FROM t WHERE false;
         TRUNCATE t;",
    );
    let sql = "SELECT string_agg(split_part(line, ' ', 2) || ' ' || split_part(line, ' ', 3), ', '
               ORDER BY id) FROM log";
    assert_eq!(
        q(&mut s, sql),
        "BEFORE INSERT, AFTER INSERT, BEFORE UPDATE, AFTER UPDATE, BEFORE DELETE, AFTER DELETE, \
         BEFORE TRUNCATE, AFTER TRUNCATE"
    );
    assert_eq!(q(&mut s, "SELECT count(*) FROM t"), "0");
}

#[test]
fn instead_of_on_a_view() {
    let (_d, mut s) = session();
    run(
        &mut s,
        "CREATE TABLE t (id int PRIMARY KEY, name text, gone boolean DEFAULT false);
         INSERT INTO t VALUES (1, 'ann'), (2, 'bob'), (3, 'cy');
         CREATE VIEW live AS SELECT id, name FROM t WHERE NOT gone;",
    );
    assert_eq!(code(&mut s, "DELETE FROM live"), "55000");
    run(
        &mut s,
        "CREATE FUNCTION on_view() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
           IF TG_OP = 'DELETE' THEN
             IF OLD.id = 3 THEN RETURN NULL; END IF;
             UPDATE t SET gone = true WHERE id = OLD.id;
             RETURN OLD;
           ELSIF TG_OP = 'UPDATE' THEN
             UPDATE t SET name = NEW.name WHERE id = OLD.id;
           ELSE
             NEW.name := upper(NEW.name);
             INSERT INTO t (id, name) VALUES (NEW.id, NEW.name);
           END IF;
           RETURN NEW;
         END $$;
         CREATE TRIGGER v INSTEAD OF INSERT OR UPDATE OR DELETE ON live
           FOR EACH ROW EXECUTE FUNCTION on_view();",
    );
    assert_eq!(
        q(&mut s, "DELETE FROM live WHERE id <> 2 RETURNING name"),
        "ann"
    );
    assert_eq!(q(&mut s, "SELECT * FROM live ORDER BY id"), "2|bob\n3|cy");
    let sql = "INSERT INTO live (id, name) VALUES (4, 'dee') RETURNING *";
    assert_eq!(q(&mut s, sql), "4|DEE");
    let sql = "UPDATE live v SET name = v.name || x.n FROM (VALUES (4, '!')) AS x(id, n)
               WHERE v.id = x.id RETURNING v.name, x.n";
    assert_eq!(q(&mut s, sql), "DEE!|!");
    assert_eq!(
        tag(&mut s, "UPDATE live SET name = 'z' WHERE id = 1"),
        "UPDATE 0"
    );
    assert_eq!(
        q(&mut s, "SELECT name, gone FROM t ORDER BY id"),
        "ann|t\nbob|f\ncy|f\nDEE!|f"
    );
    run(
        &mut s,
        "CREATE OR REPLACE VIEW live AS SELECT id, name FROM t",
    );
    assert_eq!(q(&mut s, "SELECT count(*) FROM pg_trigger"), "1");
    run(&mut s, "DROP VIEW live");
    assert_eq!(q(&mut s, "SELECT count(*) FROM pg_trigger"), "0");
}

#[test]
fn errors_undo_the_whole_statement() {
    let (_d, mut s) = session();
    run(&mut s, LOG);
    run(
        &mut s,
        "CREATE TABLE t (id int PRIMARY KEY, v int);
         INSERT INTO t VALUES (1, 1);
         CREATE FUNCTION check_it() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
           IF NEW.v = 3 THEN RAISE EXCEPTION 'no %', NEW.v USING ERRCODE = 'P0099'; END IF;
           RETURN NULL;
         END $$;
         CREATE TRIGGER a BEFORE INSERT OR UPDATE ON t FOR EACH ROW EXECUTE FUNCTION note();
         CREATE TRIGGER b AFTER INSERT OR UPDATE ON t FOR EACH ROW EXECUTE FUNCTION check_it();",
    );
    let bad = "INSERT INTO t VALUES (2, 2), (3, 3)";
    let e = fail(&mut s, bad);
    assert_eq!(
        (e.sqlstate(), e.to_string().contains("no 3")),
        ("P0099", true)
    );
    let state = "SELECT (SELECT count(*) FROM t), (SELECT count(*) FROM log)";
    assert_eq!(q(&mut s, state), "1|0");
    assert_eq!(code(&mut s, "UPDATE t SET v = 3"), "P0099");
    assert_eq!(q(&mut s, "SELECT v FROM t"), "1");
    // In a transaction, a savepoint gets back to the state before.
    run(&mut s, "BEGIN; INSERT INTO t VALUES (4, 4); SAVEPOINT p");
    fail(&mut s, bad);
    run(&mut s, "ROLLBACK TO p");
    assert_eq!(q(&mut s, state), "2|1");
    run(&mut s, "INSERT INTO t VALUES (5, 5); ROLLBACK TO p");
    assert_eq!(q(&mut s, state), "2|1");
    run(&mut s, "COMMIT");
    assert_eq!(q(&mut s, state), "2|1");
    // So does a handler in a function.
    run(
        &mut s,
        "CREATE FUNCTION attempt() RETURNS text LANGUAGE plpgsql AS $$
         BEGIN
           INSERT INTO t VALUES (6, 6), (7, 3);
           RETURN 'done';
         EXCEPTION WHEN OTHERS THEN RETURN SQLERRM;
         END $$;",
    );
    assert_eq!(q(&mut s, "SELECT attempt()"), "no 3");
    assert_eq!(q(&mut s, state), "2|1");
}

#[test]
fn on_conflict_do_update() {
    let (_d, mut s) = session();
    run(&mut s, LOG);
    run(
        &mut s,
        "CREATE TABLE t (id int PRIMARY KEY, v int);
         INSERT INTO t VALUES (1, 1);
         CREATE FUNCTION bump() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN NEW.v := NEW.v + 100; RETURN NEW; END $$;
         CREATE TRIGGER a BEFORE INSERT OR UPDATE ON t FOR EACH ROW EXECUTE FUNCTION note();
         CREATE TRIGGER b BEFORE INSERT ON t FOR EACH ROW EXECUTE FUNCTION bump();
         CREATE TRIGGER c AFTER INSERT OR UPDATE ON t FOR EACH ROW EXECUTE FUNCTION note();
         CREATE TRIGGER s AFTER INSERT OR UPDATE ON t EXECUTE FUNCTION note();",
    );
    let sql = "INSERT INTO t VALUES (1, 5), (2, 6)
               ON CONFLICT (id) DO UPDATE SET v = excluded.v + t.v RETURNING *";
    assert_eq!(q(&mut s, sql), "1|106\n2|106");
    let lines = "SELECT string_agg(split_part(line, ' ', 1) || split_part(line, ' ', 3), ' '
                 ORDER BY id) FROM log";
    assert_eq!(
        q(&mut s, lines),
        "aINSERT aUPDATE aINSERT cUPDATE cINSERT sUPDATE sINSERT"
    );
    run(
        &mut s,
        "TRUNCATE log; INSERT INTO t VALUES (1, 5) ON CONFLICT DO NOTHING",
    );
    assert_eq!(q(&mut s, lines), "aINSERT sINSERT");
    let twice = "INSERT INTO t VALUES (1, 5), (1, 6) ON CONFLICT (id) DO UPDATE SET v = 0";
    assert_eq!(code(&mut s, twice), "21000");
}

#[test]
fn triggers_see_the_rows_before() {
    let (_d, mut s) = session();
    run(
        &mut s,
        "CREATE TABLE t (id int, n int);
         CREATE FUNCTION number() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN SELECT count(*) INTO NEW.n FROM t; RETURN NEW; END $$;
         CREATE TRIGGER number BEFORE INSERT ON t FOR EACH ROW EXECUTE FUNCTION number();
         INSERT INTO t VALUES (1), (2), (3);",
    );
    assert_eq!(q(&mut s, "SELECT * FROM t ORDER BY id"), "1|0\n2|1\n3|2");
    // The statement itself does not see them.
    run(&mut s, "UPDATE t SET id = (SELECT max(id) FROM t) + id");
    assert_eq!(q(&mut s, "SELECT id FROM t ORDER BY id"), "4\n5\n6");
}

#[test]
fn a_trigger_may_not_change_what_the_statement_changes() {
    let (_d, mut s) = session();
    run(
        &mut s,
        "CREATE TABLE t (id int PRIMARY KEY, v int);
         INSERT INTO t VALUES (1, 1), (2, 2);
         CREATE FUNCTION meddle() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN UPDATE t SET v = 9 WHERE id = 2 AND v <> 9; RETURN NEW; END $$;
         CREATE TRIGGER meddle BEFORE UPDATE ON t FOR EACH ROW
           WHEN (pg_trigger_depth() = 0) EXECUTE FUNCTION meddle();",
    );
    assert_eq!(code(&mut s, "UPDATE t SET v = v + 1"), "27000");
    assert_eq!(q(&mut s, "SELECT * FROM t ORDER BY id"), "1|1\n2|2");
    run(&mut s, "UPDATE t SET v = v + 1 WHERE id = 1");
    assert_eq!(q(&mut s, "SELECT * FROM t ORDER BY id"), "1|2\n2|9");
}

#[test]
fn foreign_keys_fire_triggers() {
    let (_d, mut s) = session();
    run(&mut s, LOG);
    run(
        &mut s,
        "CREATE TABLE a (id int PRIMARY KEY);
         CREATE TABLE b (id int PRIMARY KEY, a int REFERENCES a ON DELETE CASCADE ON UPDATE CASCADE);
         CREATE TABLE c (id int PRIMARY KEY, b int REFERENCES b ON DELETE SET NULL, was int);
         INSERT INTO a VALUES (1), (2);
         INSERT INTO b VALUES (10, 1), (11, 1), (20, 2);
         INSERT INTO c VALUES (100, 10), (200, 20);
         CREATE FUNCTION keep() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN NEW.was := OLD.b; RETURN NEW; END $$;
         CREATE TRIGGER keep BEFORE UPDATE OF b ON c FOR EACH ROW EXECUTE FUNCTION keep();
         CREATE TRIGGER gone AFTER DELETE OR UPDATE ON b FOR EACH ROW EXECUTE FUNCTION note();
         DELETE FROM a WHERE id = 1;
         UPDATE a SET id = 3 WHERE id = 2;",
    );
    assert_eq!(q(&mut s, "SELECT * FROM b"), "20|3");
    assert_eq!(
        q(&mut s, "SELECT * FROM c ORDER BY id"),
        "100|~|10\n200|20|~"
    );
    assert_eq!(
        q(&mut s, LINES),
        "gone AFTER DELETE ROW b\ngone AFTER DELETE ROW b\ngone AFTER UPDATE ROW b"
    );
    // A foreign key of a row that a trigger writes is checked, too.
    run(
        &mut s,
        "CREATE FUNCTION lose() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN NEW.a := 99; RETURN NEW; END $$;
         CREATE TRIGGER lose BEFORE UPDATE ON b FOR EACH ROW EXECUTE FUNCTION lose();",
    );
    assert_eq!(code(&mut s, "UPDATE a SET id = 4 WHERE id = 3"), "23503");
    assert_eq!(q(&mut s, "SELECT * FROM a"), "3");
}

#[test]
fn with_queries_and_copy() {
    let (_d, mut s) = session();
    run(&mut s, LOG);
    run(
        &mut s,
        "CREATE TABLE t (id int PRIMARY KEY, v text);
         CREATE TRIGGER t AFTER INSERT ON t FOR EACH ROW EXECUTE FUNCTION note();
         CREATE FUNCTION up() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN NEW.v := upper(NEW.v); RETURN NEW; END $$;
         CREATE TRIGGER up BEFORE INSERT ON t FOR EACH ROW EXECUTE FUNCTION up();",
    );
    let sql = "WITH new AS (INSERT INTO t VALUES (1, 'a') RETURNING *) SELECT v FROM new";
    assert_eq!(q(&mut s, sql), "A");
    s.exec_copy_from_text("t", None, '\t', "2\tb\n3\tc\n")
        .unwrap();
    assert_eq!(q(&mut s, "SELECT * FROM t ORDER BY id"), "1|A\n2|B\n3|C");
    assert_eq!(q(&mut s, "SELECT count(*) FROM log"), "3");
    // A function in a query fires them as well.
    run(
        &mut s,
        "CREATE FUNCTION add(i int) RETURNS text LANGUAGE sql AS $$
           INSERT INTO t VALUES (i, 'x') RETURNING v $$",
    );
    assert_eq!(q(&mut s, "SELECT add(4), add(5)"), "X|X");
    assert_eq!(q(&mut s, "SELECT count(*) FROM log"), "5");
}

#[test]
fn catalog() {
    let (_d, mut s) = session();
    run(&mut s, LOG);
    run(
        &mut s,
        "CREATE TABLE t (id int PRIMARY KEY, \"Name\" text, v int);
         CREATE TRIGGER a BEFORE INSERT OR UPDATE OF v, \"Name\" ON t FOR EACH ROW
           WHEN (NEW.v > 0) EXECUTE FUNCTION note('x', 'it''s', 3);
         CREATE TRIGGER b AFTER UPDATE ON t REFERENCING NEW TABLE AS n OLD TABLE AS o
           FOR EACH STATEMENT EXECUTE FUNCTION note();
         CREATE VIEW vw AS SELECT * FROM t;
         CREATE TRIGGER c INSTEAD OF DELETE ON vw FOR EACH ROW EXECUTE FUNCTION note();",
    );
    let sql = "SELECT tgname, tgrelid::regclass, p.proname, tgtype, tgenabled, tgisinternal,
                 tgnargs, tgattr, encode(tgargs, 'escape'), tgoldtable, tgnewtable
               FROM pg_trigger t JOIN pg_proc p ON p.oid = t.tgfoid ORDER BY tgname";
    assert_eq!(
        q(&mut s, sql),
        "a|t|note|23|O|f|3|{3,2}|x\\000it's\\0003\\000|~|~\n\
         b|t|note|16|O|f|0|{}||o|n\n\
         c|vw|note|73|O|f|0|{}||~|~"
    );
    let sql = "SELECT pg_get_triggerdef(oid) FROM pg_trigger ORDER BY tgname";
    let definitions = q(&mut s, sql);
    assert_eq!(
        definitions,
        "CREATE TRIGGER a BEFORE INSERT OR UPDATE OF v, \"Name\" ON public.t FOR EACH ROW \
         WHEN ((new.v > 0)) EXECUTE FUNCTION note('x', 'it''s', '3')\n\
         CREATE TRIGGER b AFTER UPDATE ON public.t REFERENCING OLD TABLE AS o NEW TABLE AS n \
         FOR EACH STATEMENT EXECUTE FUNCTION note()\n\
         CREATE TRIGGER c INSTEAD OF DELETE ON public.vw FOR EACH ROW EXECUTE FUNCTION note()"
    );
    let sql = "SELECT pg_get_triggerdef(oid, true) FROM pg_trigger WHERE tgname = 'a'";
    assert!(q(&mut s, sql).contains(" ON t FOR EACH ROW WHEN (new.v > 0) EXECUTE"));
    assert_eq!(q(&mut s, "SELECT pg_get_triggerdef(1)"), "~");
    // The definitions make the same triggers again.
    run(
        &mut s,
        "DROP TRIGGER a ON t; DROP TRIGGER b ON t; DROP TRIGGER c ON vw",
    );
    run(&mut s, &definitions.replace('\n', ";\n"));
    let sql = "SELECT pg_get_triggerdef(oid) FROM pg_trigger ORDER BY tgname";
    assert_eq!(q(&mut s, sql), definitions);
    let sql = "SELECT relname FROM pg_class WHERE relhastriggers ORDER BY relname";
    assert_eq!(q(&mut s, sql), "t\nvw");
}

#[test]
fn drop_what_a_trigger_needs() {
    let (_d, mut s) = session();
    run(&mut s, LOG);
    run(
        &mut s,
        "CREATE TABLE t (id int PRIMARY KEY, v int, w int);
         CREATE TRIGGER a AFTER UPDATE OF v ON t FOR EACH ROW EXECUTE FUNCTION note();
         CREATE TRIGGER b AFTER UPDATE ON t FOR EACH ROW WHEN (NEW.w > 0) EXECUTE FUNCTION note();
         CREATE TRIGGER c AFTER DELETE ON t FOR EACH ROW EXECUTE FUNCTION note();",
    );
    assert_eq!(code(&mut s, "ALTER TABLE t DROP COLUMN v"), "2BP01");
    assert_eq!(
        code(&mut s, "ALTER TABLE t ALTER COLUMN w TYPE text"),
        "0A000"
    );
    let names = "SELECT string_agg(tgname, '' ORDER BY tgname) FROM pg_trigger";
    run(&mut s, "ALTER TABLE t DROP COLUMN w CASCADE");
    assert_eq!(q(&mut s, names), "ac");
    let e = fail(&mut s, "DROP FUNCTION note()");
    assert_eq!(e.sqlstate(), "2BP01");
    run(&mut s, "DROP FUNCTION note() CASCADE");
    assert_eq!(q(&mut s, names), "~");
    run(&mut s, "DELETE FROM t");
}

#[test]
fn definitions_that_make_no_sense() {
    let (_d, mut s) = session();
    run(&mut s, LOG);
    run(
        &mut s,
        "CREATE TABLE t (id int PRIMARY KEY, v int, g int GENERATED ALWAYS AS (v) STORED);
         CREATE VIEW vw AS SELECT * FROM t;
         CREATE FUNCTION one() RETURNS int LANGUAGE sql AS 'SELECT 1';
         CREATE TRIGGER x AFTER INSERT ON t EXECUTE FUNCTION note();",
    );
    let row = "FOR EACH ROW";
    let f = "EXECUTE FUNCTION note()";
    for (sql, expected) in [
        (
            "x BEFORE INSERT ON t EXECUTE FUNCTION note()".to_string(),
            "42710",
        ),
        (
            "y BEFORE INSERT ON t EXECUTE FUNCTION missing()".into(),
            "42883",
        ),
        (
            "y BEFORE INSERT ON t EXECUTE FUNCTION one()".into(),
            "42P17",
        ),
        (format!("y BEFORE INSERT ON missing {f}"), "42P01"),
        (format!("y BEFORE UPDATE OF nope ON t {f}"), "42703"),
        (format!("y BEFORE UPDATE OF v, v ON t {f}"), "42701"),
        (format!("y BEFORE INSERT OR INSERT ON t {f}"), "42601"),
        (format!("y INSTEAD OF INSERT ON t {row} {f}"), "42809"),
        (format!("y INSTEAD OF INSERT ON vw {f}"), "0A000"),
        (
            format!("y INSTEAD OF INSERT ON vw {row} WHEN (true) {f}"),
            "0A000",
        ),
        (format!("y BEFORE INSERT ON vw {row} {f}"), "42809"),
        (format!("y BEFORE TRUNCATE ON t {row} {f}"), "0A000"),
        (
            format!("y BEFORE UPDATE ON t REFERENCING NEW TABLE n {f}"),
            "42P17",
        ),
        (
            format!("y AFTER INSERT ON t REFERENCING OLD TABLE n {f}"),
            "42P17",
        ),
        (
            format!("y AFTER INSERT OR UPDATE ON t REFERENCING NEW TABLE n {f}"),
            "0A000",
        ),
        (
            format!("y AFTER UPDATE OF v ON t REFERENCING NEW TABLE n {f}"),
            "0A000",
        ),
        (
            format!("y AFTER INSERT ON t {row} WHEN (OLD.v = 1) {f}"),
            "42P17",
        ),
        (
            format!("y AFTER DELETE ON t {row} WHEN (NEW.v = 1) {f}"),
            "42P17",
        ),
        (format!("y AFTER INSERT ON t WHEN (NEW.v = 1) {f}"), "42P17"),
        (
            format!("y BEFORE INSERT ON t {row} WHEN (NEW.g = 1) {f}"),
            "42P17",
        ),
        (
            format!("y AFTER INSERT ON t {row} WHEN (NEW.nope = 1) {f}"),
            "42703",
        ),
        (
            format!("y AFTER INSERT ON t {row} WHEN (v = 1) {f}"),
            "42703",
        ),
        (
            format!("y AFTER INSERT ON t {row} WHEN (NEW.v) {f}"),
            "42804",
        ),
        (
            format!("y AFTER INSERT ON t {row} WHEN (NEW.v = (SELECT 1)) {f}"),
            "0A000",
        ),
    ] {
        assert_eq!(
            code(&mut s, &format!("CREATE TRIGGER {sql}")),
            expected,
            "{sql}"
        );
    }
    assert_eq!(code(&mut s, "DROP TRIGGER y ON t"), "42704");
    assert_eq!(code(&mut s, "DROP TRIGGER y ON missing"), "42P01");
    run(
        &mut s,
        "DROP TRIGGER IF EXISTS y ON t; DROP TRIGGER IF EXISTS y ON missing",
    );
    run(&mut s, "DROP TRIGGER x ON t CASCADE; DROP TABLE t CASCADE");
}

/// Two transactions change the same counter through triggers. The one that waits runs again.
#[test]
fn a_statement_that_runs_again_fires_only_once() {
    let (st, mut s) = session();
    run(
        &mut s,
        "CREATE TABLE t (id int PRIMARY KEY);
         CREATE TABLE total (id int PRIMARY KEY, n int);
         INSERT INTO total VALUES (1, 0);
         CREATE FUNCTION count_it() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN UPDATE total SET n = n + 1 WHERE id = 1; RETURN NEW; END $$;
         CREATE TRIGGER before BEFORE INSERT ON t FOR EACH ROW EXECUTE FUNCTION count_it();
         CREATE TRIGGER later AFTER INSERT ON t FOR EACH ROW EXECUTE FUNCTION count_it();",
    );
    let writers: Vec<_> = (0..4)
        .map(|w| {
            let mut s = sess(&st);
            std::thread::spawn(move || {
                for i in 0..10 {
                    let sql = format!("INSERT INTO t VALUES ({})", w * 100 + i);
                    match i % 2 {
                        0 => run(&mut s, &sql),
                        _ => run(&mut s, &format!("BEGIN; {sql}; COMMIT")),
                    }
                }
            })
        })
        .collect();
    writers.into_iter().for_each(|w| w.join().unwrap());
    let sql = "SELECT (SELECT count(*) FROM t), (SELECT n FROM total)";
    assert_eq!(q(&mut s, sql), "40|80");
}

#[test]
fn many_rows() {
    let (_st, mut s) = session();
    run(
        &mut s,
        "CREATE TABLE t (id int PRIMARY KEY, v int, w int);
         CREATE TABLE log (id int);
         CREATE FUNCTION set_w() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN NEW.w := NEW.v * 2; RETURN NEW; END $$;
         CREATE FUNCTION audit() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN INSERT INTO log VALUES (NEW.id); RETURN NULL; END $$;
         CREATE TRIGGER w BEFORE INSERT OR UPDATE ON t FOR EACH ROW EXECUTE FUNCTION set_w();
         CREATE TRIGGER z AFTER INSERT OR UPDATE ON t FOR EACH ROW EXECUTE FUNCTION audit();
         INSERT INTO t SELECT i, i FROM generate_series(1, 5000) AS g(i);
         UPDATE t SET v = v + 1;",
    );
    let sql = "SELECT sum(w), (SELECT count(*) FROM log) FROM t";
    assert_eq!(q(&mut s, sql), "25015000|10000");
}

#[test]
fn a_trigger_can_notify_and_change_settings() {
    let (_st, mut s) = session();
    run(
        &mut s,
        "CREATE TABLE t (id int PRIMARY KEY);
         CREATE FUNCTION tell() RETURNS trigger LANGUAGE plpgsql SET search_path = public AS $$
         BEGIN
           PERFORM set_config('app.last', NEW.id::text, false);
           NOTIFY jobs, 'new';
           RETURN NEW;
         END $$;
         CREATE TRIGGER tell AFTER INSERT ON t FOR EACH ROW EXECUTE FUNCTION tell();
         INSERT INTO t VALUES (7);",
    );
    assert_eq!(s.take_channel_actions().len(), 1);
    assert_eq!(q(&mut s, "SELECT current_setting('app.last')"), "7");
    assert_eq!(code(&mut s, "INSERT INTO t VALUES (8), (7)"), "23505");
    assert_eq!(s.take_channel_actions().len(), 0);
    assert_eq!(q(&mut s, "SELECT current_setting('app.last')"), "7");
}

#[test]
fn branches_have_their_own_triggers() {
    let (st, mut s) = session();
    run(
        &mut s,
        "CREATE TABLE t (id int PRIMARY KEY, v int);
         CREATE FUNCTION up() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN NEW.v := NEW.v + 1; RETURN NEW; END $$;
         CREATE TRIGGER up BEFORE INSERT ON t FOR EACH ROW EXECUTE FUNCTION up();",
    );
    st.create_branch("b", "main").unwrap();
    let mut b = Session::new(st, "b");
    run(&mut b, "DROP TRIGGER up ON t");
    assert_eq!(q(&mut b, "INSERT INTO t VALUES (1, 1) RETURNING v"), "1");
    assert_eq!(q(&mut s, "INSERT INTO t VALUES (1, 1) RETURNING v"), "2");
}

#[test]
fn a_trigger_that_waits_loses_no_update() {
    let (st, mut s) = session();
    run(
        &mut s,
        "CREATE TABLE t (id int PRIMARY KEY, v int, w int);
         CREATE INDEX ON t (v);
         CREATE TABLE total (id int PRIMARY KEY, n int);
         INSERT INTO t VALUES (1, 0, 0), (2, 0, 0);
         INSERT INTO total VALUES (1, 0);
         CREATE FUNCTION count_it() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN UPDATE total SET n = n + 1 WHERE id = 1; RETURN NEW; END $$;
         CREATE TRIGGER c BEFORE UPDATE ON t FOR EACH ROW EXECUTE FUNCTION count_it();",
    );
    let writers: Vec<_> = (0..4)
        .map(|w| {
            let mut s = sess(&st);
            std::thread::spawn(move || {
                for i in 0..10 {
                    let sql = match (w + i) % 3 {
                        0 => "UPDATE t SET v = v + 1 WHERE id = 1",
                        1 => "BEGIN; UPDATE t SET v = v + 1 WHERE id <= 1; COMMIT",
                        _ => {
                            "INSERT INTO t VALUES (1, 0, 0)
                             ON CONFLICT (id) DO UPDATE SET v = t.v + 1"
                        }
                    };
                    run(&mut s, sql);
                }
            })
        })
        .collect();
    writers.into_iter().for_each(|w| w.join().unwrap());
    let sql = "SELECT v, (SELECT n FROM total) FROM t WHERE id = 1";
    assert_eq!(q(&mut s, sql), "40|40");
    // The index has no entries of values that are gone.
    let sql = "SELECT v FROM t WHERE v > 0 ORDER BY v";
    assert_eq!(q(&mut s, sql), "40");
    assert_eq!(q(&mut s, "SELECT count(*) FROM t WHERE v = 1"), "0");
}

#[test]
fn conditions_on_enums() {
    let (_st, mut s) = session();
    run(&mut s, LOG);
    run(
        &mut s,
        "CREATE TYPE status AS ENUM ('open', 'done');
         CREATE TABLE t (id int PRIMARY KEY, status status);
         INSERT INTO t VALUES (1, 'open');
         CREATE TRIGGER d BEFORE UPDATE ON t FOR EACH ROW
           WHEN (NEW.status = 'done' AND OLD.status < 'done'::status) EXECUTE FUNCTION note();",
    );
    let sql = "CREATE TRIGGER e BEFORE UPDATE ON t FOR EACH ROW
               WHEN (NEW.status = 'typo') EXECUTE FUNCTION note()";
    assert_eq!(code(&mut s, sql), "22P02");
    run(
        &mut s,
        "ALTER TYPE status RENAME VALUE 'done' TO 'finished';
         ALTER TYPE status RENAME TO state;
         UPDATE t SET status = 'open';
         UPDATE t SET status = 'finished';",
    );
    assert_eq!(q(&mut s, LINES), "d BEFORE UPDATE ROW t");
}

#[test]
fn a_function_in_a_condition_is_needed() {
    let (_st, mut s) = session();
    run(&mut s, LOG);
    run(
        &mut s,
        "CREATE TABLE t (id int PRIMARY KEY);
         CREATE FUNCTION is_vip(int) RETURNS boolean LANGUAGE sql AS 'SELECT $1 > 1';
         CREATE TRIGGER v BEFORE INSERT ON t FOR EACH ROW
           WHEN (is_vip(NEW.id)) EXECUTE FUNCTION note();
         INSERT INTO t VALUES (1), (2);",
    );
    assert_eq!(q(&mut s, LINES), "v BEFORE INSERT ROW t");
    assert_eq!(code(&mut s, "DROP FUNCTION is_vip(int)"), "2BP01");
    run(
        &mut s,
        "DROP FUNCTION is_vip(int) CASCADE; INSERT INTO t VALUES (3)",
    );
    assert_eq!(q(&mut s, "SELECT count(*) FROM pg_trigger"), "0");
}

#[test]
fn transition_tables_are_only_for_their_trigger() {
    let (_st, mut s) = session();
    run(
        &mut s,
        "CREATE TABLE t (id int);
         CREATE TABLE log (n int);
         CREATE TABLE changed (id int);
         CREATE FUNCTION copy() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN INSERT INTO log SELECT count(*) FROM changed; RETURN NULL; END $$;
         CREATE FUNCTION seen() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN NEW.n := NEW.n * 10 + (SELECT count(*) FROM changed); RETURN NEW; END $$;
         CREATE TRIGGER a AFTER INSERT ON t REFERENCING NEW TABLE AS changed
           FOR EACH STATEMENT EXECUTE FUNCTION copy();
         CREATE TRIGGER b BEFORE INSERT ON log FOR EACH ROW EXECUTE FUNCTION seen();
         INSERT INTO t VALUES (1), (2);",
    );
    assert_eq!(q(&mut s, "SELECT n FROM log"), "20");
}

#[test]
fn a_table_comes_before_a_view_with_the_same_name() {
    let (_st, mut s) = session();
    run(&mut s, LOG);
    run(
        &mut s,
        "CREATE SCHEMA app; CREATE SCHEMA legacy;
         CREATE TABLE app.t (id int);
         CREATE VIEW legacy.t AS SELECT 1 AS id;
         SET search_path = app, legacy, public;
         CREATE TRIGGER a BEFORE INSERT ON t FOR EACH ROW EXECUTE FUNCTION note();
         INSERT INTO t VALUES (1);",
    );
    assert_eq!(q(&mut s, LINES), "a BEFORE INSERT ROW t");
}
