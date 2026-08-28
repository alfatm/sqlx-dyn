//! Splicing SQL that only exists at run time.
//!
//! `#{...}` carries SQL syntax and `${...}` carries one value, and between them
//! they cover everything whose *shape* is known when the template is written.
//! What they cannot express is SQL generated while the query runs: a filter tree
//! walked from a request, where both the text and the number of values it binds
//! are decided by the caller. A fragment cannot hold it — [`SqlFragment::new`]
//! takes a `&'static str`, so the only way in is `str::leak`, which the crate
//! documents as a boundary to avoid. A bind cannot hold it either: `${x}` is one
//! value, not a predicate.
//!
//! That left `builder_mut()` as the only route, which is the escape hatch —
//! unchecked, and the caller numbers nothing but also validates nothing. This
//! module is the checked route for the same job.
//!
//! # Segments, not markers
//!
//! Generated SQL is passed as the text *between* its values:
//!
//! ```text
//! WHERE (data->>'name') = $1 AND (data->>'id')::int > $2
//!       └───── segment 0 ─────┘  └──── segment 1 ─────┘ └ segment 2 (empty)
//! ```
//!
//! so `segments.len() == binds.len() + 1` always, and a mismatch is a type-level
//! length check rather than a marker character that has to be chosen so it cannot
//! occur in the SQL around it. There is no in-band signal, so there is no way to
//! smuggle one through a bind value, and no escaping rule to get wrong.
//!
//! # What is checked
//!
//! The concatenation is scanned once, and every rule
//! [`sql_fragment!`](crate::sql_fragment) applies to a fragment applies here —
//! unterminated comment, unclosed literal, no SQL at all, a leading `AND`/`OR`,
//! unbalanced brackets — because spliced text lands in a template exactly as a
//! fragment does and can reach out of its own edges the same ways.
//!
//! Two of those five depend on what the splice is *for*, and the segments cannot
//! say: a filter appended to a clause the template already filled *must* lead with
//! `AND`, and *may* be empty when there is no filter. [`SpliceMode`] is how the
//! caller states which case it is; the other three rules hold either way.
//!
//! One rule is new, because only a segmented splice can break it: each seam
//! between two segments must fall in SQL text, not inside a string literal, a
//! quoted identifier, a dollar-quoted body or a comment. A seam inside a literal
//! writes `$n` as *characters* while the value is still sent as a parameter, so
//! the statement's parameter count and the bind count disagree — PostgreSQL
//! rejects it, naming neither the segment list that caused it nor the value that
//! went missing.

use sqlx::{Encode, Postgres, QueryBuilder, Type};
use sqlx_dyn_lex::FragmentLex;

use crate::{DynQuery, DynQueryAs, DynQueryScalar};

/// Why a segment list was refused.
///
/// Every variant is a defect in how the SQL was generated, not a condition the
/// caller can recover from at run time: the fix is in the code that produced the
/// segments. They are values rather than panics so a generator driven by request
/// data can report which request broke it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpliceError {
    /// `segments.len()` was not `binds.len() + 1`.
    ///
    /// The two lists are written from one walk of the same tree, so a mismatch
    /// means the walk appended to one and not the other. Left unchecked, the
    /// query binds the wrong value to every parameter after the first divergence
    /// and matches rows nobody asked for.
    LengthMismatch { segments: usize, binds: usize },
    /// A seam between two segments falls inside a literal, a quoted identifier,
    /// a dollar-quoted body or a comment.
    ///
    /// `index` is the seam's position in `binds`. The `$n` written there is
    /// literal text to PostgreSQL while the value is still sent as a parameter,
    /// so the statement's parameter count is short and the whole statement is
    /// rejected.
    SeamInsideLiteral { index: usize },
    /// The concatenation leaves a `/*` unclosed.
    ///
    /// It comments out whatever the template writes after the splice, which
    /// silently changes which rows match rather than failing.
    CommentUnterminated,
    /// The concatenation leaves a `'`, `"` or `$tag$` unclosed.
    ///
    /// The literal runs past the spliced text and swallows the template's own
    /// SQL, so whether the statement parses depends on where it was spliced.
    LiteralUnterminated,
    /// The concatenation contributes no SQL.
    ///
    /// `WHERE ` plus nothing is a bare `WHERE`. A generator with nothing to say
    /// should emit no splice at all rather than an empty one.
    ///
    /// [`SpliceMode::Continuation`] does not raise this: there the clause already
    /// holds a predicate, so nothing to append is a no-op.
    Empty,
    /// The concatenation starts with `AND` or `OR`.
    ///
    /// The joiner belongs to the template, which is the only place the optional
    /// predicate bookkeeping can see it. Leading here, it dangles when the
    /// predicate before it drops.
    ///
    /// [`SpliceMode::Continuation`] does not raise this: there the joiner is what
    /// attaches the splice to a predicate the template always writes.
    StartsWithJoiner(&'static str),
    /// The concatenation's brackets do not balance within it.
    ///
    /// An unmatched `)` closes a bracket the template opened, so `a = $1) AND (b
    /// = $2` reaches out of the splice even though its bracket counts balance.
    BracketsUnbalanced,
}

impl std::fmt::Display for SpliceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::LengthMismatch { segments, binds } => write!(
                f,
                "a splice needs one more segment than it has binds, but got \
                 {segments} segments for {binds} binds: the SQL between values is \
                 what the segments are"
            ),
            Self::SeamInsideLiteral { index } => write!(
                f,
                "bind {index} falls inside a quoted literal or a comment, where \
                 its `$n` is text rather than a parameter: PostgreSQL would then \
                 be sent more values than the statement uses"
            ),
            Self::CommentUnterminated => write!(
                f,
                "the spliced SQL leaves a block comment unterminated, which \
                 comments out the template text after it"
            ),
            Self::LiteralUnterminated => write!(
                f,
                "the spliced SQL leaves a quoted literal unclosed, which swallows \
                 the template text after it"
            ),
            Self::Empty => write!(
                f,
                "the spliced SQL contributes nothing, leaving the clause that \
                 introduces it bare; omit the splice instead"
            ),
            Self::StartsWithJoiner(kw) => write!(
                f,
                "the spliced SQL must not start with `{kw}`: the joiner belongs \
                 to the template, where the optional-predicate bookkeeping can \
                 see it"
            ),
            Self::BracketsUnbalanced => write!(
                f,
                "the spliced SQL's brackets do not close within it, so a bracket \
                 belonging to the template is closed by the splice"
            ),
        }
    }
}

impl std::error::Error for SpliceError {}

/// A value a splice can bind, for lists whose values are not all one type.
///
/// [`DynQuery::splice`] takes any `&[T]` where `T: Encode + Type`, which covers a
/// list of one type. A generated filter is usually not that: a text predicate, a
/// numeric one and a boolean one produce a list of *different* types, which no
/// single `T` describes.
///
/// So implement this on the enum the generator already has — one arm per variant,
/// each pushing itself — and pass it to [`DynQuery::splice_with`]. The trait is
/// deliberately thin: it says how a value binds itself, and nothing else.
///
/// ```
/// use sqlx_dyn::{SpliceBind, query};
/// use sqlx::{Postgres, QueryBuilder};
///
/// enum Value {
///     Text(String),
///     Number(i64),
///     Null,
/// }
///
/// impl SpliceBind for Value {
///     fn bind_to(&self, builder: &mut QueryBuilder<Postgres>) {
///         match self {
///             Self::Text(t) => builder.push_bind(t.clone()),
///             Self::Number(n) => builder.push_bind(*n),
///             Self::Null => builder.push_bind(Option::<String>::None),
///         };
///     }
/// }
///
/// let mut q = query!("SELECT id FROM t WHERE ");
/// q.splice_with(
///     &["kind = ", " AND count > ", ""],
///     &[Value::Text("doc".into()), Value::Number(3)],
/// )
/// .unwrap();
/// assert_eq!(q.sql(), "SELECT id FROM t WHERE kind = $1 AND count > $2");
/// ```
pub trait SpliceBind {
    /// Pushes this value onto `builder` as a bind parameter.
    ///
    /// Exactly one `push_bind` per call: the seam count is what the length check
    /// guarantees, and a second push here would number a parameter the segments
    /// never wrote.
    fn bind_to(&self, builder: &mut QueryBuilder<Postgres>);
}

/// Byte offsets in `sql` that fall inside a literal, quoted identifier,
/// dollar-quoted body or comment.
///
/// Read off the [`FragmentLex`] structure view, where exactly those bytes are
/// blank: a seam landing on one is a seam inside data, where a `$n` would be
/// text. Whitespace in the source is blank in that view too, hence the check
/// against the source byte.
fn seam_is_inside_data(sql: &str, structure: &str, at: usize) -> bool {
    let source = sql.as_bytes();
    let view = structure.as_bytes();
    // A seam at the very end is past the last byte; nothing encloses it.
    if at >= source.len() {
        return false;
    }
    view[at] == b' ' && !source[at].is_ascii_whitespace()
}

/// Where the spliced SQL lands, which decides two of the rules.
///
/// Three rules hold either way — an unclosed literal, an unterminated comment and
/// escaping brackets are defects wherever they appear. Two depend on what the
/// splice is *for*, and no scan of the segments can tell which: the answer is in
/// the template, which the splice does not see.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SpliceMode {
    /// A predicate in its own right, as a `#{...}` fragment would be. The default.
    ///
    /// A leading `AND`/`OR` is refused, because the template may have handed its
    /// `WHERE` to an optional predicate that dropped — leaving
    /// `SELECT * FROM t AND (b = 1)`, which PostgreSQL rejects. The joiner belongs
    /// in the template, where the bookkeeping can see it. Contributing no SQL is
    /// refused too: it leaves the clause that introduces the splice bare.
    #[default]
    Predicate,
    /// A continuation of a clause the template has already opened and filled.
    ///
    /// This is the generated-filter shape: a template ending in a predicate that
    /// is always written — `WHERE kind = 'x'` — and a filter appended as
    /// `" AND (...)"`, or as nothing at all when there is no filter. Both are
    /// correct here and neither is expressible under [`Predicate`](Self::Predicate):
    ///
    /// - a leading `AND`/`OR` is *required*, not forbidden, since the splice joins
    ///   onto what precedes it;
    /// - an empty splice is a no-op rather than a bare clause, because the clause
    ///   already holds a predicate.
    ///
    /// The caller is asserting that the preceding predicate cannot vanish. It can
    /// only vanish by being a `${?...}` that drops, so the assertion is about the
    /// template — which is why the mode is passed rather than inferred.
    Continuation,
}

/// Validates a segment list before anything is pushed.
///
/// Split from the push so nothing reaches the builder until every check has
/// passed: a builder that has already been written to cannot be rolled back, and
/// a query half-assembled from rejected SQL is worse than one not assembled at
/// all.
///
/// Visible to the crate because [`SqlParts`](crate::SqlParts) applies the same
/// rules: the same segments-and-values pair reaches the query either way, so it
/// must clear the same checks whether it arrives through `splice` or through a
/// `#{...}` marker.
pub(crate) fn validate(
    segments: &[&str],
    binds: usize,
    mode: SpliceMode,
) -> Result<(), SpliceError> {
    if segments.len() != binds + 1 {
        return Err(SpliceError::LengthMismatch {
            segments: segments.len(),
            binds,
        });
    }

    // The concatenation is what lands in the query, so it is what gets scanned.
    // A single segment is routinely unbalanced on its own — `a = ` opens nothing
    // and closes nothing — and judging them apart would reject valid splices and
    // accept `a = $1) AND (b = $2`, whose per-segment brackets are fine.
    //
    // The seam text stands in for the `$n` QueryBuilder will write: same width
    // class, and it cannot itself open a literal or a comment.
    const SEAM: &str = "$0";
    let joined = segments.join(SEAM);
    let lex = FragmentLex::scan(&joined);

    if lex.comment_unterminated() {
        return Err(SpliceError::CommentUnterminated);
    }
    if lex.literal_unterminated() {
        return Err(SpliceError::LiteralUnterminated);
    }
    if lex.is_empty() {
        // A continuation appends to a clause that already holds a predicate, so
        // nothing to append is a no-op. The length check above still ran, which is
        // what keeps an empty *segment list with binds* from passing as one.
        return match mode {
            SpliceMode::Continuation => Ok(()),
            SpliceMode::Predicate => Err(SpliceError::Empty),
        };
    }
    if let Some(kw) = lex.starts_with_joiner() {
        if mode == SpliceMode::Predicate {
            return Err(SpliceError::StartsWithJoiner(kw));
        }
    }
    if lex.brackets_unbalanced() {
        return Err(SpliceError::BracketsUnbalanced);
    }

    // Each seam must sit in SQL text. Offsets are computed on `joined`, where the
    // structure view aligns byte for byte with what was scanned.
    let structure = lex.structure();
    let mut at = 0;
    for (index, segment) in segments.iter().take(binds).enumerate() {
        at += segment.len();
        if seam_is_inside_data(&joined, structure, at) {
            return Err(SpliceError::SeamInsideLiteral { index });
        }
        at += SEAM.len();
    }

    Ok(())
}

/// Writes validated segments and binds onto `builder`, alternating.
fn push_validated<T: SpliceBind>(
    builder: &mut QueryBuilder<Postgres>,
    segments: &[&str],
    binds: &[T],
) {
    // `segments.len() == binds.len() + 1` holds, so the last segment has no bind
    // after it and every bind has a segment before it.
    for (segment, bind) in segments.iter().zip(binds) {
        builder.push(*segment);
        bind.bind_to(builder);
    }
    builder.push(segments[segments.len() - 1]);
}

/// Adapts a plain `Encode + Type` value to [`SpliceBind`] for the homogeneous
/// case, so both entry points share one push loop.
struct Encoded<'v, T>(&'v T);

impl<T> SpliceBind for Encoded<'_, T>
where
    T: for<'q> Encode<'q, Postgres> + Type<Postgres> + Clone + Send + 'static,
{
    fn bind_to(&self, builder: &mut QueryBuilder<Postgres>) {
        builder.push_bind(self.0.clone());
    }
}

macro_rules! splice_impls {
    ($($ty:ty),+ $(,)?) => {
        $(
            impl $ty {
                /// Splices runtime-generated SQL, binding one value per seam.
                ///
                /// `segments` is the SQL *between* the values, so it must hold
                /// exactly one more entry than `binds`; the first segment leads,
                /// the last trails, and either may be empty. Nothing is written
                /// to the query unless every check passes — see
                /// [`SpliceError`](crate::SpliceError) for what is checked and
                /// why each rule exists.
                ///
                /// For a list whose values are not all one type, use
                /// [`splice_with`](Self::splice_with) with a
                /// [`SpliceBind`](crate::SpliceBind) implementation.
                ///
                /// ```
                /// # use sqlx_dyn::query;
                /// let mut q = query!("SELECT id FROM t WHERE ");
                /// q.splice(&["a = ", " OR a = ", ""], &["x", "y"]).unwrap();
                /// assert_eq!(q.sql(), "SELECT id FROM t WHERE a = $1 OR a = $2");
                /// ```
                ///
                /// Bind numbering continues from whatever the template already
                /// bound, because `QueryBuilder` assigns `$n` as values are
                /// pushed:
                ///
                /// ```
                /// # use sqlx_dyn::query;
                /// let kind = "doc";
                /// let mut q = query!("SELECT id FROM t WHERE kind = ${kind} AND ");
                /// q.splice(&["n > ", ""], &[3i32]).unwrap();
                /// assert_eq!(
                ///     q.sql(),
                ///     "SELECT id FROM t WHERE kind = $1 AND n > $2"
                /// );
                /// ```
                pub fn splice<T>(
                    &mut self,
                    segments: &[&str],
                    binds: &[T],
                ) -> Result<(), crate::SpliceError>
                where
                    T: for<'q> ::sqlx::Encode<'q, ::sqlx::Postgres>
                        + ::sqlx::Type<::sqlx::Postgres>
                        + Clone
                        + Send
                        + 'static,
                {
                    crate::splice::validate(
                        segments,
                        binds.len(),
                        crate::SpliceMode::default(),
                    )?;
                    let wrapped: Vec<_> =
                        binds.iter().map(crate::splice::Encoded).collect();
                    crate::splice::push_validated(
                        self.builder_mut(),
                        segments,
                        &wrapped,
                    );
                    Ok(())
                }

                /// Splices runtime-generated SQL whose values are not all one
                /// type.
                ///
                /// Identical to [`splice`](Self::splice) in what it checks and
                /// what it writes; the difference is only how a value binds
                /// itself. Implement [`SpliceBind`](crate::SpliceBind) on the
                /// enum the generator already produces.
                ///
                /// ```
                /// # use sqlx_dyn::{query, SpliceBind};
                /// # use sqlx::{Postgres, QueryBuilder};
                /// enum V { T(String), N(i64) }
                /// impl SpliceBind for V {
                ///     fn bind_to(&self, b: &mut QueryBuilder<Postgres>) {
                ///         match self {
                ///             Self::T(t) => b.push_bind(t.clone()),
                ///             Self::N(n) => b.push_bind(*n),
                ///         };
                ///     }
                /// }
                ///
                /// let mut q = query!("SELECT id FROM t WHERE ");
                /// q.splice_with(
                ///     &["a = ", " AND b > ", ""],
                ///     &[V::T("x".into()), V::N(1)],
                /// ).unwrap();
                /// assert_eq!(q.sql(), "SELECT id FROM t WHERE a = $1 AND b > $2");
                /// ```
                pub fn splice_with<T: crate::SpliceBind>(
                    &mut self,
                    segments: &[&str],
                    binds: &[T],
                ) -> Result<(), crate::SpliceError> {
                    self.splice_with_in(segments, binds, crate::SpliceMode::default())
                }

                /// Splices in a given [`SpliceMode`](crate::SpliceMode).
                ///
                /// [`splice_with`](Self::splice_with) is this with
                /// [`SpliceMode::Predicate`](crate::SpliceMode::Predicate).
                /// Pass [`Continuation`](crate::SpliceMode::Continuation) when the
                /// SQL joins onto a predicate the template always writes — the
                /// generated-filter shape, where a leading `AND` is required and an
                /// empty splice means "no filter".
                ///
                /// ```
                /// # use sqlx_dyn::{query, SpliceBind, SpliceMode};
                /// # use sqlx::{Postgres, QueryBuilder};
                /// # struct V(i64);
                /// # impl SpliceBind for V {
                /// #     fn bind_to(&self, b: &mut QueryBuilder<Postgres>) { b.push_bind(self.0); }
                /// # }
                /// let mut q = query!("SELECT id FROM t WHERE kind = 'x'");
                /// q.splice_with_in(&[" AND (n > ", ")"], &[V(3)], SpliceMode::Continuation)?;
                /// assert_eq!(q.sql(), "SELECT id FROM t WHERE kind = 'x' AND (n > $1)");
                ///
                /// // No filter: nothing is appended, and that is not an error.
                /// let mut q = query!("SELECT id FROM t WHERE kind = 'x'");
                /// q.splice_with_in(&[""], &[] as &[V], SpliceMode::Continuation)?;
                /// assert_eq!(q.sql(), "SELECT id FROM t WHERE kind = 'x'");
                /// # Ok::<_, sqlx_dyn::SpliceError>(())
                /// ```
                pub fn splice_with_in<T: crate::SpliceBind>(
                    &mut self,
                    segments: &[&str],
                    binds: &[T],
                    mode: crate::SpliceMode,
                ) -> Result<(), crate::SpliceError> {
                    crate::splice::validate(segments, binds.len(), mode)?;
                    crate::splice::push_validated(
                        self.builder_mut(),
                        segments,
                        binds,
                    );
                    Ok(())
                }
            }
        )+
    };
}

splice_impls!(DynQuery, DynQueryScalar);

impl<O> DynQueryAs<O> {
    /// Splices runtime-generated SQL, binding one value per seam.
    ///
    /// See [`DynQuery::splice`].
    pub fn splice<T>(&mut self, segments: &[&str], binds: &[T]) -> Result<(), SpliceError>
    where
        T: for<'q> Encode<'q, Postgres> + Type<Postgres> + Clone + Send + 'static,
    {
        validate(segments, binds.len(), SpliceMode::default())?;
        let wrapped: Vec<_> = binds.iter().map(Encoded).collect();
        push_validated(self.builder_mut(), segments, &wrapped);
        Ok(())
    }

    /// Splices runtime-generated SQL whose values are not all one type.
    ///
    /// See [`DynQuery::splice_with`].
    pub fn splice_with<T: SpliceBind>(
        &mut self,
        segments: &[&str],
        binds: &[T],
    ) -> Result<(), SpliceError> {
        self.splice_with_in(segments, binds, SpliceMode::default())
    }

    /// Splices in a given [`SpliceMode`].
    ///
    /// See [`DynQuery::splice_with_in`].
    pub fn splice_with_in<T: SpliceBind>(
        &mut self,
        segments: &[&str],
        binds: &[T],
        mode: SpliceMode,
    ) -> Result<(), SpliceError> {
        validate(segments, binds.len(), mode)?;
        push_validated(self.builder_mut(), segments, binds);
        Ok(())
    }
}
