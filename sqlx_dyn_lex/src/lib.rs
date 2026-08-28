//! The lexical pass shared by `sqlx_dyn` and `sqlx_dyn_macros`.
//!
//! A fragment's validity is decided by one scan over its text, and that decision
//! has to be the same whether it is made at compile time by `sql_fragment!` or at
//! run time by `DynQuery::splice_*`. A proc-macro crate cannot export ordinary
//! functions and `sqlx_dyn` already depends on `sqlx_dyn_macros`, so neither of
//! the two existing crates can host the scan for the other. It lives here
//! instead, and both depend on this crate: one scanner, one set of rules, no
//! second copy to drift.
//!
//! Nothing here is a SQL parser. It tracks literals, comments and brackets only
//! as far as the fragment checks need, and every view it produces preserves byte
//! offsets so an index found in one indexes the others.

/// One lexical pass over a fragment, producing every view the fragment checks
/// need.
///
/// The checks cannot be layered on top of each other, because literals and
/// comments are *mutually exclusive* contexts and each hides the other's
/// delimiters. Running `strip_literals` first and looking for comments in its
/// output gets this wrong in both directions: a `'` written inside a comment
/// (`/* it's */`) opens a literal that swallows the comment's `*/`, so the
/// comment reads as unterminated; and a `--` inside a literal is only *not* a
/// comment because the literal was blanked first. Only a single scan that tracks
/// which context it is in can tell the two apart.
///
/// Offsets are preserved byte for byte in both views, so an index found in one
/// indexes the source and the other.
pub struct FragmentLex {
    /// The source with comment bytes blanked to spaces and everything else —
    /// literals included — left exactly as written. This is the text the
    /// fragment contributes to the query.
    ///
    /// Blanked, never deleted: `1/*x*/AND` must not become `1AND`, so each
    /// comment byte becomes a space and the tokens it separated stay separated.
    comments_blanked: String,
    /// Uppercased, with both literals and comments blanked. Structure only, for
    /// keyword and bracket matching.
    structure: String,
    /// Whether a `/*` is left unclosed at the end of the fragment.
    unterminated_block: bool,
    /// Whether a `'`, `"` or `$tag$` is left unclosed at the end of the
    /// fragment.
    unterminated_literal: bool,
    /// Whether any comment was found at all.
    has_comment: bool,
}

impl FragmentLex {
    pub fn scan(sql: &str) -> Self {
        let bytes = sql.as_bytes();
        let mut blanked = bytes.to_vec();
        // Structure starts fully blank and is filled in only for bytes the scan
        // classifies as SQL, so anything it skips is already blank.
        let mut structure = vec![b' '; bytes.len()];
        let mut has_comment = false;
        let mut unterminated_block = false;
        let mut unterminated_literal = false;
        let mut i = 0;

        while i < bytes.len() {
            // A line comment runs to the newline, which stays: it is whitespace
            // either way and keeps the tokens on both sides apart.
            if bytes[i] == b'-' && bytes[i + 1..].starts_with(b"-") {
                has_comment = true;
                while i < bytes.len() && bytes[i] != b'\n' {
                    blanked[i] = b' ';
                    i += 1;
                }
                continue;
            }
            // Block comments nest in PostgreSQL. Quotes, `$tag$` and non-ASCII
            // bytes inside one are comment text, not delimiters — which is the
            // whole reason this scan exists.
            if bytes[i] == b'/' && bytes[i + 1..].starts_with(b"*") {
                has_comment = true;
                let mut nesting = 0usize;
                while i < bytes.len() {
                    if bytes[i] == b'/' && bytes[i + 1..].starts_with(b"*") {
                        nesting += 1;
                        blanked[i] = b' ';
                        blanked[i + 1] = b' ';
                        i += 2;
                        continue;
                    }
                    if bytes[i] == b'*' && bytes[i + 1..].starts_with(b"/") {
                        nesting -= 1;
                        blanked[i] = b' ';
                        blanked[i + 1] = b' ';
                        i += 2;
                        if nesting == 0 {
                            break;
                        }
                        continue;
                    }
                    blanked[i] = b' ';
                    i += 1;
                }
                if nesting != 0 {
                    unterminated_block = true;
                }
                continue;
            }
            // Dollar-quoted literal: `$tag$ ... $tag$`. Its body is arbitrary
            // text, so brackets, quotes and comment markers inside it are data.
            if bytes[i] == b'$' {
                if let Some(tag) = dollar_tag(bytes, i) {
                    match find_subslice(bytes, i + tag, &bytes[i..i + tag]) {
                        Some(at) => i = at + tag,
                        None => {
                            unterminated_literal = true;
                            i = bytes.len();
                        }
                    }
                    continue;
                }
                structure[i] = b'$';
                i += 1;
                continue;
            }
            // `'...'` / `"..."`. Its body is data, so a comment marker or
            // bracket inside it is not structure. Where the literal *ends* is
            // decided by [`quoted_end`], which is also what keeps `'a\'` from
            // swallowing the SQL after it.
            if bytes[i] == b'\'' || bytes[i] == b'"' {
                // An `E`/`e` prefix is part of the literal, not a keyword, so it
                // is blanked with it rather than left in `structure`.
                if opens_extended_string(bytes, i) {
                    structure[i - 1] = b' ';
                }
                // An unclosed literal consumes the rest of the fragment: text
                // that never closes cannot be read as structure.
                i = quoted_end(bytes, i).unwrap_or_else(|| {
                    unterminated_literal = true;
                    bytes.len()
                });
                continue;
            }
            if bytes[i].is_ascii() {
                structure[i] = bytes[i].to_ascii_uppercase();
            }
            // A non-ASCII byte cannot be part of a keyword; leaving it blank in
            // `structure` keeps that view ASCII and the offsets aligned.
            i += 1;
        }

        Self {
            comments_blanked: String::from_utf8(blanked)
                .expect("only ASCII spaces were written over comment bytes"),
            structure: String::from_utf8(structure).expect("structure is ASCII by construction"),
            unterminated_block,
            unterminated_literal,
            has_comment,
        }
    }

    /// The structure view: uppercased, with literals, quoted identifiers,
    /// dollar-quoted bodies and comments blanked to spaces.
    ///
    /// Byte offsets match the scanned source exactly, so an offset computed on
    /// the source indexes this. A blank byte here that is not whitespace in the
    /// source is a byte inside data rather than SQL — which is how a caller
    /// splicing text between values checks that a seam does not land inside a
    /// literal, where a `$n` would be characters instead of a parameter.
    pub fn structure(&self) -> &str {
        &self.structure
    }

    /// Blanks a fragment's SQL comments, or `None` when it has none.
    ///
    /// A template using `${?...}` may not contain a comment, because one can hide
    /// the joiner between two predicates and silently change which rows match. A
    /// fragment is opaque to that whole-template check, so a comment smuggled inside
    /// one reopens exactly the hole:
    ///
    /// ```text
    /// const F: SqlFragment = sql_fragment!("c = 1 --");
    /// query!("SELECT * FROM t WHERE a = ${?x} AND #{F} AND b = 1")
    /// -> SELECT * FROM t WHERE a = $1 AND c = 1 -- AND b = 1
    /// ```
    ///
    /// `AND b = 1` is commented out and the query matches more rows than written.
    /// PostgreSQL accepts it, so nothing fails loudly.
    ///
    /// A comment is a *comment about the fragment*, not SQL the fragment
    /// contributes, so it is blanked rather than rejected: the fragment keeps
    /// working and the hazard is gone. Only the comment is touched — a `--` or `/*`
    /// inside a string literal or a dollar-quoted body is data and survives, and a
    /// quote *inside* a comment is comment text, not a literal. See [`FragmentLex`].
    ///
    /// Whitespace is not trimmed: a fragment is spliced verbatim, so its leading and
    /// trailing spaces are the separators between it and the template around it.
    /// Blanking a comment must not also delete them — that is what would turn
    /// `WHERE#{F}` into `WHEREa = 1`. An unclosed `/*` is a separate matter — see
    /// `comment_unterminated`.
    pub fn comments_blanked(&self) -> Option<&str> {
        self.has_comment.then_some(self.comments_blanked.as_str())
    }

    /// Whether a fragment is empty, or contributes nothing but whitespace.
    ///
    /// A fragment holding only a comment blanks away to nothing. Emitting it would
    /// splice an empty string where SQL was expected, so `WHERE #{NOTE}` becomes a
    /// bare `WHERE` — a syntax error at runtime, pointing at the template rather
    /// than at the fragment that caused it. Rejecting it names the real problem.
    ///
    /// Runs on the comment-blanked text, so this is what the fragment would actually
    /// contribute, not what was written.
    pub fn is_empty(&self) -> bool {
        self.comments_blanked.trim().is_empty()
    }

    /// Whether a fragment leaves a block comment unterminated.
    ///
    /// An unclosed `/*` cannot be blanked away: it would comment out the template
    /// text that follows the marker, and there is no end for the blanking to stop
    /// at. `--` needs no such rule — a line comment is closed by the end of the
    /// fragment, and blanking it removes it entirely.
    ///
    /// A `/*` inside a literal is data, and a `/*` inside another block comment
    /// nests, so both are resolved by the single scan in [`FragmentLex`].
    pub fn comment_unterminated(&self) -> bool {
        self.unterminated_block
    }

    /// Whether a fragment leaves a `'`, `"` or `$tag$` unclosed.
    ///
    /// The literal runs off the end of the fragment and into the template, where
    /// it swallows SQL the fragment never wrote — the same over-extension the
    /// backslash rule exists to prevent, only reaching past the marker instead
    /// of past the quote. Unlike an unclosed `/*` this cannot silently change
    /// which rows match; PostgreSQL rejects the statement. It is still rejected
    /// here, because a fragment is validated so that it is safe to splice
    /// anywhere, and this one is not: whether it parses depends on the template
    /// that happens to follow it.
    ///
    /// A quote inside a comment or a `$tag$` body is not a delimiter, so this
    /// reads the same single scan as every other check.
    pub fn literal_unterminated(&self) -> bool {
        self.unterminated_literal
    }

    /// Whether a fragment starts with `AND`/`OR`, which the template must own.
    ///
    /// A fragment marker is opaque, so codegen cannot lift a joiner out of it the
    /// way `lift_joiners_after_optionals` does for literal text. When the optional
    /// predicate before such a fragment drops, its `WHERE` goes with it and the
    /// fragment's own `AND` is left dangling:
    ///
    /// ```text
    /// query!("SELECT * FROM t WHERE a = ${?x} #{AND_B}")   // x = None
    /// -> SELECT * FROM t AND b = 1
    /// ```
    ///
    /// Writing the joiner in the template instead — `WHERE a = ${?x} AND #{B}` —
    /// puts it where the scanner can see it, and the `WHERE` is handed over
    /// correctly. Nothing is lost: the joiner belongs to how the fragment is
    /// *combined*, not to the fragment.
    ///
    /// Matched on the [`FragmentLex`] structure view, so a leading comment does not
    /// hide the keyword and a leading literal cannot fake one.
    pub fn starts_with_joiner(&self) -> Option<&'static str> {
        let head = self.structure.trim_start();
        ["AND", "OR"].into_iter().find(|kw| {
            head.strip_prefix(*kw).is_some_and(|rest| {
                // A word boundary is required, or a column named `android` would
                // look like a leading `AND`.
                rest.is_empty()
                    || !(rest.as_bytes()[0].is_ascii_alphanumeric() || rest.as_bytes()[0] == b'_')
            })
        })
    }

    /// Whether a fragment's brackets fail to balance within it.
    ///
    /// A fragment is spliced verbatim into the template, so an unmatched `(` or `)`
    /// does not just break the fragment's own SQL — it reaches into the template's
    /// nesting, where a `)` can close a construct the fragment never opened and the
    /// clause map is built on brackets the final SQL does not have. `a = 1) AND (b =
    /// 2` is the shape: bracket counts balance, yet the first `)` closes the
    /// template's.
    ///
    /// Clause keywords are deliberately *not* rejected: a fragment *may* contain
    /// `UNION`, `HAVING` and friends, because how deep the fragment lands is a
    /// property of the template, not of the fragment, so the two cannot be judged
    /// apart. A body like `SELECT .. UNION ALL SELECT ..` is exactly what belongs in
    /// `WITH t AS (#{body})`. The cost is documented instead — see the "fragments
    /// and optional predicates" section of the crate docs — and it produces SQL
    /// Postgres rejects, not SQL that silently means something else.
    ///
    /// Brackets are matched on the [`FragmentLex`] structure view, so a bracket
    /// inside a string literal, a dollar-quoted body or a SQL comment is data and
    /// does not count.
    ///
    /// Returns `true` when the fragment must be rejected.
    pub fn brackets_unbalanced(&self) -> bool {
        let bytes = self.structure.as_bytes();
        let mut depth = 0i32;

        for &b in bytes {
            match b {
                b'(' => depth += 1,
                b')' => {
                    depth -= 1;
                    // Negative means this `)` closes a bracket belonging to the
                    // template. Checking only the final balance would pass
                    // `a = 1) AND (b = 2`.
                    if depth < 0 {
                        return true;
                    }
                }
                _ => {}
            }
        }
        depth != 0
    }
}

/// Whether the quote at `at` opens an *extended* string, where `\` escapes the
/// next character.
///
/// Verified against PostgreSQL 16 with the default
/// `standard_conforming_strings = on`:
///
/// - `select 'a\'` yields `a\` — in an ordinary literal a backslash is an
///   ordinary character, so that literal is *complete*;
/// - `select E'a\' -- c'` yields `a' -- c` — here `\'` really is an escaped
///   quote and the `--` is data;
/// - `select text'a\'` yields `a\` — a *type-prefixed* literal does not escape,
///   so the `E` must be a standalone token, not the tail of an identifier;
/// - `U&'a\'` raises "invalid Unicode escape" — there `\` introduces a codepoint
///   (`\0041`), never a quote escape, so it needs no handling here.
///
/// Quoted identifiers (`"..."`) never escape with a backslash under any setting.
pub fn opens_extended_string(bytes: &[u8], at: usize) -> bool {
    if bytes[at] != b'\'' || at == 0 {
        return false;
    }
    if !bytes[at - 1].eq_ignore_ascii_case(&b'E') {
        return false;
    }
    // `text'a\'` is a type-prefixed literal and does not escape, so the `E` only
    // counts as a prefix when it stands alone. A non-ASCII byte counts as
    // identifier material too: it cannot be established that the `E` stands
    // alone, and guessing wrong here would over-extend the literal and hide
    // whatever follows it.
    if at < 2 {
        return true;
    }
    let prev = bytes[at - 2];
    !(prev.is_ascii_alphanumeric() || prev == b'_' || !prev.is_ascii())
}

/// Advances past the quoted literal or identifier opening at `at`, returning the
/// offset just past its closing quote, or `None` if it never closes.
///
/// Shared by [`FragmentLex`] and `strip_literals` so the two cannot drift: the
/// whole point of both is that structure outside a literal is found reliably,
/// and that fails if they disagree on where a literal ends.
///
/// A doubled quote (`''`, `""`) is an escaped quote and stays inside. A
/// backslash escapes the next character **only** in an extended string — see
/// [`opens_extended_string`] for why, and for the PostgreSQL behaviour this
/// mirrors. Treating `\` as an escape everywhere would let `'a\'` swallow the
/// SQL after it, hiding a comment, a bracket or an unterminated `/*` from every
/// check that runs on these views.
///
/// `None` is returned separately from `Some(bytes.len())` — a literal closing on
/// the very last byte is well-formed, one that never closes is not, and only the
/// caller knows whether that distinction matters to it.
pub fn quoted_end(bytes: &[u8], at: usize) -> Option<usize> {
    let q = bytes[at];
    let escapes = opens_extended_string(bytes, at);
    let mut i = at + 1;
    while i < bytes.len() {
        if escapes && bytes[i] == b'\\' {
            i += 2;
            continue;
        }
        if bytes[i] == q {
            if bytes.get(i + 1) == Some(&q) {
                i += 2;
                continue;
            }
            return Some(i + 1);
        }
        i += 1;
    }
    None
}

/// Length of the opening `$tag$` sequence at `at`, if one starts there.
///
/// The tag is empty (`$$`) or a single identifier name; `$1` and `$foo bar` are
/// not tags.
pub fn dollar_tag(bytes: &[u8], at: usize) -> Option<usize> {
    let mut i = at + 1;
    while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
        // A tag cannot start with a digit — that is what stops `$1` matching.
        if bytes[i].is_ascii_digit() && i == at + 1 {
            return None;
        }
        i += 1;
    }
    (bytes.get(i) == Some(&b'$')).then_some(i + 1 - at)
}

/// First occurrence of `needle` in `haystack` starting at `from`.
pub fn find_subslice(haystack: &[u8], from: usize, needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || from + needle.len() > haystack.len() {
        return None;
    }
    (from..=haystack.len() - needle.len()).find(|&i| &haystack[i..i + needle.len()] == needle)
}

/// Convenience wrappers over [`FragmentLex`], one scan each.
///
/// `sql_fragment!` scans once and calls the methods; these exist for tests and
/// for callers checking a single property, where the extra scan costs nothing
/// and reads better than threading the lexer through.
#[cfg(test)]
mod one_shot {
    use super::FragmentLex;

    pub fn fragment_comments_blanked(sql: &str) -> Option<String> {
        FragmentLex::scan(sql).comments_blanked().map(str::to_owned)
    }

    pub fn fragment_is_empty(sql: &str) -> bool {
        FragmentLex::scan(sql).is_empty()
    }

    pub fn fragment_comment_unterminated(sql: &str) -> bool {
        FragmentLex::scan(sql).comment_unterminated()
    }

    pub fn fragment_literal_unterminated(sql: &str) -> bool {
        FragmentLex::scan(sql).literal_unterminated()
    }

    pub fn fragment_starts_with_joiner(sql: &str) -> Option<&'static str> {
        FragmentLex::scan(sql).starts_with_joiner()
    }

    pub fn fragment_brackets_unbalanced(sql: &str) -> bool {
        FragmentLex::scan(sql).brackets_unbalanced()
    }
}

#[cfg(test)]
mod fragment_checks {
    use super::one_shot::*;
    use super::FragmentLex;

    #[test]
    fn balanced_fragments_are_accepted() {
        // Every fragment shipped in this repo's tests, examples and README,
        // plus the CTE-body shape meant for `WITH t AS (#{body})`.
        for sql in [
            "deleted_at IS NULL",
            "deleted_at IS NULL AND published",
            "t.kind = 'template' AND t.deleted_at IS NULL",
            "true",
            "t.published",
            "r.data->>'locale'",
            "created_at DESC, id DESC",
            "ORDER BY name ASC",
            "LEFT JOIN profiles p ON p.user_id = u.id",
            "CREATE DATABASE \"cms_test_fixed\"",
            "'document'",
            "a IN (SELECT x FROM u WHERE y = 1)",
            "WITH active AS (SELECT id FROM u WHERE deleted_at IS NULL)",
        ] {
            assert!(!fragment_brackets_unbalanced(sql), "should accept {sql:?}");
        }
    }

    #[test]
    fn a_clause_boundary_is_not_rejected() {
        // How deep a fragment lands is a property of the template, so a
        // boundary cannot be judged from the fragment alone. A CTE body is the
        // motivating case: it is top-level *within the fragment*, but the
        // template wraps it in `WITH t AS (...)`.
        for sql in [
            "SELECT id FROM t WHERE parent IS NULL \
             UNION ALL \
             SELECT c.id FROM t c JOIN tree ON c.parent = tree.id",
            "SELECT k, count(*) n FROM t GROUP BY k HAVING count(*) > 1",
            "SELECT 1 EXCEPT SELECT 2",
            "1 UNION SELECT * FROM u",
            "x = 1; DELETE FROM u",
        ] {
            assert!(!fragment_brackets_unbalanced(sql), "should accept {sql:?}");
        }
    }

    #[test]
    fn unbalanced_brackets_are_rejected() {
        // The middle case has equal counts, but its `)` closes the template's
        // bracket before opening one of its own.
        for sql in ["(a = 1", "a = 1)", "a = 1) AND (b = 2"] {
            assert!(fragment_brackets_unbalanced(sql), "should reject {sql:?}");
        }
    }

    #[test]
    fn a_closed_comment_is_blanked_not_deleted() {
        // Deleting would glue the tokens the comment separated: `1/*x*/AND`
        // must not become `1AND`.
        assert_eq!(
            fragment_comments_blanked("c = 1/*x*/AND d = 2").as_deref(),
            Some("c = 1     AND d = 2")
        );
        assert_eq!(
            fragment_comments_blanked("c = 1 /* x */ AND d = 2").as_deref(),
            Some("c = 1         AND d = 2")
        );
        // Whitespace is not trimmed: the fragment's edges are the separators
        // between it and the template, so blanking a comment must not also
        // delete them.
        assert_eq!(
            fragment_comments_blanked("c = 1 -- trailing").as_deref(),
            Some("c = 1            ")
        );
        assert_eq!(
            fragment_comments_blanked("/* lead */ c = 1").as_deref(),
            Some("           c = 1")
        );
    }

    #[test]
    fn a_quote_inside_a_comment_is_comment_text() {
        // The delimiters are mutually exclusive: a `'` written inside a comment
        // must not open a literal, or it would swallow the comment's `*/` and
        // leave part of the comment in the emitted SQL.
        for (sql, want) in [
            ("c = 1 /* it's */ AND d = 2", "c = 1            AND d = 2"),
            ("c = 1 -- it's", "c = 1        "),
            ("c = 1 -- 'x' = 'y'", "c = 1             "),
            ("c = 1 /* \"x\" */ AND d = 2", "c = 1           AND d = 2"),
            ("/* $tag$ */ a = 1", "            a = 1"),
            ("/* ' */ a = 1", "        a = 1"),
        ] {
            assert_eq!(
                fragment_comments_blanked(sql).as_deref(),
                Some(want),
                "{sql:?}"
            );
            assert!(!fragment_comment_unterminated(sql), "{sql:?}");
        }
    }

    #[test]
    fn a_non_ascii_comment_byte_is_blanked() {
        // A multi-byte char in a comment is comment text like any other. Each of
        // its bytes is blanked, so nothing of it reaches the SQL.
        assert_eq!(
            fragment_comments_blanked("c = 1 -- \u{e9}").as_deref(),
            Some("c = 1      ")
        );
        // A non-ASCII byte outside a comment is data and survives.
        assert_eq!(fragment_comments_blanked("s = '\u{e9}'"), None);
    }

    #[test]
    fn a_backslash_does_not_escape_in_an_ordinary_literal() {
        // Verified against PostgreSQL 16 (`standard_conforming_strings = on`):
        // `select 'a\'` yields `a\`, so the literal is complete and what follows
        // is real SQL. Treating `\'` as an escape hid it — a false *acceptance*,
        // letting a comment, a bracket or an unclosed `/*` through.
        assert_eq!(
            fragment_comments_blanked(r"s = 'a\' -- c").as_deref(),
            Some(r"s = 'a\'     ")
        );
        assert!(fragment_comment_unterminated(r"s = 'a\' /*"));
        assert!(fragment_brackets_unbalanced(r"s = 'a\' )"));
        // A quoted identifier never escapes with a backslash under any setting.
        assert_eq!(
            fragment_comments_blanked(r#"s = "a\" -- c"#).as_deref(),
            Some(r#"s = "a\"     "#)
        );
        assert!(fragment_brackets_unbalanced(r#"s = "a\" )"#));
    }

    #[test]
    fn a_backslash_escapes_in_an_extended_string() {
        // `select E'a\' -- c'` yields `a' -- c`: here `\'` really is an escaped
        // quote, so the `--` is data and the literal runs on.
        for sql in [
            r"s = E'a\' -- c' AND d = 2",
            r"s = e'a\' -- c' AND d = 2",
            r"s = E'a\' /*' AND d = 2",
        ] {
            assert_eq!(fragment_comments_blanked(sql), None, "{sql:?}");
            assert!(!fragment_comment_unterminated(sql), "{sql:?}");
        }
        assert!(!fragment_brackets_unbalanced(r"s = E'a\' )'"));
        // The `E` is part of the literal, so it must not survive in the
        // structure view as a stray keyword byte.
        assert!(!FragmentLex::scan(r"s = E'x'").structure.contains('E'));
    }

    #[test]
    fn only_a_standalone_e_prefixes_an_extended_string() {
        // `select text'a\'` yields `a\`: a *type-prefixed* literal does not
        // escape, so an `e` ending an identifier is not a prefix.
        assert!(fragment_brackets_unbalanced(r"s = code'a\' )"));
        assert!(fragment_brackets_unbalanced(r"s = t_e'a\' )"));
        // Standalone, it is — including at the very start of the fragment.
        assert!(!fragment_brackets_unbalanced(r"s = E'a\' )'"));
        assert!(!fragment_brackets_unbalanced(r"E'a\' )' = s"));
    }

    #[test]
    fn a_non_ascii_byte_before_e_does_not_make_it_a_prefix() {
        // Whether `éE` names a type is unknowable here, and reading the `E` as a
        // prefix is the direction that hides SQL: the literal would run past its
        // closing quote and swallow the `)`. Stay conservative.
        assert!(fragment_brackets_unbalanced(r"s = éE'a\' )"));
        assert!(fragment_comments_blanked(r"s = éE'a\' -- c").is_some());
    }

    #[test]
    fn an_unclosed_literal_is_rejected() {
        for sql in ["'", "\"", "$q$abc", "s = 'a", "c = \"x", "s = 'it''s"] {
            assert!(
                fragment_literal_unterminated(sql),
                "{sql:?} leaves a literal open"
            );
        }
    }

    #[test]
    fn a_closed_literal_is_not_reported_unclosed() {
        // A literal ending on the very last byte closes; the check must not read
        // "ran to the end" as "never closed".
        for sql in [
            "s = 'a'",
            "s = 'it''s'",
            "\"col\" = 1",
            "s = $q$a$q$",
            "a = 1 /* it's */",
            "a = 1",
            r"s = 'a\'",
        ] {
            assert!(
                !fragment_literal_unterminated(sql),
                "{sql:?} closes its literals"
            );
        }
    }

    #[test]
    fn a_fragment_contributing_nothing_is_rejected() {
        for sql in ["", "   ", "-- only a note", "/* note */", "\n\t"] {
            assert!(fragment_is_empty(sql), "{sql:?}");
        }
        for sql in ["c = 1", "-- x\nc = 1", " a = 1 "] {
            assert!(!fragment_is_empty(sql), "{sql:?}");
        }
    }

    #[test]
    fn a_fragment_without_comments_is_left_alone() {
        for sql in ["c = 1", "deleted_at IS NULL", "a = 1 AND b = 2"] {
            assert_eq!(fragment_comments_blanked(sql), None, "{sql:?}");
        }
    }

    #[test]
    fn a_comment_marker_inside_a_literal_is_not_a_comment() {
        // Inside a literal there is no comment to find, so these survive
        // verbatim.
        for sql in ["s = '--'", "s = $tag$--$tag$", "s = '/*'", "\"--\" = 1"] {
            assert_eq!(fragment_comments_blanked(sql), None, "{sql:?}");
            assert!(!fragment_comment_unterminated(sql), "{sql:?}");
        }
    }

    #[test]
    fn an_unterminated_block_comment_is_rejected() {
        // No end to blank up to: it would swallow the template text after the
        // marker.
        assert!(fragment_comment_unterminated("c = 1 /* x"));
        assert!(fragment_comment_unterminated("c = 1 /* a /* b */"));
        // A line comment needs no such rule — the fragment's end closes it.
        assert!(!fragment_comment_unterminated("c = 1 -- x"));
        assert!(!fragment_comment_unterminated("c = 1 /* x */"));
        // A `--` inside a block comment does not close it.
        assert!(fragment_comment_unterminated("c = 1 /* -- */ /* x"));
    }

    #[test]
    fn a_leading_joiner_is_rejected() {
        assert_eq!(fragment_starts_with_joiner("AND b = 1"), Some("AND"));
        assert_eq!(fragment_starts_with_joiner("  or b = 1"), Some("OR"));
        assert_eq!(
            fragment_starts_with_joiner("/* c */ AND b = 1"),
            Some("AND")
        );
    }

    #[test]
    fn a_word_merely_starting_with_a_joiner_is_accepted() {
        for sql in [
            "android = true",
            "order_id = 1",
            "origin = 'x'",
            "ORDER BY name",
            "a = 1 AND b = 2",
            "deleted_at IS NULL",
        ] {
            assert_eq!(fragment_starts_with_joiner(sql), None, "{sql:?}");
        }
    }

    #[test]
    fn a_bracket_inside_a_comment_is_data() {
        // The bracket check runs on a comment-blanked view, so a `)` written
        // inside a comment does not look like an unbalanced bracket.
        assert!(!fragment_brackets_unbalanced("a = 1 /* ) */"));
        assert!(!fragment_brackets_unbalanced("a = 1 -- )"));
        assert!(!fragment_brackets_unbalanced("a = 1 /* nested /* ) */ */"));
        // ...but a real imbalance outside a comment still is one.
        assert!(fragment_brackets_unbalanced("a = 1 /* x */ )"));
    }

    #[test]
    fn a_bracket_inside_a_literal_is_data() {
        assert!(!fragment_brackets_unbalanced("note = '('"));
        assert!(!fragment_brackets_unbalanced("note = $q$)$q$"));
        assert!(!fragment_brackets_unbalanced("\"(\" = 1"));
    }
}
