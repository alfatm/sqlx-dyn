// A comparison operator needs an operand on its left: `WHERE LIKE $1` is not
// a predicate, so the macro refuses the template instead of emitting SQL the
// server would reject.
use sqlx_dyn::query;

fn main() {
    let v: Option<i32> = Some(1);
    query!("SELECT * FROM t WHERE LIKE ${?v}");
}
