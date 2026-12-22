use serde_json::{Number, Value};

use crate::Predicate;

#[derive(PartialEq)]
enum PolicyNumber {
    Unsigned(u64),
    Signed(i64),
    Float(f64),
}

// Preserve the number categories used by serde_json without arbitrary precision.
fn policy_number(number: &Number) -> Option<PolicyNumber> {
    number
        .as_u64()
        .map(PolicyNumber::Unsigned)
        // Negative zero was a float in the original parser.
        .or_else(|| {
            number
                .as_i64()
                .filter(|value| *value < 0)
                .map(PolicyNumber::Signed)
        })
        .or_else(|| number.as_f64().map(PolicyNumber::Float))
}

fn policy_values_equal(actual: &Value, expected: &Value) -> bool {
    match (actual, expected) {
        (Value::Number(actual), Value::Number(expected)) => {
            // Exact equality also covers numbers outside the legacy categories.
            actual == expected
                || policy_number(actual)
                    .is_some_and(|actual| Some(actual) == policy_number(expected))
        }
        (Value::Array(actual), Value::Array(expected)) => {
            actual.len() == expected.len()
                && actual
                    .iter()
                    .zip(expected)
                    .all(|(a, b)| policy_values_equal(a, b))
        }
        (Value::Object(actual), Value::Object(expected)) => {
            actual.len() == expected.len()
                && actual.iter().all(|(key, value)| {
                    expected
                        .get(key)
                        .is_some_and(|other| policy_values_equal(value, other))
                })
        }
        _ => actual == expected,
    }
}

/// A validated JSON Pointer predicate.
#[derive(Debug, Clone)]
pub struct CompiledPredicate(Predicate);

impl CompiledPredicate {
    pub(crate) const fn new(predicate: Predicate) -> Self {
        Self(predicate)
    }

    /// Test a predicate against a JSON document.
    ///
    /// Missing values never match comparison operators. They only match
    /// `exists: false`. JSON `null` is a present, typed value.
    #[must_use]
    pub fn matches(&self, document: &Value) -> bool {
        let value = document.pointer(self.0.pointer());
        match &self.0 {
            Predicate::Exists {
                value: expected, ..
            } => value.is_some() == *expected,
            Predicate::Equals {
                value: expected, ..
            } => value.is_some_and(|actual| policy_values_equal(actual, expected)),
            Predicate::NotEquals {
                value: expected, ..
            } => value.is_some_and(|actual| !policy_values_equal(actual, expected)),
            Predicate::OneOf { values, .. } => value.is_some_and(|actual| {
                values
                    .iter()
                    .any(|expected| policy_values_equal(actual, expected))
            }),
            Predicate::NotOneOf { values, .. } => value.is_some_and(|actual| {
                values
                    .iter()
                    .all(|expected| !policy_values_equal(actual, expected))
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `(actual, expected, equal)`: whether the two JSON documents compare equal.
    const NUMBER_CASES: &[(&str, &str, bool)] = &[
        ("1.25", "1.250", true),
        ("1e400", "1e400", true),
        ("1e400", "2e400", false),
        ("1e400", "10e399", false),
        ("1e400", "1e300", false),
        ("[1e400]", "[1e400]", true),
        ("1.25", "125e-2", true),
        ("1.25", "1.26", false),
        ("1", "1.0", false),
        ("-1", "-1.0", false),
        ("-0", "0.0", true),
        ("-0", "0", false),
        ("18446744073709551615", "18446744073709551615", true),
        ("18446744073709551615", "18446744073709551614", false),
        ("-9223372036854775808", "-9223372036854775807", false),
        (
            r#"{"items":[1.25,{"amount":-2.5}]}"#,
            r#"{"items":[1.250,{"amount":-2.500}]}"#,
            true,
        ),
        (
            r#"{"items":[1.25,{"amount":-2}]}"#,
            r#"{"items":[1.250,{"amount":-2.0}]}"#,
            false,
        ),
        ("[1,2]", "[2,1]", false),
        (r#"{"a":1,"b":2}"#, r#"{"b":2,"a":1}"#, true),
    ];

    /// The four equality predicates against `expected`, each with its expected result.
    fn equality_predicates(expected: &Value, equal: bool) -> [(Predicate, bool); 4] {
        [
            (
                Predicate::Equals {
                    pointer: String::new(),
                    value: expected.clone(),
                },
                equal,
            ),
            (
                Predicate::NotEquals {
                    pointer: String::new(),
                    value: expected.clone(),
                },
                !equal,
            ),
            (
                Predicate::OneOf {
                    pointer: String::new(),
                    values: vec![Value::Null, expected.clone()],
                },
                equal,
            ),
            (
                Predicate::NotOneOf {
                    pointer: String::new(),
                    values: vec![Value::Null, expected.clone()],
                },
                !equal,
            ),
        ]
    }

    #[test]
    fn comparisons_preserve_json_number_categories() {
        for &(actual, expected, equal) in NUMBER_CASES {
            let document = serde_json::from_str(actual).unwrap();
            let expected_value: Value = serde_json::from_str(expected).unwrap();
            for (predicate, matches) in equality_predicates(&expected_value, equal) {
                let compiled = CompiledPredicate::new(predicate);
                assert_eq!(
                    compiled.matches(&document),
                    matches,
                    "{compiled:?}: {actual} versus {expected}"
                );
            }
        }
    }
}
