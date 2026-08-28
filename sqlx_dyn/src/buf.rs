//! An owned, composable buffer for SQL generated at run time.
//!
//! [`SqlParts`](crate::SqlParts) carries generated SQL into a `#{...}` marker,
//! but it borrows: the segment list and the values must both outlive it, so a
//! generator that *composes* SQL — a filter tree walked into predicates, wrapped,
//! joined, concatenated — has to hold the owned lists somewhere else and thread
//! the borrows through. Every call site grows the same two lines: collect the
//! segment references, then build the marker from them.
//!
//! [`SqlBuf`] is the owned form of the same pair. It holds the text as the
//! pieces *between* the values — `segments.len() == binds.len() + 1`, the
//! invariant every constructor and combinator below preserves — and composes by
//! merging at the seams, so a value stands exactly where it was written.
//!
//! A buffer under construction cannot be checked: the rules judge the
//! concatenation, which keeps changing. So the buffer does not interpolate
//! directly. [`SqlBuf::seal`] runs the same validation a
//! [`splice`](crate::DynQuery::splice) runs, in a caller-stated
//! [`SpliceMode`](crate::SpliceMode), and returns a [`SealedSql`] — which is what
//! a `#{...}` marker accepts. Nothing unchecked reaches a query, and the check
//! runs once, when composition is done.
//!
//! ```
//! use sqlx_dyn::{query, SpliceBind, SpliceMode, SqlBuf};
//! use sqlx::{Postgres, QueryBuilder};
//!
//! struct Value(i64);
//! impl SpliceBind for Value {
//!     fn bind_to(&self, b: &mut QueryBuilder<Postgres>) { b.push_bind(self.0); }
//! }
//!
//! // What a filter serializer composes, piece by piece.
//! let filter = SqlBuf::concat([
//!     SqlBuf::text("n > "),
//!     SqlBuf::bind(Value(3)),
//! ])
//! .wrap(" AND (", ")");
//!
//! let filter = filter.seal(SpliceMode::Continuation)?;
//! let q = query!("SELECT id FROM t WHERE kind = 'x'#{filter} ORDER BY id");
//! assert_eq!(
//!     q.sql(),
//!     "SELECT id FROM t WHERE kind = 'x' AND (n > $1) ORDER BY id"
//! );
//! # Ok::<_, sqlx_dyn::SpliceError>(())
//! ```

use sqlx::{Postgres, QueryBuilder};

use crate::fragment::sealed;
use crate::{SpliceBind, SpliceError, SpliceMode, SqlFragmentLike};

/// Owned SQL text together with the values it binds, composable.
///
/// The text is held as the pieces between the values, so the correspondence
/// between a `$n` and its value is the representation itself rather than a
/// convention:
///
/// ```text
/// (data->>'name') = $1 AND (data->>'id')::int > $2
/// └──── seg 0 ────┘   └───── seg 1 ──────┘      └ seg 2 (empty)
/// ```
///
/// # Invariant
///
/// `segments.len() == binds.len() + 1`, always. Every constructor and every
/// combinator preserves it, which is what lets [`Self::seal`] hand the two lists
/// to validation with nothing left to check at the call site.
///
/// This type does not implement [`SqlFragmentLike`]: a buffer still being
/// composed cannot have passed the checks a marker requires. Sealing is the
/// checkpoint.
#[derive(Clone, Debug, PartialEq)]
pub struct SqlBuf<B> {
    segments: Vec<String>,
    binds: Vec<B>,
}

impl<B> Default for SqlBuf<B> {
    fn default() -> Self {
        Self::empty()
    }
}

impl<B> SqlBuf<B> {
    /// SQL that binds nothing.
    ///
    /// The common case: most of a generator's output is operators, casts and
    /// column references. One segment, no values, invariant satisfied.
    pub fn text(sql: impl Into<String>) -> Self {
        Self {
            segments: vec![sql.into()],
            binds: Vec::new(),
        }
    }

    /// One bound value and nothing else.
    ///
    /// Two empty segments around it: whatever text precedes and follows is
    /// merged in when this is composed, so the value stands where it was
    /// written rather than where a separate list happens to reach.
    pub fn bind(value: B) -> Self {
        Self {
            segments: vec![String::new(), String::new()],
            binds: vec![value],
        }
    }

    /// No SQL at all — a piece that contributes nothing.
    ///
    /// Distinct from `text("")` only in intent; both are one empty segment. It
    /// is its own constructor because "this piece dropped" is a decision a
    /// generator makes often, and reading `SqlBuf::empty()` says that where
    /// `SqlBuf::text("")` would not.
    pub fn empty() -> Self {
        Self::text(String::new())
    }

    /// Whether this contributes nothing to a query.
    ///
    /// Binds count: text that is only whitespace but carries a value is not
    /// empty, because dropping it would drop the value with it.
    pub fn is_empty(&self) -> bool {
        self.binds.is_empty() && self.segments.iter().all(|s| s.trim().is_empty())
    }

    /// The values this binds, in the order they are written.
    pub fn binds(&self) -> &[B] {
        &self.binds
    }

    /// Append `other`, merging the two at the seam.
    ///
    /// The last segment of this and the first of `other` become one: they are
    /// adjacent text with no value between them, so keeping them apart would
    /// claim a value that is not there and break the invariant.
    pub fn push(&mut self, other: Self) {
        let mut rest = other.segments.into_iter();
        let first = rest.next().expect("a SqlBuf holds at least one segment");
        match self.segments.last_mut() {
            Some(last) => last.push_str(&first),
            None => self.segments.push(first),
        }
        self.segments.extend(rest);
        self.binds.extend(other.binds);
    }

    /// Append literal SQL, which binds nothing.
    pub fn push_text(&mut self, sql: &str) {
        match self.segments.last_mut() {
            Some(last) => last.push_str(sql),
            None => self.segments.push(sql.to_string()),
        }
    }

    /// Everything in order, as one.
    pub fn concat(parts: impl IntoIterator<Item = Self>) -> Self {
        let mut out = Self::empty();
        for part in parts {
            out.push(part);
        }
        out
    }

    /// Everything in order with `separator` between, as one.
    ///
    /// What `Vec<String>::join` does, except the values come along.
    pub fn join(parts: impl IntoIterator<Item = Self>, separator: &str) -> Self {
        let mut out = Self::empty();
        for (index, part) in parts.into_iter().enumerate() {
            if index > 0 {
                out.push_text(separator);
            }
            out.push(part);
        }
        out
    }

    /// This, with literal SQL before and after.
    ///
    /// The `format!("{before}{this}{after}")` shape: a bind buried inside
    /// `ARRAY[…]::text[]` or an `EXISTS (…)` reads the same as it did, and the
    /// value stays attached.
    pub fn wrap(self, before: &str, after: &str) -> Self {
        Self::concat([Self::text(before), self, Self::text(after)])
    }

    /// The SQL as PostgreSQL would see it, with `$n` in place of each value,
    /// numbered from `$1`.
    ///
    /// For tests and diagnostics. A query does not need this: the numbering
    /// there belongs to `QueryBuilder`, which assigns it as values are pushed,
    /// continuing from whatever the template already bound.
    pub fn rendered(&self) -> String {
        let mut out = String::new();
        for (index, segment) in self.segments.iter().enumerate() {
            out.push_str(segment);
            if index < self.binds.len() {
                out.push_str(&format!("${}", index + 1));
            }
        }
        out
    }
}

impl<B: SpliceBind> SqlBuf<B> {
    /// Validate the composed SQL and produce what a `#{...}` marker accepts.
    ///
    /// Runs exactly the checks a [`splice`](crate::DynQuery::splice) runs, on
    /// the concatenation — see [`SpliceError`] for what is checked and why each
    /// rule exists. `mode` states what the SQL is *for*, which two of the rules
    /// depend on and no scan of the text can tell: a predicate in its own right,
    /// or a [`Continuation`](SpliceMode::Continuation) of a clause the template
    /// has already filled, where a leading `AND`/`OR` is expected and an empty
    /// buffer is a no-op rather than a defect.
    ///
    /// Errors rather than panicking, since the buffer usually comes from a
    /// generator driven by request data: the failure names the defect, and the
    /// fix is in the code that composed the SQL.
    pub fn seal(self, mode: SpliceMode) -> Result<SealedSql<B>, SpliceError> {
        {
            let segments: Vec<&str> = self.segments.iter().map(String::as_str).collect();
            crate::splice::validate(&segments, self.binds.len(), mode)?;
        }
        Ok(SealedSql {
            segments: self.segments,
            binds: self.binds,
        })
    }
}

impl<B> From<&str> for SqlBuf<B> {
    fn from(sql: &str) -> Self {
        Self::text(sql)
    }
}

impl<B> From<String> for SqlBuf<B> {
    fn from(sql: String) -> Self {
        Self::text(sql)
    }
}

/// A [`SqlBuf`] that has passed validation: what a `#{...}` marker accepts.
///
/// The owned counterpart of [`SqlParts`](crate::SqlParts), produced only by
/// [`SqlBuf::seal`], so holding one *is* holding the proof that the checks ran.
/// It is deliberately inert — no combinators, no mutation — because any further
/// composition would invalidate the check that admitted it.
///
/// Like any `#{...}`, it is opaque to the `${?...}` bookkeeping: see the
/// crate-level "Fragments and optional predicates" section, whose constraints
/// apply here unchanged.
#[derive(Clone, Debug)]
pub struct SealedSql<B> {
    segments: Vec<String>,
    binds: Vec<B>,
}

impl<B> SealedSql<B> {
    /// Whether this contributes no SQL and binds nothing.
    ///
    /// Whitespace-only counts as empty, the same way
    /// [`SqlBuf::is_empty`](SqlBuf::is_empty) does: the seal judged the text a
    /// no-op, so it still is one.
    ///
    /// Only a buffer sealed as a
    /// [`Continuation`](SpliceMode::Continuation) can be empty; a predicate
    /// seal refuses emptiness outright.
    pub fn is_empty(&self) -> bool {
        self.binds.is_empty() && self.segments.iter().all(|s| s.trim().is_empty())
    }
}

impl<B: SpliceBind> sealed::Sealed for SealedSql<B> {}

impl<B: SpliceBind> SqlFragmentLike for SealedSql<B> {
    fn push_to(&self, builder: &mut QueryBuilder<Postgres>) {
        // `seal` established that there is exactly one more segment than values,
        // so the zip covers every value and the last segment closes the run.
        for (segment, bind) in self.segments.iter().zip(&self.binds) {
            builder.push(segment.as_str());
            bind.bind_to(builder);
        }
        builder.push(self.segments[self.segments.len() - 1].as_str());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct V(i64);
    impl SpliceBind for V {
        fn bind_to(&self, b: &mut QueryBuilder<Postgres>) {
            b.push_bind(self.0);
        }
    }

    fn pushed(sealed: &SealedSql<V>) -> String {
        let mut builder = QueryBuilder::<Postgres>::new("");
        sealed.push_to(&mut builder);
        builder.sql().as_str().to_owned()
    }

    /// The seam merge: adjacent text becomes one segment, and the value count
    /// is the seam count.
    #[test]
    fn composition_places_values_where_they_are_written() {
        let buf = SqlBuf::concat([
            SqlBuf::text("a = "),
            SqlBuf::bind(V(1)),
            SqlBuf::text(" AND b = "),
            SqlBuf::bind(V(2)),
        ]);
        assert_eq!(buf.rendered(), "a = $1 AND b = $2");
        assert_eq!(buf.binds().len(), 2);

        let sealed = buf.seal(SpliceMode::Predicate).expect("a valid predicate");
        assert_eq!(pushed(&sealed), "a = $1 AND b = $2");
    }

    #[test]
    fn join_and_wrap_carry_the_values_along() {
        let buf = SqlBuf::join(
            [
                SqlBuf::bind(V(1)).wrap("x = ", ""),
                SqlBuf::bind(V(2)).wrap("y = ", ""),
            ],
            " OR ",
        )
        .wrap("(", ")");
        assert_eq!(buf.rendered(), "(x = $1 OR y = $2)");
    }

    /// `rendered` numbers from `$1`; the builder numbers from wherever the
    /// template left off. The text between the numbers is identical.
    #[test]
    fn rendered_matches_what_is_pushed() {
        let buf = SqlBuf::concat([SqlBuf::text("n > "), SqlBuf::bind(V(3))]);
        let rendered = buf.rendered();
        let sealed = buf.seal(SpliceMode::Predicate).expect("a valid predicate");
        assert_eq!(pushed(&sealed), rendered);
    }

    /// An empty buffer is a no-op as a continuation and a defect as a predicate
    /// — the same rule the splice applies.
    #[test]
    fn emptiness_depends_on_the_mode() {
        assert!(SqlBuf::<V>::empty().seal(SpliceMode::Predicate).is_err());
        let sealed = SqlBuf::<V>::empty()
            .seal(SpliceMode::Continuation)
            .expect("an empty continuation is a no-op");
        assert!(sealed.is_empty());
        assert_eq!(pushed(&sealed), "");
    }

    /// A leading joiner is what a continuation is for, and what a predicate
    /// must not have.
    #[test]
    fn a_leading_joiner_needs_continuation_mode() {
        let filter =
            || SqlBuf::concat([SqlBuf::text(" AND (n > "), SqlBuf::bind(V(3)), ")".into()]);
        assert!(matches!(
            filter().seal(SpliceMode::Predicate),
            Err(SpliceError::StartsWithJoiner("AND"))
        ));
        let sealed = filter()
            .seal(SpliceMode::Continuation)
            .expect("a valid continuation");
        assert_eq!(pushed(&sealed), " AND (n > $1)");
    }

    /// The checks run on the concatenation, so a defect assembled across pieces
    /// is still caught.
    #[test]
    fn sealing_checks_the_concatenation() {
        let unbalanced =
            SqlBuf::concat([SqlBuf::text("a = "), SqlBuf::bind(V(1)), ") AND (".into()]);
        assert!(matches!(
            unbalanced.seal(SpliceMode::Predicate),
            Err(SpliceError::BracketsUnbalanced)
        ));

        let unclosed = SqlBuf::<V>::text("name = 'x");
        assert!(matches!(
            unclosed.seal(SpliceMode::Predicate),
            Err(SpliceError::LiteralUnterminated)
        ));
    }

    /// A seam inside a literal would write `$n` as characters; the seal refuses
    /// it the way a splice does.
    #[test]
    fn a_seam_inside_a_literal_is_refused() {
        let buf = SqlBuf::concat([
            SqlBuf::text("name = 'pre"),
            SqlBuf::bind(V(1)),
            "post'".into(),
        ]);
        assert!(matches!(
            buf.seal(SpliceMode::Predicate),
            Err(SpliceError::SeamInsideLiteral { index: 0 })
        ));
    }

    /// `is_empty` on the buffer counts values: whitespace carrying a bind is
    /// not empty, because dropping it would drop the value.
    #[test]
    fn a_value_makes_whitespace_non_empty() {
        assert!(SqlBuf::<V>::text("  ").is_empty());
        let mut buf = SqlBuf::text(" ");
        buf.push(SqlBuf::bind(V(1)));
        assert!(!buf.is_empty());
    }

    /// Whitespace-only counts as empty on both sides of the seal: what `seal`
    /// accepted as a no-op continuation still reports empty afterwards.
    #[test]
    fn whitespace_only_stays_empty_through_the_seal() {
        let sealed = SqlBuf::<V>::text("  ")
            .seal(SpliceMode::Continuation)
            .expect("whitespace is a no-op continuation");
        assert!(sealed.is_empty());
        assert_eq!(pushed(&sealed), "  ");
    }
}
