-- A regclass is shown as the name of the relation. Tools like Drizzle Kit look for serial columns with it.
create table rg(id serial primary key, a int, b bigserial, i int generated always as identity);
create schema rs; create table rs.rt(id int);
select 'rg'::regclass;
select 'rs.rt'::regclass as x, 'rg_id_seq'::regclass, 'rg_pkey'::regclass;
select null::regclass, 0::regclass, 99999999::regclass;
select 'missing'::regclass;
select 'rg'::regclass::oid = 'rg'::regclass, 'rg'::regclass::text;
select pg_get_serial_sequence('"public"."rg"', 'id'), pg_get_serial_sequence('"public"."rg"', 'id')::regclass;
select a.attname, pg_get_serial_sequence('"public"."rg"', a.attname)::regclass as seq_name from pg_attribute a where a.attrelid = 'rg'::regclass and a.attnum > 0 order by a.attnum;
select distinct attrelid::regclass from pg_attribute where attrelid = 'rg'::regclass;
select attrelid::regclass, count(*) from pg_attribute where attrelid = 'rg'::regclass and attnum > 0 group by attrelid::regclass;
select 'rg'::regclass union all select 'rs.rt'::regclass;
with t as (select 'rg'::regclass as oid) select relname, c.oid::regclass from pg_class c join t on c.oid = t.oid;
select relname from pg_class where oid in (select 'rg'::regclass);
