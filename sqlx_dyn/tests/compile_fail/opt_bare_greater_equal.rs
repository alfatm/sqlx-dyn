// A comparison operator needs an operand on its left. The longer symbol
// operators are the subtle case: each has a shorter operator as its own suffix
// (`=` inside `>=`), so only the longest match may judge the operand.
use sqlx_dyn::query;

fn main() {
    let v: Option<i32> = Some(1);
    query!("SELECT * FROM t WHERE >= ${?v}");
}
