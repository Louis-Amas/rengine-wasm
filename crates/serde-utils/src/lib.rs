//! WASM-safe serde adapters. Kept dependency-light (humantime + serde only)
//! so this crate can be pulled into WASM cdylib strategies/transformers and
//! into `rengine-types`, which can't depend on `rengine-utils` due to a
//! workspace cycle through `rengine-metrics`.

/// Humantime serde adapter for `std::time::Duration`.
///
/// Use as `#[serde(with = "rengine_serde_utils::duration_serde")]` on a
/// `Duration` field. TOML/JSON sees strings like `"2s"`, `"500ms"`, `"1m30s"`.
pub mod duration_serde {
    use serde::{de::Error as DeError, Deserialize, Deserializer, Serializer};
    use std::time::Duration;

    pub fn serialize<S>(duration: &Duration, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let s = humantime::format_duration(*duration).to_string();
        serializer.serialize_str(&s)
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<Duration, D::Error>
    where
        D: Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        humantime::parse_duration(&s).map_err(DeError::custom)
    }
}

/// Humantime serde adapter for `Option<Duration>`.
///
/// Use as `#[serde(default, with = "rengine_serde_utils::option_duration_serde")]`
/// on an `Option<Duration>` field. Missing/null deserialize to `None`; present
/// strings are parsed via humantime.
pub mod option_duration_serde {
    use serde::{de::Error as DeError, Deserialize, Deserializer, Serializer};
    use std::time::Duration;

    pub fn serialize<S>(duration: &Option<Duration>, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match duration {
            Some(d) => {
                let s = humantime::format_duration(*d).to_string();
                serializer.serialize_some(&s)
            }
            None => serializer.serialize_none(),
        }
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<Option<Duration>, D::Error>
    where
        D: Deserializer<'de>,
    {
        let s: Option<String> = Option::deserialize(deserializer)?;
        s.map(|s| humantime::parse_duration(&s).map_err(DeError::custom))
            .transpose()
    }
}
