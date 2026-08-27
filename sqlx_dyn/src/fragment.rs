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
    fn as_sql(&self) -> &str;
}

/// Private supertrait: downstream crates cannot name it, so they cannot
/// implement [`SqlFragmentLike`] either.
mod sealed {
    pub trait Sealed {}
    impl Sealed for super::SqlFragment {}
    impl<T: Sealed + ?Sized> Sealed for &T {}
}

impl SqlFragmentLike for SqlFragment {
    fn as_sql(&self) -> &str {
        &self.0
    }
}

impl<T: SqlFragmentLike + ?Sized> SqlFragmentLike for &T {
    fn as_sql(&self) -> &str {
        (**self).as_sql()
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
        assert_eq!(SqlFragmentLike::as_sql(&F), "x IS NULL");
        assert_eq!(SqlFragmentLike::as_sql(&&F), "x IS NULL");
    }
}
