// `#{...}` is not allowed in `sql_buf!`: a buffer is a piece of a statement,
// and a fragment belongs in the query template that places the piece.
use sqlx_dyn::sql_buf;

fn main() {
    let v: i32 = 1;
    let _ = sql_buf!("kind = ${v} AND #{sql_fragment!(\"ORDER BY id\")}");
}
