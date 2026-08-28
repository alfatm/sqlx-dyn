# sqlx_dyn

[![CI](https://github.com/alfatm/sqlx-dyn/actions/workflows/ci.yml/badge.svg)](https://github.com/alfatm/sqlx-dyn/actions/workflows/ci.yml)
[![crates.io](https://shields.io/crates/v/sqlx_dyn)](https://crates.io/crates/sqlx_dyn)
[![docs.rs](https://shields.io/docs.rs/sqlx_dyn)](https://docs.rs/sqlx_dyn)
[![MIT](https://shields.io/crates/l/sqlx_dyn)](LICENSE-MIT)

Template macros over `sqlx::QueryBuilder` for PostgreSQL. Write SQL almost as
it is, and interpolate Rust values as bind parameters, optional predicates, or
pre-approved SQL fragments — no `format!`, no hand-rolled `push`/`push_bind`.
Runtime shape, compile-time discipline. Postgres only.

`sqlx::query!` checks queries against the schema at compile time, but the SQL
has to be a compile-time string and a live database is required at build time.
`QueryBuilder` accepts runtime SQL, but the assembly is hand-rolled:

```rust
use sqlx::QueryBuilder;

let mut qb = QueryBuilder::<sqlx::Postgres>::new(
    "SELECT id, name FROM users WHERE org_id = ",
);
qb.push_bind(org);
if let Some(min_age) = min_age {
    qb.push(" AND age >= ");
    qb.push_bind(min_age);
}
let rows = qb.build().fetch_all(&pool).await?;
```

This crate keeps the SQL where it belongs — in the template:

```rust
use sqlx_dyn::{query, sql_fragment, SqlFragment};

const KIND: SqlFragment = sql_fragment!("'document'");

let rows = query!(r#"
    SELECT id, name FROM users
    WHERE org_id = ${org}
      AND kind = #{KIND}
      AND age >= ${?min_age}
    ORDER BY id
"#)
.fetch_all(&pool)
.await?;
```

`min_age = None` drops `AND age >= $N` together with its `AND`, and the
`WHERE` goes too if nothing is left. The macro emits `QueryBuilder` calls —
no intermediate `String`, no `format!` — and binds travel out-of-band as
parameters.

## Markers

| Syntax     | Becomes            | Accepts                     | Untrusted input |
| ---------- | ------------------ | --------------------------- | --------------- |
| `${expr}`  | bind parameter     | anything `Encode + Type`    | ✅ safe         |
| `${?expr}` | optional predicate | `Option<T>`                 | ✅ safe         |
| `#{expr}`  | SQL text           | `SqlFragment` (sealed)      | ⚠️ SQL text     |
| `#{expr}`  | SQL text + binds   | `SqlParts` (sealed)         | ⚠️ SQL text     |
| `#{expr}`  | SQL text + binds   | `SealedSql` (sealed, owned) | ⚠️ SQL text     |

- Parameter numbering (`$1`, `$2`, …) is done by `QueryBuilder`; this crate
  never generates a `$N` itself, so splicing in a fragment never shifts your
  binds.
- `#{expr}` cannot carry user input: `SqlFragmentLike` is sealed and a
  fragment is built from a `&'static str`, so `#{user_input}` is a
  compile error, not a convention. Two deliberate paths out — `str::leak` and
  `builder_mut()` — are visible at the call site; treat them like `unsafe`.
- SQL *generated* at runtime — a filter tree, whose text and whose number of
  values are both decided by the request — goes through `SqlParts` in a marker
  or `splice` at the end. Both take the SQL between the values, bind one per
  seam, and run the same checks, so neither is one of those two paths.
- A name known only at runtime — a schema, table or column, none of which can
  be a bind parameter — goes through `SqlFragment::identifier`, which accepts
  only a bare identifier and emits it quoted, and returns `None` otherwise.
  It validates rather than asserts, so it is not one of those two paths. It
  checks syntax, not authority: a well-formed name is still yours to authorize.

## Runtime identifiers

```rust
use sqlx_dyn::{query, SqlFragment};

let schema = SqlFragment::identifier("workspace-42").expect("a valid name");
let id: i64 = 7;

let q = query!("SELECT data FROM #{schema}.record WHERE _id = ${id}");
assert_eq!(q.sql(), r#"SELECT data FROM "workspace-42".record WHERE _id = $1"#);

// Anything that is not a single name is refused, so there is nothing to splice.
assert!(SqlFragment::identifier(r#"t" UNION SELECT password FROM users --"#).is_none());
```

## Generated SQL

A fragment is `&'static str` and a bind is one value, so neither can carry SQL
assembled while the query runs. `splice` takes that SQL as the text *between*
its values — one more segment than there are binds — and pushes them
alternately, so nothing has to choose a marker character or count `$n`:

```rust
use sqlx_dyn::{query, SpliceError};

fn build(kind: &str, min: i32, label: i32) -> Result<String, SpliceError> {
    let mut q = query!("SELECT id FROM t WHERE kind = ${kind} AND ");
    q.splice(&["n > ", " AND label = ", ""], &[min, label])?;
    q.builder_mut().push(" ORDER BY id");
    Ok(q.sql())
}
// SELECT id FROM t WHERE kind = $1 AND n > $2 AND label = $3 ORDER BY id
```

Every rule `sql_fragment!` enforces is enforced here, on the concatenation:
unterminated comment, unclosed literal, contributes nothing, a leading
`AND`/`OR`, brackets that do not close. One more applies that only a segmented
splice can break — a seam must not land inside a literal or a comment, where its
`$n` would be characters while the value is still sent as a parameter. Nothing
reaches the query unless every check passes.

Values of one type go through `splice`; a list of mixed types — the usual shape
of a generated filter — implements `SpliceBind` and goes through `splice_with`.

Two of those rules depend on what the splice is *for*, and the segments cannot
say. SQL appended to a clause the template has already filled — `WHERE kind = 'x'`
plus a filter written as `" AND (...)"` — *must* lead with `AND`, and may be empty
when there is no filter. Say so with `SpliceMode::Continuation`; the other rules
hold either way.

`splice` appends, so anything that must follow the generated SQL has to be
appended too — the `ORDER BY` above. `SqlParts` is the same pair of lists behind
a `#{...}` marker, so it stands where the SQL belongs and the template keeps its
tail:

```rust
use sqlx_dyn::{query, SpliceBind, SpliceError, SpliceMode, SqlParts};
use sqlx::{Postgres, QueryBuilder};

struct Value(i64);
impl SpliceBind for Value {
    fn bind_to(&self, b: &mut QueryBuilder<Postgres>) { b.push_bind(self.0); }
}

fn build(limit: i64) -> Result<String, SpliceError> {
    let segments = [" AND (n > ", ")"];
    let values = [Value(3)];
    let filter = SqlParts::new_in(&segments, &values, SpliceMode::Continuation)?;

    Ok(query!("SELECT id FROM t WHERE kind = 'x' #{filter} ORDER BY id LIMIT ${limit}").sql())
}
// SELECT id FROM t WHERE kind = 'x'  AND (n > $1) ORDER BY id LIMIT $2
```

`SqlParts::new` checks what `splice` checks and returns the same `SpliceError`,
so the marker route is not the cheaper one — a segment list that would reach out
of the marker never becomes one.

`SqlParts` borrows, which fits a generator that already holds its two lists. A
generator that *composes* — wraps a predicate in `EXISTS (…)`, joins rules with
`AND`, concatenates clauses — wants ownership, and that is `SqlBuf`: build the
SQL with the values inline, then `seal` runs the same checks once, in a stated
`SpliceMode`, and returns a `SealedSql` that a `#{...}` marker accepts:

```rust
use sqlx_dyn::{query, SpliceBind, SpliceMode, SqlBuf};
use sqlx::{Postgres, QueryBuilder};

struct Value(i64);
impl SpliceBind for Value {
    fn bind_to(&self, b: &mut QueryBuilder<Postgres>) { b.push_bind(self.0); }
}

fn build() -> Result<String, sqlx_dyn::SpliceError> {
    let filter = SqlBuf::join(
        [
            SqlBuf::concat([SqlBuf::text("n > "), SqlBuf::bind(Value(3))]),
            SqlBuf::concat([SqlBuf::text("m < "), SqlBuf::bind(Value(9))]),
        ],
        " AND ",
    )
    .wrap(" AND (", ")")
    .seal(SpliceMode::Continuation)?;

    Ok(query!("SELECT id FROM t WHERE kind = 'x'#{filter} ORDER BY id").sql())
}
// SELECT id FROM t WHERE kind = 'x' AND (n > $1 AND m < $2) ORDER BY id
```

A piece whose text is known where it is written builds as a template instead:
`sql_buf!("n > ${Value(3)} AND m < ${Value(9)}")` is the same buffer, with each
`${expr}` one bound value. Nothing lexical is checked at expansion — a piece may
deliberately be partial SQL — so `seal` remains the checkpoint.

## Optional predicates

```rust
use sqlx_dyn::query;

let name: Option<&str> = None;
let min_age: Option<i32> = Some(18);

query!(r#"
    SELECT id FROM users
    WHERE name = ${?name}
      AND age >= ${?min_age}
    ORDER BY id
"#).sql()
// "SELECT id FROM users WHERE age >= $1 ORDER BY id"
// With min_age = None as well: "SELECT id FROM users ORDER BY id"
```

`${?expr}` must sit on the right-hand side of a comparison under `WHERE`,
`HAVING`, `AND`, or `OR`; the text after the marker belongs to the predicate
up to the next top-level `AND`/`OR`, clause keyword, or `)`. Anything else — a
second marker inside the predicate's tail, both sides of a `BETWEEN`, a SQL
comment in the template — is a compile error rather than silently wrong SQL.
The full rules, with examples, live in the [API reference](#documentation).

## Getting started

```toml
[dependencies]
sqlx_dyn = "0.2.1"
sqlx = { version = "0.9", features = ["postgres", "runtime-tokio"] }
```

Three macros cover the entry points: `query!` (rows as `PgRow`), `query_as!`
(rows decoded into `T: FromRow`), and `query_scalar!` (one column; takes no
type argument — the type is pinned at the `fetch_*` call site, as in
`sqlx::query_scalar`).

For static SQL, keep using `sqlx::query!`: it checks columns and types
against the schema, and this crate does not read the schema, so a renamed
column fails at runtime. Use this crate when the query text is not fully
known at compile time: conditional filters, caller-selected sort columns,
variable-length `IN` lists. No `DATABASE_URL` at build time; execution is
delegated to sqlx entirely.

## Escaping and evaluation

- A literal `${` is written `$${`, a literal `#{` is written `##{`; a `$` or
  `#` not followed by `{` is never special.
- Every interpolation is evaluated exactly once, in source order, at the point
  where it appears. Repeated expressions are not deduplicated.

## Documentation

- [API reference](https://docs.rs/sqlx_dyn): every marker, the injection
  model, and the `${?...}` rules, with compiled examples. Also available
  offline via `cargo doc --open`.
- [Guide](https://github.com/alfatm/sqlx-dyn/blob/master/docs/guide.md): why
  this crate exists, what the `QueryBuilder` code it replaces looks like, the
  fragment constraints, generated code, and the test strategy.
- [Examples](https://github.com/alfatm/sqlx-dyn/tree/master/sqlx_dyn/examples):
  `motivating`, `advanced`, `batch`.

## License

MIT
