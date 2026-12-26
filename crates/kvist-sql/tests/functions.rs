//! `CREATE FUNCTION`, calls of such functions, `pg_proc`, and the helpers that functions often use.

mod common;

use std::sync::Arc;

use common::{code, parallel, q, run, sess, store};
use kvist_sql::plpgsql::{TriggerCall, TriggerEvent, TriggerLevel, TriggerTime};
use kvist_sql::{Session, Value};
use kvist_store::KvistStore;

/// A store with some people.
fn people() -> (KvistStore, Session) {
    let st = store();
    let mut s = sess(&st);
    run(
        &mut s,
        "CREATE TABLE people (id int PRIMARY KEY, name text NOT NULL, age int, tags text[]);
         INSERT INTO people VALUES
             (1, 'Ann', 30, '{a,b}'), (2, 'Bob', 17, '{}'), (3, 'Cid', NULL, NULL);
         CREATE TABLE log (id serial PRIMARY KEY, message text)",
    );
    (st, s)
}

fn message(s: &mut Session, sql: &str) -> String {
    s.execute_sql(sql).unwrap_err().to_string()
}

// ---- LANGUAGE sql

#[test]
fn sql_scalars() {
    let (_st, mut s) = people();
    run(
        &mut s,
        "CREATE FUNCTION twice(x int) RETURNS int LANGUAGE sql IMMUTABLE AS $$ SELECT x * 2 $$;
         CREATE FUNCTION unnamed(int, int) RETURNS int AS 'SELECT $1 - $2;' LANGUAGE sql;
         CREATE FUNCTION area(w int, h int DEFAULT 21) RETURNS int LANGUAGE sql
             AS $$ SELECT w * h $$;
         CREATE FUNCTION age_of(name text) RETURNS int STABLE LANGUAGE sql AS $$
             SELECT age FROM people WHERE people.name = $1
         $$;
         CREATE FUNCTION none() RETURNS int LANGUAGE sql AS 'SELECT id FROM people WHERE false'",
    );
    assert_eq!(q(&mut s, "SELECT twice(4), twice(twice(4)) + 1"), "8|17");
    assert_eq!(q(&mut s, "SELECT unnamed(5, 3)"), "2");
    assert_eq!(
        q(&mut s, "SELECT area(2), area(2, 3), area(h => 5, w := 2)"),
        "42|6|10"
    );
    assert_eq!(
        q(&mut s, "SELECT public.twice(age) FROM people ORDER BY id"),
        "60;34;NULL"
    );
    assert_eq!(
        q(&mut s, "SELECT name FROM people WHERE twice(age) > 40"),
        "Ann"
    );
    assert_eq!(q(&mut s, "SELECT sum(twice(age)) FROM people"), "94");
    assert_eq!(
        q(
            &mut s,
            "SELECT twice(age), count(*) FROM people GROUP BY twice(age) ORDER BY 1"
        ),
        "34|1;60|1;NULL|1"
    );
    assert_eq!(
        q(&mut s, "SELECT ARRAY[twice(1), 5], upper(twice(6)::text)"),
        "{2,5}|12"
    );
    assert_eq!(
        q(&mut s, "SELECT age_of('Ann'), age_of('nobody'), none()"),
        "30|NULL|NULL"
    );
    assert_eq!(
        q(
            &mut s,
            "SELECT CASE WHEN true THEN twice(2) ELSE twice(1/0) END"
        ),
        "4"
    );
    let columns = |s: &mut Session, sql: &str| {
        let result = s.execute_sql(sql).unwrap().pop().unwrap();
        let shown = result.columns.iter();
        let shown = shown.map(|c| format!("{} {}", c.name, c.data_type.pg_display_name()));
        shown.collect::<Vec<_>>().join(", ")
    };
    assert_eq!(
        columns(&mut s, "SELECT twice(1), public.age_of('x') AS a"),
        "twice integer, a integer"
    );
}

#[test]
fn sql_with_several_statements() {
    let (_st, mut s) = people();
    run(
        &mut s,
        "CREATE FUNCTION add_log(m text) RETURNS int LANGUAGE sql AS $$
             INSERT INTO log (message) VALUES (m);
             SELECT count(*)::int FROM log;
         $$;
         CREATE FUNCTION add_quietly(m text) RETURNS void LANGUAGE sql AS $$
             INSERT INTO log (message) VALUES (m)
         $$;
         CREATE FUNCTION add_returning(m text) RETURNS text LANGUAGE sql AS $$
             INSERT INTO log (message) VALUES (upper(m)) RETURNING message
         $$",
    );
    assert_eq!(q(&mut s, "SELECT add_log('x')"), "1");
    // Every call sees what those before it wrote.
    assert_eq!(
        q(&mut s, "SELECT add_log(name) FROM people ORDER BY id"),
        "2;3;4"
    );
    assert_eq!(q(&mut s, "SELECT add_quietly('q')"), "");
    assert_eq!(q(&mut s, "SELECT add_returning('r')"), "R");
    assert_eq!(
        q(&mut s, "SELECT message FROM log ORDER BY id"),
        "x;Ann;Bob;Cid;q;R"
    );
    // A failed statement takes everything back.
    assert_eq!(
        code(&mut s, "SELECT add_log('y'), 1 / (age - 17) FROM people"),
        "22012"
    );
    assert_eq!(q(&mut s, "SELECT count(*) FROM log"), "6");
    run(
        &mut s,
        "BEGIN; SELECT add_log('in a transaction'); ROLLBACK",
    );
    assert_eq!(q(&mut s, "SELECT count(*) FROM log"), "6");
}

#[test]
fn strict_functions_and_null() {
    let (_st, mut s) = people();
    run(
        &mut s,
        "CREATE FUNCTION s1(a int, b int) RETURNS text LANGUAGE sql STRICT AS $$ SELECT 'ran' $$;
         CREATE FUNCTION s2(a int) RETURNS text LANGUAGE sql RETURNS NULL ON NULL INPUT
             AS $$ SELECT 'ran' $$;
         CREATE FUNCTION s3(a int) RETURNS text LANGUAGE sql CALLED ON NULL INPUT
             AS $$ SELECT 'ran' $$;
         CREATE FUNCTION s4(a int) RETURNS SETOF int LANGUAGE sql STRICT AS $$ SELECT 1 $$;
         CREATE FUNCTION s5(a int) RETURNS int LANGUAGE plpgsql STRICT
             AS $$ BEGIN RAISE EXCEPTION 'ran'; END $$",
    );
    assert_eq!(
        q(
            &mut s,
            "SELECT s1(1, 2), s1(1, NULL), s2(NULL), s3(NULL), s5(NULL)"
        ),
        "ran|NULL|NULL|ran|NULL"
    );
    assert_eq!(q(&mut s, "SELECT count(*) FROM s4(NULL)"), "0");
    assert_eq!(q(&mut s, "SELECT * FROM s5(NULL)"), "NULL");
}

#[test]
fn sets_in_from() {
    let (_st, mut s) = people();
    run(
        &mut s,
        "CREATE FUNCTION older(min_age int) RETURNS TABLE (person_id int, who text)
             LANGUAGE sql STABLE AS $$
             SELECT id, name FROM people WHERE age >= min_age ORDER BY id
         $$;
         CREATE FUNCTION upto(n int) RETURNS SETOF int LANGUAGE sql
             AS $$ SELECT g FROM generate_series(1, n) g $$;
         CREATE FUNCTION all_people() RETURNS SETOF people LANGUAGE sql
             AS $$ SELECT * FROM people ORDER BY id $$;
         CREATE FUNCTION first_person() RETURNS people LANGUAGE sql
             AS $$ SELECT * FROM people ORDER BY id LIMIT 1 $$;
         CREATE FUNCTION both(IN a int, OUT plus int, OUT minus int) LANGUAGE sql
             AS $$ SELECT a + 1, a - 1 $$",
    );
    assert_eq!(q(&mut s, "SELECT * FROM older(18)"), "1|Ann");
    assert_eq!(
        q(
            &mut s,
            "SELECT o.who FROM older(10) AS o WHERE o.person_id = 2"
        ),
        "Bob"
    );
    assert_eq!(
        q(
            &mut s,
            "SELECT older.who, x.n FROM older(10), upto(1) AS x(n)"
        ),
        "Ann|1;Bob|1"
    );
    assert_eq!(
        q(
            &mut s,
            "SELECT * FROM older(10) WITH ORDINALITY AS t(a, b, c)"
        ),
        "1|Ann|1;2|Bob|2"
    );
    assert_eq!(q(&mut s, "SELECT upto FROM upto(3)"), "1;2;3");
    assert_eq!(
        q(
            &mut s,
            "SELECT p.id, n FROM people p, LATERAL upto(p.id) n WHERE p.id < 3"
        ),
        "1|1;2|1;2|2"
    );
    // `LATERAL` is optional for functions.
    assert_eq!(
        q(
            &mut s,
            "SELECT p.id, n FROM people p JOIN upto(p.id) n ON n > 1 ORDER BY 1, 2"
        ),
        "2|2;3|2;3|3"
    );
    assert_eq!(
        q(
            &mut s,
            "SELECT p.id, o.who FROM people p LEFT JOIN LATERAL older(p.age + 1) o ON true ORDER BY 1"
        ),
        "1|NULL;2|Ann;3|NULL"
    );
    assert_eq!(
        q(
            &mut s,
            "SELECT name, tags FROM all_people() WHERE age IS NOT NULL"
        ),
        "Ann|{a,b};Bob|{}"
    );
    assert_eq!(q(&mut s, "SELECT f.name FROM first_person() f"), "Ann");
    assert_eq!(q(&mut s, "SELECT * FROM both(5)"), "6|4");
    assert_eq!(
        q(
            &mut s,
            "SELECT count(*) FROM people WHERE id IN (SELECT person_id FROM older(1))"
        ),
        "2"
    );
    assert_eq!(code(&mut s, "SELECT nope FROM older(1)"), "42703");
    assert_eq!(code(&mut s, "SELECT older(1)"), "0A000");
    // A view keeps the call.
    run(&mut s, "CREATE VIEW adults AS SELECT * FROM older(18)");
    assert_eq!(q(&mut s, "SELECT who FROM adults"), "Ann");
}

#[test]
fn rows_as_arguments() {
    let (_st, mut s) = people();
    run(
        &mut s,
        "CREATE FUNCTION label(p people) RETURNS text LANGUAGE sql STABLE
             AS $$ SELECT p.name || ':' || coalesce(p.age::text, '?') $$;
         CREATE FUNCTION is_adult(p people) RETURNS boolean LANGUAGE plpgsql AS $$
         BEGIN
             IF p.age IS NULL THEN RETURN NULL; END IF;
             RETURN p.age >= 18;
         END $$;
         CREATE FUNCTION older(p people) RETURNS people LANGUAGE plpgsql AS $$
         BEGIN
             p.age := p.age + 1;
             RETURN p;
         END $$",
    );
    assert_eq!(
        q(&mut s, "SELECT label(p) FROM people p ORDER BY id"),
        "Ann:30;Bob:17;Cid:?"
    );
    assert_eq!(
        q(
            &mut s,
            "SELECT label(people), is_adult(people.*) FROM people WHERE id = 2"
        ),
        "Bob:17|f"
    );
    assert_eq!(
        q(&mut s, "SELECT is_adult(p) FROM people p ORDER BY p.id"),
        "t;f;NULL"
    );
    assert_eq!(
        q(
            &mut s,
            "SELECT o.name, o.age FROM people p, older(p) o WHERE p.id = 2"
        ),
        "Bob|18"
    );
}

#[test]
fn arrays_and_variadic() {
    let (_st, mut s) = people();
    run(
        &mut s,
        "CREATE FUNCTION joined(parts text[], sep text DEFAULT ',') RETURNS text LANGUAGE sql
             AS $$ SELECT array_to_string(parts, sep) $$;
         CREATE FUNCTION split(t text) RETURNS text[] LANGUAGE sql
             AS $$ SELECT string_to_array(t, ' ') $$;
         CREATE FUNCTION total(VARIADIC n int[]) RETURNS bigint LANGUAGE sql
             AS $$ SELECT sum(x) FROM unnest(n) x $$",
    );
    assert_eq!(
        q(
            &mut s,
            "SELECT joined(ARRAY['a','b']), joined(tags, '-') FROM people WHERE id = 1"
        ),
        "a,b|a-b"
    );
    assert_eq!(
        q(&mut s, "SELECT split('x y'), (split('x y'))[2]"),
        "{x,y}|y"
    );
    assert_eq!(q(&mut s, "SELECT u FROM unnest(split('x y')) u"), "x;y");
    assert_eq!(
        q(&mut s, "SELECT total(1, 2, 3), total(VARIADIC ARRAY[4, 5])"),
        "6|9"
    );
}

// ---- LANGUAGE plpgsql

#[test]
fn plpgsql_loops_and_select_into() {
    let (_st, mut s) = people();
    run(
        &mut s,
        "CREATE OR REPLACE FUNCTION fib(n int) RETURNS bigint AS $$
         DECLARE a bigint := 0; b bigint := 1; t bigint;
         BEGIN
             FOR i IN 1..n LOOP
                 t := a + b; a := b; b := t;
             END LOOP;
             RETURN a;
         END;
         $$ LANGUAGE plpgsql IMMUTABLE PARALLEL SAFE;
         CREATE FUNCTION describe(who int) RETURNS text LANGUAGE plpgsql AS $$
         DECLARE p people%ROWTYPE; n people.name%TYPE;
         BEGIN
             SELECT * INTO p FROM people WHERE id = who;
             IF NOT FOUND THEN RETURN 'nobody'; END IF;
             SELECT name INTO STRICT n FROM people WHERE id = who;
             RETURN format('%s is %s', n, coalesce(p.age, 0));
         END $$;
         CREATE FUNCTION names() RETURNS text LANGUAGE plpgsql AS $$
         DECLARE r record; out text := '';
         BEGIN
             FOR r IN SELECT * FROM people ORDER BY id DESC LOOP
                 out := out || r.name;
             END LOOP;
             RETURN out;
         END $$;
         CREATE FUNCTION fact(n int) RETURNS numeric LANGUAGE plpgsql AS $$
         BEGIN
             IF n <= 1 THEN RETURN 1; END IF;
             RETURN n * fact(n - 1);
         END $$",
    );
    assert_eq!(
        q(&mut s, "SELECT fib(50), names()"),
        "12586269025|CidBobAnn"
    );
    assert_eq!(
        q(&mut s, "SELECT describe(1), describe(3), describe(9)"),
        "Ann is 30|Cid is 0|nobody"
    );
    assert_eq!(q(&mut s, "SELECT fact(10)"), "3628800");
}

#[test]
fn plpgsql_return_query() {
    let (_st, mut s) = people();
    run(
        &mut s,
        "CREATE FUNCTION search(part text) RETURNS TABLE (pid int, label text) LANGUAGE plpgsql AS $$
         BEGIN
             RETURN QUERY SELECT p.id, p.name FROM people p WHERE p.name ILIKE '%' || part || '%';
             IF NOT FOUND THEN
                 pid := 0; label := 'none';
                 RETURN NEXT;
             END IF;
         END $$;
         CREATE FUNCTION dynamic(tab text) RETURNS SETOF int LANGUAGE plpgsql AS $$
         BEGIN
             RETURN QUERY EXECUTE format('SELECT id FROM %I ORDER BY id', tab);
         END $$",
    );
    assert_eq!(q(&mut s, "SELECT * FROM search('n')"), "1|Ann");
    assert_eq!(q(&mut s, "SELECT label FROM search('zzz') AS s"), "none");
    assert_eq!(
        q(
            &mut s,
            "SELECT p.id, s.label FROM people p, LATERAL search(p.name) s ORDER BY 1"
        ),
        "1|Ann;2|Bob;3|Cid"
    );
    assert_eq!(q(&mut s, "SELECT sum(d) FROM dynamic('people') d"), "6");
}

#[test]
fn exceptions_roll_back_to_the_start_of_the_block() {
    let (_st, mut s) = people();
    run(
        &mut s,
        "CREATE FUNCTION try_insert(i int, n text) RETURNS text LANGUAGE plpgsql AS $$
         BEGIN
             INSERT INTO log (message) VALUES ('before');
             BEGIN
                 INSERT INTO log (message) VALUES ('inside');
                 INSERT INTO people (id, name) VALUES (i, n);
             EXCEPTION
                 WHEN unique_violation THEN
                     INSERT INTO log (message) VALUES ('caught');
                     RETURN 'duplicate';
                 WHEN OTHERS THEN
                     RETURN SQLSTATE;
             END;
             RETURN 'ok';
         END $$",
    );
    assert_eq!(q(&mut s, "SELECT try_insert(1, 'x')"), "duplicate");
    assert_eq!(
        q(&mut s, "SELECT message FROM log ORDER BY id"),
        "before;caught"
    );
    assert_eq!(q(&mut s, "SELECT try_insert(5, NULL)"), "23502");
    assert_eq!(q(&mut s, "SELECT try_insert(5, 'Eve')"), "ok");
    assert_eq!(
        q(&mut s, "SELECT message FROM log ORDER BY id"),
        "before;caught;before;before;inside"
    );
    assert_eq!(q(&mut s, "SELECT name FROM people WHERE id = 5"), "Eve");
    // The same in a transaction, which goes on after the error.
    run(
        &mut s,
        "BEGIN; INSERT INTO people (id, name) VALUES (6, 'Fay')",
    );
    assert_eq!(q(&mut s, "SELECT try_insert(6, 'x')"), "duplicate");
    run(&mut s, "COMMIT");
    assert_eq!(q(&mut s, "SELECT count(*) FROM people WHERE id = 6"), "1");
}

#[test]
fn functions_in_commands_that_write() {
    let (st, mut s) = people();
    run(
        &mut s,
        "CREATE FUNCTION note(m text) RETURNS text LANGUAGE plpgsql AS $$
         BEGIN
             INSERT INTO log (message) VALUES (m);
             RETURN m || '!';
         END $$;
         CREATE FUNCTION next_id() RETURNS int LANGUAGE sql AS 'SELECT max(id) + 1 FROM people';
         CREATE TABLE notes (id int DEFAULT next_id(), t text DEFAULT note('default'))",
    );
    run(
        &mut s,
        "INSERT INTO people (id, name) VALUES (next_id(), note('new'))",
    );
    assert_eq!(
        q(&mut s, "SELECT id, name FROM people WHERE id > 3"),
        "4|new!"
    );
    run(&mut s, "UPDATE people SET name = note(name) WHERE id < 3");
    assert_eq!(
        q(&mut s, "SELECT name FROM people ORDER BY id"),
        "Ann!;Bob!;Cid;new!"
    );
    run(&mut s, "DELETE FROM people WHERE note(name) = 'Cid!'");
    run(&mut s, "INSERT INTO notes DEFAULT VALUES");
    assert_eq!(q(&mut s, "SELECT id, t FROM notes"), "5|default!");
    let all = "new;Ann;Bob;Ann!;Bob!;Cid;new!;default";
    assert_eq!(q(&mut s, "SELECT message FROM log ORDER BY id"), all);
    // Others see it, too.
    assert_eq!(q(&mut sess(&st), "SELECT count(*) FROM log"), "8");
    // A row that a function has changed can't be changed by the same command again.
    run(
        &mut s,
        "CREATE FUNCTION touch(i int) RETURNS int LANGUAGE plpgsql AS $$
         BEGIN UPDATE people SET age = 1 WHERE id = i; RETURN 2; END $$",
    );
    assert_eq!(
        code(&mut s, "UPDATE people SET age = touch(id) WHERE id = 1"),
        "27000"
    );
    // Not in a transaction that only reads.
    run(&mut s, "BEGIN READ ONLY");
    assert_eq!(code(&mut s, "SELECT note('x')"), "25006");
    run(&mut s, "ROLLBACK");
}

#[test]
fn functions_that_write_from_several_sessions() {
    let (st, mut s) = people();
    run(
        &mut s,
        "CREATE TABLE counter (id int PRIMARY KEY, n int);
         INSERT INTO counter VALUES (1, 0);
         CREATE FUNCTION bump() RETURNS int LANGUAGE plpgsql AS $$
         DECLARE v int;
         BEGIN
             UPDATE counter SET n = n + 1 WHERE id = 1 RETURNING n INTO v;
             INSERT INTO log (message) VALUES (v::text);
             RETURN v;
         END $$",
    );
    common::parallel(&st, 4, |_, s| {
        for _ in 0..25 {
            run(s, "SELECT bump()");
        }
    });
    assert_eq!(q(&mut s, "SELECT n FROM counter"), "100");
    assert_eq!(q(&mut s, "SELECT count(DISTINCT message) FROM log"), "100");
}

#[test]
fn recursion_and_loops_have_an_end() {
    let (_st, mut s) = people();
    run(
        &mut s,
        "CREATE FUNCTION deep(n int) RETURNS int LANGUAGE plpgsql
             AS $$ BEGIN RETURN deep(n + 1); END $$;
         CREATE FUNCTION deep_sql(n int) RETURNS int LANGUAGE sql AS $$ SELECT deep(n) $$;
         CREATE FUNCTION swallow(n int) RETURNS int LANGUAGE plpgsql AS $$
         BEGIN
             RETURN swallow(n + 1);
         EXCEPTION WHEN OTHERS THEN
             RETURN n;
         END $$",
    );
    assert_eq!(code(&mut s, "SELECT deep(1)"), "54001");
    assert_eq!(code(&mut s, "SELECT deep_sql(1)"), "54001");
    // It can go on after that, but still ends.
    s.execute_sql("SELECT swallow(1)").ok();
    assert_eq!(q(&mut s, "SELECT 1"), "1");
    // Nested calls share what is left.
    run(
        &mut s,
        "CREATE FUNCTION tree(n int) RETURNS int LANGUAGE plpgsql AS $$
         BEGIN
             IF n = 0 THEN
                 LOOP END LOOP;
             END IF;
             RETURN tree(n - 1) + tree(n - 1);
         END $$",
    );
    assert_eq!(code(&mut s, "SELECT tree(3)"), "54000");
}

#[test]
fn notices() {
    let (_st, mut s) = people();
    run(
        &mut s,
        "CREATE FUNCTION talk() RETURNS void LANGUAGE plpgsql AS $$
         BEGIN
             RAISE DEBUG 'hidden';
             RAISE NOTICE 'hello %', 1;
             INSERT INTO log (message) VALUES ('x');
             RAISE WARNING 'careful';
         END $$",
    );
    let messages = |s: &mut Session| -> Vec<String> {
        s.take_notices().into_iter().map(|n| n.message).collect()
    };
    run(&mut s, "SELECT talk()");
    assert_eq!(messages(&mut s), ["hello 1", "careful"]);
    run(&mut s, "SET client_min_messages = warning; SELECT talk()");
    assert_eq!(messages(&mut s), ["careful"]);
}

// ---- The catalog

#[test]
fn create_replace_and_drop() {
    let (st, mut s) = people();
    let create = "CREATE FUNCTION f(x int) RETURNS int LANGUAGE sql AS 'SELECT 1'";
    run(&mut s, create);
    assert_eq!(code(&mut s, create), "42723");
    run(
        &mut s,
        "CREATE OR REPLACE FUNCTION f(x int) RETURNS int LANGUAGE sql AS 'SELECT 2'",
    );
    assert_eq!(q(&mut s, "SELECT f(0)"), "2");
    // Another session, and one that has not seen the function before.
    assert_eq!(q(&mut sess(&st), "SELECT f(0)"), "2");
    let replace = |rest: &str| format!("CREATE OR REPLACE FUNCTION f{rest}");
    for (sql, expected) in [
        (
            replace("(x int) RETURNS text LANGUAGE sql AS 'SELECT 1'"),
            "42P13",
        ),
        (
            replace("(y int) RETURNS int LANGUAGE sql AS 'SELECT 1'"),
            "42P13",
        ),
        (
            "CREATE FUNCTION g() RETURNS int LANGUAGE nope AS ''".into(),
            "42704",
        ),
        (
            "CREATE FUNCTION g() RETURNS nope LANGUAGE sql AS 'SELECT 1'".into(),
            "42704",
        ),
        (
            "CREATE FUNCTION g(a int, a int) RETURNS int LANGUAGE sql AS 'SELECT 1'".into(),
            "42P13",
        ),
        (
            "CREATE FUNCTION g(a int DEFAULT 1, b int) RETURNS int LANGUAGE sql AS 'SELECT 1'"
                .into(),
            "42P13",
        ),
        (
            "CREATE FUNCTION g() RETURNS int LANGUAGE sql AS 'SELEC 1'".into(),
            "42601",
        ),
        (
            "CREATE FUNCTION g() RETURNS int LANGUAGE sql AS 'DELETE FROM log'".into(),
            "42P13",
        ),
        (
            "CREATE FUNCTION g() RETURNS int LANGUAGE plpgsql AS 'BEGIN RETURN 1; EN'".into(),
            "42601",
        ),
        (
            "CREATE FUNCTION g(x int) RETURNS trigger LANGUAGE plpgsql AS 'BEGIN RETURN NEW; END'"
                .into(),
            "42P13",
        ),
        ("SELECT nope(1)".into(), "42883"),
        ("SELECT nope(id) FROM people WHERE false".into(), "42883"),
        ("SELECT f(1, 2)".into(), "42883"),
        ("DROP FUNCTION nope(int)".into(), "42883"),
        ("DROP FUNCTION f(text)".into(), "42883"),
    ] {
        assert_eq!(code(&mut s, &sql), expected, "{sql}");
    }
    assert_eq!(
        message(&mut s, "SELECT nope(1, 'x')"),
        "function nope(integer, unknown) does not exist"
    );
    run(
        &mut s,
        "DROP FUNCTION f(int); DROP FUNCTION IF EXISTS f(int); DROP FUNCTION IF EXISTS f",
    );
    assert_eq!(code(&mut s, "SELECT f(0)"), "42883");
    // Part of the transaction like anything else.
    run(&mut s, "BEGIN");
    run(&mut s, create);
    assert_eq!(q(&mut s, "SELECT f(0)"), "1");
    run(&mut s, "ROLLBACK");
    assert_eq!(code(&mut s, "SELECT f(0)"), "42883");
}

#[test]
fn overloads_and_schemas() {
    let (_st, mut s) = people();
    run(
        &mut s,
        "CREATE SCHEMA app;
         CREATE FUNCTION kind(x int) RETURNS text LANGUAGE sql AS $$ SELECT 'int' $$;
         CREATE FUNCTION kind(x text) RETURNS text LANGUAGE sql AS $$ SELECT 'text' $$;
         CREATE FUNCTION kind(x int, y int) RETURNS text LANGUAGE sql AS $$ SELECT 'two' $$;
         CREATE FUNCTION app.kind(x int) RETURNS text LANGUAGE sql AS $$ SELECT 'app' $$",
    );
    assert_eq!(
        q(
            &mut s,
            "SELECT kind(1), kind('a'), kind('a'::text), kind(1, 2), app.kind(1)"
        ),
        "int|text|text|two|app"
    );
    assert_eq!(
        q(
            &mut s,
            "SELECT kind(name), kind(age) FROM people WHERE id = 1"
        ),
        "text|int"
    );
    run(&mut s, "SET search_path = app, public");
    assert_eq!(q(&mut s, "SELECT kind(1), kind('a'::text)"), "app|text");
    run(&mut s, "SET search_path = public");
    assert_eq!(code(&mut s, "DROP FUNCTION kind"), "42725");
    run(&mut s, "DROP FUNCTION kind(int)");
    assert_eq!(q(&mut s, "SELECT kind('a'), kind(1, 2)"), "text|two");
    assert_eq!(code(&mut s, "DROP SCHEMA app"), "2BP01");
    run(&mut s, "DROP SCHEMA app CASCADE");
    assert_eq!(code(&mut s, "SELECT app.kind(1)"), "42883");
}

#[test]
fn what_uses_a_function() {
    let (_st, mut s) = people();
    run(
        &mut s,
        "CREATE FUNCTION one() RETURNS int LANGUAGE sql AS 'SELECT 1';
         CREATE TABLE t (id int, n int DEFAULT one());
         CREATE VIEW v AS SELECT one() + 1 AS two",
    );
    assert_eq!(code(&mut s, "DROP FUNCTION one()"), "2BP01");
    assert_eq!(q(&mut s, "SELECT two FROM v"), "2");
    run(
        &mut s,
        "DROP FUNCTION one() CASCADE; INSERT INTO t (id) VALUES (1)",
    );
    assert_eq!(q(&mut s, "SELECT * FROM t"), "1|NULL");
    assert_eq!(code(&mut s, "SELECT * FROM v"), "42P01");
}

#[test]
fn branches_have_their_own_functions() {
    let (st, mut s) = people();
    run(
        &mut s,
        "CREATE FUNCTION f() RETURNS int LANGUAGE sql AS 'SELECT 1'",
    );
    st.create_branch("dev", "main").unwrap();
    let mut dev = Session::new(st.clone(), "dev");
    run(
        &mut dev,
        "CREATE OR REPLACE FUNCTION f() RETURNS int LANGUAGE sql AS 'SELECT 2'",
    );
    assert_eq!(q(&mut dev, "SELECT f()"), "2");
    assert_eq!(q(&mut s, "SELECT f()"), "1");
}

#[test]
fn trigger_functions() {
    let (_st, mut s) = people();
    run(
        &mut s,
        "CREATE FUNCTION audit() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
             INSERT INTO log (message) VALUES (TG_OP || ' ' || TG_TABLE_NAME || ' ' || NEW.name);
             NEW.name := upper(NEW.name);
             IF NEW.age < 0 THEN RETURN NULL; END IF;
             RETURN NEW;
         END $$",
    );
    let sql = "SELECT p.prorettype::regtype, l.lanname, p.pronargs, p.prosrc LIKE '%NEW.name%'
               FROM pg_catalog.pg_proc p JOIN pg_catalog.pg_language l ON l.oid = p.prolang
               WHERE p.proname = 'audit'";
    assert_eq!(q(&mut s, sql), "trigger|plpgsql|0|t");
    // It can't be called like others.
    assert_ne!(code(&mut s, "SELECT audit()"), "ok");
    let table = kvist_sql::ColumnInfo::clone;
    let columns = s.execute_sql("SELECT id, name, age FROM people").unwrap();
    let columns: Arc<[_]> = columns[0].columns.iter().map(table).collect();
    let call = |age: i64| TriggerCall {
        name: "t".into(),
        event: TriggerEvent::Insert,
        time: TriggerTime::Before,
        level: TriggerLevel::Row,
        table_schema: "public".into(),
        table_name: "people".into(),
        table_oid: 1,
        args: Vec::new(),
        columns: Arc::clone(&columns),
        new: Some(vec![
            Value::Int64(7),
            Value::Text("gus".into()),
            Value::Int64(age),
        ]),
        old: None,
    };
    run(&mut s, "BEGIN");
    let row = s
        .execute_trigger_function(None, "audit", call(3))
        .unwrap()
        .unwrap();
    assert_eq!(row[1], Value::Text("GUS".into()));
    assert_eq!(
        s.execute_trigger_function(None, "audit", call(-1)).unwrap(),
        None
    );
    run(&mut s, "ROLLBACK");
}

#[test]
fn pg_proc() {
    let (_st, mut s) = people();
    run(
        &mut s,
        "CREATE FUNCTION f(a int, b text DEFAULT 'x') RETURNS text LANGUAGE sql STRICT IMMUTABLE
             AS $$ SELECT b $$;
         CREATE FUNCTION rows(n int) RETURNS TABLE (id int, name text) LANGUAGE sql STABLE
             AS $$ SELECT id, name FROM people LIMIT n $$",
    );
    let sql = "SELECT proname, prokind, provolatile, proisstrict, proretset, pronargs, proargtypes,
                      proargnames, prorettype, prosrc
               FROM pg_catalog.pg_proc WHERE pronamespace = 2200 ORDER BY proname";
    assert_eq!(
        q(&mut s, sql),
        "f|f|i|t|f|2|{23,25}|{a,b}|25| SELECT b ;\
         rows|f|s|f|t|1|{23}|{n,id,name}|2249| SELECT id, name FROM people LIMIT n "
    );
    // `\df` of psql.
    let df = r#"SELECT n.nspname as "Schema", p.proname as "Name",
          pg_catalog.pg_get_function_result(p.oid) as "Result data type",
          pg_catalog.pg_get_function_arguments(p.oid) as "Argument data types",
          CASE p.prokind WHEN 'a' THEN 'agg' WHEN 'w' THEN 'window' WHEN 'p' THEN 'proc'
               ELSE 'func' END as "Type"
        FROM pg_catalog.pg_proc p
             LEFT JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace
        WHERE pg_catalog.pg_function_is_visible(p.oid)
              AND n.nspname <> 'pg_catalog' AND n.nspname <> 'information_schema'
        ORDER BY 1, 2, 4"#;
    assert_eq!(
        q(&mut s, df),
        "public|f|text|a integer, b text DEFAULT 'x'::text|func;\
         public|rows|TABLE(id integer, name text)|n integer|func"
    );
    // What `pg_get_functiondef` says makes the same function again.
    let definition = q(
        &mut s,
        "SELECT pg_get_functiondef(oid) FROM pg_proc WHERE proname = 'f'",
    );
    run(&mut s, "DROP FUNCTION f");
    run(&mut s, &definition);
    assert_eq!(q(&mut s, "SELECT f(1)"), "x");
    assert_ne!(
        q(&mut s, "SELECT count(*) FROM pg_proc WHERE proname = 'now'"),
        "0"
    );
}

// ---- Helpers

#[test]
fn helpers() {
    let (_st, mut s) = people();
    for (sql, expected) in [
        ("format('Hello %s, %s', 'a', 1)", "Hello a, 1"),
        ("format('%2$s %1$s %%', 'a', 'b')", "b a %"),
        (
            "format('INSERT INTO %I VALUES (%L, %L)', 'My t', 'it''s', NULL)",
            "INSERT INTO \"My t\" VALUES ('it''s', NULL)",
        ),
        ("format('%s-%s', VARIADIC ARRAY['a', 'b'])", "a-b"),
        ("quote_literal('it''s')", "'it''s'"),
        ("quote_literal(42)", "'42'"),
        ("quote_literal(NULL)", "NULL"),
        ("quote_nullable(NULL) || '.'", "NULL."),
        ("quote_ident('Some col')", "\"Some col\""),
        (
            "jsonb_set('{\"a\": {\"b\": 1}}', '{a,b}', '2')",
            "{\"a\": {\"b\": 2}}",
        ),
        (
            "jsonb_set('{\"a\": 1}'::jsonb, ARRAY['c'], to_jsonb('x'::text))",
            "{\"a\": 1, \"c\": \"x\"}",
        ),
        ("jsonb_set('{\"a\": 1}', '{c}', '2', false)", "{\"a\": 1}"),
        ("jsonb_set('{\"a\": 1}', '{c}', NULL)", "NULL"),
        (
            "timestamptz '2024-07-01 12:00+00' AT TIME ZONE 'UTC'",
            "2024-07-01 12:00:00",
        ),
        (
            "timestamptz '2024-07-01 12:00+00' AT TIME ZONE 'America/New_York'",
            "2024-07-01 08:00:00",
        ),
        (
            "timestamp '2024-07-01 12:00' AT TIME ZONE 'America/New_York'",
            "2024-07-01 16:00:00+00",
        ),
        (
            "timestamp '2024-07-01 12:00' AT TIME ZONE 'UTC' AT TIME ZONE 'Europe/Paris'",
            "2024-07-01 14:00:00",
        ),
        (
            "timezone('UTC', timestamp '2024-07-01 12:00')",
            "2024-07-01 12:00:00+00",
        ),
        (
            "timestamptz '2024-07-01 12:00+00' AT TIME ZONE INTERVAL '2 hours'",
            "2024-07-01 14:00:00",
        ),
        (
            "date_trunc('day', timestamptz '2024-07-01 23:00+00', 'Europe/Paris')",
            "2024-07-01 22:00:00+00",
        ),
        (
            "pg_typeof(now() AT TIME ZONE 'UTC')",
            "timestamp without time zone",
        ),
        ("pg_typeof(jsonb_set('{}', '{a}', '1'))", "jsonb"),
    ] {
        assert_eq!(q(&mut s, &format!("SELECT {sql}")), expected, "{sql}");
    }
    assert_eq!(code(&mut s, "SELECT now() AT TIME ZONE 'nowhere'"), "22023");
    assert_eq!(code(&mut s, "SELECT format('%s')"), "22023");
    assert_eq!(code(&mut s, "SELECT jsonb_set('1', '{a}', '2')"), "22023");
}

/// The examples of docs/sql.md.
#[test]
fn documented_functions() {
    let mut s = sess(&store());
    run(
        &mut s,
        "CREATE TABLE users (id INT PRIMARY KEY, name TEXT);
         INSERT INTO users VALUES (1, 'Cy'), (2, 'Ada'), (3, 'Bo')",
    );
    let docs = include_str!("../../../docs/sql.md");
    let part = docs.split("\n## Functions\n").nth(1).unwrap();
    let code = part.split("```sql\n").nth(1).unwrap();
    let code = code.split("```").next().unwrap();
    let (create, select) = code.rsplit_once("\n\n").unwrap();
    run(&mut s, create);
    let select = select.trim().trim_end_matches(';');
    let want = "2|Hello, Ada!;3|Hello, Bo!;1|Hello, Cy!";
    assert_eq!(q(&mut s, select), want);
    assert_eq!(q(&mut s, "SELECT id FROM greetings(size => 1)"), "2");
}

/// Constraints hold for what a function writes and for the statement that calls it.
#[test]
fn functions_and_constraints() {
    let mut s = sess(&store());
    run(
        &mut s,
        "CREATE TABLE t (id INT PRIMARY KEY, email TEXT UNIQUE);
         CREATE TABLE p (id INT PRIMARY KEY);
         CREATE TABLE c (id INT PRIMARY KEY, p INT REFERENCES p (id));
         INSERT INTO t VALUES (1, 'x'); INSERT INTO p VALUES (1);
         CREATE FUNCTION ins(i INT, e TEXT) RETURNS BOOLEAN LANGUAGE plpgsql AS $$
         BEGIN INSERT INTO t VALUES (i, e); RETURN true; END $$;
         CREATE FUNCTION add_child(i INT) RETURNS BOOLEAN LANGUAGE plpgsql AS $$
         BEGIN INSERT INTO c VALUES (i, i); RETURN true; END $$;
         CREATE FUNCTION touch(i INT) RETURNS TEXT LANGUAGE plpgsql AS $$
         BEGIN UPDATE t SET email = 'touched' WHERE id = i; RETURN 'own'; END $$",
    );
    for begin in ["", "BEGIN"] {
        for (sql, want) in [
            (
                "UPDATE t SET email = 'a' WHERE id = 1 AND ins(2, 'a')",
                "23505",
            ),
            (
                "UPDATE t SET email = CASE WHEN ins(2, 'a') THEN 'a' END",
                "23505",
            ),
            ("DELETE FROM p WHERE add_child(id)", "23503"),
            ("UPDATE t SET email = touch(id)", "27000"),
            (
                "INSERT INTO t VALUES (1, 'q')
                 ON CONFLICT (id) DO UPDATE SET email = CASE WHEN ins(2, 'a') THEN 'a' END",
                "27000",
            ),
        ] {
            run(&mut s, begin);
            assert_eq!(code(&mut s, sql), want, "{begin}: {sql}");
            run(&mut s, if begin.is_empty() { "" } else { "ROLLBACK" });
            assert_eq!(q(&mut s, "SELECT * FROM t"), "1|x");
            assert_eq!(
                q(&mut s, "SELECT * FROM p LEFT JOIN c ON c.p = p.id"),
                "1|NULL|NULL"
            );
        }
    }
    run(
        &mut s,
        "UPDATE t SET email = CASE WHEN ins(2, 'a') THEN 'b' END",
    );
    assert_eq!(q(&mut s, "SELECT * FROM t ORDER BY id"), "1|b;2|a");
}

#[test]
fn functions_in_returning_see_the_rows() {
    let mut s = sess(&store());
    run(
        &mut s,
        "CREATE TABLE p (id INT PRIMARY KEY, v TEXT);
         CREATE TABLE c (p INT REFERENCES p (id));
         CREATE FUNCTION v_of(i INT) RETURNS TEXT LANGUAGE sql AS $$
         SELECT v FROM p WHERE id = i $$;
         CREATE FUNCTION add_child(i INT) RETURNS INT LANGUAGE sql AS $$
         INSERT INTO c VALUES (i) RETURNING p $$",
    );
    for begin in ["", "BEGIN"] {
        run(&mut s, begin);
        let insert = "INSERT INTO p VALUES (1, 'a') RETURNING v_of(id), add_child(id)";
        assert_eq!(q(&mut s, insert), "a|1");
        let update = "UPDATE p SET v = 'b' RETURNING v_of(id), (SELECT v FROM p)";
        assert_eq!(q(&mut s, update), "b|a");
        run(&mut s, "DELETE FROM c");
        assert_eq!(q(&mut s, "DELETE FROM p RETURNING v_of(id)"), "NULL");
        run(&mut s, if begin.is_empty() { "" } else { "COMMIT" });
    }
}

#[test]
fn functions_share_the_session() {
    let st = store();
    let mut s = sess(&st);
    run(
        &mut s,
        "CREATE TABLE log (v TEXT); CREATE TABLE t (a INT, b INT); CREATE SEQUENCE s;
         CREATE FUNCTION note(v TEXT) RETURNS INT LANGUAGE plpgsql AS $$
         BEGIN INSERT INTO log VALUES (v); RETURN 0; END $$;
         CREATE FUNCTION audit() RETURNS INT LANGUAGE plpgsql AS $$
         BEGIN
           PERFORM set_config('app.user', '7', true);
           INSERT INTO log VALUES (current_setting('app.user'));
           RETURN nextval('s');
         END $$",
    );
    run(&mut s, "INSERT INTO t VALUES (note('x'), nextval('s'))");
    assert_eq!(q(&mut s, "SELECT currval('s')"), "1");
    assert_eq!(q(&mut s, "SELECT audit(), lastval()"), "2|2");
    assert_eq!(q(&mut s, "SELECT v FROM log"), "x;7");
    assert_eq!(
        q(&mut s, "SELECT nextval('s'), note('y'), nextval('s')"),
        "3|0|4"
    );
    drop(s);
    let mut s = sess(&st);
    assert_eq!(q(&mut s, "SELECT nextval('s')"), "5");
    run(&mut s, "SELECT set_config('app.a', 'x', false), note('z')");
    assert_eq!(q(&mut s, "SELECT current_setting('app.a')"), "x");
    // A lock of the session is taken once, although the statement needs a transaction.
    run(
        &mut s,
        "CREATE FUNCTION locked() RETURNS INT LANGUAGE plpgsql AS $$
         BEGIN
           PERFORM pg_advisory_lock(1);
           PERFORM note('l');
           PERFORM pg_advisory_unlock(1);
           RETURN 1;
         END $$",
    );
    run(&mut s, "SELECT locked()");
    let mut other = sess(&st);
    assert_eq!(q(&mut other, "SELECT pg_try_advisory_lock(1)"), "t");
}

#[test]
fn functions_wait_for_no_lock_of_their_own_statement() {
    let mut s = sess(&store());
    run(
        &mut s,
        "CREATE TABLE t (id INT PRIMARY KEY, n INT); INSERT INTO t VALUES (1, 0), (2, 0);
         CREATE FUNCTION up(i INT) RETURNS INT LANGUAGE sql AS $$
         UPDATE t SET n = n + 1 WHERE id = i RETURNING n $$;
         BEGIN",
    );
    let sql = "SELECT up(1), (SELECT id FROM t WHERE id = 2 FOR UPDATE), up(2)";
    assert_eq!(q(&mut s, sql), "1|2|1");
    run(&mut s, "COMMIT");
    assert_eq!(q(&mut s, "SELECT n FROM t"), "1;1");
}

/// Like in PostgreSQL, functions run for the rows that a query returns, and in their order.
#[test]
fn functions_run_after_limit() {
    let mut s = sess(&store());
    run(
        &mut s,
        "CREATE TABLE jobs (id INT PRIMARY KEY, at INT); CREATE TABLE done (n SERIAL, id INT);
         INSERT INTO jobs VALUES (1, 3), (2, 2), (3, 1);
         CREATE FUNCTION work(i INT) RETURNS INT LANGUAGE sql AS $$
         INSERT INTO done (id) VALUES (i) RETURNING id * 10 $$;
         CREATE FUNCTION work(j jobs, plus INT DEFAULT 0) RETURNS INT LANGUAGE sql AS $$
         INSERT INTO done (id) VALUES (j.id) RETURNING id * 100 + plus $$",
    );
    for (sql, want, done) in [
        ("SELECT work(id) FROM jobs ORDER BY at LIMIT 1", "30", "3"),
        (
            "SELECT work(id) AS x, at FROM jobs ORDER BY at DESC",
            "10|3;20|2;30|1",
            "1;2;3",
        ),
        (
            "SELECT *, work(id) + at FROM jobs j ORDER BY at OFFSET 2",
            "1|3|13",
            "1",
        ),
        (
            "SELECT work(j, plus => at) FROM jobs j ORDER BY id LIMIT 1",
            "103",
            "1",
        ),
        (
            "SELECT work(j.*), 5 FROM jobs j ORDER BY 2, at LIMIT 1",
            "300|5",
            "3",
        ),
        (
            "SELECT work(id) FROM jobs ORDER BY id LIMIT 1 FOR UPDATE SKIP LOCKED",
            "10",
            "1",
        ),
        // It is needed to sort.
        (
            "SELECT work(id) FROM jobs ORDER BY 1 LIMIT 1",
            "10",
            "1;2;3",
        ),
        (
            "SELECT work((SELECT max(x.id) FROM jobs x WHERE x.id < jobs.id)) FROM jobs
             ORDER BY at LIMIT 1",
            "20",
            "2",
        ),
    ] {
        assert_eq!(q(&mut s, sql), want, "{sql}");
        assert_eq!(q(&mut s, "SELECT id FROM done ORDER BY n"), done, "{sql}");
        run(&mut s, "DELETE FROM done");
    }
}

#[test]
fn only_volatile_functions_write() {
    let mut s = sess(&store());
    run(
        &mut s,
        "CREATE TABLE t (id INT);
         CREATE FUNCTION f() RETURNS VOID LANGUAGE sql STABLE AS 'INSERT INTO t VALUES (1)';
         CREATE FUNCTION g() RETURNS VOID LANGUAGE plpgsql IMMUTABLE AS $$
         BEGIN DELETE FROM t; END $$",
    );
    assert_eq!(code(&mut s, "SELECT f()"), "0A000");
    assert_eq!(code(&mut s, "SELECT g()"), "0A000");
    for name in ["version()", "app.lower(x INT)", "count(x INT)"] {
        let sql = format!("CREATE FUNCTION {name} RETURNS INT LANGUAGE sql AS 'SELECT 1'");
        run(&mut s, "CREATE SCHEMA IF NOT EXISTS app");
        assert_eq!(code(&mut s, &sql), "0A000", "{name}");
    }
}

/// A statement that runs again after a lost race leaves nothing of its first attempt.
#[test]
fn attempts_notify_once() {
    let st = store();
    let mut s = sess(&st);
    run(
        &mut s,
        "CREATE TABLE t (id INT PRIMARY KEY, n INT); INSERT INTO t VALUES (1, 0), (2, 0);
         CREATE FUNCTION bump(n INT) RETURNS INT LANGUAGE plpgsql AS $$
         BEGIN NOTIFY bumped; RETURN n + 1; END $$",
    );
    parallel(&st, 4, |_, s| {
        for _ in 0..15 {
            run(s, "BEGIN");
            s.take_channel_actions();
            run(s, "UPDATE t SET n = bump(n) WHERE id < 2");
            run(s, "COMMIT");
            assert_eq!(s.take_channel_actions().len(), 1);
        }
    });
    assert_eq!(q(&mut s, "SELECT n FROM t ORDER BY id"), "60;0");
}

/// Calls that wait for `LIMIT` leave the rest of their expression as it is.
#[test]
fn calls_after_limit_keep_conditions() {
    let mut s = sess(&store());
    run(
        &mut s,
        "CREATE TYPE mood AS ENUM ('sad', 'ok', 'happy');
         CREATE TABLE t (id INT PRIMARY KEY, m mood); CREATE TABLE log (id INT);
         INSERT INTO t VALUES (0, 'happy'), (1, 'sad'), (2, 'ok');
         CREATE FUNCTION f(i INT) RETURNS INT LANGUAGE sql AS $$
         INSERT INTO log VALUES (i) RETURNING id $$;
         CREATE FUNCTION b(x BOOLEAN) RETURNS BOOLEAN LANGUAGE sql AS 'SELECT x'",
    );
    for (sql, want, log) in [
        (
            "SELECT f(id) IN (SELECT 1) FROM t ORDER BY id DESC LIMIT 1",
            "f",
            "2",
        ),
        (
            "SELECT f(id) = ANY (SELECT 2) FROM t ORDER BY id DESC LIMIT 1",
            "t",
            "2",
        ),
        (
            "SELECT CASE WHEN id = 0 THEN 0 ELSE f(100 / id) END FROM t ORDER BY id",
            "0;100;50",
            "50;100",
        ),
        (
            "SELECT f(100 / id) FROM t ORDER BY id DESC LIMIT 1",
            "50",
            "50",
        ),
        (
            "SELECT id = 1 OR f(id) = 2 FROM t ORDER BY id DESC LIMIT 2",
            "t;t",
            "2",
        ),
        (
            "SELECT f(id + (SELECT max(id) FROM t)) FROM t ORDER BY id LIMIT 1",
            "2",
            "2",
        ),
        (
            "SELECT b(m > 'ok'), b(m BETWEEN 'sad' AND 'ok') FROM t ORDER BY id",
            "t|f;f|t;f|t",
            "",
        ),
    ] {
        assert_eq!(q(&mut s, sql), want, "{sql}");
        assert_eq!(q(&mut s, "SELECT id FROM log ORDER BY id"), log, "{sql}");
        run(&mut s, "DELETE FROM log");
    }
}

#[test]
fn functions_do_not_change_tables_in_use() {
    let st = store();
    let mut s = sess(&st);
    run(
        &mut s,
        "CREATE TABLE t (id INT PRIMARY KEY, v TEXT); INSERT INTO t VALUES (1, 'a');
         CREATE FUNCTION f() RETURNS INT LANGUAGE plpgsql AS $$
         BEGIN CREATE INDEX t_v ON t (v); RETURN 5; END $$;
         CREATE FUNCTION g() RETURNS INT LANGUAGE sql SET work_mem = '64MB' AS 'SELECT 1'",
    );
    for sql in [
        "INSERT INTO t VALUES (f(), 'b')",
        "UPDATE t SET id = f()",
        "DELETE FROM t WHERE id < f()",
        "INSERT INTO t VALUES (1, 'b') ON CONFLICT (id) DO UPDATE SET id = f()",
    ] {
        assert_eq!(code(&mut s, sql), "55006", "{sql}");
    }
    assert_eq!(q(&mut s, "SELECT f()"), "5");
    run(&mut s, "INSERT INTO t VALUES (2, 'b')");
    assert_eq!(q(&mut s, "SELECT id FROM t WHERE v = 'b'"), "2");
    // The statement does not run twice, so it takes the lock once.
    run(&mut s, "SELECT pg_advisory_lock(1), g()");
    run(&mut s, "SELECT pg_advisory_unlock(1)");
    assert_eq!(q(&mut sess(&st), "SELECT pg_try_advisory_lock(1)"), "t");
}

#[test]
fn functions_with_shapes() {
    let mut s = sess(&store());
    run(
        &mut s,
        "CREATE EXTENSION postgis;
         CREATE FUNCTION east(p geometry, by FLOAT8 DEFAULT 1) RETURNS geometry LANGUAGE sql AS
         'SELECT ST_MakePoint(ST_X(p) + by, ST_Y(p))'",
    );
    let sql = "SELECT ST_AsText(east(ST_MakePoint(1, 2))), encode(decode('ff', 'hex'), 'hex')";
    assert_eq!(q(&mut s, sql), "POINT(2 2)|ff");
    let sql = "SELECT format_type(prorettype, NULL), pg_get_function_arguments(oid) FROM pg_proc
               WHERE proname = 'east'";
    assert_eq!(
        q(&mut s, sql),
        "geometry|p geometry, by double precision DEFAULT 1"
    );
    assert_eq!(
        code(
            &mut s,
            "CREATE FUNCTION st_x(a INT) RETURNS INT LANGUAGE sql AS 'SELECT 1'"
        ),
        "0A000"
    );
}
