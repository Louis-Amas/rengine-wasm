pub mod http;

pub fn init_logging() {
    _ = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::DEBUG)
        .try_init();
}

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

pub mod ts_milliseconds {
    use chrono::{DateTime, TimeZone, Utc};
    use serde::{self, de::Error as DeError, Deserialize, Deserializer, Serializer};

    pub fn serialize<S>(dt: &DateTime<Utc>, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_i64(dt.timestamp_millis())
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<DateTime<Utc>, D::Error>
    where
        D: Deserializer<'de>,
    {
        let millis = i64::deserialize(deserializer)?;
        Utc.timestamp_millis_opt(millis)
            .single()
            .ok_or_else(|| DeError::custom("invalid millis timestamp"))
    }
}

/// Serde helpers for `String` fields that should transparently resolve
/// `$ENV_VAR` references at deserialize time. A value of `"$FOO"` reads
/// the `FOO` env var; any other value is taken literally. This lets the
/// same config file work with secrets baked in (dev) or pulled from the
/// environment (prod).
pub mod env_string {
    use serde::{de::Error as DeError, Deserialize, Deserializer};
    use std::env;

    pub fn resolve(value: &str) -> Result<String, env::VarError> {
        if let Some(name) = value.strip_prefix('$') {
            env::var(name)
        } else {
            Ok(value.to_string())
        }
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<String, D::Error>
    where
        D: Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        resolve(&s).map_err(|e| DeError::custom(format!("env var `{s}` not set: {e}")))
    }

    pub mod option {
        use serde::{de::Error as DeError, Deserialize, Deserializer};

        pub fn deserialize<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
        where
            D: Deserializer<'de>,
        {
            let opt: Option<String> = Option::deserialize(deserializer)?;
            match opt {
                Some(s) => super::resolve(&s)
                    .map(Some)
                    .map_err(|e| DeError::custom(format!("env var `{s}` not set: {e}"))),
                None => Ok(None),
            }
        }
    }
}

pub mod as_base64 {
    use base64::{engine::general_purpose::STANDARD, Engine};
    use serde::{de::Error as DeError, Deserialize, Deserializer, Serializer};

    pub fn serialize<S>(bytes: &Vec<u8>, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let encoded = STANDARD.encode(bytes);
        serializer.serialize_str(&encoded)
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<Vec<u8>, D::Error>
    where
        D: Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        STANDARD.decode(s.as_bytes()).map_err(DeError::custom)
    }
}
