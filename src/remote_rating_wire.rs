//! Tolerant decoding for optional rating metadata from remote JSON APIs.
//!
//! A malformed optional rating must not make an otherwise usable catalogue or
//! search response fail. Conversion into Tributary's canonical range remains
//! the responsibility of each backend after decoding.

use serde::{Deserialize, Deserializer};

/// Decode an optional JSON integer, treating null, non-integers, wrong types,
/// and values outside `i32` as absent.
pub fn optional_i32<'de, D>(deserializer: D) -> Result<Option<i32>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(value
        .and_then(|value| value.as_i64())
        .and_then(|value| i32::try_from(value).ok()))
}

/// Decode an optional JSON number, treating null and wrong types as absent.
pub fn optional_f64<'de, D>(deserializer: D) -> Result<Option<f64>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(value.and_then(|value| value.as_f64()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, Deserialize, PartialEq)]
    struct OptionalRatings {
        #[serde(default, deserialize_with = "optional_i32")]
        integer: Option<i32>,
        #[serde(default, deserialize_with = "optional_f64")]
        decimal: Option<f64>,
    }

    #[test]
    fn syntactically_valid_oversized_numbers_fail_soft() {
        for json in [
            r#"{"integer": 1e400, "decimal": 1e400}"#,
            r#"{"integer": 999999999999999999999999999999999999999999,
                 "decimal": -1e400}"#,
        ] {
            assert_eq!(
                serde_json::from_str::<OptionalRatings>(json)
                    .expect("oversized optional ratings must not reject their object"),
                OptionalRatings {
                    integer: None,
                    decimal: None,
                }
            );
        }
    }

    /// RUSTSEC-2026-0650: a rating decodes through `serde_json::Value`, whose
    /// private `RawValue` key let a server nest documents past the parser's
    /// depth limit and overflow the stack, aborting the process.
    #[test]
    fn nested_raw_value_documents_are_rejected_without_overflowing() {
        let mut rating = "1".to_string();
        for _ in 0..160 {
            let text = format!("{}{rating}{}", "[".repeat(120), "]".repeat(120))
                .replace('\\', "\\u005c")
                .replace('"', "\\u0022");
            rating = format!(r#"{{"$serde_json::private::RawValue":"{text}"}}"#);
        }

        for field in ["integer", "decimal"] {
            let json = format!(r#"{{"{field}": {rating}}}"#);
            assert!(serde_json::from_str::<OptionalRatings>(&json).is_err());
        }
    }
}
