//! Strict unknown-field rejection for internally tagged serde configuration enums.

use serde::Deserialize;
use serde::de::{self, DeserializeOwned, Unexpected};

/// Deserialize an internally tagged map (`tag_key`) into `Raw` while rejecting
/// any field not listed by `fields_for_variant(tag_value)`.
///
/// Serde's built-in `#[serde(tag = "...")]` ignores `#[serde(deny_unknown_fields)]`.
/// Validating keys up front via [`de::Error::unknown_field`] works identically
/// across `serde_json` and `toml` and produces actionable error messages naming
/// both the unrecognized key and the expected fields (`#630` CFG-02).
pub fn deserialize_strict_tagged<'de, D, Raw>(
    deserializer: D,
    tag_key: &'static str,
    known_variants: &'static [&'static str],
    fields_for_variant: fn(&str) -> Option<&'static [&'static str]>,
) -> Result<Raw, D::Error>
where
    D: serde::Deserializer<'de>,
    Raw: DeserializeOwned,
{
    let val = serde_json::Value::deserialize(deserializer)?;
    let serde_json::Value::Object(map) = val else {
        return Err(de::Error::custom(format!(
            "expected a configuration map/table with `{tag_key}` tag"
        )));
    };

    let Some(tag_val) = map.get(tag_key) else {
        return Err(de::Error::missing_field(tag_key));
    };
    let Some(variant) = tag_val.as_str() else {
        return Err(de::Error::invalid_type(
            Unexpected::Other("non-string tag"),
            &"a string variant tag",
        ));
    };

    let Some(allowed_fields) = fields_for_variant(variant) else {
        return Err(de::Error::unknown_variant(variant, known_variants));
    };

    for key in map.keys() {
        if key != tag_key && !allowed_fields.contains(&key.as_str()) {
            return Err(de::Error::unknown_field(key, allowed_fields));
        }
    }

    serde_json::from_value(serde_json::Value::Object(map)).map_err(de::Error::custom)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, PartialEq, Deserialize)]
    #[serde(tag = "kind", rename_all = "snake_case")]
    enum SampleRaw {
        Unit,
        WithFields { alpha: u32, beta: Option<f64> },
    }

    fn sample_fields(v: &str) -> Option<&'static [&'static str]> {
        match v {
            "unit" => Some(&[]),
            "with_fields" => Some(&["alpha", "beta"]),
            _ => None,
        }
    }

    #[derive(Debug)]
    struct Sample(SampleRaw);

    impl<'de> Deserialize<'de> for Sample {
        fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
            deserialize_strict_tagged(d, "kind", &["unit", "with_fields"], sample_fields)
                .map(Sample)
        }
    }

    #[test]
    fn rejects_unknown_fields_in_json_and_toml_and_names_expected() {
        let ok: Sample =
            serde_json::from_str(r#"{"kind":"with_fields","alpha":3}"#).expect("valid JSON");
        assert_eq!(
            ok.0,
            SampleRaw::WithFields {
                alpha: 3,
                beta: None
            }
        );

        let err = serde_json::from_str::<Sample>(r#"{"kind":"with_fields","alpha":3,"betta":1.0}"#)
            .unwrap_err()
            .to_string();
        assert!(err.contains("unknown field `betta`"), "got: {err}");
        assert!(
            err.contains("`alpha`") && err.contains("`beta`"),
            "got: {err}"
        );

        let toml_err = toml::from_str::<Sample>("kind = \"unit\"\nextra = true\n")
            .unwrap_err()
            .to_string();
        assert!(
            toml_err.contains("unknown field `extra`"),
            "got: {toml_err}"
        );
    }
}
