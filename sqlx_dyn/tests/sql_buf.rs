//! `sql_buf!` — a template for a *piece* of a statement, expanded to `SqlBuf`.

use sqlx::{Postgres, QueryBuilder};
use sqlx_dyn::{query, sql_buf, SpliceBind, SpliceError, SpliceMode, SqlBuf};

struct Value(i64);

impl SpliceBind for Value {
    fn bind_to(&self, builder: &mut QueryBuilder<Postgres>) {
        builder.push_bind(self.0);
    }
}

/// The macro places each value where it is written, and the buffer seals into
/// what a `#{...}` marker accepts — the same route hand-composed buffers take.
#[test]
fn a_template_becomes_a_buffer_with_its_values_in_place() {
    let low = Value(3);
    let high = Value(9);
    let buf = sql_buf!("n > ${low} AND n < ${high}");
    assert_eq!(buf.rendered(), "n > $1 AND n < $2");
    assert_eq!(buf.binds().len(), 2);

    let piece = buf
        .wrap(" AND (", ")")
        .seal(SpliceMode::Continuation)
        .expect("a valid continuation");
    let q = query!("SELECT id FROM t WHERE kind = 'x'#{piece} ORDER BY id");
    assert_eq!(
        q.sql(),
        "SELECT id FROM t WHERE kind = 'x' AND (n > $1 AND n < $2) ORDER BY id"
    );
}

/// A piece may be partial SQL that only the composition completes — nothing is
/// checked until the whole is sealed.
#[test]
fn a_partial_piece_composes_before_it_is_checked() {
    let excluded = Value(7);
    let opening = sql_buf!("(a IS NULL OR a <> ${excluded}");
    let whole = SqlBuf::concat([opening, sql_buf!(")")]);
    assert_eq!(whole.rendered(), "(a IS NULL OR a <> $1)");
    assert!(whole.seal(SpliceMode::Predicate).is_ok());
}

/// An expression is evaluated exactly once, in source order.
#[test]
fn expressions_evaluate_once_in_order() {
    let mut calls = Vec::new();
    let mut value = |n: i64| {
        calls.push(n);
        Value(n)
    };
    let buf = sql_buf!("a = ${value(1)} AND b = ${value(2)}");
    assert_eq!(buf.binds().len(), 2);
    assert_eq!(calls, [1, 2]);
}

/// A template with no `${...}` is a plain text piece; the bind type comes from
/// the context that uses it.
#[test]
fn a_bind_less_template_is_text() {
    let buf: SqlBuf<Value> = sql_buf!("kind = 'x'");
    assert_eq!(buf.rendered(), "kind = 'x'");
    assert!(buf.binds().is_empty());
}

/// The `$${` escape writes a literal `${`, as in the query templates.
#[test]
fn the_dollar_escape_is_honoured() {
    let buf: SqlBuf<Value> = sql_buf!("tag = '$${literal}'");
    assert_eq!(buf.rendered(), "tag = '${literal}'");
}

/// A piece whose opening bracket the template would close cannot be sealed:
/// the check sees the composition, not the template around the `#{...}` marker.
#[test]
fn a_composition_the_template_would_close_cannot_be_sealed() {
    let v = Value(7);
    let buf = sql_buf!("(a IS NULL OR b = ${v}");
    assert!(matches!(
        buf.seal(SpliceMode::Predicate),
        Err(SpliceError::BracketsUnbalanced)
    ));
}
