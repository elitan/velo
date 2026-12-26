--
-- PostgreSQL database dump
--

\restrict kvistfixture

-- Dumped from database version 18.6 (Homebrew)
-- Dumped by pg_dump version 18.6 (Homebrew)

SET statement_timeout = 0;
SET lock_timeout = 0;
SET idle_in_transaction_session_timeout = 0;
SET transaction_timeout = 0;
SET client_encoding = 'UTF8';
SET standard_conforming_strings = on;
SELECT pg_catalog.set_config('search_path', '', false);
SET check_function_bodies = false;
SET xmloption = content;
SET client_min_messages = warning;
SET row_security = off;

--
-- Name: billing; Type: SCHEMA; Schema: -; Owner: app
--

CREATE SCHEMA billing;


ALTER SCHEMA billing OWNER TO app;

--
-- Name: pgcrypto; Type: EXTENSION; Schema: -; Owner: -
--

CREATE EXTENSION IF NOT EXISTS pgcrypto WITH SCHEMA public;


--
-- Name: EXTENSION pgcrypto; Type: COMMENT; Schema: -; Owner: 
--

COMMENT ON EXTENSION pgcrypto IS 'cryptographic functions';


--
-- Name: mood; Type: TYPE; Schema: public; Owner: app
--

CREATE TYPE public.mood AS ENUM (
    'ok',
    'it''s bad; really'
);


ALTER TYPE public.mood OWNER TO app;

SET default_tablespace = '';

SET default_table_access_method = heap;

--
-- Name: orders; Type: TABLE; Schema: billing; Owner: app
--

CREATE TABLE billing.orders (
    id bigint NOT NULL,
    user_id integer,
    total numeric(10,2),
    dbl numeric GENERATED ALWAYS AS ((total * (2)::numeric)) STORED
);


ALTER TABLE billing.orders OWNER TO app;

--
-- Name: orders_id_seq; Type: SEQUENCE; Schema: billing; Owner: app
--

ALTER TABLE billing.orders ALTER COLUMN id ADD GENERATED ALWAYS AS IDENTITY (
    SEQUENCE NAME billing.orders_id_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1
);


--
-- Name: users; Type: TABLE; Schema: public; Owner: app
--

CREATE TABLE public.users (
    id integer NOT NULL,
    name text DEFAULT 'a;b'::text NOT NULL,
    email character varying(80),
    m public.mood,
    data jsonb,
    tags text[],
    created timestamp with time zone DEFAULT now(),
    blob bytea,
    price numeric(10,2),
    CONSTRAINT nm CHECK ((name <> ';'::text))
);


ALTER TABLE public.users OWNER TO app;

--
-- Name: TABLE users; Type: COMMENT; Schema: public; Owner: app
--

COMMENT ON TABLE public.users IS 'people; ''quoted'' -- not a comment';


--
-- Name: COLUMN users.name; Type: COMMENT; Schema: public; Owner: app
--

COMMENT ON COLUMN public.users.name IS 'x;y';


--
-- Name: users_id_seq; Type: SEQUENCE; Schema: public; Owner: app
--

CREATE SEQUENCE public.users_id_seq
    AS integer
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1;


ALTER SEQUENCE public.users_id_seq OWNER TO app;

--
-- Name: users_id_seq; Type: SEQUENCE OWNED BY; Schema: public; Owner: app
--

ALTER SEQUENCE public.users_id_seq OWNED BY public.users.id;


--
-- Name: v; Type: VIEW; Schema: public; Owner: app
--

CREATE VIEW public.v AS
 SELECT u.name,
    sum(o.total) AS s
   FROM (public.users u
     JOIN billing.orders o ON ((o.user_id = u.id)))
  GROUP BY u.name;


ALTER VIEW public.v OWNER TO app;

--
-- Name: users id; Type: DEFAULT; Schema: public; Owner: app
--

ALTER TABLE ONLY public.users ALTER COLUMN id SET DEFAULT nextval('public.users_id_seq'::regclass);


--
-- Data for Name: orders; Type: TABLE DATA; Schema: billing; Owner: app
--

COPY billing.orders (id, user_id, total) FROM stdin;
1	2	1.00
2	3	2.00
3	1	3.00
4	2	4.00
5	3	5.00
6	1	6.00
7	2	7.00
8	3	8.00
9	1	9.00
10	2	10.00
11	3	11.00
12	1	12.00
13	2	13.00
14	3	14.00
15	1	15.00
16	2	16.00
17	3	17.00
18	1	18.00
19	2	19.00
20	3	20.00
\.


--
-- Data for Name: users; Type: TABLE DATA; Schema: public; Owner: app
--

COPY public.users (id, name, email, m, data, tags, created, blob, price) FROM stdin;
1	tab\tnl\nback\\slash;	a@x	it's bad; really	{"a": "$$;"}	{x;y,z}	2026-12-24 18:00:00+00	\\x00ff	1.50
2	\\.	b@x	\N	\N	\N	2026-12-24 18:00:00+00	\N	\N
3	åäö'	c@x	ok	[]	{}	2026-12-24 18:00:00+00	\\x	2.00
\.


--
-- Name: orders_id_seq; Type: SEQUENCE SET; Schema: billing; Owner: app
--

SELECT pg_catalog.setval('billing.orders_id_seq', 20, true);


--
-- Name: users_id_seq; Type: SEQUENCE SET; Schema: public; Owner: app
--

SELECT pg_catalog.setval('public.users_id_seq', 3, true);


--
-- Name: orders orders_pkey; Type: CONSTRAINT; Schema: billing; Owner: app
--

ALTER TABLE ONLY billing.orders
    ADD CONSTRAINT orders_pkey PRIMARY KEY (id);


--
-- Name: users users_email_key; Type: CONSTRAINT; Schema: public; Owner: app
--

ALTER TABLE ONLY public.users
    ADD CONSTRAINT users_email_key UNIQUE (email);


--
-- Name: users users_pkey; Type: CONSTRAINT; Schema: public; Owner: app
--

ALTER TABLE ONLY public.users
    ADD CONSTRAINT users_pkey PRIMARY KEY (id);


--
-- Name: o_u; Type: INDEX; Schema: billing; Owner: app
--

CREATE INDEX o_u ON billing.orders USING btree (user_id) WHERE (total > (0)::numeric);


--
-- Name: orders orders_user_id_fkey; Type: FK CONSTRAINT; Schema: billing; Owner: app
--

ALTER TABLE ONLY billing.orders
    ADD CONSTRAINT orders_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id) ON DELETE CASCADE;


--
-- Name: TABLE users; Type: ACL; Schema: public; Owner: app
--

GRANT SELECT ON TABLE public.users TO ro;


--
-- Name: DEFAULT PRIVILEGES FOR TABLES; Type: DEFAULT ACL; Schema: -; Owner: postgres
--

ALTER DEFAULT PRIVILEGES FOR ROLE postgres GRANT SELECT ON TABLES TO ro;


--
-- Name: notes; Type: TABLE DATA; Schema: public; Owner: app
--

/* Added by hand /* nested; */ with a ; and a ' in it. */
CREATE TABLE public.notes (id integer PRIMARY KEY, body text);
INSERT INTO public.notes VALUES (1, $body$BEGIN; -- not a comment
  PERFORM 'it''s $$ here';
END;$body$); INSERT INTO public.notes VALUES (2, $$a;b$$), (3, E'it\'s;\n');

COPY public.notes (id, body) FROM stdin WITH (FORMAT csv, HEADER);
id,body
4,"two
lines; ""quoted"""
5,
\.


--
-- PostgreSQL database dump complete
--

\unrestrict kvistfixture

