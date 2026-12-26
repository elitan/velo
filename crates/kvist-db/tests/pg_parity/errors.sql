-- What errors say about the table, column and constraint
create table p1(a int, b text, primary key(a,b)); create table c1(id int primary key, a int, b text, constraint c1_fk foreign key(a,b) references p1);
create table t1(id int primary key, "E mail" text unique, n int not null check (n>0), txt text, constraint big check (id<1000)); create unique index t1_low on t1 (lower(txt)) where id>5;
insert into p1 values(1,'x'); insert into c1 values(1,1,'x'); insert into t1 values(1,'a@b',1,'long');
insert into t1 values(1,'z',1,null)
insert into t1 values(2,'a@b',1,null)
insert into t1 values(2,'q',null,null)
insert into t1(id) values(2)
insert into t1 values(2000,'q',1,null)
update t1 set n=null where id=1
update t1 set n=null
update t1 set n=-1
insert into t1 values(6,'q6',1,'Low'),(7,'q7',1,'LOW')
insert into c1 values(2,1,'nope')
insert into c1 values(2,1,null)
delete from p1
update p1 set a=5
insert into nope values(1)
select nope from t1
select t1.nope from t1
select x.id from t1
insert into t1(nope) values(1)
insert into t1(id,id) values(1,1)
alter table t1 add column z int not null
alter table t1 alter column txt set not null; alter table t1 alter "E mail" drop not null
alter table t1 add constraint cc check (id>50)
alter table t1 add constraint fx foreign key(id) references c1(id); alter table t1 drop constraint fx; alter table t1 add constraint fy foreign key (n) references t1(id); delete from t1
alter table t1 drop constraint nope
alter table t1 drop column nope
alter table t1 add column n int
alter table t1 rename column n to txt
alter table t1 rename column nope to z2
create table t1(id int)
create unique index t1_low on t1(id)
drop table p1
drop table nope
drop index nope
drop type nope
drop view nope
create table bad(id int, id int)
create table bad(id int, primary key(nope))
create table bad(id int, x int references nope(id))
create table bad(id int, x nopetype)
insert into t1 values(3,'dup',1,null),(4,'dup',1,null)
update t1 set id=1; insert into t1 values(8,'d8',7,'w'),(9,'d9',7,'w9'); create unique index nn on t1(n)
alter table t1 add constraint nnn unique(n)
delete from t1 where id=9; update t1 set id=1 where id=8
select 1+'a'
select 'a'::int
insert into t1 values(1)
insert into t1 values(1,2,3,4,5,6)
insert into t1 values(1,'z',1,null) on conflict(txt) do nothing
truncate p1
alter table p1 drop constraint p1_pkey
drop schema nope
set search_path to public; create schema public
create table ck(a int check (a > 0), b int constraint aa check (b > 0), check (a + b > 5), constraint "Z" check (b < 0));
insert into ck values (-1,-1); insert into ck values (-1, 1); insert into ck values (1,1); insert into ck values (null,null);
update ck set a = -1, b = -2;

-- What changes data without RETURNING has no rows to read.
create table f12(id int primary key, v int);
with x as (insert into f12 values (1,1)) select * from x;
with x as (insert into f12 values (2,1)) select 1;
with x as (update f12 set v = 3 returning v), y as (delete from f12) select * from x, y;
with x as (insert into f12 values (5,1)), z as (select * from x) select 1;
select * from f12;
