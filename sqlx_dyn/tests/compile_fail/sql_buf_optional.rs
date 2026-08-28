// `${?...}` is not allowed in `sql_buf!`: optional-predicate bookkeeping
// belongs to the query template, which knows the clause the predicate joins.
use sqlx_dyn::sql_buf;

fn main() {
    let v: Option<i32> = Some(1);
    let _ = sql_buf!("WHERE kind = ${?v}");
}
