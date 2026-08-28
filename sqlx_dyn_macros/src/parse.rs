//! Template scanner for `${...}` / `#{...}` markers.
//!
//! Everything outside a marker is copied verbatim. This is not a SQL parser: it
//! tracks bracket nesting and string literals only as far as needed to find the
//! end of an interpolation.

use proc_macro2::Span;
use sqlx_dyn_lex::{dollar_tag, find_subslice, opens_extended_string, quoted_end};

#[derive(Debug)]
pub enum Part {
    Text(String),
    /// Rust source between `${` and `}`, plus the span to blame for a parse error.
    Bind(String, Span),
    /// Rust source between `#{` and `}`.
    Fragment(String, Span),
    /// `${?expr}`: an optional predicate. `expr` is an `Option<T>`; on `None`
    /// the whole predicate — including the `AND`/`OR` joining it — is dropped
    /// from the SQL.
    ///
    /// `predicate` is the predicate's literal SQL without the marker, split
    /// around the bind site: `before` is the part left of the marker (e.g.
    /// `"name ILIKE "`), `after` is the part right of it. `joiner` is the
    /// `AND`/`OR`/`WHERE` keyword that introduced the predicate; it is kept so
    /// it can be re-emitted only if the predicate survives.
    OptBind(OptPredicate),
    /// Mandatory SQL whose leading `AND`/`OR` must be decided at runtime.
    ///
    /// Created when literal text follows an optional predicate: if that
    /// predicate is dropped, the text becomes first in the clause and needs a
    /// `WHERE` rather than the written `AND`. `joiner` is the keyword lifted out
    /// of the text; `text` is the remainder. `clause` is the predicate list it
    /// belongs to.
    Joined {
        joiner: String,
        text: String,
        clause: u32,
    },
}

/// A predicate emitted only if its bind is `Some`.
#[derive(Debug)]
pub struct OptPredicate {
    /// Rust expression; must be an `Option<T>`.
    pub expr: String,
    /// `AND`, `OR`, `WHERE` or `HAVING` — the keyword that introduced this
    /// predicate; kept so it can be re-emitted only if the predicate survives.
    ///
    /// The cut in [`split_predicate`] always consumes the keyword itself (that
    /// is exactly what `text_len` points at), so it never stays behind in the
    /// mandatory text and is never absent: the first predicate of a clause
    /// carries `WHERE` or `HAVING` as its own joiner.
    pub joiner: String,
    /// SQL between the joiner and the marker, e.g. `" name ILIKE "`.
    pub before: String,
    /// SQL between the marker and the end of the predicate; usually empty.
    pub after: String,
    /// Which top-level predicate list it belongs to. Predicates of different
    /// clauses must not share joiner bookkeeping.
    pub clause: u32,
    pub span: Span,
}

/// Spans are ignored: two parts are equal if their kind and contents match.
/// `proc_macro2::Span` is not comparable, and the tests only care about content.
impl PartialEq for Part {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Part::Text(a), Part::Text(b)) => a == b,
            (Part::Bind(a, _), Part::Bind(b, _)) => a == b,
            (Part::Fragment(a, _), Part::Fragment(b, _)) => a == b,
            (
                Part::Joined {
                    joiner: ja,
                    text: ta,
                    clause: ca,
                },
                Part::Joined {
                    joiner: jb,
                    text: tb,
                    clause: cb,
                },
            ) => ja == jb && ta == tb && ca == cb,
            (Part::OptBind(a), Part::OptBind(b)) => {
                a.expr == b.expr
                    && a.joiner == b.joiner
                    && a.before == b.before
                    && a.after == b.after
                    && a.clause == b.clause
            }
            _ => false,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct ParseError {
    pub message: String,
}

impl ParseError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

/// Splits the template into literal text and interpolations.
///
/// Escapes: `$${` yields a literal `${`, `##{` a literal `#{`. A `$` or `#` not
/// followed by `{` is never special and needs no escaping.
pub fn parse_template(input: &str, span: Span) -> Result<Vec<Part>, ParseError> {
    let bytes = input.as_bytes();
    // Clause bookkeeping and the whole-template comment check only matter when a
    // `${?..}` marker is present, so both are computed on the first one. The
    // stripped view is computed once and shared between them.
    let mut stripped: Option<String> = None;
    let mut clauses: Option<Vec<(usize, u32)>> = None;
    let mut parts = Vec::new();
    let mut text = String::new();
    let mut i = 0;

    while i < bytes.len() {
        match bytes[i] {
            // `$${` / `##{` escape to a literal marker.
            b'$' if bytes[i + 1..].starts_with(b"${") => {
                text.push_str("${");
                i += 3;
            }
            b'#' if bytes[i + 1..].starts_with(b"#{") => {
                text.push_str("#{");
                i += 3;
            }
            b'$' | b'#' if bytes[i + 1..].starts_with(b"{") => {
                let marker = bytes[i];
                let expr_start = i + 2;
                let expr_end = find_close(input, expr_start).ok_or_else(|| {
                    ParseError::new(format!(
                        "unterminated interpolation `{}{{...}}`: missing closing `}}`",
                        marker as char
                    ))
                })?;
                let expr = input[expr_start..expr_end].trim().to_string();
                if expr.is_empty() {
                    return Err(ParseError::new(format!(
                        "empty interpolation `{}{{}}`",
                        marker as char
                    )));
                }
                // `${?expr}` is an optional predicate, not a plain bind.
                if marker == b'$' {
                    if let Some(inner) = expr.strip_prefix('?') {
                        let inner = inner.trim();
                        if inner.is_empty() {
                            return Err(ParseError::new(
                                "empty optional interpolation `${?}`".to_string(),
                            ));
                        }
                        let mut predicate = split_predicate(&text, inner.to_string(), span)?;
                        // `split_predicate` cut the predicate's own SQL out of
                        // the accumulated text; whatever remains is mandatory.
                        text.truncate(predicate.text_len);
                        if !text.is_empty() {
                            parts.push(Part::Text(std::mem::take(&mut text)));
                        }
                        // Text right of the marker that still belongs to this
                        // predicate (a cast, a concatenation) must disappear
                        // along with it.
                        let rest = &input[expr_end + 1..];
                        let tail = predicate_tail(rest);
                        // The tail stops at the next marker or escape, because
                        // that text is not ours to copy. If no boundary was seen
                        // before it, the interpolation is inside this predicate
                        // and the predicate cannot be emitted or removed as one
                        // unit.
                        if tail.split_by_interpolation {
                            return Err(ParseError::new(
                                "another interpolation appears inside the same \
                                 predicate as `${?...}`.\n\
                                 The predicate must be removable as one piece, \
                                 while each interpolation is expanded \
                                 separately, so the two cannot overlap: \
                                 `a = ${?x} || ${y}` would drop to \
                                 `... FROM t $1`.\n\
                                 Give the optional condition its own `AND` \
                                 clause, or use a plain bind `${...}`."
                                    .to_string(),
                            ));
                        }
                        let tail = tail.len;
                        predicate.predicate.after = rest[..tail].to_string();
                        // The marker sits inside the predicate its joiner
                        // opened, and `clause_map` binds a boundary keyword to
                        // the clause it opens, so the marker's offset yields
                        // that same clause.
                        let stripped = stripped.get_or_insert_with(|| strip_literals(input));
                        let clauses = clauses.get_or_insert_with(|| clause_map(stripped));
                        let clause = clause_at(clauses, i);
                        // `Predicates` tracks one bit per clause in a `u64`, so
                        // an index past the width would share the top bit with
                        // an earlier clause and lose its introducing keyword,
                        // emitting a dangling `AND`. Refuse the template rather
                        // than expand to SQL that does not parse.
                        if clause > MAX_CLAUSE {
                            return Err(ParseError::new(format!(
                                "too many clause boundaries in one template: \
                                 this `${{?...}}` is in clause {clause}, past the \
                                 limit of {MAX_CLAUSE}.\n\
                                 One index is consumed per clause boundary \
                                 keyword ({boundaries}), nested ones included, \
                                 and each needs its own bit in a `u64` to know \
                                 whether its introducing keyword is still \
                                 pending.\n\
                                 Split the query into smaller templates.",
                                boundaries = CLAUSE_BOUNDARIES.join(", "),
                            )));
                        }
                        predicate.predicate.clause = clause;
                        parts.push(Part::OptBind(predicate.predicate));
                        i = expr_end + 1 + tail;
                        continue;
                    }
                }

                if !text.is_empty() {
                    parts.push(Part::Text(std::mem::take(&mut text)));
                }
                parts.push(if marker == b'$' {
                    Part::Bind(expr, span)
                } else {
                    Part::Fragment(expr, span)
                });
                i = expr_end + 1;
            }
            _ => {
                // Push the whole UTF-8 character, not a byte, so multi-byte
                // characters in the SQL survive.
                let ch = input[i..].chars().next().expect("index on a char boundary");
                text.push(ch);
                i += ch.len_utf8();
            }
        }
    }

    if !text.is_empty() {
        parts.push(Part::Text(text));
    }

    // A comment *after* a `${?..}` marker is just as dangerous: the predicate
    // tail stops at the next keyword even inside a comment, and `trim_end` drops
    // the newline that closes a line comment, so the surviving word lands on the
    // comment line and gets commented out — `WHERE a = ${?x} -- n\nAND b = 1`
    // would emit `WHERE a = $1 -- n AND b = 1`. The check in `split_predicate`
    // only covers the text before the marker; reject the whole template if it
    // mixes `${?..}` with a comment. Literals are stripped first so that `'--'`
    // stays data, and marker regions are skipped so a Rust comment inside
    // `${..}` is not mistaken for SQL.
    // `stripped` is `Some` exactly when a `${?..}` marker was found, so this is
    // the whole-template comment check.
    if stripped
        .as_deref()
        .is_some_and(|s| find_comment(s).is_some())
    {
        return Err(ParseError::new(
            "SQL comments are not supported in a template using `${?..}`.\n\
             A comment after the marker hides the keyword that follows it: the \
             predicate tail stops at that keyword, and the newline closing a line \
             comment is dropped, so the surviving keyword ends up commented out \
             and the query silently matches the wrong rows.\n\
             Remove the comment or build this query without `${?..}`."
                .to_string(),
        ));
    }

    Ok(lift_joiners_after_optionals(parts))
}

/// Keywords that start a new top-level predicate list.
///
/// Each resets joiner bookkeeping: a `WHERE` after `UNION` belongs to a new
/// select, and `HAVING` is a separate list from the `WHERE` above it. Without
/// per-clause state, one clause's `WHERE` could introduce a predicate in
/// another, or a clause's own `WHERE` would be replaced by a dangling `AND`.
const CLAUSE_BOUNDARIES: [&str; 6] = ["WHERE", "HAVING", "UNION", "INTERSECT", "EXCEPT", "QUALIFY"];

/// The highest clause index a predicate may carry.
///
/// `Predicates::emitted` is a `u64` with one bit per clause, so index 63 is the
/// last that can be tracked on its own. Templates past it are rejected at
/// expansion time; see the check in [`parse_template`].
const MAX_CLAUSE: u32 = 63;

/// Assigns a clause index to every byte offset of the template.
///
/// Index 0 covers everything before the first predicate list; every boundary
/// keyword takes a fresh index, *including* one inside brackets. A subquery's
/// `WHERE` opens a predicate list of its own, and its predicates join inside the
/// subquery rather than across it — so it needs its own index, not the enclosing
/// clause's. Sharing one collapsed the two: a `WHERE` recorded as the introducer
/// of a dropped predicate inside the subquery fired for the first predicate
/// emitted after the `)`, producing a second top-level `WHERE`.
///
/// A `)` re-opens the clause that was current at the matching `(`, which is why
/// the map is a list of starts rather than a running index: an offset past a
/// subquery belongs to the clause the subquery interrupted, not to a new one.
///
/// The index is drawn from a monotonic counter and never reused. Re-deriving it
/// by decrementing on `)` conflated two different clauses whenever a boundary
/// followed the bracket: `WHERE EXISTS (... WHERE k = ${?k}) GROUP BY k HAVING
/// count(*) > ${?b}` gave both the subquery's `WHERE` and the `HAVING` the same
/// index, so the dropped inner predicate's `WHERE` fired for the `HAVING` one
/// and emitted `GROUP BY k WHERE count(*) > $1`. Uniqueness and nesting are
/// separate concerns: the counter provides the first, the stack the second.
///
/// Returns a sorted list of `(offset, clause)` starts; use [`clause_at`].
///
/// Takes the [`strip_literals`] view of the template, not the template itself.
fn clause_map(upper: &str) -> Vec<(usize, u32)> {
    let bytes = upper.as_bytes();
    let mut starts = vec![(0usize, 0u32)];
    // The clause currently open, and the next unused index. Two variables
    // because a `)` moves the first back to an earlier clause while the second
    // must keep climbing: an index that has been open once is never handed out
    // again.
    let mut clause = 0u32;
    let mut next = 1u32;
    // The clause open at each enclosing `(`. A `)` re-opens it, so a predicate
    // past the subquery rejoins the clause the subquery interrupted.
    let mut enclosing: Vec<u32> = Vec::new();
    let mut i = 0;

    while i < bytes.len() {
        match bytes[i] {
            b'(' => {
                enclosing.push(clause);
                i += 1;
            }
            b')' => {
                if let Some(outer) = enclosing.pop() {
                    clause = outer;
                    // From the `)` onward the enclosing clause is open again.
                    starts.push((i, clause));
                }
                i += 1;
            }
            // A statement separator starts a new list wherever it appears.
            b';' => {
                clause = next;
                next += 1;
                starts.push((i + 1, clause));
                enclosing.clear();
                i += 1;
            }
            b if b.is_ascii_alphabetic() => {
                let start = i;
                while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                    i += 1;
                }
                if CLAUSE_BOUNDARIES.contains(&&upper[start..i]) {
                    clause = next;
                    next += 1;
                    // The keyword itself belongs to the clause it opens, so a
                    // predicate it introduces joins inside that clause.
                    starts.push((start, clause));
                }
            }
            _ => i += 1,
        }
    }
    starts
}

/// The clause index covering `offset`, per [`clause_map`].
fn clause_at(starts: &[(usize, u32)], offset: usize) -> u32 {
    starts
        .partition_point(|(at, _)| *at <= offset)
        .checked_sub(1)
        .map_or(0, |idx| starts[idx].1)
}

/// Upper-cases `sql` and blanks out string literals and quoted identifiers so
/// keyword scanning does not trip over data.
///
/// **Byte offsets are preserved**: each input byte maps to exactly one output
/// byte, so an index found in the result also indexes the source. Callers rely
/// on this to cut the original text at a position found here. Multi-byte
/// characters therefore become runs of spaces, one per byte.
fn strip_literals(sql: &str) -> String {
    let bytes = sql.as_bytes();
    let mut out = vec![b' '; bytes.len()];
    let mut i = 0;

    while i < bytes.len() {
        // Interpolation markers hold *Rust*, not SQL, and escapes are literal
        // text. Skipping both keeps the offsets of real SQL keywords correct:
        // otherwise an escape's `$${` would be scanned as SQL and shift the
        // clause it opens, and an apostrophe in a marker's text (a lifetime, a
        // char literal) would open a string literal that never closes.
        if let Some(end) = marker_span(sql, i) {
            i = end;
            continue;
        }
        match bytes[i] {
            // Dollar-quoted literal: `$tag$ ... $tag$`. Its body is arbitrary
            // text, so brackets and quotes inside it must not be seen.
            b'$' => match dollar_tag(bytes, i) {
                Some(tag) => {
                    i = find_subslice(bytes, i + tag, &bytes[i..i + tag])
                        .map_or(bytes.len(), |at| at + tag);
                }
                None => {
                    out[i] = b'$';
                    i += 1;
                }
            },
            // `'...'` / `"..."`. The body is data: a keyword, bracket or
            // comment marker inside it is not structure. [`quoted_end`] decides
            // where it ends, and is shared with [`FragmentLex`] so the two views
            // cannot disagree about that.
            b'\'' | b'"' => {
                // An `E`/`e` prefix belongs to the literal, not to the SQL
                // around it, so it is blanked with it.
                if opens_extended_string(bytes, i) {
                    out[i - 1] = b' ';
                }
                // An unclosed literal blanks to the end: text that never closes
                // cannot be read as structure.
                i = quoted_end(bytes, i).unwrap_or(bytes.len());
            }
            b if b.is_ascii() => {
                out[i] = b.to_ascii_uppercase();
                i += 1;
            }
            // A non-ASCII byte cannot be part of a keyword; blanking it keeps
            // the result ASCII and the offsets aligned.
            _ => i += 1,
        }
    }
    String::from_utf8(out).expect("all bytes are ASCII by construction")
}

/// If a marker or escape starts at `at`, the offset just past it.
///
/// Escapes (`$${`, `##{`) are three bytes of literal text; a real marker runs to
/// its closing brace, which [`find_close`] locates by Rust nesting rules.
///
/// Both must be skipped for [`clause_map`] to assign the right clause: without
/// the escape case, `$${?x} WHERE a = ${?y}` would put the predicate in clause 0
/// instead of the clause its `WHERE` opens.
fn marker_span(sql: &str, at: usize) -> Option<usize> {
    let bytes = sql.as_bytes();
    if bytes[at + 1..].starts_with(b"${") && bytes[at] == b'$'
        || bytes[at + 1..].starts_with(b"#{") && bytes[at] == b'#'
    {
        return Some(at + 3);
    }
    if matches!(bytes[at], b'$' | b'#') && bytes[at + 1..].starts_with(b"{") {
        // An unterminated marker is reported later by `parse_template`; here it
        // just means the rest of the template is marker text.
        return Some(find_close(sql, at + 2).map_or(bytes.len(), |end| end + 1));
    }
    None
}

/// Makes the leading `AND`/`OR` of any text following an optional predicate
/// conditional too.
///
/// Without this, `WHERE a = ${?x} AND b IS NULL` emits a dangling
/// `AND b IS NULL` when `x` is `None`: the `WHERE` belonged to the dropped
/// predicate, but the literal `AND` was written anyway. By lifting the keyword
/// out, `Predicates` picks between `WHERE` and `AND` based on what actually
/// survived.
fn lift_joiners_after_optionals(parts: Vec<Part>) -> Vec<Part> {
    let mut out: Vec<Part> = Vec::with_capacity(parts.len());
    // `Some(clause)` while the previous part was an optional predicate; the
    // lifted text joins inside that same clause.
    let mut after_optional: Option<u32> = None;

    for part in parts {
        match part {
            Part::Text(text) if after_optional.is_some() => {
                let clause = after_optional.take().expect("checked by the guard");
                match strip_leading_joiner(&text) {
                    Some((joiner, rest)) => out.push(Part::Joined {
                        joiner,
                        text: rest,
                        clause,
                    }),
                    None => out.push(Part::Text(text)),
                }
            }
            Part::OptBind(pred) => {
                after_optional = Some(pred.clause);
                out.push(Part::OptBind(pred));
            }
            other => {
                // A bind or fragment right after an optional predicate carries
                // no joiner of its own, so there is nothing to lift.
                out.push(other);
                after_optional = None;
            }
        }
    }
    out
}

/// Strips a leading `AND`/`OR` (ignoring whitespace) from `text`, returning the
/// keyword as written and the remainder.
fn strip_leading_joiner(text: &str) -> Option<(String, String)> {
    let trimmed = text.trim_start();
    for kw in ["AND", "OR"] {
        if trimmed.len() >= kw.len() && trimmed[..kw.len()].eq_ignore_ascii_case(kw) {
            let rest = &trimmed[kw.len()..];
            // Must be a whole word: `ORDER BY` must not match `OR`.
            if rest
                .as_bytes()
                .first()
                .is_none_or(|b| !b.is_ascii_alphanumeric() && *b != b'_')
            {
                return Some((trimmed[..kw.len()].to_string(), rest.to_string()));
            }
        }
    }
    None
}

/// Result of cutting an optional predicate out of the accumulated literal
/// text.
struct SplitPredicate {
    predicate: OptPredicate,
    /// How much of the accumulated text belongs to the *mandatory* SQL before
    /// the predicate; the caller truncates to this length.
    text_len: usize,
}

/// Keywords that can introduce a top-level predicate.
///
/// `HAVING` introduces a predicate list with the same removal semantics as
/// `WHERE`; [`clause_map`] counts it as its own clause, so a `HAVING` predicate
/// and a `WHERE` predicate never share joiner bookkeeping — a template may carry
/// both.
const JOINERS: [&str; 4] = ["AND", "OR", "WHERE", "HAVING"];

/// Finds an opening `--` or `/*` comment, returning its byte offset.
///
/// Takes a [`strip_literals`] view, never raw SQL: both callers pass one, and
/// that is what makes `WHERE note = 'a--b'` safe here — the literal is already
/// blanked, so this function needs no notion of quoting at all. Deciding where a
/// literal ends is [`quoted_end`]'s job, in one place, for every view.
fn find_comment(sql: &str) -> Option<usize> {
    let bytes = sql.as_bytes();
    (0..bytes.len()).find(|&i| {
        (bytes[i] == b'-' && bytes[i + 1..].starts_with(b"-"))
            || (bytes[i] == b'/' && bytes[i + 1..].starts_with(b"*"))
    })
}

/// Keywords that end the predicate the marker sits in. Everything from one of
/// them onward is mandatory SQL, never part of the optional predicate.
/// `FOR` covers the locking clauses (`FOR UPDATE`, `FOR SHARE`); `ON` covers
/// `ON CONFLICT`. Both are safe to list only because the scan runs over the
/// [`strip_literals`] view: on raw text, every keyword here is also a false
/// positive waiting inside some string literal.
const CLAUSE_ENDS: [&str; 13] = [
    "GROUP",
    "ORDER",
    "LIMIT",
    "OFFSET",
    "HAVING",
    "UNION",
    "INTERSECT",
    "EXCEPT",
    "RETURNING",
    "FETCH",
    "FOR",
    "WINDOW",
    "ON",
];

/// Captures the part of the predicate sitting *right* of the marker, e.g. the
/// `::uuid` in `a = ${?x}::uuid` or the `|| '%'` in `a LIKE ${?x} || '%'`.
///
/// Without this, the trailing text is emitted unconditionally and grafts onto
/// whatever preceded the dropped predicate (`SELECT * FROM t::uuid`).
///
/// The tail runs to the end of the predicate: the next top-level `AND`/`OR`, a
/// clause keyword from [`CLAUSE_ENDS`], or the `)`/`;` closing the surrounding
/// construct. Returns the tail's byte length within `rest`, excluding any
/// trailing whitespace — that belongs to the mandatory text, so the separator
/// before the next keyword survives a dropped predicate.
///
/// "Top-level" is relative to the marker: a group opened inside the tail is part
/// of the operand, so neither its `)` nor a keyword inside it ends the predicate.
/// `coalesce(tax, 0)` and `IN (SELECT 1 UNION SELECT 2)` are taken whole. A `)`
/// at depth zero closes a group opened *before* the marker and does end the
/// tail, which is what keeps `EXISTS (SELECT 1 WHERE k = ${?x})` working.
///
/// Every token above is recognised on the [`strip_literals`] view, never on raw
/// text: a `)` or an `AND` inside a string literal, a quoted identifier or a
/// dollar-quoted body is data, and stopping there would cut the predicate
/// mid-literal — emitting a dangling joiner and an unterminated quote.
fn predicate_tail(rest: &str) -> Tail {
    // Never scan past another interpolation: its text is not ours, and
    // swallowing it would silently turn a bind into literal SQL — or worse, cut
    // an escape so that `$${z}` loses its leading `$` and the rest is re-read as
    // a live marker, yielding SQL that Postgres accepts with the wrong string
    // inside.
    let limit = next_marker(rest).unwrap_or(rest.len());
    // Offsets in the stripped view index `rest` unchanged, so the end found
    // there cuts the original bytes.
    let (end, stop) = predicate_tail_end(&strip_literals(&rest[..limit]));
    let end = end.min(limit);
    // Whether an interpolation capped the scan at all. `next_marker` returns
    // `None` when the tail holds none, and `unwrap_or` then sets `limit` to
    // `rest.len()` — so this is what separates "no interpolation" from "capped by
    // one", and dropping it rejects every template whose tail simply ends.
    let capped = limit < rest.len();
    // A bare `#{...}` at the top level of the tail is exempt: a fragment's SQL
    // is opaque here, and it may *be* the boundary — `WHERE a = ${?x}
    // #{ORDER_BY_ID}` is a documented, working pattern. Whether it is instead a
    // continuation (`#{"|| 'x'"}`) cannot be decided from the template, and may
    // be chosen at runtime, so it stays under the fragment constraint the crate
    // documents rather than enforces. Nested in a group the tail opened it can
    // be neither: `f(#{F})` is positionally inside the predicate whatever the
    // fragment says. Escapes are never exempt — `##{` is literal text, not SQL.
    let exempt_fragment = matches!(stop, TailStop::EndOfText) && rest[limit..].starts_with("#{");
    Tail {
        len: rest[..end].trim_end().len(),
        split_by_interpolation: capped && !matches!(stop, TailStop::Boundary) && !exempt_fragment,
    }
}

/// Why [`predicate_tail_end`] stopped scanning.
///
/// The caller caps the scan at the next interpolation, so where it stopped
/// decides whether that interpolation belongs to this predicate.
enum TailStop {
    /// A depth-zero `)`/`]`/`;` or a top-level clause keyword. The predicate
    /// ends here and anything after it stands on its own.
    Boundary,
    /// The scan ran out of text without a boundary, which means it reached the
    /// interpolation that capped it — or the genuine end of the template.
    EndOfText,
    /// A group opened inside the tail never closed, so the scan ended within it.
    /// Whatever capped the scan is nested in that group, and therefore inside
    /// this predicate.
    InsideGroup,
}

/// The trailing text of a predicate, plus whether capturing it was possible.
struct Tail {
    /// Byte length within `rest`, excluding trailing whitespace.
    len: usize,
    /// Whether another `${...}`/`#{...}` marker — or a `$${`/`##{` escape — sits
    /// inside this predicate rather than after it.
    ///
    /// The tail stops at the first interpolation either way, because its text is
    /// not ours to copy. Where it stopped is what distinguishes the two cases: a
    /// boundary seen first means the interpolation belongs to the SQL *after*
    /// the predicate and both parts stand on their own. No boundary means the
    /// predicate straddles it, and the predicate cannot be emitted or removed as
    /// one unit — `a = ${?x} || ${y}` would drop to `SELECT * FROM t $1`.
    split_by_interpolation: bool,
}

/// Offset of the next `${`/`#{` marker **or `$${`/`##{` escape**.
///
/// The tail is copied verbatim into the generated SQL, so it must not contain an
/// escape: it is the main scanner that turns `$${` into a literal `${`, and text
/// taken as a tail never reaches it. Stopping at an escape leaves it to the main
/// loop, which keeps `'$${z}'` rendering as `'${z}'` whether or not an optional
/// precedes it. Cutting through it instead would lose the leading sigil and
/// re-read the remainder as a live marker — SQL that Postgres accepts with the
/// wrong string inside.
fn next_marker(rest: &str) -> Option<usize> {
    // `$` and `#` are ASCII, so a candidate is always on a char boundary and
    // [`marker_span`] can be asked directly — it is the single source of truth
    // for which prefixes are escapes and which are markers.
    let bytes = rest.as_bytes();
    (0..bytes.len()).find(|&i| matches!(bytes[i], b'$' | b'#') && marker_span(rest, i).is_some())
}

/// Scans to the first byte past the predicate; see [`predicate_tail`].
///
/// Takes the [`strip_literals`] view of the tail, not the tail itself: keyword
/// and bracket matching must not see literal data. Offsets are preserved by that
/// view, so the returned index also indexes the source.
///
/// Returns the offset and whether the scan stopped at a *boundary* — a
/// depth-zero `)`/`]`/`;`, a depth-zero clause keyword, or a group opened before
/// the marker. `false` means it ran to the end of its input, which the caller
/// capped at the next interpolation: the predicate straddles that interpolation
/// and cannot be removed as one unit.
fn predicate_tail_end(stripped: &str) -> (usize, TailStop) {
    let bytes = stripped.as_bytes();
    let mut i = 0;
    // Groups opened *within* the tail. A `)` or a keyword only ends the
    // predicate at depth zero: inside `coalesce(tax, 0)` or
    // `IN (SELECT 1 UNION SELECT 2)` both are part of the operand, and stopping
    // there cut the group in half — leaving the `)` as mandatory text, so a
    // dropped predicate emitted `SELECT * FROM t)`.
    let mut depth = 0u32;
    // Where a group opened *inside* the tail that never closes began. Only a
    // depth-zero `(` records one, and the scan starts at depth zero relative to
    // the marker, so this is always a group the tail itself opened — a group
    // opened before the marker closes through the depth-zero `)` branch below.
    // The tail ends where such a group began: text past an unbalanced `(` cannot
    // be taken as the operand, since dropping it would leave the `(` behind.
    let mut unclosed_at = None;

    while i < bytes.len() {
        match bytes[i] {
            b'(' | b'[' => {
                if depth == 0 {
                    unclosed_at = Some(i);
                }
                depth += 1;
                i += 1;
                continue;
            }
            // A `)` below our own depth closes a group opened before the
            // marker, so it is where the surrounding construct resumes.
            b')' | b']' if depth == 0 => return (i, TailStop::Boundary),
            b')' | b']' => {
                depth -= 1;
                if depth == 0 {
                    unclosed_at = None;
                }
                i += 1;
                continue;
            }
            // A statement separator ends the predicate at any depth: it cannot
            // legally appear inside a group, so treating it as an operand would
            // only ever extend the tail over SQL that is not ours.
            b';' => return (i, TailStop::Boundary),
            b if b.is_ascii_whitespace() => {
                i += 1;
                continue;
            }
            _ => {}
        }
        // At a word start, check whether that word ends the predicate.
        let start = i;
        while i < bytes.len()
            && !bytes[i].is_ascii_whitespace()
            && !matches!(bytes[i], b'(' | b')' | b'[' | b']' | b';')
        {
            i += 1;
        }
        let word = &stripped[start..i];
        // Only a top-level keyword ends the predicate. A `UNION` inside a
        // subquery in the tail belongs to that subquery, not to the clause the
        // marker sits in.
        if depth == 0 && (JOINERS.contains(&word) || CLAUSE_ENDS.contains(&word)) {
            return (start, TailStop::Boundary);
        }
    }
    // An unbalanced `(` is *not* a boundary. The group was opened inside the
    // tail, so the interpolation that capped the scan sits within it and within
    // this predicate: `a = ${?x} + f(${y})` dropped to `SELECT * FROM t($1)`.
    // Reporting a boundary here declared the predicate separable when it is not.
    // `len` still cuts at the `(`, which is what keeps the no-interpolation case
    // (`a = ${?x} + f(b`) from swallowing text it does not own.
    match unclosed_at {
        Some(at) => (at, TailStop::InsideGroup),
        None => (stripped.len(), TailStop::EndOfText),
    }
}

/// Splits the SQL accumulated so far so the trailing predicate — the one the
/// `${?...}` marker belongs to — can be emitted conditionally.
///
/// The predicate must be introduced by `AND`, `OR` or `WHERE`. That restriction
/// is what makes removal well defined: anywhere else (inside a `BETWEEN`, a
/// function call, or a `SELECT` list) there is no way to know how much text to
/// drop without parsing SQL, so such positions are rejected outright.
fn split_predicate(pending: &str, expr: String, span: Span) -> Result<SplitPredicate, ParseError> {
    // A comment would make the joiner search wrong in both directions:
    // `-- and` yields a phantom joiner, and the newline closing the comment is
    // consumed as the space before a joiner, which silently comments out the
    // surviving predicate. Recognising comments properly needs a SQL lexer, so
    // reject them.
    // Strip literals and quoted identifiers before scanning: an `or` inside
    // `'p or q'` or `"c or d"` would otherwise be picked as the joiner, and the
    // cut would land mid-token, leaving an unclosed quote. Offsets are preserved
    // because each character is replaced by exactly one space. The same view
    // answers the comment question: a `--` inside a literal or a dollar-quoted
    // body is data, and scanning raw text rejected `s = $tag$--$tag$ AND ..`.
    let upper = strip_literals(pending);

    if let Some(at) = find_comment(&upper) {
        return Err(ParseError::new(format!(
            "SQL comments are not supported in a template using `${{?...}}`, but \
             `{}` appears before the marker.\n\
             A comment can hide an `AND`/`OR` or swallow the predicate itself, \
             silently changing which rows match.\n\
             Remove the comment or build this query without `${{?...}}`.",
            if upper[at..].starts_with("--") {
                "--"
            } else {
                "/*"
            }
        )));
    }

    // Find the last joiner keyword, matching on word boundaries.
    let mut best: Option<(usize, &str)> = None;
    for joiner in JOINERS {
        let mut from = 0;
        while let Some(rel) = upper[from..].find(joiner) {
            let at = from + rel;
            let end = at + joiner.len();
            let before_ok = at == 0
                || !upper.as_bytes()[at - 1].is_ascii_alphanumeric()
                    && upper.as_bytes()[at - 1] != b'_';
            let after_ok = end >= upper.len()
                || !upper.as_bytes()[end].is_ascii_alphanumeric() && upper.as_bytes()[end] != b'_';
            if before_ok && after_ok && best.is_none_or(|(b, _)| at > b) {
                best = Some((at, joiner));
            }
            from = end;
        }
    }

    let (at, joiner) = best.ok_or_else(|| {
        ParseError::new(
            "`${?...}` must sit in a predicate introduced by `WHERE`, `AND` or `OR`.\n\
             No such keyword precedes this marker, so there is no way to tell \
             which SQL to remove when the value is `None`.\n\
             Use a plain bind `${...}` or restructure the query so the optional \
             condition is its own `AND` clause.",
        )
    })?;

    let after_joiner = &pending[at + joiner.len()..];
    // Structure is matched on the stripped view, never on `after_joiner`: a
    // bracket or comma inside a string literal, a quoted identifier or a
    // dollar-quoted body is data, and stopping there rejects valid SQL such as
    // `coalesce(a, ')') = ${?v}`. Offsets are preserved, so both slices index
    // the same positions.
    let after_joiner_upper = &upper[at + joiner.len()..];

    // The marker must sit at bracket depth zero relative to the joiner. An open
    // group means the marker is an argument or inside a group (`ANY(${?x})`,
    // `make_interval(days => ${?d})`, `(a = ${?x} OR b)`); a comma at depth zero
    // means the predicate is one element of a list. A *balanced* group is fine:
    // it is just the left operand, as in `HAVING count(*) >= ${?n}`.
    let mut depth = 0i32;
    let mut offence = None;
    for (idx, ch) in after_joiner_upper.char_indices() {
        match ch {
            // Subscripts count toward depth like parentheses do: the comma in
            // `b[1,2] = ${?x}` delimits array bounds, not a predicate list, and
            // reading it as top-level rejected valid SQL.
            '(' | '[' => depth += 1,
            ')' | ']' => {
                depth -= 1;
                // Closing below the joiner means the group was opened before
                // it, so the predicate is not the whole clause.
                if depth < 0 {
                    offence = Some((idx, ch));
                    break;
                }
            }
            ',' if depth == 0 => {
                offence = Some((idx, ','));
                break;
            }
            _ => {}
        }
    }
    if offence.is_none() && depth > 0 {
        offence = after_joiner_upper
            .find(['(', '['])
            .map(|idx| (idx, after_joiner_upper[idx..].chars().next().unwrap()));
    }
    if let Some((_, ch)) = offence {
        return Err(ParseError::new(format!(
            "`${{?...}}` must be a whole top-level predicate, but `{ch}` appears \
             between `{joiner}` and the marker.\n\
             Removing the predicate would leave unbalanced SQL. Move the optional \
             condition into its own `AND` clause or use a plain bind `${{...}}`.",
        )));
    }

    // The marker must be the predicate's right operand: the text between the
    // joiner and the marker must end in a comparison operator with a left
    // operand of its own. `WHERE LIKE${?x}` and `WHERE =${?x}` have none — the
    // assembled `WHERE LIKE $1` / `WHERE =$1` is a server-side syntax error
    // the macro should catch. `NOT` is not an operand either, so a bare
    // `NOT LIKE` is rejected the same way. Symbol operators need no word
    // boundary; `LIKE`/`ILIKE` do, otherwise a column named `dislike` would
    // pass the check and emit `WHERE dislike $1`.
    const SYMBOL_OPS: [&str; 7] = ["=", "<>", "!=", "<", ">", "<=", ">="];
    const WORD_OPS: [&str; 2] = ["LIKE", "ILIKE"];
    let body = after_joiner.trim_end();
    // `upper` already upper-cases and blanks literals, so an operator inside a
    // literal cannot be mistaken for the predicate's own. The operand
    // question, in contrast, runs on the raw text: the operand itself may be a
    // literal — `'p or q' < ${?u}` blanks to spaces, and the spaces are the
    // operand.
    let body_upper = after_joiner_upper[..body.len()].to_string();
    let has_operand = |head_raw: &str| {
        let trimmed = head_raw.trim();
        !trimmed.is_empty() && trimmed != "NOT"
    };
    // The longest operator suffix, so the operand question slices at the
    // operator's real start. Shorter operators that are themselves suffixes of
    // a longer one (`=` inside `>=`, `LIKE` inside `ILIKE`) must not be
    // considered: they would slice the operator in half and read the leftover
    // half as the left operand, accepting a bare `>=`.
    let symbol_op = SYMBOL_OPS
        .iter()
        .copied()
        .filter(|op| body_upper.ends_with(op))
        .max_by_key(|op| op.len());
    let ends_with_symbol = symbol_op.is_some_and(|op| has_operand(&body[..body.len() - op.len()]));
    let word_op = WORD_OPS
        .iter()
        .copied()
        .filter(|op| body_upper.ends_with(op))
        .max_by_key(|op| op.len())
        .filter(|op| {
            let head = &body_upper[..body_upper.len() - op.len()];
            head.as_bytes()
                .last()
                .is_some_and(|b| !b.is_ascii_alphanumeric() && *b != b'_')
        });
    let ends_with_word = word_op.is_some_and(|op| has_operand(&body[..body.len() - op.len()]));
    if !ends_with_symbol && !ends_with_word {
        let operand = body.split_whitespace().last().unwrap_or(body);
        let bare_operator = SYMBOL_OPS
            .iter()
            .chain(WORD_OPS.iter())
            .any(|op| *op == operand.to_uppercase());
        if bare_operator {
            return Err(ParseError::new(format!(
                "`${{?...}}` must have an operand on the left of `{operand}`, \
                 but there is none.\n\
                 `{joiner} {} $1` is not a predicate: a value alone, with no \
                 column to compare it against, matches no rows.\n\
                 Name the column: `{joiner} col {operand} ${{?x}}`.",
                body.trim(),
            )));
        }
        return Err(ParseError::new(format!(
            "`${{?...}}` must follow a comparison operator, but follows \
             `{operand}`.\n\
             Supported: = <> != < > <= >= LIKE ILIKE\n\
             Only predicates of the form `col = ${{?x}}` are unambiguously \
             removable: `BETWEEN ${{?lo}} AND ${{?hi}}` would leave \
             `WHERE age BETWEEN $1`, and `LIMIT`/`OFFSET`/`ORDER BY` are not \
             predicates at all.\n\
             Make the value unconditional via `COALESCE(${{x}}, <default>)`, use a \
             plain bind `${{...}}`, or give the condition its own `AND` clause.",
        )));
    }

    // `WHERE` is emitted unconditionally when other predicates follow it; only a
    // trailing `AND`/`OR` is safe to fold into the optional part. Treating
    // `WHERE` as the joiner is correct only when it is the sole predicate, which
    // is not known yet — so keep it and let codegen handle the empty-WHERE case.
    // Also take the whitespace indenting the joiner, so a removed predicate
    // leaves no blank line or double space. The surviving separator is re-emitted
    // as a single space by `Predicates::open`.
    let mut cut = at;
    while cut > 0 && pending.as_bytes()[cut - 1].is_ascii_whitespace() {
        cut -= 1;
    }

    Ok(SplitPredicate {
        predicate: OptPredicate {
            expr,
            // Filled in by the caller, which knows the marker's offset.
            clause: 0,
            joiner: pending[at..at + joiner.len()].to_string(),
            // Normalise the gap after the keyword to a single space, but keep
            // the trailing space before the bind — `name ILIKE ${?x}` needs it.
            // A word operator written flush against the marker (`name LIKE${?x}`)
            // has no such space to keep, and `LIKE$1` is a syntax error to the
            // server, so supply one. Symbol operators need none: `a =$1` parses.
            before: {
                let body = after_joiner.trim_start();
                let gap = if ends_with_word && !body.ends_with(char::is_whitespace) {
                    " "
                } else {
                    ""
                };
                format!(" {body}{gap}")
            },
            after: String::new(),
            span,
        },
        text_len: cut,
    })
}

/// Finds the `}` closing the interpolation that starts at `from`.
///
/// Tracks `{}`, `()`, `[]` nesting and skips string/char literals so expressions
/// like `${map["a}b"]` or `${S { x: 1 }.x}` end at the right brace.
fn find_close(input: &str, from: usize) -> Option<usize> {
    let bytes = input.as_bytes();
    let mut depth = 0usize;
    let mut i = from;

    while i < bytes.len() {
        // Rust comments first: a `}` or a quote inside one is text, and without
        // this `${/* } */ 1}` cut at the wrong brace and reported the valid Rust
        // `/*` as an invalid expression.
        if bytes[i] == b'/' && bytes[i + 1..].starts_with(b"/") {
            // A line comment cannot be closed inside a single-line string
            // literal, so the interpolation would be unterminated anyway; stop
            // at the newline and let the normal scan continue.
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if bytes[i] == b'/' && bytes[i + 1..].starts_with(b"*") {
            // Rust block comments nest.
            let mut nesting = 0usize;
            while i < bytes.len() {
                if bytes[i] == b'/' && bytes[i + 1..].starts_with(b"*") {
                    nesting += 1;
                    i += 2;
                    continue;
                }
                if bytes[i] == b'*' && bytes[i + 1..].starts_with(b"/") {
                    nesting -= 1;
                    i += 2;
                    if nesting == 0 {
                        break;
                    }
                    continue;
                }
                i += 1;
            }
            // An unterminated block comment consumed the rest: no closing brace.
            if nesting != 0 {
                return None;
            }
            continue;
        }
        match bytes[i] {
            b'"' => i = skip_string(input, i)?,
            b'\'' => {
                // May be a char literal or a lifetime/label. Treat it as a
                // literal only if it actually closes at the same nesting
                // level.
                match skip_char_literal(input, i) {
                    Some(next) => i = next,
                    None => i += 1,
                }
            }
            b'{' | b'(' | b'[' => {
                depth += 1;
                i += 1;
            }
            b')' | b']' => {
                depth = depth.checked_sub(1)?;
                i += 1;
            }
            b'}' => {
                if depth == 0 {
                    return Some(i);
                }
                depth -= 1;
                i += 1;
            }
            _ => i += 1,
        }
    }
    None
}

/// Whether the byte at `at` starts a token, i.e. is not preceded by an
/// identifier character.
///
/// Distinguishes the raw-string prefix in `r"x"` from an identifier's trailing
/// `r` in `var"x"`. `b` is allowed, since `br"x"` is a raw byte string.
fn starts_a_token(bytes: &[u8], at: usize) -> bool {
    if at == 0 {
        return true;
    }
    let prev = bytes[at - 1];
    if prev == b'b' {
        return starts_a_token(bytes, at - 1);
    }
    !prev.is_ascii_alphanumeric() && prev != b'_'
}

/// Skips a `"..."` or `r#"..."#` literal starting at `start`; returns the index
/// just past it.
fn skip_string(input: &str, start: usize) -> Option<usize> {
    let bytes = input.as_bytes();
    // Raw strings: count the hashes before the quote.
    let mut hashes = 0;
    let mut k = start;
    while k > 0 && bytes[k - 1] == b'#' {
        hashes += 1;
        k -= 1;
    }
    // `r"..."` is raw with zero hashes, so the hash count alone cannot be the
    // gate: without this check the `\\` in `r"a\"` would be treated as an escape
    // and eat the closing quote, and `${ pat.replace(r"\", r"\\") }` would not
    // parse.
    let is_raw = k > 0 && bytes[k - 1] == b'r' && starts_a_token(bytes, k - 1);

    let mut i = start + 1;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' if !is_raw => i += 2,
            b'"' => {
                if !is_raw {
                    return Some(i + 1);
                }
                let close = &bytes[i + 1..];
                if close.len() >= hashes && close[..hashes].iter().all(|&b| b == b'#') {
                    return Some(i + 1 + hashes);
                }
                i += 1;
            }
            _ => i += 1,
        }
    }
    None
}

/// Skips a char literal `'x'` / `'\n'`. Returns `None` if the quote is not a
/// char literal (a lifetime such as `'static`).
fn skip_char_literal(input: &str, start: usize) -> Option<usize> {
    let bytes = input.as_bytes();
    let mut i = start + 1;
    if i >= bytes.len() {
        return None;
    }
    if bytes[i] == b'\\' {
        i += 2;
    } else {
        i += input[i..].chars().next()?.len_utf8();
    }
    if bytes.get(i) == Some(&b'\'') {
        Some(i + 1)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(s: &str) -> Vec<Part> {
        parse_template(s, Span::call_site()).expect("template should parse")
    }

    fn text(s: &str) -> Part {
        Part::Text(s.to_string())
    }
    fn bind(s: &str) -> Part {
        Part::Bind(s.to_string(), Span::call_site())
    }
    fn frag(s: &str) -> Part {
        Part::Fragment(s.to_string(), Span::call_site())
    }
    /// `Part::OptBind` in clause 1 with an empty `after` — the shape produced by
    /// a single-clause template whose marker ends its predicate.
    fn opt(expr: &str, joiner: &str, before: &str) -> Part {
        opt_in(expr, joiner, before, "", 1)
    }

    /// `Part::OptBind` with every field spelled out, for multi-clause and tail
    /// cases.
    fn opt_in(expr: &str, joiner: &str, before: &str, after: &str, clause: u32) -> Part {
        Part::OptBind(OptPredicate {
            expr: expr.to_string(),
            joiner: joiner.to_string(),
            before: before.to_string(),
            after: after.to_string(),
            clause,
            span: Span::call_site(),
        })
    }

    #[test]
    fn plain_sql_is_one_text_part() {
        assert_eq!(parse("SELECT 1"), vec![text("SELECT 1")]);
    }

    #[test]
    fn empty_template_yields_no_parts() {
        assert_eq!(parse(""), vec![]);
    }

    #[test]
    fn single_bind() {
        assert_eq!(
            parse("WHERE id = ${id}"),
            vec![text("WHERE id = "), bind("id")]
        );
    }

    #[test]
    fn multiple_binds_keep_order() {
        assert_eq!(
            parse("a = ${x} AND b = ${y}"),
            vec![text("a = "), bind("x"), text(" AND b = "), bind("y")]
        );
    }

    #[test]
    fn adjacent_interpolations_have_no_text_between() {
        assert_eq!(parse("${a}${b}"), vec![bind("a"), bind("b")]);
    }

    #[test]
    fn fragment_marker() {
        assert_eq!(
            parse("WHERE #{FILTER}"),
            vec![text("WHERE "), frag("FILTER")]
        );
    }

    #[test]
    fn bind_and_fragment_mixed() {
        assert_eq!(
            parse("WHERE a = ${v} AND #{F} AND c = ${w}"),
            vec![
                text("WHERE a = "),
                bind("v"),
                text(" AND "),
                frag("F"),
                text(" AND c = "),
                bind("w"),
            ]
        );
    }

    #[test]
    fn expr_is_trimmed() {
        assert_eq!(parse("${  foo.bar()  }"), vec![bind("foo.bar()")]);
    }

    #[test]
    fn nested_braces_in_struct_literal() {
        assert_eq!(parse("${ S { id: 1 }.id }"), vec![bind("S { id: 1 }.id")]);
    }

    #[test]
    fn nested_parens_and_brackets() {
        assert_eq!(parse("${ f(g(1), h[2]) }"), vec![bind("f(g(1), h[2])")]);
    }

    #[test]
    fn brace_inside_string_literal_does_not_close() {
        assert_eq!(parse(r#"${ f("}") }"#), vec![bind(r#"f("}")"#)]);
    }

    #[test]
    fn escaped_brace_in_string_literal() {
        assert_eq!(parse(r#"${ f("\"}") }"#), vec![bind(r#"f("\"}")"#)]);
    }

    #[test]
    fn char_literal_brace() {
        assert_eq!(parse("${ f('}') }"), vec![bind("f('}')")]);
    }

    #[test]
    fn hashless_raw_string_with_trailing_backslash() {
        // `r"a\"` is a complete two-character raw string: `\` is not an escape
        // in a raw string, so it must not swallow the closing quote.
        assert_eq!(parse(r#"${ r"a\".len() }"#), vec![bind(r#"r"a\".len()"#)]);
    }

    #[test]
    fn hashless_raw_string_is_recognised_as_raw() {
        assert_eq!(parse(r#"${ r"\" }"#), vec![bind(r#"r"\""#)]);
    }

    #[test]
    fn raw_byte_string_prefix_is_recognised() {
        assert_eq!(parse(r#"${ br"a\".len() }"#), vec![bind(r#"br"a\".len()"#)]);
    }

    #[test]
    fn identifier_ending_in_r_is_not_a_raw_prefix() {
        // `var"x"` is not a raw string; the `r` belongs to the identifier.
        assert_eq!(parse(r#"${ f(var, "x") }"#), vec![bind(r#"f(var, "x")"#)]);
    }

    #[test]
    fn lifetime_is_not_a_char_literal() {
        assert_eq!(
            parse("${ x as &'static str }"),
            vec![bind("x as &'static str")]
        );
    }

    #[test]
    fn reference_expr() {
        assert_eq!(
            parse("ANY(${&all_ids})"),
            vec![text("ANY("), bind("&all_ids"), text(")")]
        );
    }

    #[test]
    fn escape_bind_marker() {
        assert_eq!(
            parse("SELECT '$${literal}'"),
            vec![text("SELECT '${literal}'")]
        );
    }

    #[test]
    fn escape_fragment_marker() {
        assert_eq!(
            parse("SELECT '##{literal}'"),
            vec![text("SELECT '#{literal}'")]
        );
    }

    #[test]
    fn escape_then_real_interpolation() {
        assert_eq!(parse("$${a} AND ${b}"), vec![text("${a} AND "), bind("b")]);
    }

    #[test]
    fn bare_dollar_is_literal() {
        // Positional parameters and casts must survive untouched.
        assert_eq!(
            parse("SELECT $1, a::text"),
            vec![text("SELECT $1, a::text")]
        );
    }

    #[test]
    fn bare_hash_is_literal() {
        assert_eq!(parse("SELECT a # b"), vec![text("SELECT a # b")]);
    }

    #[test]
    fn dollar_at_end_of_input_is_literal() {
        assert_eq!(parse("SELECT $"), vec![text("SELECT $")]);
    }

    #[test]
    fn multibyte_text_is_preserved() {
        assert_eq!(
            parse("WHERE name = 'é' AND id = ${id}"),
            vec![text("WHERE name = 'é' AND id = "), bind("id")]
        );
    }

    #[test]
    fn unterminated_interpolation_errors() {
        let err = parse_template("WHERE id = ${id", Span::call_site()).unwrap_err();
        assert!(err.message.contains("unterminated"), "{}", err.message);
    }

    #[test]
    fn empty_interpolation_errors() {
        let err = parse_template("WHERE ${}", Span::call_site()).unwrap_err();
        assert!(err.message.contains("empty"), "{}", err.message);
    }

    #[test]
    fn empty_fragment_interpolation_errors() {
        assert!(parse_template("WHERE #{}", Span::call_site()).is_err());
    }

    // --- `${?expr}` optional predicates ---

    #[test]
    fn optional_predicate_takes_the_where_as_its_joiner() {
        // The predicate's own SQL is cut out of the accumulated text, so no
        // `Text` part remains before it.
        assert_eq!(
            parse("WHERE col = ${?x}"),
            vec![opt("x", "WHERE", " col = ")]
        );
    }

    #[test]
    fn optional_after_required_bind_joins_with_and() {
        // `WHERE` is emitted unconditionally by the leading text, so only the
        // `AND` is folded into the optional part.
        assert_eq!(
            parse("WHERE org = ${org} AND name = ${?name}"),
            vec![
                text("WHERE org = "),
                bind("org"),
                opt("name", "AND", " name = "),
            ]
        );
    }

    #[test]
    fn two_optionals_keep_where_then_and() {
        assert_eq!(
            parse("WHERE a = ${?x} AND b = ${?y}"),
            vec![opt("x", "WHERE", " a = "), opt("y", "AND", " b = ")]
        );
    }

    #[test]
    fn or_is_kept_as_the_joiner() {
        assert_eq!(
            parse("WHERE a = ${?x} OR b = ${?y}"),
            vec![opt("x", "WHERE", " a = "), opt("y", "OR", " b = ")]
        );
    }

    #[test]
    fn joiner_matching_is_case_insensitive() {
        assert_eq!(
            parse("where a = ${?x} and b = ${?y}"),
            vec![opt("x", "where", " a = "), opt("y", "and", " b = ")]
        );
    }

    #[test]
    fn comparison_operators_are_accepted() {
        for (sql, before) in [
            ("WHERE n ILIKE ${?v}", " n ILIKE "),
            ("WHERE n LIKE ${?v}", " n LIKE "),
            ("WHERE n <> ${?v}", " n <> "),
            ("WHERE n != ${?v}", " n != "),
            ("WHERE n >= ${?v}", " n >= "),
            ("WHERE n <= ${?v}", " n <= "),
            ("WHERE n > ${?v}", " n > "),
            ("WHERE n < ${?v}", " n < "),
        ] {
            assert_eq!(parse(sql), vec![opt("v", "WHERE", before)], "{sql}");
        }
    }

    #[test]
    fn text_after_the_optional_predicate_is_its_own_part() {
        assert_eq!(
            parse("WHERE a = ${?x} ORDER BY id"),
            vec![opt("x", "WHERE", " a = "), text(" ORDER BY id")]
        );
    }

    #[test]
    fn expr_inside_optional_marker_is_trimmed() {
        assert_eq!(
            parse("WHERE a = ${? foo.bar() }"),
            vec![opt("foo.bar()", "WHERE", " a = ")]
        );
    }

    #[test]
    fn whitespace_before_the_joiner_is_consumed() {
        // The indent before `AND` is dropped so a removed predicate leaves no
        // blank line or double space; `Predicates::open` emits a single space.
        assert_eq!(
            parse("SELECT 1\n    WHERE a = ${?x}\n      AND b = ${?y}"),
            vec![
                text("SELECT 1"),
                opt("x", "WHERE", " a = "),
                opt("y", "AND", " b = "),
            ]
        );
    }

    #[test]
    fn escaped_optional_marker_is_literal_text() {
        assert_eq!(parse("SELECT '$${?x}'"), vec![text("SELECT '${?x}'")]);
    }

    #[test]
    fn optional_marker_can_follow_an_escaped_one() {
        assert_eq!(
            parse("$${?x} WHERE a = ${?y}"),
            vec![text("${?x}"), opt("y", "WHERE", " a = ")]
        );
    }

    /// A template whose predicate lands in a clause the `u64` mask can still
    /// track on its own, and the next one past it.
    fn unions_before_the_predicate(n: usize) -> String {
        let mut sql = String::from("SELECT 1");
        for _ in 0..n {
            sql.push_str(" UNION SELECT 1");
        }
        sql.push_str(" UNION SELECT 1 WHERE a = ${?x}");
        sql
    }

    #[test]
    fn the_last_trackable_clause_is_accepted() {
        // 61 unions plus the predicate's own `UNION` and `WHERE` put it in
        // clause 63, the highest bit of `Predicates::emitted`.
        let sql = unions_before_the_predicate(61);
        parse_template(&sql, Span::call_site()).expect("clause 63 should parse");
    }

    #[test]
    fn too_many_clause_boundaries_errors() {
        // One more boundary than the mask can track. Without the guard this
        // expanded to SQL whose introducing `WHERE` never fired, leaving a
        // dangling `AND`.
        let sql = unions_before_the_predicate(62);
        let err = parse_template(&sql, Span::call_site()).unwrap_err();
        assert!(
            err.message.starts_with(
                "too many clause boundaries in one template: this `${?...}` is in \
                 clause 64, past the limit of 63."
            ),
            "{}",
            err.message
        );
    }

    #[test]
    fn empty_optional_interpolation_errors() {
        let err = parse_template("WHERE a = ${?}", Span::call_site()).unwrap_err();
        assert_eq!(err.message, "empty optional interpolation `${?}`");
    }

    #[test]
    fn optional_without_a_joiner_errors() {
        let err = parse_template("SELECT id, ${?extra} FROM t", Span::call_site()).unwrap_err();
        assert!(
            err.message.starts_with(
                "`${?...}` must sit in a predicate introduced by `WHERE`, `AND` or `OR`."
            ),
            "{}",
            err.message
        );
    }

    #[test]
    fn optional_after_between_errors() {
        let err = parse_template("WHERE age BETWEEN ${?lo} AND 9", Span::call_site()).unwrap_err();
        assert!(
            err.message
                .starts_with("`${?...}` must follow a comparison operator, but follows `BETWEEN`."),
            "{}",
            err.message
        );
    }

    #[test]
    fn optional_inside_parens_errors() {
        let err = parse_template("WHERE (a = ${?x} OR b = 1)", Span::call_site()).unwrap_err();
        assert!(
            err.message.starts_with(
                "`${?...}` must be a whole top-level predicate, but `(` appears \
                 between `WHERE` and the marker."
            ),
            "{}",
            err.message
        );
    }

    #[test]
    fn optional_inside_function_call_errors() {
        let err = parse_template("WHERE d >= make_interval(days => ${?d})", Span::call_site())
            .unwrap_err();
        assert!(
            err.message
                .starts_with("`${?...}` must be a whole top-level predicate, but `(` appears"),
            "{}",
            err.message
        );
    }

    #[test]
    fn line_comment_after_the_optional_marker_errors() {
        let err =
            parse_template("WHERE a = ${?x} -- note\nAND b = 1", Span::call_site()).unwrap_err();
        assert!(
            err.message.contains("SQL comments are not supported"),
            "{}",
            err.message
        );
    }

    #[test]
    fn block_comment_after_the_optional_marker_errors() {
        let err =
            parse_template("WHERE a = ${?x} /* AND */ AND b = 1", Span::call_site()).unwrap_err();
        assert!(
            err.message.contains("SQL comments are not supported"),
            "{}",
            err.message
        );
    }

    #[test]
    fn comment_like_text_inside_a_literal_after_the_marker_is_not_a_comment() {
        // `'--'` is data, and marker regions of a template without optionals are
        // never flagged: only templates using `${?..}` are checked at all.
        let parts = parse_template("WHERE a = ${?x} AND note = '--'", Span::call_site()).unwrap();
        assert_eq!(
            parts,
            vec![
                opt("x", "WHERE", " a = "),
                Part::Joined {
                    joiner: "AND".to_string(),
                    text: " note = '--'".to_string(),
                    clause: 1
                }
            ]
        );
    }

    #[test]
    fn a_rust_comment_inside_a_marker_is_not_a_sql_comment() {
        parse_template("WHERE a = ${?opt /* keep */}", Span::call_site()).unwrap();
    }

    #[test]
    fn optional_not_after_a_comparison_errors() {
        // `IS NULL` is not a comparison the marker could be the right side of.
        let err = parse_template("WHERE a IS NULL ${?x}", Span::call_site()).unwrap_err();
        assert!(
            err.message
                .starts_with("`${?...}` must follow a comparison operator"),
            "{}",
            err.message
        );
    }

    #[test]
    fn a_word_operator_without_an_operand_errors() {
        let err = parse_template("WHERE LIKE ${?x}", Span::call_site()).unwrap_err();
        assert!(
            err.message.starts_with(
                "`${?...}` must have an operand on the left of `LIKE`, but there is none."
            ),
            "{}",
            err.message
        );
    }

    #[test]
    fn a_flush_word_operator_without_an_operand_errors() {
        let err = parse_template("WHERE LIKE${?x}", Span::call_site()).unwrap_err();
        assert!(
            err.message.starts_with(
                "`${?...}` must have an operand on the left of `LIKE`, but there is none."
            ),
            "{}",
            err.message
        );
    }

    #[test]
    fn a_bare_not_like_without_an_operand_errors() {
        let err = parse_template("WHERE NOT LIKE ${?x}", Span::call_site()).unwrap_err();
        assert!(
            err.message.starts_with(
                "`${?...}` must have an operand on the left of `LIKE`, but there is none."
            ),
            "{}",
            err.message
        );
    }

    #[test]
    fn a_symbol_operator_without_an_operand_errors() {
        let err = parse_template("WHERE = ${?x}", Span::call_site()).unwrap_err();
        assert!(
            err.message.starts_with(
                "`${?...}` must have an operand on the left of `=`, but there is none."
            ),
            "{}",
            err.message
        );
    }

    #[test]
    fn multi_char_symbol_operators_without_an_operand_error() {
        // Each of these has a shorter operator as its own suffix (`=` inside
        // `>=`, `>` inside `<>`): only the longest match may judge the
        // operand, or the leftover half of the operator passes as one.
        for (template, op) in [
            ("WHERE <> ${?x}", "<>"),
            ("WHERE != ${?x}", "!="),
            ("WHERE >= ${?x}", ">="),
            ("WHERE <= ${?x}", "<="),
            ("WHERE NOT <> ${?x}", "<>"),
        ] {
            let err = parse_template(template, Span::call_site()).unwrap_err();
            assert!(
                err.message.starts_with(&format!(
                    "`${{?...}}` must have an operand on the left of `{op}`, but there is \
                     none."
                )),
                "{template}: {}",
                err.message
            );
        }
    }

    #[test]
    fn multi_char_symbol_operators_with_an_operand_pass() {
        for template in [
            "WHERE a <> ${?x}",
            "WHERE a != ${?x}",
            "WHERE a >= ${?x}",
            "WHERE a <= ${?x}",
        ] {
            parse_template(template, Span::call_site()).unwrap();
        }
    }
}
