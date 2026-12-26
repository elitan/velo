-- Checked against PostgreSQL 18: each query is followed by its rows, or by the SQLSTATE it fails with.

-- setup
CREATE TABLE users (id INT PRIMARY KEY, name TEXT NOT NULL, boss INT, score NUMERIC);
CREATE TABLE posts (id INT PRIMARY KEY, author_id INT, title TEXT, views BIGINT, rate FLOAT8, day DATE);
CREATE TABLE comments (id INT PRIMARY KEY, post_id INT, user_id INT, body TEXT);
CREATE TABLE empty (id INT PRIMARY KEY, v INT);
CREATE TABLE nums (i INT, n NUMERIC, f FLOAT8, t TEXT, ts TIMESTAMP);
CREATE INDEX posts_author ON posts (author_id);
CREATE INDEX comments_post ON comments (post_id);
INSERT INTO users VALUES (1, 'ann', NULL, 1.0), (2, 'bob', 1, 2.5), (3, 'cat', 1, 3), (4, 'dan', 2, NULL), (5, 'eve', 9, 10.50);
INSERT INTO posts VALUES (1, 1, 'a', 10, 1, '2025-01-01'), (2, 1, 'b', 20, 2.5, '2025-01-02'), (3, 2, 'c', 30, 0.1, '2025-01-03'), (4, 2, 'bob', 3, 3, NULL), (5, 3, NULL, 5, NULL, '2025-01-05'), (6, NULL, 'f', 6, 6, '2025-01-06'), (77, 2, 'g', 7, 7, '2025-01-07');
INSERT INTO comments VALUES (1, 1, 2, 'x'), (2, 1, 3, 'y'), (3, 3, 1, 'z'), (4, 4, 2, 'x'), (5, 77, 5, NULL), (6, NULL, 1, 'w');
INSERT INTO nums VALUES (1, 1.0, 1, '1', '2025-01-01'), (2, 2.50, 2.5, 'bob', '2025-01-02 12:00'), (3, 0.1, 0.1, 'x', '2025-01-03'), (NULL, NULL, NULL, NULL, NULL);
CREATE VIEW busy AS SELECT author_id AS uid, count(*) AS n FROM posts GROUP BY author_id HAVING count(*) > (SELECT 1);

-- names of the outer row
SELECT (SELECT count(*) FROM posts p WHERE u.id = 2 AND p.author_id = u.id) FROM users u WHERE u.id = 2
=> 3
SELECT u.id, (SELECT count(*) FROM posts p WHERE u.id = 77 AND p.author_id = 2) FROM users u ORDER BY 1
=> 1|0;2|0;3|0;4|0;5|0
SELECT u.id, (SELECT count(*) FROM posts WHERE posts.author_id = u.id AND u.id > 1) FROM users u ORDER BY 1
=> 1|0;2|3;3|1;4|0;5|0
SELECT p.id, (SELECT count(*) FROM posts q WHERE q.author_id = p.author_id AND p.id = 3) FROM posts p ORDER BY 1
=> 1|0;2|0;3|3;4|0;5|0;6|0;77|0
SELECT u.id, (SELECT string_agg(title, ',' ORDER BY p.id) FROM posts p WHERE author_id = u.id) FROM users u ORDER BY 1
=> 1|a,b;2|c,bob,g;3|NULL;4|NULL;5|NULL
SELECT id, (SELECT max(id) FROM posts WHERE author_id = users.id) FROM users ORDER BY 1
=> 1|2;2|77;3|5;4|NULL;5|NULL
SELECT u.id, (SELECT b.name FROM users b WHERE b.id = u.boss) FROM users u ORDER BY 1
=> 1|NULL;2|ann;3|ann;4|bob;5|NULL
SELECT u.id, (SELECT count(*) FROM posts p WHERE p.id > u.boss AND p.id < 5) FROM users u ORDER BY 1
=> 1|0;2|3;3|3;4|2;5|0
SELECT u.id, (SELECT count(*) FROM posts p WHERE p.id BETWEEN u.boss AND u.id) FROM users u ORDER BY 1
=> 1|0;2|2;3|3;4|3;5|0
SELECT u.id, (SELECT p.title FROM posts p WHERE p.author_id = u.id ORDER BY p.id DESC LIMIT 1) FROM users u ORDER BY 1
=> 1|b;2|g;3|NULL;4|NULL;5|NULL
SELECT u.id, (SELECT count(*) FROM posts p WHERE p.rate = u.id) FROM users u ORDER BY 1
=> 1|1;2|0;3|1;4|0;5|0
SELECT u.id, (SELECT count(*) FROM posts p WHERE p.id = u.score) FROM users u ORDER BY 1
=> 1|1;2|0;3|1;4|0;5|0
SELECT u.id, (SELECT count(*) FROM posts p WHERE p.title = u.name) FROM users u ORDER BY 1
=> 1|0;2|1;3|0;4|0;5|0
SELECT u.id, ARRAY(SELECT p.id FROM posts p WHERE p.author_id = u.id ORDER BY p.id) FROM users u ORDER BY 1
=> 1|{1,2};2|{3,4,77};3|{5};4|{};5|{}
SELECT u.id FROM users u ORDER BY (SELECT count(*) FROM posts p WHERE p.author_id = u.id) DESC, u.id
=> 2;1;3;4;5
SELECT CASE WHEN EXISTS (SELECT 1 FROM posts p WHERE p.author_id = u.id) THEN u.name ELSE '-' END FROM users u ORDER BY u.id
=> ann;bob;cat;-;-

-- EXISTS
SELECT u.id FROM users u WHERE EXISTS (SELECT 1 FROM posts p WHERE p.author_id = u.id) ORDER BY 1
=> 1;2;3
SELECT u.id FROM users u WHERE NOT EXISTS (SELECT 1 FROM posts p WHERE p.author_id = u.id) ORDER BY 1
=> 4;5
SELECT u.id FROM users u WHERE NOT EXISTS (SELECT 1 FROM posts p WHERE p.author_id = u.boss) ORDER BY 1
=> 1;5
SELECT count(*) FROM users u WHERE EXISTS (SELECT 1 FROM empty e WHERE e.v = u.id)
=> 0
SELECT count(*) FROM users u WHERE NOT EXISTS (SELECT 1 FROM empty e WHERE e.v = u.id)
=> 5
SELECT count(*) FROM users WHERE EXISTS (SELECT 1 FROM posts)
=> 5
SELECT u.id FROM users u WHERE EXISTS (SELECT 1 FROM posts p JOIN comments c ON c.post_id = p.id WHERE p.author_id = u.id AND c.user_id <> u.id) ORDER BY 1
=> 1;2
SELECT u.id FROM users u WHERE EXISTS (SELECT 1 WHERE u.id = 3)
=> 3
SELECT u.id FROM users u WHERE EXISTS (SELECT author_id FROM posts WHERE author_id = u.id GROUP BY author_id HAVING count(*) > 1) ORDER BY 1
=> 1;2

-- two levels deep
SELECT u.id FROM users u WHERE EXISTS (SELECT 1 FROM posts p WHERE EXISTS (SELECT 1 FROM comments c WHERE c.post_id = p.id AND c.user_id = u.id)) ORDER BY 1
=> 1;2;3;5
SELECT u.id FROM users u WHERE EXISTS (SELECT 1 FROM posts p WHERE p.id IN (SELECT c.post_id FROM comments c WHERE c.user_id = u.id)) ORDER BY 1
=> 1;2;3;5
SELECT u.id, (SELECT count(*) FROM posts p WHERE p.id IN (SELECT c.post_id FROM comments c WHERE c.user_id = u.id)) FROM users u ORDER BY 1
=> 1|1;2|2;3|1;4|0;5|1
SELECT u.id, (SELECT count(*) FROM posts p WHERE p.author_id = u.id AND p.id IN (SELECT c.post_id FROM comments c)) FROM users u ORDER BY 1
=> 1|1;2|3;3|0;4|0;5|0
SELECT u.id, (SELECT (SELECT u.name)) FROM users u ORDER BY 1
=> 1|ann;2|bob;3|cat;4|dan;5|eve
SELECT u.id, (SELECT max((SELECT count(*) FROM comments c WHERE c.post_id = p.id)) FROM posts p WHERE p.author_id = u.id) FROM users u ORDER BY 1
=> 1|2;2|1;3|0;4|NULL;5|NULL
SELECT u.id FROM users u WHERE u.id IN (SELECT p.author_id FROM posts p WHERE p.views > (SELECT avg(q.views) FROM posts q WHERE q.author_id = u.id)) ORDER BY 1
=> 1;2
SELECT u.id, (SELECT count(*) FROM (SELECT p.id FROM posts p WHERE p.author_id = u.id) x) FROM users u ORDER BY 1
=> 1|2;2|3;3|1;4|0;5|0
SELECT u.id, x.n FROM users u CROSS JOIN LATERAL (SELECT count(*) n FROM posts p WHERE p.author_id = u.id AND EXISTS (SELECT 1 FROM comments c WHERE c.post_id = p.id AND c.user_id <> u.id)) x ORDER BY 1
=> 1|1;2|2;3|0;4|0;5|0

-- an inner column hides an outer one
SELECT id FROM users WHERE id IN (SELECT id FROM posts WHERE views > 5) ORDER BY 1
=> 1;2;3
SELECT count(*) FROM users WHERE EXISTS (SELECT 1 FROM posts WHERE id = 77)
=> 5
SELECT id FROM users WHERE EXISTS (SELECT 1 FROM posts WHERE name = 'bob') ORDER BY 1
=> 2
SELECT id FROM users WHERE id IN (SELECT boss FROM posts) ORDER BY 1
=>
SELECT u.id, (SELECT count(*) FROM users u WHERE u.id > 3) FROM users u ORDER BY 1
=> 1|2;2|2;3|2;4|2;5|2
SELECT u.id, (SELECT count(*) FROM (SELECT id AS name FROM posts) p WHERE name = 3) FROM users u ORDER BY 1
=> 1|1;2|1;3|1;4|1;5|1
SELECT u.id, (SELECT count(*) FROM (SELECT id, title FROM posts) AS p (boss) WHERE boss = 3 AND id = 1) FROM users u ORDER BY 1
=> 1|1;2|0;3|0;4|0;5|0
SELECT id, (SELECT count(*) FROM generate_series(1, 9) id WHERE id > 4) FROM users ORDER BY 1
=> 1|5;2|5;3|5;4|5;5|5
SELECT u.id, (SELECT max(g) FROM generate_series(1, u.id) g) FROM users u ORDER BY 1
=> 1|1;2|2;3|3;4|4;5|5

-- NULLs
SELECT id FROM users WHERE id NOT IN (SELECT author_id FROM posts) ORDER BY 1
=>
SELECT id FROM users WHERE id NOT IN (SELECT author_id FROM posts WHERE author_id IS NOT NULL) ORDER BY 1
=> 4;5
SELECT id, id IN (SELECT author_id FROM posts), id NOT IN (SELECT author_id FROM posts) FROM users ORDER BY 1
=> 1|t|f;2|t|f;3|t|f;4|NULL|NULL;5|NULL|NULL
SELECT id, boss IN (SELECT id FROM users), boss NOT IN (SELECT id FROM users) FROM users ORDER BY 1
=> 1|NULL|NULL;2|t|f;3|t|f;4|t|f;5|f|t
SELECT id, boss IN (SELECT v FROM empty), boss NOT IN (SELECT v FROM empty) FROM users ORDER BY 1
=> 1|f|t;2|f|t;3|f|t;4|f|t;5|f|t
SELECT id, boss IN (SELECT boss FROM users WHERE id = 1), id NOT IN (SELECT boss FROM users WHERE id = 1) FROM users ORDER BY 1
=> 1|NULL|NULL;2|NULL|NULL;3|NULL|NULL;4|NULL|NULL;5|NULL|NULL
SELECT u.id, u.boss IN (SELECT p.author_id FROM posts p WHERE p.id = u.id) FROM users u ORDER BY 1
=> 1|NULL;2|t;3|f;4|t;5|f
SELECT u.id, u.id NOT IN (SELECT p.author_id FROM posts p WHERE p.id >= u.id) FROM users u ORDER BY 1
=> 1|f;2|f;3|f;4|NULL;5|NULL
SELECT id, (SELECT v FROM empty) IS NULL, id = (SELECT v FROM empty) FROM users ORDER BY 1
=> 1|t|NULL;2|t|NULL;3|t|NULL;4|t|NULL;5|t|NULL
SELECT id, boss = ANY (SELECT id FROM users), boss <> ALL (SELECT id FROM users) FROM users ORDER BY 1
=> 1|NULL|NULL;2|t|f;3|t|f;4|t|f;5|f|t
SELECT id, id = ANY (SELECT author_id FROM posts), id <> ALL (SELECT author_id FROM posts) FROM users ORDER BY 1
=> 1|t|f;2|t|f;3|t|f;4|NULL|NULL;5|NULL|NULL
SELECT id, id > ALL (SELECT author_id FROM posts WHERE author_id < 3), id < ANY (SELECT author_id FROM posts), boss > ALL (SELECT v FROM empty) FROM users ORDER BY 1
=> 1|f|t|t;2|f|t|t;3|t|NULL|t;4|t|NULL|t;5|t|NULL|t
SELECT id, id = ALL (SELECT author_id FROM posts WHERE id = 1), id <> ANY (SELECT author_id FROM posts WHERE id < 3) FROM users ORDER BY 1
=> 1|t|f;2|f|t;3|f|t;4|f|t;5|f|t

-- mixed types
SELECT i, i IN (SELECT n FROM nums), n IN (SELECT i FROM nums), f IN (SELECT i FROM nums), i IN (SELECT f FROM nums) FROM nums ORDER BY i
=> 1|t|t|t|t;2|NULL|NULL|NULL|NULL;3|NULL|NULL|NULL|NULL;NULL|NULL|NULL|NULL|NULL
SELECT i, n IN (SELECT f FROM nums WHERE f IS NOT NULL), f IN (SELECT n FROM nums WHERE n IS NOT NULL), f NOT IN (SELECT n FROM nums) FROM nums ORDER BY i
=> 1|t|t|f;2|t|t|f;3|t|t|f;NULL|NULL|NULL|NULL
SELECT id, id IN (SELECT score FROM users), score IN (SELECT id FROM users), views IN (SELECT score FROM users) FROM posts JOIN users USING (id) ORDER BY 1
=> 1|t|t|NULL;2|NULL|f|NULL;3|t|t|NULL;4|NULL|NULL|t;5|NULL|f|NULL
SELECT i, ts IN (SELECT day FROM posts WHERE day IS NOT NULL) FROM nums ORDER BY i
=> 1|t;2|f;3|t;NULL|NULL
SELECT id, day IN (SELECT ts FROM nums WHERE ts IS NOT NULL) FROM posts ORDER BY id
=> 1|t;2|f;3|t;4|NULL;5|f;6|f;77|f
SELECT t, t IN (SELECT title FROM posts WHERE title IS NOT NULL) FROM nums ORDER BY i
=> 1|f;bob|t;x|f;NULL|NULL
SELECT i, i IN (SELECT id FROM users UNION ALL SELECT 2.5) FROM nums ORDER BY i
=> 1|t;2|t;3|t;NULL|NULL
SELECT i, f IN (SELECT i FROM nums WHERE i > 0 UNION ALL SELECT 2.5::float8) FROM nums ORDER BY i
=> 1|t;2|t;3|f;NULL|NULL
SELECT DATE '2025-01-01' + 200000000 * g IN (SELECT ts FROM nums WHERE ts IS NOT NULL) FROM generate_series(0, 1) g
=> t;f
SELECT DATE '2025-01-01' + 200000002 IN (SELECT DATE '2025-01-01' + 200000000 + g FROM generate_series(0, 2) g)
=> t
SELECT DATE '2025-01-01' + 200000003 IN (SELECT DATE '2025-01-01' + 200000000 + g FROM generate_series(0, 2) g)
=> f
SELECT TIMESTAMP '2025-01-01' IN (SELECT DATE '2025-01-01' + 200000000 * g FROM generate_series(0, 1) g)
=> t

-- WITH
WITH x AS (SELECT id FROM users WHERE id < 3) SELECT p.id FROM posts p WHERE p.author_id IN (SELECT id FROM x) ORDER BY 1
=> 1;2;3;4;77
WITH x AS (SELECT id, boss FROM users) SELECT u.id, (SELECT count(*) FROM x WHERE x.boss = u.id) FROM users u ORDER BY 1
=> 1|2;2|1;3|0;4|0;5|0
SELECT u.id, (WITH c AS (SELECT p.id FROM posts p WHERE p.author_id = u.id) SELECT count(*) FROM posts t WHERE t.id IN (SELECT id FROM c)) FROM users u ORDER BY 1
=> 1|2;2|3;3|1;4|0;5|0
SELECT u.id, (WITH c AS (SELECT p.id FROM posts p WHERE p.author_id = u.id), d AS (SELECT id + 1 AS id FROM c) SELECT count(*) FROM posts t WHERE t.id IN (WITH e AS (SELECT * FROM d) SELECT id FROM e)) FROM users u ORDER BY 1
=> 1|2;2|2;3|1;4|0;5|0
SELECT u.id, (WITH c AS (SELECT p.id FROM posts p WHERE p.author_id = u.id) SELECT count(*) FROM posts t WHERE EXISTS (SELECT 1 FROM c WHERE c.id = t.id + 1)) FROM users u ORDER BY 1
=> 1|1;2|2;3|1;4|0;5|0
SELECT u.id, (WITH RECURSIVE r AS (SELECT u.id AS n UNION ALL SELECT n + 1 FROM r WHERE n < 4) SELECT count(*) FROM posts t WHERE t.id IN (SELECT n FROM r)) FROM users u ORDER BY 1
=> 1|4;2|3;3|2;4|1;5|1
WITH RECURSIVE r AS (SELECT id, 0 AS depth FROM users WHERE boss IS NULL UNION ALL SELECT u.id, r.depth + 1 FROM users u JOIN r ON u.boss = r.id WHERE u.id NOT IN (SELECT id FROM empty)) SELECT * FROM r ORDER BY 1
=> 1|0;2|1;3|1;4|2
WITH x AS (SELECT 1 AS id) SELECT u.id, (WITH x AS (SELECT u.id + 1 AS id) SELECT count(*) FROM posts p WHERE p.id IN (SELECT id FROM x)) + (SELECT id FROM x) FROM users u ORDER BY 1
=> 1|2;2|2;3|2;4|2;5|2

-- views, whole rows
SELECT u.id, (SELECT n FROM busy WHERE uid = u.id) FROM users u ORDER BY 1
=> 1|2;2|3;3|NULL;4|NULL;5|NULL
SELECT u.id FROM users u WHERE u.id IN (SELECT uid FROM busy) ORDER BY 1
=> 1;2
SELECT u.id, (SELECT to_json(e) FROM (SELECT p.id, p.title FROM posts p WHERE p.author_id = u.id ORDER BY p.id LIMIT 1) e) IS NULL FROM users u ORDER BY 1
=> 1|f;2|f;3|f;4|t;5|t

-- aggregates around and inside
SELECT author_id, count(*) FROM posts p GROUP BY author_id HAVING count(*) >= (SELECT count(*) FROM comments c WHERE c.user_id = p.author_id) ORDER BY 1
=> 1|2;2|3;3|1;NULL|1
SELECT count(*) FILTER (WHERE id IN (SELECT author_id FROM posts)) FROM users
=> 3
SELECT sum((SELECT count(*) FROM posts p WHERE p.author_id = u.id)) FROM users u
=> 6
SELECT u.id, (SELECT count(*) FROM posts p WHERE p.author_id = u.id UNION SELECT 9 WHERE u.id = 9) FROM users u ORDER BY 1
=> 1|2;2|3;3|1;4|0;5|0

-- one row at most, checked only when it runs
SELECT u.id, CASE WHEN u.id < 0 THEN (SELECT id FROM posts) ELSE 0 END FROM users u ORDER BY 1
=> 1|0;2|0;3|0;4|0;5|0
SELECT u.id, (SELECT p.id FROM posts p WHERE p.author_id = u.id) FROM users u WHERE u.id = 3
=> 3|5

-- volatile functions
SELECT count(DISTINCT r) FROM (SELECT (SELECT random()) AS r FROM users) x
=> 1
SELECT count(DISTINCT r) FROM (SELECT (SELECT random() WHERE u.id > 0) AS r FROM users u) x
=> 5

-- joins
SELECT p.id, u.id FROM posts p JOIN users u ON u.id = p.author_id AND EXISTS (SELECT 1 FROM comments c WHERE c.post_id = p.id AND c.user_id <> u.id) ORDER BY 1
=> 1|1;3|2;77|2
SELECT p.id FROM posts p JOIN users u ON u.id = p.author_id WHERE p.id IN (SELECT post_id FROM comments) AND u.id = (SELECT min(b.id) FROM users b WHERE b.id >= u.id) ORDER BY 1
=> 1;3;4;77
SELECT x.id, (SELECT count(*) FROM users x, (posts p JOIN comments c ON c.user_id = x.id)) FROM users x ORDER BY 1
=> 1|70;2|70;3|35;4|0;5|35
SELECT x.id, (SELECT count(*) FROM users x JOIN (posts p JOIN comments c ON c.user_id = x.id) ON true) FROM users x ORDER BY 1
=> 1|70;2|70;3|35;4|0;5|35
SELECT x.id, (SELECT count(*) FROM users x, (posts p JOIN comments c ON c.user_id = boss)) FROM users x ORDER BY 1
=> 1|0;2|70;3|70;4|70;5|0

-- errors
SELECT u.id, (SELECT p.id FROM posts p WHERE p.author_id = u.id) FROM users u
=> error 21000
SELECT (SELECT id FROM posts)
=> error 21000
SELECT u.id FROM users u WHERE u.id = (SELECT nope FROM posts)
=> error 42703
SELECT u.id FROM users u WHERE EXISTS (SELECT 1 FROM posts p WHERE p.nope = u.id)
=> error 42703
SELECT u.id FROM users u WHERE EXISTS (SELECT 1 FROM posts p WHERE p.id = u.nope)
=> error 42703
SELECT u.id FROM users u WHERE EXISTS (SELECT 1 FROM missing m WHERE m.id = u.id)
=> error 42P01
