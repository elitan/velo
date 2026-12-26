//! Random SQL that PostgreSQL accepts, most of the time.
//!
//! Every query has one right result: `LIMIT`, `DISTINCT ON`, row-based window frames and the like
//! only appear with an order that leaves no choice.

use rand::prelude::*;
use rand::rngs::StdRng;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Ty {
    Int,
    Big,
    Num,
    Float,
    Text,
    Bool,
    Date,
    Stamp,
    Zoned,
    Span,
    Json,
    Ints,
    Texts,
}
use Ty::*;

const ALL: [Ty; 13] = [
    Int, Big, Num, Float, Text, Bool, Date, Stamp, Zoned, Span, Json, Ints, Texts,
];

impl Ty {
    fn sql(self) -> &'static str {
        match self {
            Int => "int",
            Big => "bigint",
            Num => "numeric",
            Float => "float8",
            Text => "text",
            Bool => "bool",
            Date => "date",
            Stamp => "timestamp",
            Zoned => "timestamptz",
            Span => "interval",
            Json => "jsonb",
            Ints => "int[]",
            Texts => "text[]",
        }
    }

    fn values(self) -> &'static [&'static str] {
        match self {
            Int => &[
                "0",
                "1",
                "2",
                "3",
                "7",
                "-1",
                "-5",
                "10",
                "100",
                "2147483647",
                "-2147483648",
            ],
            Big => &[
                "0",
                "1",
                "2",
                "-3",
                "42",
                "9223372036854775807",
                "-9223372036854775808",
                "3000000000",
            ],
            Num => &[
                "0",
                "1",
                "1.5",
                "-2.25",
                "0.1",
                "3",
                "100.01",
                "12345678901234567890.123",
                "-0.001",
            ],
            Float => &[
                "0",
                "1",
                "1.5",
                "-2.5",
                "0.1",
                "1e10",
                "-1e-5",
                "NaN",
                "Infinity",
                "-Infinity",
            ],
            Text => &[
                "", "a", "b", "A", "ab", "abc", "a b", "é", "ö", "日本", "1", "10", "%", "a_b",
                "\\",
            ],
            Bool => &["true", "false"],
            Date => &[
                "2024-01-01",
                "2024-02-29",
                "1999-12-31",
                "2000-03-01",
                "1969-07-20",
            ],
            Stamp | Zoned => &[
                "2024-01-01 00:00:00",
                "2024-02-29 12:30:45.123456",
                "1999-12-31 23:59:59",
                "1969-12-31 23:59:59.5",
                "2024-03-31 02:30:00",
            ],
            Span => &[
                "1 day",
                "24 hours",
                "1 mon",
                "-2 days",
                "00:00:01.5",
                "1 year 2 mons 3 days",
                "0",
            ],
            Json => &[
                "1",
                "\"a\"",
                "null",
                "[1, 2]",
                "{\"a\": 1}",
                "{\"a\": {\"b\": [1, null]}}",
                "[]",
                "true",
                "{}",
            ],
            Ints => &["{}", "{1}", "{1,2,3}", "{3,NULL,1}", "{7}"],
            Texts => &["{}", "{a}", "{a,b}", "{NULL}", "{\"a b\",\"\"}"],
        }
    }
}

#[derive(Clone)]
pub struct Col {
    /// How to refer to it, with its table.
    pub sql: String,
    pub name: String,
    pub ty: Ty,
}

#[derive(Clone)]
pub struct Table {
    pub name: String,
    pub cols: Vec<Col>,
    /// Columns that are unique together with nothing else.
    unique: Vec<String>,
}

pub struct Gen {
    rng: StdRng,
    pub tables: Vec<Table>,
    aliases: usize,
    /// Columns of the surrounding queries.
    outer: Vec<Col>,
    /// Put some constants between `\u{1}` and `\u{2}`, to be used as parameters.
    pub mark: bool,
    id_step: i32,
}

fn list<T>(items: &[T], f: impl Fn(&T) -> String) -> String {
    items.iter().map(f).collect::<Vec<_>>().join(", ")
}

impl Gen {
    pub fn new(seed: u64) -> Self {
        Self {
            rng: StdRng::seed_from_u64(seed),
            tables: Vec::new(),
            aliases: 0,
            outer: Vec::new(),
            mark: false,
            id_step: 500,
        }
    }

    fn chance(&mut self, percent: u32) -> bool {
        self.rng.random_range(0..100) < percent
    }

    fn below(&mut self, n: usize) -> usize {
        self.rng.random_range(0..n)
    }

    fn pick<'a, T: ?Sized>(&mut self, items: &[&'a T]) -> &'a T {
        items[self.below(items.len())]
    }

    fn ty(&mut self) -> Ty {
        // Mostly the common ones.
        match self.chance(60) {
            true => [Int, Int, Text, Num, Bool][self.below(5)],
            false => ALL[self.below(ALL.len())],
        }
    }

    fn alias(&mut self) -> String {
        self.aliases += 1;
        format!("q{}", self.aliases)
    }

    // ---- Schema and rows ----

    /// Statements that make and fill the tables.
    pub fn setup(&mut self) -> Vec<String> {
        let mut out = Vec::new();
        for t in 0..self.rng.random_range(2..=4) {
            let name = format!("t{t}");
            let mut cols = vec![("id".to_string(), Int)];
            for c in 0..self.rng.random_range(2..=6) {
                cols.push((format!("c{c}"), self.ty()));
            }
            let mut unique = vec!["id".to_string()];
            let mut defs = vec!["id int PRIMARY KEY".to_string()];
            for (c, ty) in &cols[1..] {
                let mut def = format!("{c} {}", ty.sql());
                if self.chance(10) {
                    def += &format!(" DEFAULT {}", self.literal(*ty));
                }
                if self.chance(8) && !matches!(ty, Json | Float) {
                    def += " UNIQUE";
                    unique.push(c.clone());
                }
                defs.push(def);
            }
            if self.chance(15) {
                let checks = ["id > 0", "id % 7 <> 5", "length(id::text) < 3 OR id > 0"];
                defs.push(format!("CHECK ({})", self.pick(&checks)));
            }
            if self.chance(10) {
                defs[1] += " NOT NULL";
            }
            if t > 0 && self.chance(40) {
                // Changes and deletes of the parent reach this table, too.
                let parent = format!("t{}", self.below(t));
                let does = self.pick(&["CASCADE", "SET NULL", "NO ACTION", "RESTRICT"]);
                let on_update = self.pick(&["", " ON UPDATE CASCADE", " ON UPDATE SET NULL"]);
                defs.push(format!(
                    "pid int REFERENCES {parent} (id) ON DELETE {does}{on_update}"
                ));
                cols.push(("pid".into(), Int));
            }
            out.push(format!("CREATE TABLE {name} ({})", defs.join(", ")));
            if self.chance(15) {
                let of = self.pick(&["id % 5", "(-id)", "(id::text || 'x')"]);
                out.push(format!("CREATE INDEX {name}_expr ON {name} (({of}))"));
            }
            if self.chance(15) {
                out.push(format!(
                    "CREATE UNIQUE INDEX {name}_part ON {name} ((id % 20)) WHERE id > 15"
                ));
            }
            for (c, _) in &cols[1..] {
                if self.chance(25) {
                    out.push(format!("CREATE INDEX {name}_{c} ON {name} ({c})"));
                }
            }
            if cols.len() > 2 && self.chance(20) {
                out.push(format!("CREATE INDEX {name}_two ON {name} (c1, c0)"));
            }
            let rows = match self.below(6) {
                0 => 0,
                1 => 1,
                2 => self.rng.random_range(40..=60),
                _ => self.rng.random_range(3..=14),
            };
            let table = Table {
                cols: (cols.iter())
                    .map(|(c, ty)| Col {
                        sql: format!("{name}.{c}"),
                        name: c.clone(),
                        ty: *ty,
                    })
                    .collect(),
                name,
                unique,
            };
            for id in 1..=rows {
                let values = self.row(&table, id);
                out.push(format!(
                    "INSERT INTO {} VALUES ({values}) ON CONFLICT DO NOTHING",
                    table.name
                ));
            }
            self.tables.push(table);
        }
        out
    }

    fn row(&mut self, table: &Table, id: usize) -> String {
        let mut values = vec![id.to_string()];
        for c in &table.cols[1..] {
            values.push(match self.chance(20) {
                _ if c.name == "pid" => (1 + self.below(12)).to_string(),
                true => "NULL".into(),
                false => self.constant(c.ty, true),
            });
        }
        values.join(", ")
    }

    /// A constant of this type for sure.
    fn literal(&mut self, ty: Ty) -> String {
        self.constant(ty, false)
    }

    /// The extremes of the integers make most expressions fail. PostgreSQL even fails for rows that
    /// do not exist, as it computes constants when planning.
    fn constant(&mut self, ty: Ty, extreme: bool) -> String {
        let extreme = extreme && self.chance(4);
        let values = match ty {
            Int if !extreme => &ty.values()[..9],
            Big if !extreme => &ty.values()[..5],
            Float if !self.chance(20) => &ty.values()[..7],
            _ => ty.values(),
        };
        let v = values[self.below(values.len())];
        match ty {
            _ if !v.contains('(') && self.mark && self.chance(20) => {
                format!("\u{1}'{v}'::{}\u{2}", ty.sql())
            }
            Int => format!("({v})").replace("(-2147483648)", "(-2147483648)::int"),
            Num => format!("({v})::numeric"),
            Bool => v.into(),
            _ => format!("'{v}'::{}", ty.sql()),
        }
    }

    // ---- Expressions ----

    pub fn expr(&mut self, ty: Ty, scope: &[Col], depth: usize) -> String {
        let fits: Vec<Col> = (scope.iter().chain(&self.outer))
            .filter(|c| c.ty == ty)
            .cloned()
            .collect();
        if depth == 0 || self.chance(25) {
            return if !fits.is_empty() && self.chance(75) {
                fits[self.below(fits.len())].sql.clone()
            } else if self.chance(8) {
                format!("NULL::{}", ty.sql())
            } else {
                self.literal(ty)
            };
        }
        let d = depth - 1;
        macro_rules! e {
            ($t:expr) => {
                self.expr($t, scope, d)
            };
        }
        // What works for all types.
        if self.chance(22) {
            return match self.below(8) {
                0 => format!("coalesce({}, {})", e!(ty), e!(ty)),
                1 => format!("CASE WHEN {} THEN {} ELSE {} END", e!(Bool), e!(ty), e!(ty)),
                2 => format!("CASE WHEN {} THEN {} END", e!(Bool), e!(ty)),
                3 => {
                    let of = self.ty();
                    let (a, b, c) = (e!(of), e!(of), e!(of));
                    format!(
                        "CASE {a} WHEN {b} THEN {} WHEN {c} THEN {} ELSE {} END",
                        e!(ty),
                        e!(ty),
                        e!(ty)
                    )
                }
                4 => format!("nullif({}, {})", e!(ty), e!(ty)),
                5 if !matches!(ty, Json | Ints | Texts) => {
                    let f = self.pick(&["greatest", "least"]);
                    format!("{f}({}, {}, {})", e!(ty), e!(ty), e!(ty))
                }
                _ => self.scalar_subquery(ty, scope, d),
            };
        }
        match ty {
            Int => match self.below(19) {
                11 => format!("position({} IN {})", e!(Text), e!(Text)),
                12 => format!("cardinality({})", e!(Ints)),
                13 => format!("array_position({}, {})", e!(Ints), e!(Int)),
                14 => format!("round({})::int", self.small_number()),
                15 => {
                    let v = self.pick(&["12", " -3 ", "+7", "0"]);
                    format!("'{v}'::text::int")
                }
                16 => format!(
                    "extract({} FROM {})::int",
                    self.pick(&["year", "month", "day", "dow", "doy", "week", "quarter"]),
                    e!(Date)
                ),
                17 => format!(
                    "({} ->> 'a')::int",
                    self.pick(&[
                        "'{\"a\": 5}'::jsonb",
                        "'{\"a\": null}'::jsonb",
                        "'{}'::jsonb"
                    ])
                ),
                0..=3 => {
                    let op = self.pick(&["+", "-", "*"]);
                    format!("({} {op} {})", e!(Int), e!(Int))
                }
                4 => {
                    let op = self.pick(&["/", "%"]);
                    let by = self.pick(&["2", "3", "(-7)", "10"]);
                    format!("({} {op} {by})", e!(Int))
                }
                5 => format!("(- {})", e!(Int)),
                6 => format!("abs({})", e!(Int)),
                7 => format!("length({})", e!(Text)),
                8 => format!("({} - {})", e!(Date), e!(Date)),
                9 => format!("{}::int", e!(Bool)),
                10 => format!("({})[{}]", e!(Ints), self.rng.random_range(0..4)),
                _ => format!("coalesce(array_length({}, 1), 0)", e!(Ints)),
            },
            Big => match self.below(4) {
                0 => format!("({} + {})", e!(Big), e!(Int)),
                1 => format!("({} - {})", e!(Int), e!(Big)),
                2 => format!("{}::bigint", e!(Int)),
                _ => format!("({} * {}::bigint)", e!(Int), e!(Int)),
            },
            Num => match self.below(14) {
                8 => format!("{}::numeric(30,2)", e!(Num)),
                9 => format!(
                    "extract({} FROM {})",
                    self.pick(&["epoch", "second", "hour", "milliseconds"]),
                    e!(Stamp)
                ),
                10 => format!(
                    "extract({} FROM {})",
                    self.pick(&["epoch", "day", "month", "hour", "minute"]),
                    e!(Span)
                ),
                11 => format!("round({}, -1)", e!(Num)),
                12 => format!("trunc({}, {})", e!(Num), self.below(3)),
                0..=2 => {
                    let op = self.pick(&["+", "-", "*"]);
                    format!("({} {op} {})", e!(Num), e!(Num))
                }
                3 => format!("({} + {})", e!(Num), e!(Int)),
                4 => format!("round({}, {})", e!(Num), self.rng.random_range(0..4)),
                5 => {
                    let f = self.pick(&["ceil", "floor", "abs", "trunc", "round"]);
                    format!("{f}({})", e!(Num))
                }
                6 => format!(
                    "({} / {})",
                    e!(Num),
                    self.pick(&["2.0", "3", "-7.5", "0.3"])
                ),
                7 => format!("{}::numeric", e!(Int)),
                _ => format!("({} % {})", e!(Num), self.pick(&["2", "1.5", "-3"])),
            },
            Float => match self.below(8) {
                4 => format!(
                    "{}({})",
                    self.pick(&["abs", "floor", "ceil", "round", "trunc"]),
                    e!(Float)
                ),
                5 => format!("(- {})", e!(Float)),
                6 => format!("{}::text::float8", e!(Float)),
                0 | 1 => {
                    let op = self.pick(&["+", "-", "*"]);
                    format!("({} {op} {})", e!(Float), e!(Float))
                }
                2 => format!("({} * {})", e!(Float), e!(Num)),
                3 => format!("{}::float8", e!(Num)),
                _ => format!("({} / {})", e!(Float), self.pick(&["2", "3", "0.5"])),
            },
            Text => match self.below(20) {
                13 => format!("array_to_string({}, '-', '?')", e!(Texts)),
                14 => format!("({} ->> {})", e!(Json), self.pick(&["'a'", "0", "-1", "1"])),
                15 => format!("jsonb_typeof({})", e!(Json)),
                16 => format!("({} #>> '{{a,b,0}}')", e!(Json)),
                17 => format!("{}::varchar(200)::text", e!(Text)),
                18 => format!("{}::varchar(2)::text", e!(Text)),
                0 | 1 => format!("({} || {})", e!(Text), e!(Text)),
                2 => format!("upper({})", e!(Text)),
                3 => format!("lower({})", e!(Text)),
                4 => format!(
                    "substring({}, {}, {})",
                    e!(Text),
                    self.rng.random_range(-1..4),
                    self.below(4)
                ),
                5 => {
                    let f = self.pick(&["left", "right"]);
                    format!("{f}({}, {})", e!(Text), self.rng.random_range(-2..4))
                }
                6 => format!("replace({}, {}, {})", e!(Text), e!(Text), e!(Text)),
                7 => format!("btrim({}, 'a ')", e!(Text)),
                8 => {
                    let of =
                        [Int, Big, Num, Bool, Date, Stamp, Span, Json, Ints, Texts][self.below(10)];
                    format!("{}::text", e!(of))
                }
                9 => format!("concat({}, {}, {})", e!(Text), e!(Int), e!(Bool)),
                10 => format!("split_part({}, 'a', {})", e!(Text), 1 + self.below(3)),
                11 => format!("({} || {})", e!(Text), e!(Int)),
                12 => format!("({})[{}]", e!(Texts), self.below(3)),
                _ => format!("concat_ws(',', {}, {})", e!(Text), e!(Text)),
            },
            Bool => self.condition(scope, d),
            Date => match self.below(4) {
                0 => format!("({} + {})", e!(Date), self.rng.random_range(-40..400)),
                1 => format!("({} - {})", e!(Date), self.below(50)),
                2 => format!("{}::date", e!(Stamp)),
                _ => self.literal(Date),
            },
            Stamp | Zoned => match self.below(5) {
                0 => format!("({} + {})", e!(ty), e!(Span)),
                1 => format!("({} - {})", e!(ty), e!(Span)),
                2 => {
                    let unit =
                        self.pick(&["year", "month", "week", "day", "hour", "minute", "second"]);
                    format!("date_trunc('{unit}', {})", e!(ty))
                }
                3 if ty == Stamp => format!("({} + {})", e!(Date), e!(Span)),
                _ => format!("{}::{}", e!(Date), ty.sql()),
            },
            Span => match self.below(5) {
                0 => format!("({} + {})", e!(Span), e!(Span)),
                1 => format!("({} - {})", e!(Span), e!(Span)),
                2 => format!("({} * {})", e!(Span), self.rng.random_range(-3..4)),
                3 => format!("({} - {})", e!(Stamp), e!(Stamp)),
                _ => format!("(- {})", e!(Span)),
            },
            Json => match self.below(12) {
                5 => format!("({} || {})", e!(Json), e!(Json)),
                6 => format!(
                    "({} - 'a')",
                    self.pick(&[
                        "'{\"a\": 1, \"b\": 2}'::jsonb",
                        "'[\"a\", \"b\"]'::jsonb",
                        "'{}'::jsonb"
                    ])
                ),
                7 => format!("jsonb_strip_nulls({})", e!(Json)),
                8 => {
                    // Not numerics: numbers in JSON are doubles here.
                    let of = [Text, Bool, Date, Stamp, Ints, Texts, Json, Big][self.below(8)];
                    format!("to_jsonb({})", e!(of))
                }
                9 => format!("(ARRAY[{}, {}])[{}]", e!(Json), e!(Json), 1 + self.below(3)),
                10 => format!("{}::text::jsonb", e!(Json)),
                0 => format!("({} -> 'a')", e!(Json)),
                1 => format!("({} -> {})", e!(Json), self.rng.random_range(-1..3)),
                2 => format!("jsonb_build_object('k', {}, 'l', {})", e!(Int), e!(Text)),
                3 => format!("to_jsonb({})", e!(Int)),
                4 => format!("jsonb_build_array({}, {})", e!(Int), e!(Bool)),
                _ => format!("({} #> '{{a,b}}')", e!(Json)),
            },
            Ints | Texts => {
                let of = if ty == Ints { Int } else { Text };
                match self.below(8) {
                    3 => {
                        let q = self.column_query(of, scope);
                        format!("ARRAY({q} ORDER BY 1)")
                    }
                    4 => format!("array_prepend({}, {})", e!(of), e!(ty)),
                    5 if ty == Texts => format!(
                        "string_to_array({}, {})",
                        e!(Text),
                        self.pick(&["','", "''", "'a'", "NULL"])
                    ),
                    5 => format!("{}::text::int[]", e!(ty)),
                    6 => format!("array_cat({}, {})", e!(ty), e!(ty)),
                    0 => format!("ARRAY[{}, {}]", e!(of), e!(of)),
                    1 => format!("({} || {})", e!(ty), e!(ty)),
                    2 => format!("array_append({}, {})", e!(ty), e!(of)),
                    _ => format!("({})[{}:{}]", e!(ty), 1 + self.below(2), self.below(4)),
                }
            }
        }
    }

    fn small_number(&mut self) -> String {
        let v = self.pick(&["0.5", "1.5", "2.5", "-0.5", "-1.5", "0.49999", "7"]);
        let ty = self.pick(&["numeric", "float8"]);
        format!("'{v}'::{ty}")
    }

    fn condition(&mut self, scope: &[Col], d: usize) -> String {
        macro_rules! e {
            ($t:expr) => {
                self.expr($t, scope, d)
            };
        }
        let not = self.pick(&["", "NOT "]);
        match self.below(27) {
            16 => {
                let (a, b) = (
                    [Int, Text, Num][self.below(3)],
                    [Int, Text, Bool][self.below(3)],
                );
                let op = self.pick(&["=", "<>", "<", ">=", "IS DISTINCT FROM"]);
                format!("(({}, {}) {op} ({}, {}))", e!(a), e!(b), e!(a), e!(b))
            }
            17 => {
                let op = self.pick(&["@>", "<@"]);
                format!("({} {op} {})", e!(Json), e!(Json))
            }
            18 => format!("({} ? 'a')", e!(Json)),
            19 => {
                let (ty, op) = ([Ints, Texts][self.below(2)], self.pick(&["@>", "<@", "&&"]));
                format!("({} {op} {})", e!(ty), e!(ty))
            }
            20 => {
                let op = self.pick(&["~", "~*", "!~", "!~*"]);
                let re = self.pick(&["^a", "b$", "a|b", "[a-c]+", "^$", ".", "a.b", "\\w"]);
                format!("({} {op} '{re}')", e!(Text))
            }
            21 if !self.tables.is_empty() => {
                let hidden = self.outer.len();
                self.outer.extend_from_slice(scope);
                let (from, cols) = self.table_ref();
                let (a, b) = (self.expr(Int, &cols, 1), self.expr(Text, &cols, 1));
                self.outer.truncate(hidden);
                format!(
                    "(({}, {}) {not}IN (SELECT {a}, {b} FROM {from}))",
                    e!(Int),
                    e!(Text)
                )
            }
            // What an index can answer.
            22..=25 if !scope.is_empty() => {
                let col = scope[self.below(scope.len())].clone();
                let op = self.pick(&["=", "=", "<", "<=", ">", ">="]);
                let first = format!("{} {op} {}", col.sql, self.constant(col.ty, true));
                match self.below(4) {
                    0 => {
                        let other = scope[self.below(scope.len())].clone();
                        format!("({first} AND {} = {})", other.sql, self.literal(other.ty))
                    }
                    1 => format!("({first} OR {} IS NULL)", col.sql),
                    2 => format!(
                        "({} IN ({}, {}))",
                        col.sql,
                        self.literal(col.ty),
                        self.literal(col.ty)
                    ),
                    _ => format!("({first})"),
                }
            }
            0..=3 => {
                let ty = self.ty();
                let op = self.pick(&["=", "<>", "<", "<=", ">", ">="]);
                format!("({} {op} {})", e!(ty), e!(ty))
            }
            4 => {
                let (a, b) = [
                    (Int, Num),
                    (Int, Big),
                    (Num, Float),
                    (Date, Stamp),
                    (Int, Float),
                ][self.below(5)];
                let op = self.pick(&["=", "<", ">="]);
                format!("({} {op} {})", e!(a), e!(b))
            }
            5 => format!("({} AND {})", e!(Bool), e!(Bool)),
            6 => format!("({} OR {})", e!(Bool), e!(Bool)),
            7 => format!("(NOT {})", e!(Bool)),
            8 => {
                let ty = self.ty();
                format!("({} IS {not}NULL)", e!(ty))
            }
            9 => {
                let ty = self.ty();
                format!("({} IS {not}DISTINCT FROM {})", e!(ty), e!(ty))
            }
            10 => {
                let ty = [Int, Text, Num, Date][self.below(4)];
                let null = self.pick(&["", ", NULL"]);
                format!("({} {not}IN ({}, {}{null}))", e!(ty), e!(ty), e!(ty))
            }
            11 => {
                let ty = [Int, Num, Text, Stamp][self.below(4)];
                format!("({} {not}BETWEEN {} AND {})", e!(ty), e!(ty), e!(ty))
            }
            12 => {
                let pattern = self.pick(&["a%", "%b%", "_", "%", "a\\%", ""]);
                let op = self.pick(&["LIKE", "ILIKE"]);
                format!("({} {not}{op} '{pattern}')", e!(Text))
            }
            13 => {
                let what = self.pick(&["TRUE", "FALSE", "UNKNOWN", "NOT TRUE", "NOT FALSE"]);
                format!("({} IS {what})", e!(Bool))
            }
            14 => {
                let (all, op) = (self.pick(&["ANY", "ALL"]), self.pick(&["=", "<", "<>"]));
                format!("({} {op} {all} ({}))", e!(Int), e!(Ints))
            }
            15 => {
                let q = self.column_query(Int, scope);
                format!("({not}EXISTS ({q}))")
            }
            _ => {
                let ty = [Int, Text, Num][self.below(3)];
                let q = self.column_query(ty, scope);
                let how = self.pick(&["IN", "NOT IN", "= ANY", "<> ALL", "< ALL", ">= ANY"]);
                format!("({} {how} ({q}))", e!(ty))
            }
        }
    }

    /// A query with one column that may refer to `scope`.
    fn column_query(&mut self, ty: Ty, scope: &[Col]) -> String {
        if self.tables.is_empty() {
            return format!("SELECT {}", self.literal(ty));
        }
        let hidden = self.outer.len();
        self.outer.extend_from_slice(scope);
        let (from, cols) = self.table_ref();
        let item = self.expr(ty, &cols, 1);
        let mut q = format!("SELECT {item} FROM {from}");
        if self.chance(70) {
            q += &format!(" WHERE {}", self.expr(Bool, &cols, 1));
        }
        self.outer.truncate(hidden);
        q
    }

    fn scalar_subquery(&mut self, ty: Ty, scope: &[Col], d: usize) -> String {
        if self.tables.is_empty() || d == 0 {
            return self.literal(ty);
        }
        if matches!(ty, Int | Num | Text | Date | Float) && self.chance(60) {
            let q = self.column_query(ty, scope);
            let f = self.pick(&["min", "max"]);
            return format!("(SELECT {f}(v) FROM ({q}) AS sub(v))");
        }
        let q = self.column_query(ty, scope);
        format!("({q} ORDER BY 1 LIMIT 1)")
    }

    // ---- FROM ----

    fn any_table(&mut self) -> Table {
        let i = self.below(self.tables.len());
        self.tables[i].clone()
    }

    fn table_ref(&mut self) -> (String, Vec<Col>) {
        let t = self.any_table();
        let alias = self.alias();
        (format!("{} AS {alias}", t.name), qualify(&t.cols, &alias))
    }

    fn relation(&mut self, depth: usize, left: &[Col]) -> (String, Vec<Col>) {
        match self.below(12) {
            0 | 1 if depth > 0 => {
                let (q, tys) = self.query(depth - 1, None);
                self.derived(&q, &tys)
            }
            2 => {
                let alias = self.alias();
                let n = self.rng.random_range(0..5);
                let col = Col {
                    sql: format!("{alias}.g"),
                    name: "g".into(),
                    ty: Int,
                };
                (format!("generate_series(1, {n}) AS {alias}(g)"), vec![col])
            }
            3 => {
                let tys: Vec<Ty> = (0..1 + self.below(3)).map(|_| self.ty()).collect();
                let rows: Vec<String> = (0..1 + self.below(4))
                    .map(|_| {
                        let row: Vec<_> = tys.iter().map(|&t| self.expr(t, &[], 1)).collect();
                        format!("({})", row.join(", "))
                    })
                    .collect();
                self.derived(&format!("VALUES {}", rows.join(", ")), &tys)
            }
            4 if depth > 0 && !left.is_empty() => {
                let hidden = self.outer.len();
                self.outer.extend_from_slice(left);
                let (q, tys) = self.query(0, None);
                self.outer.truncate(hidden);
                let (sql, cols) = self.derived(&q, &tys);
                (format!("LATERAL {sql}"), cols)
            }
            5 => {
                let alias = self.alias();
                let (array, of) = [(Ints, Int), (Texts, Text)][self.below(2)];
                let col = Col {
                    sql: format!("{alias}.u"),
                    name: "u".into(),
                    ty: of,
                };
                let array = self.expr(array, left, 1);
                (format!("LATERAL unnest({array}) AS {alias}(u)"), vec![col])
            }
            _ => self.table_ref(),
        }
    }

    fn derived(&mut self, q: &str, tys: &[Ty]) -> (String, Vec<Col>) {
        let alias = self.alias();
        let cols: Vec<Col> = (tys.iter().enumerate())
            .map(|(i, &ty)| Col {
                sql: format!("{alias}.x{i}"),
                name: format!("x{i}"),
                ty,
            })
            .collect();
        let names = list(&cols, |c| c.name.clone());
        (format!("({q}) AS {alias}({names})"), cols)
    }

    fn from(&mut self, depth: usize) -> (String, Vec<Col>) {
        let (mut sql, mut cols) = self.relation(depth, &[]);
        let joins = [0, 0, 1, 1, 2][self.below(5)];
        for i in 1..=joins {
            // `ON` can't refer to what is before a comma.
            let tail_is_free = i == joins;
            let (right, rcols) = self.relation(depth, &cols);
            let is_lateral = right.starts_with("LATERAL");
            let equal: Vec<String> = (cols.iter())
                .flat_map(|a| rcols.iter().map(move |b| (a, b)))
                .filter(|(a, b)| a.ty == b.ty && a.ty != Json)
                .map(|(a, b)| format!("{} = {}", a.sql, b.sql))
                .collect();
            let all = [&cols[..], &rcols].concat();
            let has_id = [&cols, &rcols]
                .iter()
                .all(|c| c[0].name == "id" && c[0].ty == Int);
            let kind = match is_lateral {
                true => self.pick(&["JOIN", "LEFT JOIN", "CROSS JOIN", ","]),
                false => self.pick(&[
                    "JOIN",
                    "LEFT JOIN",
                    "RIGHT JOIN",
                    "FULL JOIN",
                    "CROSS JOIN",
                    ",",
                ]),
            };
            sql = match kind {
                "JOIN" | "LEFT JOIN" if i == 1 && !is_lateral && has_id && self.chance(20) => {
                    format!("{sql} {kind} {right} USING (id)")
                }
                "CROSS JOIN" => format!("{sql} CROSS JOIN {right}"),
                "," if tail_is_free => format!("{sql}, {right}"),
                "," => format!("{sql} CROSS JOIN {right}"),
                _ => {
                    let mut on = match equal.is_empty() {
                        true => "true".into(),
                        false => equal[self.below(equal.len())].clone(),
                    };
                    // PostgreSQL can only do full joins on equality.
                    if kind != "FULL JOIN" && self.chance(35) {
                        let more = self.expr(Bool, &all, 1);
                        on = match self.chance(60) {
                            true => format!("{on} AND {more}"),
                            false => more,
                        };
                    }
                    format!("{sql} {kind} {right} ON {on}")
                }
            };
            cols = all;
        }
        (sql, cols)
    }

    // ---- SELECT ----

    fn order(&mut self) -> String {
        let dir = self.pick(&["", "", " ASC", " DESC"]);
        let nulls = self.pick(&["", "", " NULLS FIRST", " NULLS LAST"]);
        format!("{dir}{nulls}")
    }

    /// `ORDER BY` all columns, and perhaps a limit.
    fn tail(&mut self, width: usize) -> String {
        if self.chance(45) {
            return String::new();
        }
        let mut keys: Vec<usize> = (1..=width).collect();
        keys.shuffle(&mut self.rng);
        let keys: Vec<String> = keys
            .iter()
            .map(|k| format!("{k}{}", self.order()))
            .collect();
        let mut out = format!(" ORDER BY {}", keys.join(", "));
        if self.chance(50) {
            out += &format!(" LIMIT {}", self.below(8));
        }
        if self.chance(25) {
            out += &format!(" OFFSET {}", self.below(4));
        }
        out
    }

    /// A query and the types of its columns, which are `wanted` if given.
    pub fn query(&mut self, depth: usize, wanted: Option<&[Ty]>) -> (String, Vec<Ty>) {
        let tys: Vec<Ty> = match wanted {
            Some(t) => t.to_vec(),
            None => (0..1 + self.below(4)).map(|_| self.ty()).collect(),
        };
        let width = tys.len();
        if depth > 0 && self.chance(12) {
            let op = self.pick(&[
                "UNION",
                "UNION ALL",
                "INTERSECT",
                "EXCEPT",
                "INTERSECT ALL",
                "EXCEPT ALL",
            ]);
            let (a, _) = self.query(depth - 1, Some(&tys));
            let (b, _) = self.query(depth - 1, Some(&tys));
            let tail = self.tail(width);
            return (format!("({a}) {op} ({b}){tail}"), tys);
        }
        match self.below(10) {
            0 if self.chance(50) => (self.grouped_by_key(&tys), tys),
            0..=2 => (self.grouped(depth, &tys), tys),
            3 if wanted.is_none() => self.windowed(),
            _ => {
                let (from, cols) = self.from(depth);
                let items: Vec<String> = tys.iter().map(|&t| self.expr(t, &cols, 2)).collect();
                let mut distinct = "";
                let mut on = String::new();
                let mut tail = self.tail(width);
                if self.chance(12) {
                    distinct = "DISTINCT ";
                } else if self.chance(8) {
                    on = "DISTINCT ON (1) ".into();
                    let rest: Vec<String> = (1..=width)
                        .map(|k| format!("{k}{}", self.order()))
                        .collect();
                    tail = format!(" ORDER BY {}", rest.join(", "));
                }
                let mut q = format!("SELECT {distinct}{on}{} FROM {from}", items.join(", "));
                if self.chance(60) {
                    q += &format!(" WHERE {}", self.expr(Bool, &cols, 2));
                }
                (q + &tail, tys)
            }
        }
    }

    fn aggregate(&mut self, ty: Ty, cols: &[Col]) -> String {
        // An aggregate of nothing but outer columns belongs to the outer query.
        let outer = std::mem::take(&mut self.outer);
        let call = self.aggregate_call(ty, cols);
        self.outer = outer;
        call
    }

    fn aggregate_call(&mut self, ty: Ty, cols: &[Col]) -> String {
        macro_rules! e {
            ($t:expr) => {
                self.expr($t, cols, 1)
            };
        }
        let distinct = if self.chance(15) { "DISTINCT " } else { "" };
        let call = match ty {
            Int => match self.below(3) {
                0 => format!("min({})", e!(Int)),
                1 => format!("max({distinct}{})", e!(Int)),
                _ => return format!("count({distinct}{})::int", e!(Int)),
            },
            Big => match self.below(3) {
                0 => "count(*)".into(),
                1 => format!("count({distinct}{})", e!(Text)),
                _ => format!("sum({distinct}{})", e!(Int)),
            },
            Num => match self.below(4) {
                0 => format!("sum({distinct}{})", e!(Num)),
                1 => format!("avg({distinct}{})", e!(Int)),
                2 => format!("avg({})", e!(Num)),
                _ => format!("sum({})", e!(Big)),
            },
            Float => match self.below(4) {
                0 => format!("max({})", e!(Float)),
                1 => format!("sum({})", e!(Float)),
                2 => format!("avg({})", e!(Float)),
                _ => format!("min({})", e!(Float)),
            },
            Text => match self.below(3) {
                0 => format!("min({})", e!(Text)),
                1 => format!("max({})", e!(Text)),
                _ => {
                    let v = e!(Text);
                    format!("string_agg({v}, ',' ORDER BY {v}{})", self.order())
                }
            },
            Bool => {
                let f = self.pick(&["bool_and", "bool_or", "every"]);
                format!("{f}({})", e!(Bool))
            }
            Ints | Texts => {
                let v = e!(if ty == Ints { Int } else { Text });
                format!("array_agg({v} ORDER BY {v}{})", self.order())
            }
            Span => format!("{}({})", self.pick(&["min", "max", "sum"]), e!(Span)),
            Json => {
                let v = e!(Int);
                format!("jsonb_agg({v} ORDER BY {v})")
            }
            _ => format!("max({})", e!(ty)),
        };
        match self.chance(20) {
            true => format!("{call} FILTER (WHERE {})", e!(Bool)),
            false => call,
        }
    }

    fn grouped(&mut self, depth: usize, tys: &[Ty]) -> String {
        let (from, cols) = self.from(depth.min(1));
        let mut keys = Vec::new();
        let mut items = Vec::new();
        for (i, &ty) in tys.iter().enumerate() {
            if self.chance(45) {
                items.push(self.expr(ty, &cols, 1));
                keys.push((i + 1).to_string());
            } else {
                items.push(self.aggregate(ty, &cols));
            }
        }
        let mut q = format!("SELECT {} FROM {from}", items.join(", "));
        if self.chance(35) {
            q += &format!(" WHERE {}", self.expr(Bool, &cols, 1));
        }
        if !keys.is_empty() {
            q += &format!(" GROUP BY {}", keys.join(", "));
        }
        if self.chance(25) {
            let (ty, op) = (self.pick(&[&Int, &Big, &Num]), self.pick(&["<", ">=", "="]));
            let a = self.aggregate(*ty, &cols);
            q += &format!(" HAVING {a} {op} {}", self.below(5));
        }
        q + &self.tail(tys.len())
    }

    /// Groups by the primary key of a table, so that its other columns can be used, too.
    fn grouped_by_key(&mut self, tys: &[Ty]) -> String {
        let (mut from, mut cols) = self.table_ref();
        // `WITH` queries have no keys.
        while cols[0].name != "id" {
            (from, cols) = self.table_ref();
        }
        let alias = cols[0].sql.trim_end_matches(".id").to_string();
        let mut items = Vec::new();
        for &ty in tys {
            items.push(match self.below(5) {
                0 => self.aggregate(ty, &cols),
                1 => self.expr(ty, &cols, 1),
                2 if matches!(ty, Json) => format!("to_jsonb({alias}) -> 'id'"),
                2 if matches!(ty, Text) => format!("to_jsonb({alias}) ->> 'id'"),
                _ => self.scalar_subquery(ty, &cols, 1),
            });
        }
        let mut q = format!("SELECT {} FROM {from}", items.join(", "));
        if self.chance(35) {
            q += &format!(" WHERE {}", self.expr(Bool, &cols, 1));
        }
        q += &format!(" GROUP BY {alias}.id");
        if self.chance(25) {
            q += &format!(" HAVING {}", self.expr(Bool, &cols, 1));
        }
        q + &self.tail(tys.len())
    }

    /// Window functions over one table, whose `id` breaks ties.
    fn windowed(&mut self) -> (String, Vec<Ty>) {
        let (from, cols) = self.table_ref();
        let id = cols[0].sql.clone();
        let (mut items, mut tys) = (vec![id.clone()], vec![Int]);
        for _ in 0..1 + self.below(3) {
            let part = match self.chance(55) {
                true => {
                    let ty = [Int, Text, Bool][self.below(3)];
                    format!("PARTITION BY {} ", self.expr(ty, &cols, 1))
                }
                false => String::new(),
            };
            let ty = [Int, Text, Num, Date][self.below(4)];
            let key = format!("{}{}", self.expr(ty, &cols, 1), self.order());
            let (f, t) = match self.below(9) {
                0 => ("row_number()".into(), Big),
                1 => (
                    format!("lag({}, {})", self.expr(Int, &cols, 1), self.below(3)),
                    Int,
                ),
                2 => {
                    let (v, or) = (self.expr(Text, &cols, 1), self.literal(Text));
                    (format!("lead({v}, 1, {or})"), Text)
                }
                3 => (format!("first_value({})", self.expr(Text, &cols, 1)), Text),
                4 => (format!("nth_value({}, 2)", self.expr(Int, &cols, 1)), Int),
                5 => (format!("ntile({})::bigint", 1 + self.below(4)), Big),
                6 => {
                    let f = self.pick(&["rank()", "dense_rank()"]);
                    (f.into(), Big)
                }
                7 => (format!("last_value({})", self.expr(Int, &cols, 1)), Int),
                _ => {
                    let ty = [Big, Num, Int, Text][self.below(4)];
                    let mut call = self.aggregate(ty, &cols);
                    while call.contains("DISTINCT")
                        || call.contains("ORDER BY")
                        || call.contains("::int")
                    {
                        call = self.aggregate(ty, &cols);
                    }
                    (call, ty)
                }
            };
            let frame = match self.below(11) {
                0 => " ROWS UNBOUNDED PRECEDING".to_string(),
                1 => format!(
                    " ROWS BETWEEN {} PRECEDING AND {} FOLLOWING",
                    self.below(3),
                    self.below(3)
                ),
                2 => " ROWS BETWEEN CURRENT ROW AND UNBOUNDED FOLLOWING".into(),
                3 => " RANGE BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING".into(),
                4 => format!(
                    " GROUPS BETWEEN {} PRECEDING AND CURRENT ROW",
                    self.below(3)
                ),
                5 => " ROWS BETWEEN 2 PRECEDING AND 1 PRECEDING EXCLUDE NO OTHERS".into(),
                6 => format!(
                    " ROWS BETWEEN 2 PRECEDING AND 1 FOLLOWING EXCLUDE {}",
                    self.pick(&["CURRENT ROW", "GROUP", "TIES"])
                ),
                _ => String::new(),
            };
            let over = format!("OVER ({part}ORDER BY {key}, {id}{frame})");
            // The cast of `ntile` comes after `OVER`.
            items.push(match f.strip_suffix("::bigint") {
                Some(f) => format!("({f} {over})::bigint"),
                None => format!("{f} {over}"),
            });
            tys.push(t);
        }
        let mut q = format!("SELECT {} FROM {from}", items.join(", "));
        if self.chance(30) {
            q += &format!(" WHERE {}", self.expr(Bool, &cols, 1));
        }
        (q + &self.tail(tys.len()), tys)
    }

    /// A complete read-only statement, perhaps with a `WITH`.
    pub fn select(&mut self) -> String {
        match self.below(12) {
            0 => {
                let (q, tys) = self.query(1, None);
                let name = self.alias();
                let names: Vec<String> = (0..tys.len()).map(|i| format!("x{i}")).collect();
                let cols = (names.iter().zip(&tys))
                    .map(|(n, &ty)| Col {
                        sql: format!("{name}.{n}"),
                        name: n.clone(),
                        ty,
                    })
                    .collect();
                self.tables.push(Table {
                    name: name.clone(),
                    cols,
                    unique: Vec::new(),
                });
                let (main, _) = self.query(1, None);
                self.tables.pop();
                format!("WITH {name}({}) AS ({q}) {main}", names.join(", "))
            }
            1 => {
                let n = self.below(6);
                let (step, ty) = [("n + 1", Int), ("n * 2 + 1", Int)][self.below(2)];
                let all = self.pick(&["ALL ", ""]);
                let col = Col {
                    sql: "r.n".into(),
                    name: "n".into(),
                    ty,
                };
                let e = self.expr(Text, &[col], 2);
                format!(
                    "WITH RECURSIVE r(n) AS (SELECT 1 UNION {all}SELECT {step} FROM r WHERE n < {n}) \
                     SELECT n, {e} FROM r ORDER BY 1, 2"
                )
            }
            _ => self.query(2, None).0,
        }
    }

    // ---- Writes ----

    fn returning(&mut self, cols: &[Col]) -> String {
        match self.below(3) {
            0 => String::new(),
            1 => " RETURNING *".into(),
            _ => {
                let (a, b) = (self.ty(), self.ty());
                format!(
                    " RETURNING {}, {}",
                    self.expr(a, cols, 1),
                    self.expr(b, cols, 1)
                )
            }
        }
    }

    /// Assignments to columns that are not unique.
    fn set(&mut self, table: &Table, scope: &[Col]) -> Option<String> {
        let free: Vec<Col> = (table.cols.iter())
            .filter(|c| !table.unique.contains(&c.name))
            .cloned()
            .collect();
        let n = 1 + self.below(2);
        let mut chosen: Vec<Col> = free.choose_multiple(&mut self.rng, n).cloned().collect();
        if self.chance(12) {
            chosen = table.cols[..1].to_vec();
        }
        if let [a, b] = &chosen[..]
            && self.chance(20)
        {
            let (x, y) = (self.expr(a.ty, scope, 1), self.expr(b.ty, scope, 1));
            return Some(match self.chance(50) {
                true => format!("({}, {}) = ({x}, {y})", a.name, b.name),
                false => format!("({}, {}) = (SELECT {x}, {y})", a.name, b.name),
            });
        }
        let set: Vec<String> = (chosen.iter())
            .map(|c| match self.chance(5) {
                // Far enough that no two rows get the same one on the way.
                _ if c.name == "id" => {
                    self.id_step *= 2;
                    format!("id = {}.id + {}", table.name, self.id_step)
                }
                true => format!("{} = DEFAULT", c.name),
                false => format!("{} = {}", c.name, self.expr(c.ty, scope, 2)),
            })
            .collect();
        (!set.is_empty()).then(|| set.join(", "))
    }

    /// Change the schema of a table.
    fn alter(&mut self) -> (String, String) {
        let i = self.below(self.tables.len());
        let name = self.tables[i].name.clone();
        let col = self.tables[i].cols.last().unwrap().clone();
        let can_drop = self.tables[i].cols.len() > 3;
        self.aliases += 1;
        let n = self.aliases;
        let sql = match self.below(7) {
            0 | 1 => {
                let ty = self.ty();
                self.tables[i].cols.push(Col {
                    sql: format!("{name}.n{n}"),
                    name: format!("n{n}"),
                    ty,
                });
                let default = match self.chance(60) {
                    true => format!(" DEFAULT {}", self.literal(ty)),
                    false => String::new(),
                };
                format!("ALTER TABLE {name} ADD COLUMN n{n} {}{default}", ty.sql())
            }
            2 if can_drop => {
                self.tables[i].cols.pop();
                self.tables[i].unique.retain(|c| *c != col.name);
                format!("ALTER TABLE {name} DROP COLUMN {}", col.name)
            }
            3 => {
                let c = self.tables[i].cols.last_mut().unwrap();
                (c.name, c.sql) = (format!("r{n}"), format!("{name}.r{n}"));
                self.tables[i].unique.retain(|c| *c != col.name);
                format!("ALTER TABLE {name} RENAME COLUMN {} TO r{n}", col.name)
            }
            4 => format!("TRUNCATE {name} CASCADE"),
            5 => format!("DROP INDEX IF EXISTS {name}_{}", col.name),
            _ => format!("CREATE INDEX {name}_i{n} ON {name} ({}, id)", col.name),
        };
        (name, sql)
    }

    /// A statement that changes the table with this name.
    pub fn write(&mut self) -> (String, String) {
        if self.chance(12) {
            return self.alter();
        }
        let table = self.any_table();
        let name = table.name.clone();
        let sql = loop {
            if let Some(sql) = self.write_to(&table) {
                break sql;
            }
        };
        if self.chance(12) && sql.contains("RETURNING *") {
            let (q, _) = self.query(0, None);
            let sql =
                format!("WITH w AS ({sql}) SELECT (SELECT count(*) FROM w), s.* FROM ({q}) AS s");
            return (name, sql);
        }
        (name, sql)
    }

    fn write_to(&mut self, table: &Table) -> Option<String> {
        let name = &table.name;
        Some(match self.below(10) {
            0 if table.unique.len() > 1 => {
                let key = table.unique[1].clone();
                let id = 1 + self.below(40);
                let row = self.row(table, id);
                let scope = [&table.cols[..], &qualify(&table.cols, "excluded")].concat();
                let set = self.set(table, &scope)?;
                format!(
                    "INSERT INTO {name} VALUES ({row}) ON CONFLICT ({key}) DO UPDATE SET {set}{}",
                    self.returning(&table.cols)
                )
            }
            0..=3 => {
                let rows: Vec<String> = (0..1 + self.below(3))
                    .map(|_| {
                        let id = 1 + self.below(25);
                        format!("({})", self.row(table, id))
                    })
                    .collect();
                let mut sql = format!("INSERT INTO {name} VALUES {}", rows.join(", "));
                match self.below(4) {
                    0 => {}
                    1 => sql += " ON CONFLICT DO NOTHING",
                    2 => sql += " ON CONFLICT (id) DO NOTHING",
                    _ => {
                        let mut scope = table.cols.clone();
                        scope.extend(qualify(&table.cols, "excluded"));
                        let set = self.set(table, &scope)?;
                        sql += &format!(" ON CONFLICT (id) DO UPDATE SET {set}");
                        if self.chance(30) {
                            sql += &format!(" WHERE {}", self.expr(Bool, &scope, 1));
                        }
                    }
                }
                sql + &self.returning(&table.cols)
            }
            4 => {
                let mut tys: Vec<Ty> = table.cols[1..].iter().map(|c| c.ty).collect();
                if tys.len() > 1 && self.chance(20) {
                    tys.pop();
                }
                let (from, cols) = self.table_ref();
                let items: Vec<String> = tys.iter().map(|&t| self.expr(t, &cols, 1)).collect();
                let id = &cols[0].sql;
                format!(
                    "INSERT INTO {name} SELECT {id} + {}, {} FROM {from} WHERE {id} < 6 \
                     ORDER BY {id} ON CONFLICT DO NOTHING{}",
                    self.below(30),
                    items.join(", "),
                    self.returning(&table.cols)
                )
            }
            5 | 6 => {
                let set = self.set(table, &table.cols)?;
                let mut sql = format!("UPDATE {name} SET {set}");
                if self.chance(85) {
                    sql += &format!(" WHERE {}", self.expr(Bool, &table.cols, 2));
                }
                sql + &self.returning(&table.cols)
            }
            7 => {
                // Joined by its key, so there is one source row for each target.
                let (from, cols) = self.table_ref();
                let scope = [&table.cols[..], &cols].concat();
                let set = self.set(table, &scope)?;
                let mut sql = format!(
                    "UPDATE {name} SET {set} FROM {from} WHERE {name}.id = {}",
                    cols[0].sql
                );
                if self.chance(50) {
                    sql += &format!(" AND {}", self.expr(Bool, &scope, 1));
                }
                sql + &self.returning(&scope)
            }
            8 => {
                let mut sql = format!(
                    "DELETE FROM {name} WHERE {}",
                    self.expr(Bool, &table.cols, 2)
                );
                if self.chance(60) {
                    sql += &format!(" AND {name}.id % 3 = {}", self.below(3));
                }
                sql + &self.returning(&table.cols)
            }
            _ => {
                let (from, cols) = self.table_ref();
                let scope = [&table.cols[..], &cols].concat();
                format!(
                    "DELETE FROM {name} USING {from} WHERE {name}.id = {} AND {}{}",
                    cols[0].sql,
                    self.expr(Bool, &scope, 1),
                    self.returning(&scope)
                )
            }
        })
    }
}

fn qualify(cols: &[Col], table: &str) -> Vec<Col> {
    (cols.iter())
        .map(|c| Col {
            sql: format!("{table}.{}", c.name),
            ..c.clone()
        })
        .collect()
}
