//! `SqlFragment::identifier` must stay a runtime check, not a `const` one.
//!
//! `sql_fragment!` and `SqlFragment::new` are usable in `const`; this one is
//! not, and that is the line between "checked while compiling" and "checked
//! while running". Making it `const fn` would erase that distinction silently,
//! so the error is pinned here.

use sqlx_dyn::SqlFragment;

const SCHEMA: SqlFragment = SqlFragment::identifier("workspace").unwrap();

fn main() {
    let _ = SCHEMA;
}
