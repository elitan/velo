-- Infinite numbers.
select 'inf'::float8, '-inf'::float8, 'Infinity'::float8, '-infinity'::float4, 'nan'::float8;
select 'inf'::float8::text, 'x' || 'inf'::float8, concat('-inf'::float8);
select array['inf'::float8, '-inf'::float8, 'nan'::float8], array['inf'::float8]::text;
select '{inf,-Infinity,NaN}'::float8[];
select to_json('inf'::float8), to_jsonb('-inf'::float8);
select 'inf'::numeric, '-inf'::numeric, 'inf'::float8::numeric, 'inf'::numeric::float8;
create table inf_t(f float8 default 'inf', g float4, a float8[], h float8 generated always as (-f) stored);
insert into inf_t values (default, '-inf', array['inf'::float8, 1]);
insert into inf_t values ('infinity', '+inf', '{-inf}');
select * from inf_t;
select f::text, g::text, a::text from inf_t;
copy inf_t to stdout;
copy inf_t to stdout csv;
copy inf_t from stdin csv;
< -Infinity,inf,{Infinity}\n
select count(*) from inf_t where f = 'Infinity';
select string_agg(f::text, ','), array_agg(g), max(f), min(g), sum(f), avg(f) from inf_t;
select 'inf'::float8 - 'inf'::float8, 'inf'::float8 * 0, 1 / 'inf'::float8;
select 1e308::float8 * 10;
