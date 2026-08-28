//! Runtime splicing of generated SQL: what it accepts, and what each rejection
//! rule is protecting.
//!
//! The accepting tests assert the exact SQL, because the point of the API is that
//! spliced text and template text end up in one statement with one parameter
//! numbering. The rejecting tests each name the SQL that would have been produced
//! had the check not fired — that is what makes them regression tests rather than
//! restatements of the implementation.

use sqlx::{Postgres, QueryBuilder};
use sqlx_dyn::{query, query_scalar, SpliceBind, SpliceError, SpliceMode};

/// The shape a generated filter actually has: one enum, several SQL types.
#[derive(Clone)]
enum Value {
    Text(String),
    Number(f64),
    Bool(bool),
    NullText,
}

impl SpliceBind for Value {
    fn bind_to(&self, builder: &mut QueryBuilder<Postgres>) {
        match self {
            Self::Text(text) => builder.push_bind(text.clone()),
            Self::Number(number) => builder.push_bind(*number),
            Self::Bool(flag) => builder.push_bind(*flag),
            Self::NullText => builder.push_bind(Option::<String>::None),
        };
    }
}

fn norm(s: impl AsRef<str>) -> String {
    s.as_ref().split_whitespace().collect::<Vec<_>>().join(" ")
}

// ---------------------------------------------------------------------------
// Accepting
// ---------------------------------------------------------------------------

#[test]
fn segments_and_binds_alternate_in_order() {
    let mut q = query!("SELECT id FROM t WHERE ");
    q.splice(&["a = ", " AND b = ", " AND c IS NULL"], &["x", "y"])
        .unwrap();
    assert_eq!(
        q.sql(),
        "SELECT id FROM t WHERE a = $1 AND b = $2 AND c IS NULL"
    );
}

#[test]
fn a_single_segment_binds_nothing() {
    // The degenerate case a generator hits whenever the filter has no values:
    // one segment, no binds, and no seam to check.
    let mut q = query!("SELECT id FROM t WHERE ");
    q.splice::<&str>(&["deleted_at IS NULL"], &[]).unwrap();
    assert_eq!(q.sql(), "SELECT id FROM t WHERE deleted_at IS NULL");
}

#[test]
fn leading_and_trailing_segments_may_be_empty() {
    // A generator that starts or ends on a value writes an empty edge segment
    // rather than special-casing it.
    let mut q = query!("SELECT id FROM t WHERE id = ");
    q.splice(&["", ""], &[7i32]).unwrap();
    assert_eq!(q.sql(), "SELECT id FROM t WHERE id = $1");
}

#[test]
fn numbering_continues_from_the_template() {
    // `QueryBuilder` numbers as values are pushed, so a splice after a template
    // bind starts at $2 without anything having to count.
    let kind = "doc";
    let mut q = query!("SELECT id FROM t WHERE kind = ${kind} AND ");
    q.splice(&["n > ", ""], &[3i32]).unwrap();
    assert_eq!(q.sql(), "SELECT id FROM t WHERE kind = $1 AND n > $2");
}

#[test]
fn a_splice_may_be_followed_by_more_template_text() {
    // The `ORDER BY`/`LIMIT` tail is the reason this matters: it has to come
    // after the spliced predicate, and its binds after the splice's.
    let mut q = query!("SELECT id FROM t WHERE ");
    q.splice(&["a = ", ""], &["x"]).unwrap();
    q.builder_mut().push(" ORDER BY id LIMIT ");
    q.builder_mut().push_bind(10i64);
    assert_eq!(
        q.sql(),
        "SELECT id FROM t WHERE a = $1 ORDER BY id LIMIT $2"
    );
}

#[test]
fn two_splices_compose() {
    let mut q = query!("SELECT id FROM t WHERE ");
    q.splice(&["a = ", ""], &["x"]).unwrap();
    q.builder_mut().push(" AND ");
    q.splice(&["b = ", ""], &["y"]).unwrap();
    assert_eq!(q.sql(), "SELECT id FROM t WHERE a = $1 AND b = $2");
}

#[test]
fn heterogeneous_values_bind_through_the_trait() {
    let mut q = query!("SELECT id FROM t WHERE ");
    q.splice_with(
        &["a = ", " AND n > ", " AND flag = ", " AND s = ", ""],
        &[
            Value::Text("x".into()),
            Value::Number(1.5),
            Value::Bool(true),
            Value::NullText,
        ],
    )
    .unwrap();
    assert_eq!(
        q.sql(),
        "SELECT id FROM t WHERE a = $1 AND n > $2 AND flag = $3 AND s = $4"
    );
}

#[test]
fn nested_groups_spanning_seams_are_accepted() {
    // A filter tree's own parentheses open in one segment and close in another,
    // which is exactly why the checks run on the concatenation.
    let mut q = query!("SELECT id FROM t WHERE ");
    q.splice(
        &["((a = ", " OR a = ", ") AND (b = ", " OR b = ", "))"],
        &["w", "x", "y", "z"],
    )
    .unwrap();
    assert_eq!(
        q.sql(),
        "SELECT id FROM t WHERE ((a = $1 OR a = $2) AND (b = $3 OR b = $4))"
    );
}

#[test]
fn a_literal_containing_sql_punctuation_is_data() {
    // `AND`, `)` and `--` inside a quoted literal are text. They must not be read
    // as structure, or a legitimate predicate would be rejected.
    let mut q = query!("SELECT id FROM t WHERE ");
    q.splice(&["label = 'a) AND b -- c' AND n = ", ""], &[1i32])
        .unwrap();
    assert_eq!(
        q.sql(),
        "SELECT id FROM t WHERE label = 'a) AND b -- c' AND n = $1"
    );
}

#[test]
fn query_scalar_and_query_as_splice_the_same_way() {
    let mut count = query_scalar!("SELECT COUNT(*) FROM t WHERE ");
    count.splice(&["a = ", ""], &["x"]).unwrap();
    assert_eq!(count.sql(), "SELECT COUNT(*) FROM t WHERE a = $1");

    #[derive(sqlx::FromRow)]
    struct Row {
        #[allow(dead_code)]
        id: i64,
    }
    let mut rows = sqlx_dyn::query_as!(Row, "SELECT id FROM t WHERE ");
    rows.splice(&["a = ", ""], &["x"]).unwrap();
    assert_eq!(rows.sql(), "SELECT id FROM t WHERE a = $1");
}

// ---------------------------------------------------------------------------
// Rejecting
// ---------------------------------------------------------------------------

#[test]
fn a_length_mismatch_is_refused() {
    // The defect this catches: a walk that appended to one list and not the
    // other. Unchecked, every parameter after the divergence binds the wrong
    // value and the query matches rows nobody asked for.
    let mut q = query!("SELECT id FROM t WHERE ");
    assert_eq!(
        q.splice(&["a = ", " AND b = ", ""], &["x"]).unwrap_err(),
        SpliceError::LengthMismatch {
            segments: 3,
            binds: 1
        }
    );
    assert_eq!(
        q.splice(&["a = ", ""], &["x", "y"]).unwrap_err(),
        SpliceError::LengthMismatch {
            segments: 2,
            binds: 2
        }
    );
}

#[test]
fn a_seam_inside_a_literal_is_refused() {
    // Would have produced `WHERE a = '$1 -- $2'`: PostgreSQL reads the `$n` as
    // characters, so the statement uses no parameters while two are sent, and it
    // rejects the whole bind message.
    let mut q = query!("SELECT id FROM t WHERE ");
    assert_eq!(
        q.splice(&["a = '", " -- ", "'"], &["x", "y"]).unwrap_err(),
        SpliceError::SeamInsideLiteral { index: 0 }
    );
}

#[test]
fn a_seam_inside_a_quoted_identifier_is_refused() {
    let mut q = query!("SELECT id FROM t WHERE ");
    assert_eq!(
        q.splice(&["\"col", "\" = 1"], &["x"]).unwrap_err(),
        SpliceError::SeamInsideLiteral { index: 0 }
    );
}

#[test]
fn a_seam_inside_a_comment_is_refused() {
    let mut q = query!("SELECT id FROM t WHERE ");
    assert_eq!(
        q.splice(&["a = 1 /* ", " */ AND b = 2"], &["x"])
            .unwrap_err(),
        SpliceError::SeamInsideLiteral { index: 0 }
    );
}

#[test]
fn a_seam_inside_a_dollar_quoted_body_is_refused() {
    let mut q = query!("SELECT id FROM t WHERE ");
    assert_eq!(
        q.splice(&["a = $tag$", "$tag$"], &["x"]).unwrap_err(),
        SpliceError::SeamInsideLiteral { index: 0 }
    );
}

#[test]
fn the_reported_seam_index_names_the_offending_bind() {
    // Two good seams before the bad one, so the index is not incidentally 0.
    let mut q = query!("SELECT id FROM t WHERE ");
    assert_eq!(
        q.splice(&["a = ", " AND b = ", " AND c = '", "'"], &["x", "y", "z"])
            .unwrap_err(),
        SpliceError::SeamInsideLiteral { index: 2 }
    );
}

#[test]
fn an_unterminated_block_comment_is_refused() {
    // The silent one: `/*` with no close comments out whatever the template
    // writes after the splice, so the query matches more rows than written and
    // PostgreSQL accepts it.
    let mut q = query!("SELECT id FROM t WHERE ");
    assert_eq!(
        q.splice(&["a = ", " /* rest"], &["x"]).unwrap_err(),
        SpliceError::CommentUnterminated
    );
}

#[test]
fn an_unclosed_literal_is_refused() {
    let mut q = query!("SELECT id FROM t WHERE ");
    assert_eq!(
        q.splice(&["a = ", " AND b = 'x"], &["y"]).unwrap_err(),
        SpliceError::LiteralUnterminated
    );
}

#[test]
fn a_splice_contributing_no_sql_is_refused() {
    // Would have left a bare `WHERE`. An empty filter means "no splice", not
    // "an empty splice".
    let mut q = query!("SELECT id FROM t WHERE ");
    assert_eq!(
        q.splice::<&str>(&[""], &[]).unwrap_err(),
        SpliceError::Empty
    );
    assert_eq!(
        q.splice::<&str>(&["   "], &[]).unwrap_err(),
        SpliceError::Empty
    );
}

#[test]
fn a_leading_joiner_is_refused() {
    // The joiner belongs to the template, where the optional-predicate
    // bookkeeping can see it; leading here it dangles when the predicate before
    // it drops.
    let mut q = query!("SELECT id FROM t WHERE ");
    assert_eq!(
        q.splice(&["AND a = ", ""], &["x"]).unwrap_err(),
        SpliceError::StartsWithJoiner("AND")
    );
    assert_eq!(
        q.splice(&["  or a = ", ""], &["x"]).unwrap_err(),
        SpliceError::StartsWithJoiner("OR")
    );
}

#[test]
fn a_column_named_like_a_joiner_is_not_a_leading_joiner() {
    let mut q = query!("SELECT id FROM t WHERE ");
    q.splice(&["android = ", ""], &["x"]).unwrap();
    assert_eq!(q.sql(), "SELECT id FROM t WHERE android = $1");
}

#[test]
fn unbalanced_brackets_are_refused() {
    let mut q = query!("SELECT id FROM t WHERE ");
    assert_eq!(
        q.splice(&["(a = ", ""], &["x"]).unwrap_err(),
        SpliceError::BracketsUnbalanced
    );
}

#[test]
fn brackets_that_balance_but_escape_are_refused() {
    // The shape a plain count would pass: one `)` then one `(`, so the totals
    // agree, yet the first closes a bracket the template opened.
    let mut q = query!("SELECT id FROM t WHERE (");
    assert_eq!(
        q.splice(&["a = ", ") AND (b = ", ""], &["x", "y"])
            .unwrap_err(),
        SpliceError::BracketsUnbalanced
    );
}

// ---------------------------------------------------------------------------
// Nothing is written when a check fails
// ---------------------------------------------------------------------------

#[test]
fn a_rejected_splice_leaves_the_query_untouched() {
    // A builder cannot be rolled back, so validation has to complete before the
    // first push. Otherwise a rejected splice leaves half its SQL behind and the
    // caller's error handling cannot undo it.
    let mut q = query!("SELECT id FROM t WHERE ");
    let before = q.sql();

    assert!(q.splice(&["a = ", " AND b = ", ""], &["x"]).is_err());
    assert!(q.splice(&["a = '", "'"], &["x"]).is_err());
    assert!(q.splice(&["(a = ", ""], &["x"]).is_err());
    assert!(q.splice::<&str>(&[""], &[]).is_err());

    assert_eq!(q.sql(), before);

    // And the query still works afterwards, with numbering starting at $1
    // because nothing was bound by the rejected calls.
    q.splice(&["a = ", ""], &["x"]).unwrap();
    assert_eq!(norm(q.sql()), "SELECT id FROM t WHERE a = $1");
}

#[test]
fn errors_render_with_a_reason() {
    // The message has to say what is wrong with the generated SQL, since the
    // caller sees it far from the code that produced the segments.
    let e = SpliceError::LengthMismatch {
        segments: 3,
        binds: 1,
    };
    assert!(e.to_string().contains("3 segments for 1 binds"), "{e}");

    let e = SpliceError::SeamInsideLiteral { index: 2 };
    assert!(e.to_string().contains("bind 2"), "{e}");

    let e = SpliceError::StartsWithJoiner("AND");
    assert!(e.to_string().contains("`AND`"), "{e}");
}

// ---------------------------------------------------------------------------
// Continuation mode
// ---------------------------------------------------------------------------

#[test]
fn a_continuation_may_lead_with_a_joiner() {
    // The generated-filter shape: the template writes a predicate that is always
    // there, and the filter joins onto it. Under the default mode this is
    // `StartsWithJoiner`; here the joiner is exactly what is wanted.
    let mut q = query!("SELECT id FROM t WHERE kind = 'x'");
    q.splice_with_in(
        &[" AND ((data->>'name') = ", ")"],
        &[Value::Text("y".into())],
        SpliceMode::Continuation,
    )
    .unwrap();
    assert_eq!(
        q.sql(),
        "SELECT id FROM t WHERE kind = 'x' AND ((data->>'name') = $1)"
    );
}

#[test]
fn an_empty_continuation_appends_nothing() {
    // "No filter" is a real answer, and it must not be an error: the clause
    // already holds a predicate, so there is nothing to leave bare.
    let mut q = query!("SELECT id FROM t WHERE kind = 'x'");
    let before = q.sql();
    q.splice_with_in(&[""], &[] as &[Value], SpliceMode::Continuation)
        .unwrap();
    assert_eq!(q.sql(), before);
}

#[test]
fn a_continuation_still_enforces_the_unconditional_rules() {
    // The two relaxed rules are the only ones that change. Escaping brackets, an
    // unclosed literal, an unterminated comment and a length mismatch are defects
    // wherever the SQL lands.
    let mut q = query!("SELECT id FROM t WHERE kind = 'x'");

    assert_eq!(
        q.splice_with_in(
            &[" AND (a = ", ""],
            &[Value::Text("y".into())],
            SpliceMode::Continuation
        )
        .unwrap_err(),
        SpliceError::BracketsUnbalanced
    );
    assert_eq!(
        q.splice_with_in(
            &[" AND (a = '", ")"],
            &[Value::Text("y".into())],
            SpliceMode::Continuation
        )
        .unwrap_err(),
        SpliceError::LiteralUnterminated
    );
    assert_eq!(
        q.splice_with_in(
            &[" AND (a = ", " /* x"],
            &[Value::Text("y".into())],
            SpliceMode::Continuation
        )
        .unwrap_err(),
        SpliceError::CommentUnterminated
    );
    assert_eq!(
        q.splice_with_in(
            &[" AND (a = ", ", ", ")"],
            &[Value::Text("y".into())],
            SpliceMode::Continuation
        )
        .unwrap_err(),
        SpliceError::LengthMismatch {
            segments: 3,
            binds: 1
        }
    );
    assert_eq!(
        q.splice_with_in(
            &[" AND (a = '", "')"],
            &[Value::Text("y".into())],
            SpliceMode::Continuation
        )
        .unwrap_err(),
        SpliceError::SeamInsideLiteral { index: 0 }
    );
}

#[test]
fn an_empty_continuation_with_binds_is_still_a_length_error() {
    // The empty-is-a-no-op relaxation must not swallow a real mismatch: one
    // segment with one bind is a defect, not "no filter".
    let mut q = query!("SELECT id FROM t WHERE kind = 'x'");
    assert_eq!(
        q.splice_with_in(&[""], &[Value::Number(1.0)], SpliceMode::Continuation)
            .unwrap_err(),
        SpliceError::LengthMismatch {
            segments: 1,
            binds: 1
        }
    );
}

#[test]
fn the_default_mode_is_predicate() {
    assert_eq!(SpliceMode::default(), SpliceMode::Predicate);

    // And `splice_with` is `splice_with_in` at that default.
    let mut a = query!("SELECT id FROM t WHERE ");
    let mut b = query!("SELECT id FROM t WHERE ");
    a.splice_with(&["a = ", ""], &[Value::Text("x".into())])
        .unwrap();
    b.splice_with_in(
        &["a = ", ""],
        &[Value::Text("x".into())],
        SpliceMode::Predicate,
    )
    .unwrap();
    assert_eq!(a.sql(), b.sql());
}

// ---------------------------------------------------------------------------
// `SqlParts` in a `#{...}` marker
//
// The reason this exists: `splice` can only append, so SQL that binds values had
// to go after the whole template — and everything that must follow it went there
// too. As a marker it stands where it belongs, and the template keeps its tail.
// ---------------------------------------------------------------------------

#[test]
fn a_marker_places_generated_sql_where_it_belongs() {
    let segments = [" AND (n > ", ")"];
    let values = [Value::Number(3.0)];
    let filter = sqlx_dyn::SqlParts::new_in(&segments, &values, SpliceMode::Continuation)
        .expect("well-formed");

    let limit = 50i64;
    let q = query!("SELECT id FROM t WHERE kind = 'x' #{filter} ORDER BY id LIMIT ${limit}");

    // The filter is mid-statement and the `LIMIT` after it is still template text,
    // numbered after the filter's own value.
    assert_eq!(
        norm(q.sql()),
        "SELECT id FROM t WHERE kind = 'x' AND (n > $1) ORDER BY id LIMIT $2"
    );
}

#[test]
fn a_marker_binds_every_value_between_its_segments() {
    let segments = ["a = ", " AND b = ", " AND c = ", ""];
    let values = [
        Value::Text("x".into()),
        Value::Number(2.0),
        Value::Bool(true),
    ];
    let parts = sqlx_dyn::SqlParts::new(&segments, &values).expect("well-formed");
    let q = query!("SELECT id FROM t WHERE #{parts}");
    assert_eq!(
        q.sql(),
        "SELECT id FROM t WHERE a = $1 AND b = $2 AND c = $3"
    );
}

#[test]
fn a_marker_numbering_interleaves_with_the_templates_own_binds() {
    // The ordering the type exists for: `QueryBuilder` numbers as values are
    // pushed, so a template bind before the marker takes `$1` and one after it
    // continues past the marker's.
    let kind = "doc";
    let limit = 10i64;
    let segments = [" AND (n > ", ")"];
    let values = [Value::Number(1.0)];
    let filter = sqlx_dyn::SqlParts::new_in(&segments, &values, SpliceMode::Continuation)
        .expect("well-formed");

    let q = query!("SELECT id FROM t WHERE kind = ${kind} #{filter} ORDER BY id LIMIT ${limit}");
    assert_eq!(
        norm(q.sql()),
        "SELECT id FROM t WHERE kind = $1 AND (n > $2) ORDER BY id LIMIT $3"
    );
}

#[test]
fn a_length_mismatch_is_refused_at_construction() {
    // The one invariant the type carries. Refused where the two lists are handed
    // over, not later where the wrong value is already bound.
    let segments = ["a = ", " AND b = ", ""];
    let one = [Value::Number(1.0)];
    assert_eq!(
        sqlx_dyn::SqlParts::new(&segments, &one).err(),
        Some(SpliceError::LengthMismatch {
            segments: 3,
            binds: 1
        })
    );

    let two = [Value::Number(1.0), Value::Number(2.0)];
    assert!(sqlx_dyn::SqlParts::new(&segments, &two).is_ok());
}

#[test]
fn an_empty_marker_contributes_nothing() {
    // What "no filter" looks like: one empty segment, no values. The statement is
    // the template with nothing spliced in.
    let segments = [""];
    let none: [Value; 0] = [];
    let parts = sqlx_dyn::SqlParts::new_in(&segments, &none, SpliceMode::Continuation)
        .expect("well-formed");
    assert!(parts.is_empty());

    // As a predicate in its own right it is a bare clause, and refused there.
    assert_eq!(
        sqlx_dyn::SqlParts::new(&segments, &none).err(),
        Some(SpliceError::Empty)
    );

    let q = query!("SELECT id FROM t WHERE kind = 'x' #{parts}");
    assert_eq!(q.sql(), "SELECT id FROM t WHERE kind = 'x' ");
}

#[test]
fn a_marker_after_an_optional_predicate_needs_a_predicate_that_cannot_drop() {
    // `#{...}` is opaque to the `${?...}` bookkeeping — the marker's text is only
    // known at run time, so the macro cannot see the `AND` inside it and cannot
    // hand a dropped `WHERE` over to it. This is the hazard the crate documents
    // for fragments, and it applies here unchanged: put a marker carrying a
    // joiner after an optional predicate, and the joiner dangles when that
    // predicate drops.
    fn straddling(day: Option<&str>) -> String {
        let segments = [" AND (n > ", ")"];
        let values = [Value::Number(7.0)];
        let filter = sqlx_dyn::SqlParts::new_in(&segments, &values, SpliceMode::Continuation)
            .expect("well-formed");
        query!("SELECT id FROM t WHERE created = ${?day} #{filter}").sql()
    }
    assert_eq!(
        norm(straddling(Some("2026-01-01"))),
        "SELECT id FROM t WHERE created = $1 AND (n > $2)"
    );
    // Documented, not prevented: PostgreSQL rejects this one.
    assert_eq!(norm(straddling(None)), "SELECT id FROM t AND (n > $1)");

    // The shape that holds: a predicate the template always writes stands between
    // the optional one and the marker, so the marker's `AND` always has something
    // to join onto whatever the optional did.
    fn safe(day: Option<&str>) -> String {
        let segments = [" AND (n > ", ")"];
        let values = [Value::Number(7.0)];
        let filter = sqlx_dyn::SqlParts::new_in(&segments, &values, SpliceMode::Continuation)
            .expect("well-formed");
        query!("SELECT id FROM t WHERE created = ${?day} AND kind = 'x' #{filter}").sql()
    }
    assert_eq!(
        norm(safe(Some("2026-01-01"))),
        "SELECT id FROM t WHERE created = $1 AND kind = 'x' AND (n > $2)"
    );
    assert_eq!(
        norm(safe(None)),
        "SELECT id FROM t WHERE kind = 'x' AND (n > $1)"
    );
}

// ---------------------------------------------------------------------------
// A marker is validated, not trusted
//
// `SqlParts` and `splice` take the same segments-and-values pair, so they must
// refuse the same SQL: a marker that reaches out of its own edges corrupts the
// statement exactly as an appended splice would. These pin that the marker route
// is not the cheaper one.
// ---------------------------------------------------------------------------

#[test]
fn a_marker_with_an_unterminated_literal_is_refused() {
    // Left unchecked this swallows whatever the template writes after the marker,
    // so `ORDER BY id` would become part of the string.
    let segments = ["x = 'oops", ""];
    let values = [Value::Number(1.0)];
    assert_eq!(
        sqlx_dyn::SqlParts::new(&segments, &values).err(),
        Some(SpliceError::LiteralUnterminated)
    );
}

#[test]
fn a_marker_with_a_seam_inside_a_literal_is_refused() {
    // The failure only a segmented splice has: the `$1` lands inside the quotes,
    // where PostgreSQL reads it as text, while the value is still sent as a
    // parameter. The statement then uses fewer parameters than were bound.
    let segments = ["x = 'lit", "tail'"];
    let values = [Value::Number(1.0)];
    assert_eq!(
        sqlx_dyn::SqlParts::new(&segments, &values).err(),
        Some(SpliceError::SeamInsideLiteral { index: 0 })
    );
}

#[test]
fn a_marker_whose_brackets_escape_is_refused() {
    // Bracket counts balance across the whole thing, yet the `)` closes a bracket
    // the template opened. Judged on the concatenation, which is what lands.
    let segments = ["a = ", ") AND (b = ", ""];
    let values = [Value::Number(1.0), Value::Number(2.0)];
    assert_eq!(
        sqlx_dyn::SqlParts::new(&segments, &values).err(),
        Some(SpliceError::BracketsUnbalanced)
    );
}

#[test]
fn a_marker_with_an_unterminated_comment_is_refused() {
    let segments = ["a = ", " /* trailing"];
    let values = [Value::Number(1.0)];
    assert_eq!(
        sqlx_dyn::SqlParts::new(&segments, &values).err(),
        Some(SpliceError::CommentUnterminated)
    );
}

#[test]
fn a_marker_leading_with_a_joiner_is_refused_as_a_predicate() {
    // As a predicate the joiner belongs to the template, where the `${?...}`
    // bookkeeping can see it. As a continuation it is what attaches the marker,
    // so the same segments are accepted there.
    let segments = [" AND (n > ", ")"];
    let values = [Value::Number(3.0)];
    assert_eq!(
        sqlx_dyn::SqlParts::new(&segments, &values).err(),
        Some(SpliceError::StartsWithJoiner("AND"))
    );
    assert!(
        sqlx_dyn::SqlParts::new_in(&segments, &values, SpliceMode::Continuation).is_ok(),
        "a continuation is exactly where a leading joiner is correct"
    );
}

#[test]
fn a_marker_and_a_splice_agree_on_what_they_refuse() {
    // One list of hostile segment lists, both routes, same verdict — the property
    // that keeps the marker from being a way around the checks.
    let cases: &[&[&str]] = &[
        &["x = 'oops", ""],
        &["x = 'lit", "tail'"],
        &["a = ", ") AND (b = ", ""],
        &["a = ", " /* trailing"],
    ];

    for segments in cases {
        let values: Vec<Value> = (0..segments.len() - 1)
            .map(|_| Value::Number(1.0))
            .collect();

        let from_marker = sqlx_dyn::SqlParts::new(segments, &values).err();

        let mut q = query!("SELECT id FROM t WHERE ");
        let from_splice = q.splice_with(segments, &values).err();

        assert_eq!(
            from_marker, from_splice,
            "the two routes disagreed on {segments:?}"
        );
        assert!(
            from_marker.is_some(),
            "neither route refused {segments:?}, which it must"
        );
    }
}
