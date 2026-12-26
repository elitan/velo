-- COPY in the text and CSV formats
drop table if exists c1; drop table if exists c2; drop table if exists cg; drop view if exists cv;
create table c1(id int, a text, b text default 'dflt');
create table c2(id int primary key, n int not null, f float8, d date, j jsonb, arr int[], y bytea, bo bool, nu numeric(6,2), ts timestamp, check (n < 1000));
create table cg(id int, g int generated always as (id*2) stored, s serial);
create view cv as select * from c1;
copy c1 from stdin with (format csv)
< 1,a,b\n
select * from c1; truncate c1 restart identity;
copy c1 from stdin with (format csv)
< 1,"a,1","b\nc"\n2,"q""q",\n3,"",""\n4,,\n
select * from c1; truncate c1 restart identity;
copy c1 from stdin with (format csv)
< 1,"a
<  b"
< "c",d\r
< \n2,x,y
select * from c1; truncate c1 restart identity;
copy c1 from stdin with (format csv)
< 1,a,b\r\n2,c,d\r\n
select * from c1; truncate c1 restart identity;
copy c1 from stdin with (format csv)
< 1,a,b\r2,c,d\r
select * from c1; truncate c1 restart identity;
copy c1 from stdin with (format csv)
< 1,a,b\n2,c,d\r\n
select * from c1; truncate c1 restart identity;
copy c1 from stdin with (format csv)
< 1,a,b\r\n2,c,d\n
select * from c1; truncate c1 restart identity;
copy c1 from stdin with (format csv)
< 1,a\rx,b\n
select * from c1; truncate c1 restart identity;
copy c1 from stdin with (format csv)
< 1,"a\rx\r\n","b\n"\n
select * from c1; truncate c1 restart identity;
copy c1 from stdin with (format csv)
< 1,a\n
select * from c1; truncate c1 restart identity;
copy c1 from stdin with (format csv)
< 1,a,b,c\n
select * from c1; truncate c1 restart identity;
copy c1 from stdin with (format csv)
< \n
select * from c1; truncate c1 restart identity;
copy c1 from stdin with (format csv)
< 1,a,b\n\n
select * from c1; truncate c1 restart identity;
copy c1 from stdin with (format csv)
copy c1 from stdin with (format csv)
< 1,"abc,d\n
select * from c1; truncate c1 restart identity;
copy c1 from stdin with (format csv)
< x,a,b\n
select * from c1; truncate c1 restart identity;
copy c1 from stdin with (format csv)
< 1,a,b\n\\.\n2,c,d\n
select * from c1; truncate c1 restart identity;
copy c1 from stdin with (format csv)
< 1,a,b\n\\.
select * from c1; truncate c1 restart identity;
copy c1 from stdin with (format csv)
< \\.\n
select * from c1; truncate c1 restart identity;
copy c1 from stdin with (format csv)
< 1,\\.,b\n
select * from c1; truncate c1 restart identity;
copy c1 from stdin with (format csv)
< 1,"\\.",b\n
select * from c1; truncate c1 restart identity;
copy c1 from stdin with (format csv)
< 1,ab"c,d"e,f\n
select * from c1; truncate c1 restart identity;
copy c1 from stdin with (format csv)
< 1,"a"b"c",z\n
select * from c1; truncate c1 restart identity;
copy c1 from stdin with (format csv)
<  1 , a , b \n
select * from c1; truncate c1 restart identity;
copy c1 from stdin with (format csv)
< 1, "a" ,b\n
select * from c1; truncate c1 restart identity;
copy c1 from stdin with (format csv)
< 1,\xc3\xa5\xc3\xa4\xc3\xb6\xf0\x9f\x8e\x89,"\xc3\xa9,\xc3\xa8"\n
select * from c1; truncate c1 restart identity;
copy c1 from stdin with (format csv)
< 1,\xff,b\n
select * from c1; truncate c1 restart identity;
copy c1 from stdin with (format csv)
< 1,a\x00b,b\n
select * from c1; truncate c1 restart identity;
copy c1 from stdin with (format csv)
< 1,\xc3
< \xa5,b\n
select * from c1; truncate c1 restart identity;
copy c1 from stdin with (format csv)
< 1,\\N,\\n\n
select * from c1; truncate c1 restart identity;
copy c1 from stdin csv header
< id,a,b\n1,x,y\n
select * from c1; truncate c1 restart identity;
copy c1 from stdin with csv header delimiter ';' quote ''''
< id;a;b\n1;'x;';y\n
select * from c1; truncate c1 restart identity;
copy c1 from stdin (format csv, header false)
< 1,x,y\n
select * from c1; truncate c1 restart identity;
copy c1 from stdin (format csv, header match)
< id,a,b\n1,x,y\n
select * from c1; truncate c1 restart identity;
copy c1 from stdin (format csv, header match)
< id,a\n1,x,y\n
select * from c1; truncate c1 restart identity;
copy c1 from stdin (format csv, header match)
< id,A,b\n
select * from c1; truncate c1 restart identity;
copy c1 from stdin (format csv, header match)
< ,a,b\n
select * from c1; truncate c1 restart identity;
copy c1 from stdin (format csv, header)
copy c1 from stdin (format csv, header)
< "id\n",a,b\n1,2,3\n
select * from c1; truncate c1 restart identity;
copy c1 from stdin (format csv, header)
< id,a,b\nx,2,3\n
select * from c1; truncate c1 restart identity;
copy c1 from stdin (format csv, escape '\')
< 1,"a\\"b\\\\c\\d",x\n
select * from c1; truncate c1 restart identity;
copy c1 from stdin (format csv, null 'NULL')
< 1,NULL,"NULL"\n2,,""\n
select * from c1; truncate c1 restart identity;
copy c1 from stdin (format csv, null 'x', force_null (a), force_not_null (b))
< 1,"x",x\n
select * from c1; truncate c1 restart identity;
copy c1 from stdin (format csv, force_not_null *)
< 1,,\n
select * from c1; truncate c1 restart identity;
copy c1 from stdin (format csv, force_null *)
< 1,"",""\n
select * from c1; truncate c1 restart identity;
copy c1 from stdin (format csv, force_not_null (zz))
< 1,,\n
select * from c1; truncate c1 restart identity;
copy c1(id,a) from stdin (format csv, force_null (b))
< 1,,\n
select * from c1; truncate c1 restart identity;
copy c1 from stdin (format csv, default '\D')
< 1,\\D,\\D\n2,"\\D",x\n
select * from c1; truncate c1 restart identity;
copy c1 from stdin (default 'DD')
< 1\tDD\tDD\n
select * from c1; truncate c1 restart identity;
copy c1(id,a) from stdin csv
< 1,x\n
select * from c1; truncate c1 restart identity;
copy c1(b,id) from stdin csv
< 1,2\n
select * from c1; truncate c1 restart identity;
copy c1(id,zz) from stdin csv
< 1,2\n
select * from c1; truncate c1 restart identity;
copy c1(id,id) from stdin csv
< 1,2\n
select * from c1; truncate c1 restart identity;
copy c1 from stdin (format csv, delimiter '	')
< 1\ta\tb\n
select * from c1; truncate c1 restart identity;
copy c1 from stdin (delimiter '|')
< 1|a\\|b|c\n
select * from c1; truncate c1 restart identity;
copy c1 from stdin (delimiter '|', null '')
< 1||c\n
select * from c1; truncate c1 restart identity;
copy c1 from stdin (header)
< id\ta\tb\n1\tx\ty\n
select * from c1; truncate c1 restart identity;
copy c1 from stdin (header match)
< id\ta\tc\n1\tx\ty\n
select * from c1; truncate c1 restart identity;
copy c1 from stdin
< 1\ta\tb\n
select * from c1; truncate c1 restart identity;
copy c1 from stdin
< 1\ta\\tb\\n\\r\\b\\f\\v\\\\\\x41\\101\\q\t\\N\n
select * from c1; truncate c1 restart identity;
copy c1 from stdin
< 1\t\\N\n
select * from c1; truncate c1 restart identity;
copy c1 from stdin
< 1\ta\tb\tc\n
select * from c1; truncate c1 restart identity;
copy c1 from stdin
copy c1 from stdin
< \n
select * from c1; truncate c1 restart identity;
copy c1 from stdin
< 1\ta\tb\n\\.\n
select * from c1; truncate c1 restart identity;
copy c1 from stdin
< 1\ta\tb\n\\.\nzz
select * from c1; truncate c1 restart identity;
copy c1 from stdin
< 1\ta\\\nb\tc\n
select * from c1; truncate c1 restart identity;
copy c1 from stdin
< 1\ta\tb\\
select * from c1; truncate c1 restart identity;
copy c1 from stdin
< 1\ta\tb
select * from c1; truncate c1 restart identity;
copy c1 from stdin
< x\ta\tb\n
select * from c1; truncate c1 restart identity;
copy c1 from stdin
< 1\ta\r\n
select * from c1; truncate c1 restart identity;
copy c1 from stdin
< 1\ta\tb\r\n2\tc\td\n
select * from c1; truncate c1 restart identity;
copy c1 from stdin
< 1\ta\tb\n2\tc\td\r\n
select * from c1; truncate c1 restart identity;
copy c1 from stdin
< 1\t\\xff\tb\n
select * from c1; truncate c1 restart identity;
copy c1 from stdin
< 1\t\\.\tb\n
select * from c1; truncate c1 restart identity;
copy c1 from stdin
< 1\ta\tb\\.\n
select * from c1; truncate c1 restart identity;
copy c1 from stdin
< 1\ta\tb\n\\.x\n
select * from c1; truncate c1 restart identity;
copy c1 from stdin
< \\N\t\\\\N\t\\N\n
select * from c1; truncate c1 restart identity;
copy c1 from stdin
< 1\t\\x4\\7\\08\tx\n
select * from c1; truncate c1 restart identity;
copy c2 from stdin csv
< 1,2,1.5,2020-01-02,"{""a"":1}","{1,2}",\\x00ff,t,3.14159,2020-01-01 00:00:00+00\n
select * from c2; truncate c2 restart identity;
copy c2 from stdin csv
< 1,2,,,,,,,,\n1,3,,,,,,,,\n
select * from c2; truncate c2 restart identity;
copy c2 from stdin csv
< 1,,,,,,,,,\n
select * from c2; truncate c2 restart identity;
copy c2 from stdin csv
< 1,5000,,,,,,,,\n
select * from c2; truncate c2 restart identity;
copy c2 from stdin csv
< 1,2,x,,,,,,,\n
select * from c2; truncate c2 restart identity;
copy c2 from stdin csv
< 1,2,,,,x,,,,\n
select * from c2; truncate c2 restart identity;
copy c2 from stdin csv
< 1,2,,,,,,maybe,,\n
select * from c2; truncate c2 restart identity;
copy c2 from stdin csv
< 1,2,,,,,,,99999,\n
select * from c2; truncate c2 restart identity;
copy c2 from stdin csv
< 99999999999,2,,,,,,,,\n
select * from c2; truncate c2 restart identity;
copy c2 from stdin csv
< "",2,,,,,,,,\n
select * from c2; truncate c2 restart identity;
copy c2 from stdin csv
< 1,999999999999999999999999999999999999999999999999999999999999999999999999999999999999999999999999999999999999999999999999999999999999999999999999999999,,,,,,,,\n
select * from c2; truncate c2 restart identity;
copy cg from stdin csv
< 1,1\n
select * from cg; truncate cg restart identity;
copy cg(id) from stdin csv
< 1\n2\n
select * from cg; truncate cg restart identity;
copy cg(id,g) from stdin csv
< 1,2\n
select * from cg; truncate cg restart identity;
copy nope from stdin
< 1\n
copy c1 from stdin (format csv); select 1
< 1,a,b\n
select * from c1; truncate c1 restart identity;
copy c1 from stdin (format csv, delimiter ',,')
copy c1 from stdin (format csv, delimiter '')
copy c1 from stdin (format csv, delimiter E'\n')
copy c1 from stdin (delimiter 'a')
copy c1 from stdin (delimiter '\')
copy c1 from stdin (delimiter '.')
copy c1 from stdin (format csv, quote 'ab')
copy c1 from stdin (format csv, quote ',')
copy c1 from stdin (quote '"')
copy c1 from stdin (escape 'x')
copy c1 from stdin (format csv, escape 'xx')
copy c1 from stdin (force_quote *)
copy c1 from stdin (format csv, force_quote *)
copy c1 from stdin (force_null (a))
copy c1 from stdin (force_not_null (a))
copy c1 from stdin (format csv, null E'a\nb')
copy c1 from stdin (null E'\r')
copy c1 from stdin (format csv, null ',')
copy c1 from stdin (format csv, null 'a"')
copy c1 from stdin (delimiter ',', null 'a,b')
copy c1 from stdin (format csv, format csv)
copy c1 from stdin (header, header)
copy c1 from stdin (delimiter ',', delimiter ',')
copy c1 from stdin (format xml)
copy c1 from stdin (format text, header maybe)
copy c1 from stdin (nope 1)
copy c1 from stdin (nope)
copy c1 from stdin (format csv, default 'x', null 'x')
copy c1 from stdin (default E'\n')
copy c1 from stdin (default ',', format csv)
copy c1 from stdin (header 2)
copy c1 from stdin (header 'match')
copy c1 from stdin (header 0)
copy c1 from stdin (header on)
copy c1 from stdin (header off)
copy c1 from stdin (encoding 'utf8')
copy c1 from stdin (on_error stop)
copy c1 from stdin (on_error what)
copy c1 from stdin (format csv, header true, quote '''', escape '"')
copy c1 from stdin (log_verbosity default)
copy c1 from stdin (format 'csv')
copy c1 from stdin (FORMAT CSV, HEADER TRUE)
copy c1 from stdin ()
copy c1 to stdout (format csv, delimiter ',,')
copy c1 to stdout (format csv, delimiter '')
copy c1 to stdout (format csv, delimiter E'\n')
copy c1 to stdout (delimiter 'a')
copy c1 to stdout (delimiter '\')
copy c1 to stdout (delimiter '.')
copy c1 to stdout (format csv, quote 'ab')
copy c1 to stdout (format csv, quote ',')
copy c1 to stdout (quote '"')
copy c1 to stdout (escape 'x')
copy c1 to stdout (format csv, escape 'xx')
copy c1 to stdout (force_quote *)
copy c1 to stdout (format csv, force_quote *)
copy c1 to stdout (force_null (a))
copy c1 to stdout (force_not_null (a))
copy c1 to stdout (format csv, null E'a\nb')
copy c1 to stdout (null E'\r')
copy c1 to stdout (format csv, null ',')
copy c1 to stdout (format csv, null 'a"')
copy c1 to stdout (delimiter ',', null 'a,b')
copy c1 to stdout (format csv, format csv)
copy c1 to stdout (header, header)
copy c1 to stdout (delimiter ',', delimiter ',')
copy c1 to stdout (format xml)
copy c1 to stdout (format text, header maybe)
copy c1 to stdout (nope 1)
copy c1 to stdout (nope)
copy c1 to stdout (format csv, default 'x', null 'x')
copy c1 to stdout (default E'\n')
copy c1 to stdout (default ',', format csv)
copy c1 to stdout (header 2)
copy c1 to stdout (header 'match')
copy c1 to stdout (header 0)
copy c1 to stdout (header on)
copy c1 to stdout (header off)
copy c1 to stdout (encoding 'utf8')
copy c1 to stdout (on_error stop)
copy c1 to stdout (on_error what)
copy c1 to stdout (format csv, header true, quote '''', escape '"')
copy c1 to stdout (log_verbosity default)
copy c1 to stdout (format 'csv')
copy c1 to stdout (FORMAT CSV, HEADER TRUE)
copy c1 to stdout ()
copy c1 from stdin csv header
copy c1 to stdout csv header
copy c1 from stdin with csv
copy c1 to stdout with csv
copy c1 from stdin csv quote '|' escape '!'
copy c1 to stdout csv quote '|' escape '!'
copy c1 from stdin delimiter '|'
copy c1 to stdout delimiter '|'
copy c1 from stdin delimiters ','
copy c1 to stdout delimiters ','
copy c1 from stdin with null 'x'
copy c1 to stdout with null 'x'
copy c1 from stdin csv force quote a, b
copy c1 to stdout csv force quote a, b
copy c1 from stdin csv force quote *
copy c1 to stdout csv force quote *
copy c1 from stdin csv header header
copy c1 to stdout csv header header
copy c1 from stdin with delimiter as ',' null as 'N'
copy c1 to stdout with delimiter as ',' null as 'N'
copy c1 from stdin csv force not null a
copy c1 to stdout csv force not null a
copy c1 from stdin to x
copy c1 to stdout to x
insert into c1 values (1,'a,b','c"d'),(2,'',null),(3,E'new\nline',E'tab\tx'),(4,'\N','\.'),(5,E'cr\r',E'back\\slash'),(6,' sp ','åäö🎉'),(7,'NULL','x'),(null,E'\x01\x08\x0b\x0c','\.')
insert into c2 values (1,2,1.5,'2020-01-02','{"a": [1, "x"]}','{1,NULL}','\x00ff',true,3.14,'2020-01-01 00:00:00+00'),(2,3,'NaN',null,null,'{}',null,false,-0.5,null)
insert into cg(id) values (1),(2)
copy c1 to stdout
copy c1 to stdout csv
copy c1 to stdout csv header
copy c1(b,id) to stdout (format csv, header)
copy c1 to stdout (header)
copy c1 to stdout (format csv, force_quote *)
copy c1 to stdout (format csv, force_quote (id,b))
copy c1 to stdout (format csv, null 'NULL')
copy c1 to stdout (format csv, quote '''', escape '\', delimiter ';')
copy c1 to stdout (delimiter 'x')
copy c1 to stdout (delimiter ',', null 'n')
copy c2 to stdout
copy c2 to stdout csv
copy cg to stdout csv header
copy cg(g) to stdout
copy cv to stdout
copy (select * from cv) to stdout csv header
copy (select id, a||'!' as x from c1 order by id desc limit 2) to stdout (format csv, header)
copy (select 1) to stdout csv header
copy (select '\.') to stdout csv
copy (select '\.' a, 1 b) to stdout csv
copy (select ''::text) to stdout csv
copy (select null::text) to stdout csv
copy (select where false) to stdout
copy (select) to stdout csv
copy (select 1/0) to stdout
copy (values (1,'a'),(2,'b')) to stdout
copy (with x as (select 1) select * from x) to stdout
copy (select 1;) to stdout
copy nope to stdout
copy (select * from nope) to stdout
copy c1 to stdout (format csv, header match)
copy (select 'a' "x,y") to stdout csv header
copy c1 from stdout
copy c1 to stdin
copy (select 1) from stdin

-- Line numbers in errors after values with line breaks.
create table m12(a text, b int);
copy m12 from stdin csv;
"x
y",1
z,q
\.
copy m12 from stdin csv;
a,1
"x
y",1
z,q
\.
copy m12 from stdin csv;
a,1
b,"2
2"
\.
copy m12 from stdin csv;
a,1
"x
y",1,3
\.
