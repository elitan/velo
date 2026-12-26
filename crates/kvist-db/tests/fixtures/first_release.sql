CREATE TABLE users (id SERIAL PRIMARY KEY, email TEXT UNIQUE NOT NULL, age INT CHECK (age >= 0), bio TEXT DEFAULT 'none')
INSERT INTO users (email, age) VALUES ('a@x', 10), ('b@x', 20), ('c@x', 30)
CREATE TABLE orders (id BIGSERIAL PRIMARY KEY, user_id INT REFERENCES users(id) ON DELETE CASCADE, total NUMERIC(10,2) NOT NULL, placed TIMESTAMPTZ, due DATE, wait INTERVAL, local TIMESTAMP)
INSERT INTO orders (user_id, total, placed, due, wait, local) VALUES (1, 10.50, '2025-01-02 03:04:05+00', '2025-02-03', '1 day', '2025-01-02 03:04:05'), (1, 20.25, '2025-01-03 03:04:05+00', '2025-02-04', '2 hours', '2025-01-03 03:04:05'), (2, 9, '2025-01-04 03:04:05+00', '2025-02-05', '3 months', '2025-01-04 03:04:05')
CREATE INDEX orders_total ON orders (total)
CREATE INDEX orders_local ON orders (local)
CREATE TABLE prices (amount NUMERIC PRIMARY KEY, label TEXT)
INSERT INTO prices VALUES (1.5, 'low'), (2.75, 'mid'), (100, 'high'), (-3.25, 'neg')
CREATE TABLE keyless (a INT, b TEXT)
INSERT INTO keyless VALUES (1, 'one'), (2, 'two'), (2, 'two')
CREATE TABLE types (id INT PRIMARY KEY, u UUID, j JSONB, r REAL, d DOUBLE PRECISION, b BYTEA, arr INT[], tarr TEXT[], bo BOOLEAN)
INSERT INTO types VALUES (1, 'a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11', '{"a": 1, "b": [1,2.5]}', 1.5, 2.5, '\x0102', '{1,2,3}', '{"x","y z"}', true)
CREATE INDEX types_j ON types USING gin (j)
CREATE TABLE docs (id SERIAL PRIMARY KEY, body TEXT, emb VECTOR(3))
INSERT INTO docs (body, emb) VALUES ('the quick brown fox', '[1,0,0]'), ('lazy dogs sleep', '[0,1,0]'), ('quick databases branch', '[0,0,1]')
CREATE INDEX docs_fts ON docs USING bm25 (body)
CREATE INDEX docs_vec ON docs USING hnsw (emb)
CREATE TABLE multi (a INT, b TEXT, c INT, PRIMARY KEY (a, b), UNIQUE (b, c), CHECK (c > 0))
INSERT INTO multi VALUES (1, 'x', 1), (1, 'y', 2)
CREATE VIEW v_simple AS SELECT id, email FROM users WHERE age > 15
CREATE VIEW v_cte AS WITH big AS (SELECT * FROM orders WHERE total > 9.5) SELECT user_id, count(*) AS n FROM big GROUP BY user_id
CREATE VIEW v_join AS SELECT u.email, o.total FROM users u JOIN orders o ON o.user_id = u.id ORDER BY o.total DESC
CREATE TABLE moved (a INT PRIMARY KEY, b TEXT, c TEXT UNIQUE, u INT REFERENCES users(id))
INSERT INTO moved VALUES (1, 'x', 'c1', 2), (2, 'y', 'c2', 3)
ALTER TABLE moved DROP COLUMN b
CREATE TABLE cut (a INT PRIMARY KEY, b TEXT, c TEXT UNIQUE)
INSERT INTO cut VALUES (1, 'x', 'c1'), (2, 'y', 'c2')
ALTER TABLE cut DROP COLUMN b
CREATE TABLE cut_last (a INT PRIMARY KEY, b TEXT, c TEXT UNIQUE, d TEXT)
INSERT INTO cut_last VALUES (1, 'x', 'c1', 'd1'), (2, 'y', 'c2', 'd2')
CREATE INDEX cut_last_d ON cut_last (d)
ALTER TABLE cut_last DROP COLUMN d
CREATE TABLE merged (id INT PRIMARY KEY, x TEXT)
INSERT INTO merged VALUES (1, 'a')
-- branch side main
ALTER TABLE merged ADD COLUMN extra INT DEFAULT 7 -- on side
INSERT INTO merged VALUES (2, 'b'), (3, 'c')
-- merge side main
-- drop side
-- snapshot s1 main
-- checkpoint
-- branch dev main
INSERT INTO users (email, age) VALUES ('dev@x', 44) -- on dev
UPDATE orders SET total = 11.75 WHERE id = 1 -- on dev
ALTER TABLE users ADD COLUMN extra INT DEFAULT 5 -- on dev
DELETE FROM keyless WHERE a = 1 -- on main
INSERT INTO users (email, age) VALUES ('main@x', 55) -- on main
