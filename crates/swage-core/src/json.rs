//! Comparing JSON a plugin or a program handed back with what it was given.

use serde_json::{Number, Value};

/// Whether two values say the same. A script hands `1.0` back as `1`, which
/// is no change of its own.
pub fn same(one: &Value, other: &Value) -> bool {
    match (one, other) {
        (Value::Number(one), Value::Number(other)) => {
            one == other
                || whole(one)
                    .zip(whole(other))
                    .is_some_and(|(one, other)| one == other)
        }
        (Value::Array(one), Value::Array(other)) => all_same(one, other),
        (Value::Object(one), Value::Object(other)) => {
            one.len() == other.len()
                && one
                    .iter()
                    .all(|(key, one)| other.get(key).is_some_and(|other| same(one, other)))
        }
        _ => one == other,
    }
}

/// Whether two lists hold the [`same`] values in the same order.
pub fn all_same(one: &[Value], other: &[Value]) -> bool {
    one.len() == other.len() && one.iter().zip(other).all(|(one, other)| same(one, other))
}

/// `number` as the whole number it is, exactly, however it was written.
/// Reading an integer as a float instead would round a large one onto its
/// neighbour.
fn whole(number: &Number) -> Option<i128> {
    if let Some(number) = number.as_i64() {
        return Some(number.into());
    }
    if let Some(number) = number.as_u64() {
        return Some(number.into());
    }
    number
        .as_f64()
        .filter(|number| number.fract() == 0.0 && number.abs() < 2f64.powi(127))
        .map(|number| number as i128)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_number_is_the_same_however_it_is_written_and_no_other() {
        assert!(same(&json!({ "scale": [1.0] }), &json!({ "scale": [1] })));
        assert!(same(&json!(0.5), &json!(0.5)));
        assert!(same(
            &json!(9_007_199_254_740_992_u64),
            &json!(9_007_199_254_740_992.0)
        ));
        assert!(!same(
            &json!(9_007_199_254_740_993_u64),
            &json!(9_007_199_254_740_992.0)
        ));
        assert!(!same(&json!(1), &json!(1.5)));
        assert!(!same(&json!(u64::MAX), &json!(u64::MAX as f64)));
    }
}
