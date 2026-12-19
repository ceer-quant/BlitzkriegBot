//! Decimal (money/price/size) wire helpers.
//!
//! Prices/sizes cross the plugin boundary as JSON numbers or strings.
//! Monetary arithmetic uses `rust_decimal::Decimal`; the
//! boundary decodes both forms via these serde functions. Mirrors
//! `blitzkrieg_core`'s own `decimal.rs` so DTOs serialize identically on both
//! sides.

use rust_decimal::Decimal;
use serde::{Deserialize, Deserializer, Serializer};
use std::str::FromStr;

pub fn parse_str(raw: &str) -> Result<Decimal, rust_decimal::Error> {
    let trimmed = raw.trim();
    if trimmed.contains(['e', 'E']) {
        Decimal::from_scientific(trimmed)
    } else {
        Decimal::from_str_exact(trimmed)
    }
}

pub fn deserialize<'de, D>(d: D) -> Result<Decimal, D::Error>
where
    D: Deserializer<'de>,
{
    use serde::de::Error;
    let v = serde_json::Value::deserialize(d)?;
    match v {
        serde_json::Value::String(s) => parse_str(&s).map_err(Error::custom),
        serde_json::Value::Number(n) => parse_str(&n.to_string()).map_err(Error::custom),
        other => Err(Error::custom(format!(
            "expected number/string, got {other}"
        ))),
    }
}

pub fn serialize<S>(d: &Decimal, s: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    // Plain JSON number with finite precision; Node/zod sees a normal value.
    match f64::from_str(&d.to_string()) {
        Ok(f) if f.is_finite() => s.serialize_f64(f),
        _ => s.serialize_str(&d.to_string()),
    }
}

pub mod opt {
    use super::*;
    pub fn deserialize<'de, D>(d: D) -> Result<Option<Decimal>, D::Error>
    where
        D: Deserializer<'de>,
    {
        use serde::de::Error;
        let v = Option::<serde_json::Value>::deserialize(d)?;
        match v {
            None | Some(serde_json::Value::Null) => Ok(None),
            Some(serde_json::Value::String(s)) => parse_str(&s).map(Some).map_err(Error::custom),
            Some(serde_json::Value::Number(n)) => {
                parse_str(&n.to_string()).map(Some).map_err(Error::custom)
            }
            Some(other) => Err(Error::custom(format!(
                "expected number/string, got {other}"
            ))),
        }
    }
    pub fn serialize<S>(d: &Option<Decimal>, s: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match d {
            Some(v) => super::serialize(v, s),
            None => s.serialize_none(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::{Deserialize, Serialize};

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    struct Sample {
        #[serde(with = "super")]
        val: Decimal,
        #[serde(default, with = "super::opt")]
        opt_val: Option<Decimal>,
    }

    #[test]
    fn roundtrip_tiny_decimals_serialized_in_scientific_notation() {
        let cases = [
            "-0.00001",
            "0.0000052",
            "-0.000000000001",
            "0.0000999",
            "0",
            "-123.4567",
        ];
        let mut saw_scientific = false;
        for raw in cases {
            let d = Decimal::from_str_exact(raw).unwrap();
            let sample = Sample {
                val: d,
                opt_val: Some(d),
            };
            let json = serde_json::to_string(&sample).unwrap();
            if json.contains('e') || json.contains('E') {
                saw_scientific = true;
            }
            let decoded: Sample = serde_json::from_str(&json).unwrap();
            assert_eq!(decoded.val, d, "val mismatch for {raw} (json={json})");
            assert_eq!(
                decoded.opt_val,
                Some(d),
                "opt_val mismatch for {raw} (json={json})"
            );
        }
        assert!(
            saw_scientific,
            "expected at least one tiny decimal to serialize in scientific notation"
        );
    }

    #[test]
    fn deserialize_scientific_numbers_and_strings_and_null() {
        let decoded: Sample =
            serde_json::from_str(r#"{"val":-1e-5,"opt_val":" 2.5E-6 "}"#).unwrap();
        assert_eq!(decoded.val, Decimal::from_str_exact("-0.00001").unwrap());
        assert_eq!(
            decoded.opt_val,
            Some(Decimal::from_str_exact("0.0000025").unwrap())
        );

        let with_null: Sample = serde_json::from_str(r#"{"val":"1.5e2","opt_val":null}"#).unwrap();
        assert_eq!(with_null.val, Decimal::from_str_exact("150").unwrap());
        assert_eq!(with_null.opt_val, None);

        assert!(serde_json::from_str::<Sample>(r#"{"val":"not-a-number"}"#).is_err());
    }
}
