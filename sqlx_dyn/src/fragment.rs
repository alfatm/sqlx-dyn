//! Raw SQL fragments.
//!
//! `#{expr}` in [`query!`](crate::query) interpolates SQL *syntax*, not a bind
//! parameter. To keep that from becoming a SQL injection primitive, the macro
//! requires the expression to implement [`SqlFragmentLike`], which is sealed and
//! deliberately *not* implemented for `String`, `&str` or any `Display` type.
//!
//! Fragments hold a `Cow<'static, str>`: static ones borrow and never allocate.
//! [`SqlFragment::identifier`] is the one that allocates, to add its quotes.
//! This crate leaks nothing.

use std::borrow::Cow;

use sqlx::{Postgres, QueryBuilder};

use crate::{SpliceBind, SpliceError, SpliceMode};

/// A SQL fragment: text interpolated as SQL *syntax*.
///
/// ```
/// use sqlx_dyn::{sql_fragment, SqlFragment};
/// const ACTIVE: SqlFragment = sql_fragment!("deleted_at IS NULL");
/// assert_eq!(ACTIVE.as_str(), "deleted_at IS NULL");
/// ```
///
/// Build one via [`sql_fragment!`](crate::sql_fragment) or
/// [`SqlFragment::new`]; both require a `&'static str`, so neither can
/// accidentally carry user input.
///
/// [`SqlFragment::identifier`] is the one constructor that takes a runtime
/// string. It is not an exception to the model: it accepts only a bare
/// identifier and emits it quoted, so what it produces cannot be anything but
/// one name. A rejected name returns `None` rather than reaching SQL.
///
/// A runtime string can still be carried deliberately: `str::leak` turns a
/// `String` into a `&'static str` in safe code. That is an intentional act, not
/// a typo, and it is a boundary this type marks rather than enforces.
///
/// Static fragments borrow and do not allocate; [`SqlFragment::new`] is
/// `const`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SqlFragment(Cow<'static, str>);

impl SqlFragment {
    /// Wraps a static SQL string. Callable in `const`, never allocates.
    ///
    /// Being a `const fn`, this runs **none** of the checks
    /// [`sql_fragment!`](crate::sql_fragment) applies. It accepts fragment text
    /// that the macro rejects:
    ///
    /// - a SQL comment, which `sql_fragment!` strips; left in, it comments out
    ///   the template text following the marker and silently changes which rows
    ///   match — and an unterminated `/*`, which the macro rejects outright;
    /// - text that contributes no SQL, which splices an empty string and leaves
    ///   `WHERE #{F}` as a bare `WHERE`;
    /// - an unclosed `'`, `"` or `$tag$`, which does not stop at the fragment's
    ///   edge and swallows the template text after the marker;
    /// - a leading `AND`/`OR`, which is left dangling when the optional
    ///   predicate before it drops;
    /// - brackets that do not balance within the fragment, which reach into the
    ///   template's own nesting.
    ///
    /// Prefer `sql_fragment!`. This is the same kind of marked-not-enforced
    /// boundary as `str::leak` above: visible at the call site, so it does not
    /// happen by accident.
    ///
    /// Neither constructor checks clause keywords — see the crate-level
    /// "Fragments and optional predicates" section for the constraint that
    /// applies to both.
    pub const fn new(sql: &'static str) -> Self {
        Self(Cow::Borrowed(sql))
    }

    /// A quoted identifier from a runtime name — a schema, table or column whose
    /// name is only known while running.
    ///
    /// The one constructor that takes a runtime string, and the only one that
    /// *validates* rather than trusting the caller. Returns `None` for a name
    /// that is not a bare identifier, so a rejected name cannot reach SQL text.
    ///
    /// # Why this is safe where a plain `String` is not
    ///
    /// The output is always `"name"` — quoted, with the name checked first. That
    /// is what makes it satisfy, by construction, every rule
    /// [`sql_fragment!`](crate::sql_fragment) checks on a literal fragment:
    ///
    /// | Rule | Why it holds here |
    /// |---|---|
    /// | no unterminated `/*` | `/` and `*` are not accepted characters |
    /// | no unclosed quote | `"` is rejected, so the pair added here is balanced |
    /// | contributes SQL | an empty name is rejected |
    /// | no leading `AND`/`OR` | the text starts with `"` |
    /// | brackets balance | brackets are not accepted characters |
    ///
    /// Rejecting `"` is the load-bearing part: it is what stops a name from
    /// closing the quoting added around it and continuing as SQL. PostgreSQL
    /// spells an embedded quote `""`, and this deliberately does not accept that
    /// escape — a name needing it is not a name this is for.
    ///
    /// # Accepted
    ///
    /// ASCII letters, digits, `_` and `-`, and at most 63 bytes — PostgreSQL's
    /// `NAMEDATALEN - 1`. A longer name is rejected rather than passed on,
    /// because the server truncates silently and the query would then name a
    /// different object than the caller wrote.
    ///
    /// `-` is accepted because quoted identifiers admit it, which is what lets a
    /// name like `workspace-<uuid>` be used as written. Unquoted it would parse
    /// as subtraction; that is precisely why the quotes are not optional.
    ///
    /// Note this is deliberately narrower than PostgreSQL allows: no leading
    /// digit rule to worry about (quoting removes it), but also no `.` — a
    /// qualified name is two identifiers, so build it as two fragments or write
    /// the dot in the template.
    ///
    /// # What this does not decide
    ///
    /// This is a check on *syntax*, not on *authority*. A name that passes is
    /// well-formed; it is not thereby a name the caller is entitled to read. An
    /// attacker-chosen `other_tenant` is a valid identifier and produces valid
    /// SQL naming the wrong schema. Whether a given name may be used stays the
    /// caller's decision — check it against what the request is allowed to
    /// reach, then pass it here.
    ///
    /// ```
    /// use sqlx_dyn::SqlFragment;
    ///
    /// let schema = SqlFragment::identifier("workspace-42").expect("a valid name");
    /// assert_eq!(schema.as_str(), "\"workspace-42\"");
    ///
    /// // A name that would break out of its own quoting is refused.
    /// assert!(SqlFragment::identifier("a\"; DROP TABLE t --").is_none());
    /// assert!(SqlFragment::identifier("").is_none());
    /// assert!(SqlFragment::identifier("public.record").is_none());
    /// ```
    pub fn identifier(name: &str) -> Option<Self> {
        const MAX_LEN: usize = 63;

        let valid = !name.is_empty()
            && name.len() <= MAX_LEN
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');

        valid.then(|| Self(Cow::Owned(format!("\"{name}\""))))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Types usable in a `#{...}` interpolation.
///
/// Sealed: implemented for [`SqlFragment`] and references to it, and impossible
/// to implement downstream. That is what makes `#{user_input}` a compile error
/// rather than a convention — a newtype around `String` cannot opt itself in.
///
/// Note that sealing closes the *trait*, but closes neither `str::leak` nor
/// [`DynQuery::builder_mut`](crate::DynQuery::builder_mut). See the crate-level
/// "SQL injection protection model" section for where the guarantee actually
/// stands.
pub trait SqlFragmentLike: sealed::Sealed {
    /// Emit this onto `builder`, text and bind parameters alike.
    ///
    /// The only method, so that a `#{...}` marker can stand for SQL that binds
    /// values as well as for SQL that does not. A plain fragment pushes its text
    /// and nothing else; [`SqlParts`] alternates its segments with its values.
    ///
    /// There is deliberately no accessor returning the text as one string: for a
    /// value carrying binds that string does not exist, because the parameters
    /// sit between its pieces.
    fn push_to(&self, builder: &mut QueryBuilder<Postgres>);
}

/// Private supertrait: downstream crates cannot name it, so they cannot
/// implement [`SqlFragmentLike`] either. Crate-visible so the other
/// implementors — [`SealedSql`](crate::SealedSql) — can opt in from their own
/// module.
pub(crate) mod sealed {
    pub trait Sealed {}
    impl Sealed for super::SqlFragment {}
    impl<B: super::SpliceBind> Sealed for super::SqlParts<'_, B> {}
    impl<T: Sealed + ?Sized> Sealed for &T {}
}

impl SqlFragmentLike for SqlFragment {
    fn push_to(&self, builder: &mut QueryBuilder<Postgres>) {
        builder.push(self.0.as_ref());
    }
}

impl<T: SqlFragmentLike + ?Sized> SqlFragmentLike for &T {
    fn push_to(&self, builder: &mut QueryBuilder<Postgres>) {
        (**self).push_to(builder);
    }
}

/// Runtime-generated SQL in a `#{...}` marker: the text between its values, and
/// the values.
///
/// A [`SqlFragment`] is a `&'static str`, so it cannot carry SQL assembled while
/// the query runs — a filter tree walked from a request, whose text *and* whose
/// number of values are both decided then. Such SQL previously had to be appended
/// after the whole template with [`splice`](crate::DynQuery::splice), which put it
/// at the end whether or not that is where it belonged, and dragged everything
/// that had to follow it out of the template too.
///
/// This is the same segments-and-values pair that `splice` takes, borrowed rather
/// than owned, so a marker can stand where the SQL actually goes:
///
/// ```
/// use sqlx_dyn::{query, SpliceMode, SqlParts, SpliceBind};
/// use sqlx::{Postgres, QueryBuilder};
///
/// # struct Value(i64);
/// # impl SpliceBind for Value {
/// #     fn bind_to(&self, b: &mut QueryBuilder<Postgres>) { b.push_bind(self.0); }
/// # }
/// // What a filter serializer produces: the SQL between the values, and the values.
/// let segments = [" AND (n > ", " AND m < ", ")"];
/// let values = [Value(3), Value(9)];
/// let filter = SqlParts::new_in(&segments, &values, SpliceMode::Continuation)?;
///
/// let limit = 50i64;
/// let q = query!(
///     "SELECT id FROM t WHERE kind = 'x' #{filter} ORDER BY id LIMIT ${limit}"
/// );
/// assert_eq!(
///     q.sql(),
///     "SELECT id FROM t WHERE kind = 'x'  AND (n > $1 AND m < $2) ORDER BY id LIMIT $3"
/// );
/// # Ok::<_, sqlx_dyn::SpliceError>(())
/// ```
///
/// Note where the `LIMIT` is: in the template, numbered after the filter's values,
/// with nothing appended by hand.
///
/// # What is checked
///
/// The same rules [`splice`](crate::DynQuery::splice) applies, by the same scan:
/// the segments-and-values pair reaches the query either way, so it clears the
/// same checks whichever route it takes. [`Self::new`] returns the same
/// [`SpliceError`](crate::SpliceError) `splice` would:
///
/// - `segments.len() == binds.len() + 1`, the invariant the type exists for — a
///   mismatch would bind the wrong value to every parameter after it;
/// - no unclosed literal or unterminated comment, either of which runs past the
///   marker and swallows the template text after it;
/// - brackets balance within the splice, so it cannot close one the template
///   opened;
/// - every seam falls in SQL text, not inside a literal or a comment, where the
///   `$n` would be written as characters while the value is still sent as a
///   parameter;
/// - it contributes SQL and does not lead with `AND`/`OR` — the two rules
///   [`SpliceMode`](crate::SpliceMode) relaxes, for which use
///   [`Self::new_in`].
///
/// So this is *not* the marked-not-enforced boundary [`SqlFragment::new`] is: the
/// text is checked, and a rejected segment list never becomes a marker. What
/// cannot be checked is what no scan can see — whether the SQL means what the
/// generator intended.
///
/// Like any `#{...}`, this is opaque to the `${?...}` bookkeeping: see the
/// crate-level "Fragments and optional predicates" section, whose constraints
/// apply here unchanged.
#[derive(Debug, Clone, Copy)]
pub struct SqlParts<'a, B> {
    segments: &'a [&'a str],
    binds: &'a [B],
}

impl<'a, B: SpliceBind> SqlParts<'a, B> {
    /// The SQL between the values, and the values, checked as a predicate.
    ///
    /// [`SpliceMode::Predicate`](crate::SpliceMode::Predicate), so the marker must
    /// stand as a predicate in its own right: it contributes SQL and does not lead
    /// with `AND`/`OR`. For a filter that continues a clause the template has
    /// already filled, use [`new_in`](Self::new_in) with
    /// [`Continuation`](crate::SpliceMode::Continuation).
    ///
    /// Errors rather than panicking, since the two lists usually come from a
    /// generator driven by request data — see [`SpliceError`](crate::SpliceError)
    /// for what each refusal means.
    pub fn new(segments: &'a [&'a str], binds: &'a [B]) -> Result<Self, SpliceError> {
        Self::new_in(segments, binds, SpliceMode::default())
    }

    /// The SQL between the values, and the values, checked in a given mode.
    ///
    /// [`new`](Self::new) is this with
    /// [`SpliceMode::Predicate`](crate::SpliceMode::Predicate). Pass
    /// [`Continuation`](crate::SpliceMode::Continuation) when the marker follows a
    /// predicate the template always writes — the generated-filter shape, where a
    /// leading `AND` is required and an empty filter is a no-op.
    ///
    /// ```
    /// use sqlx_dyn::{query, SpliceBind, SpliceMode, SqlParts};
    /// use sqlx::{Postgres, QueryBuilder};
    ///
    /// # struct V(i64);
    /// # impl SpliceBind for V {
    /// #     fn bind_to(&self, b: &mut QueryBuilder<Postgres>) { b.push_bind(self.0); }
    /// # }
    /// // A filter joining onto a predicate the template always writes.
    /// let segments = [" AND (n > ", ")"];
    /// let values = [V(3)];
    /// let filter = SqlParts::new_in(&segments, &values, SpliceMode::Continuation)?;
    ///
    /// let q = query!("SELECT id FROM t WHERE kind = 'x' #{filter}");
    /// assert_eq!(q.sql(), "SELECT id FROM t WHERE kind = 'x'  AND (n > $1)");
    ///
    /// // No filter at all is a no-op here, not a bare clause.
    /// let none = SqlParts::new_in(&[""], &[] as &[V], SpliceMode::Continuation)?;
    /// let q = query!("SELECT id FROM t WHERE kind = 'x' #{none}");
    /// assert_eq!(q.sql(), "SELECT id FROM t WHERE kind = 'x' ");
    /// # Ok::<_, sqlx_dyn::SpliceError>(())
    /// ```
    pub fn new_in(
        segments: &'a [&'a str],
        binds: &'a [B],
        mode: SpliceMode,
    ) -> Result<Self, SpliceError> {
        crate::splice::validate(segments, binds.len(), mode)?;
        Ok(Self { segments, binds })
    }

    /// Whether this contributes no SQL and binds nothing.
    pub fn is_empty(&self) -> bool {
        self.binds.is_empty() && self.segments.iter().all(|s| s.is_empty())
    }
}

impl<B: SpliceBind> SqlFragmentLike for SqlParts<'_, B> {
    fn push_to(&self, builder: &mut QueryBuilder<Postgres>) {
        // `new` established that there is exactly one more segment than values, so
        // the zip covers every value and the last segment closes the run.
        for (segment, bind) in self.segments.iter().zip(self.binds) {
            builder.push(*segment);
            bind.bind_to(builder);
        }
        builder.push(self.segments[self.segments.len() - 1]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn static_fragment_borrows_and_does_not_allocate() {
        const F: SqlFragment = SqlFragment::new("a = 1");
        assert!(matches!(F.0, Cow::Borrowed(_)));
        assert_eq!(F.as_str(), "a = 1");
    }

    #[test]
    fn const_fragment_usable_in_match_without_copy() {
        // `SqlFragment` is not `Copy`; constants are inlined into each arm, so
        // the dynamic ORDER BY pattern from the SQL injection model keeps
        // working.
        const A: SqlFragment = SqlFragment::new("created_at DESC");
        const B: SqlFragment = SqlFragment::new("name ASC");
        let pick = |newest: bool| if newest { A } else { B };
        assert_eq!(pick(true).as_str(), "created_at DESC");
        assert_eq!(pick(false).as_str(), "name ASC");
    }

    #[test]
    fn identifier_quotes_a_valid_name() {
        // `a--b` and `a-b` included on purpose: inside `"..."` a `-` is name
        // text, and so is a `--`. The closing quote is the only terminator, which
        // is why rejecting `"` is what makes the rest of these harmless.
        for name in [
            "record",
            "workspace-42",
            "a_b-C9",
            "_x",
            "9",
            "a--b",
            "a-b",
            &"a".repeat(63),
        ] {
            let f = SqlFragment::identifier(name).expect("a valid identifier");
            assert_eq!(f.as_str(), format!("\"{name}\""));
        }
    }

    /// The rule the quoting rests on: a name that could close the quotes added
    /// around it, or end the statement, or open a comment, never becomes a
    /// fragment. Same payload list as `tests/injection.rs` uses for binds.
    #[test]
    fn identifier_rejects_anything_that_is_not_a_bare_name() {
        for name in [
            "",
            "a\"",
            "\"",
            "a\"; DROP TABLE t --",
            "a\"\"b",
            "public.record",
            "a b",
            "a;b",
            "a'b",
            "a/*b",
            "a*/b",
            "a)b",
            "a(b",
            "a[b",
            "$tag$",
            "a\0b",
            "a\nb",
            "тест",
            "a\\b",
            &"a".repeat(64),
        ] {
            assert!(
                SqlFragment::identifier(name).is_none(),
                "accepted a name it must reject: {name:?}"
            );
        }
    }

    /// Whatever it accepts is one quoted name and nothing else: exactly two
    /// quotes, both at the ends. That is the property the template scanner's
    /// rules are satisfied by, so it is asserted rather than assumed.
    #[test]
    fn identifier_output_is_always_one_quoted_name() {
        for name in [
            "record",
            "workspace-00000000-0000-0000-0000-000000000000",
            "_",
        ] {
            let sql = SqlFragment::identifier(name).expect("a valid identifier");
            let sql = sql.as_str();
            assert_eq!(sql.matches('"').count(), 2, "not exactly two quotes: {sql}");
            assert!(
                sql.starts_with('"') && sql.ends_with('"'),
                "unquoted: {sql}"
            );
            assert!(!sql.is_empty());
            // The rules `sql_fragment!` enforces on a literal fragment.
            assert!(!sql.contains("/*") && !sql.contains("--"));
            assert!(!sql.contains('(') && !sql.contains(')'));
            let upper = sql.to_uppercase();
            assert!(!upper.starts_with("AND") && !upper.starts_with("OR"));
        }
    }

    #[test]
    fn identifier_allocates_because_it_quotes() {
        let f = SqlFragment::identifier("record").expect("a valid identifier");
        assert!(matches!(f.0, Cow::Owned(_)));
    }

    #[test]
    fn fragment_like_reaches_through_reference() {
        const F: SqlFragment = SqlFragment::new("x IS NULL");
        let mut one = QueryBuilder::<Postgres>::new("");
        SqlFragmentLike::push_to(&F, &mut one);
        let mut two = QueryBuilder::<Postgres>::new("");
        SqlFragmentLike::push_to(&&F, &mut two);
        assert_eq!(one.sql(), "x IS NULL");
        assert_eq!(two.sql(), "x IS NULL");
    }
}
