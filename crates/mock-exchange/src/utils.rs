use serde::{Deserialize, Deserializer, Serializer};
use std::{
    collections::HashSet,
    net::TcpListener,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex, OnceLock,
    },
};

pub mod ts_milliseconds {
    use chrono::{DateTime, TimeZone, Utc};
    use serde::{de, Deserialize, Deserializer, Serializer};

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
            .ok_or_else(|| de::Error::custom("invalid millis timestamp"))
    }
}

pub mod duration_serde {
    use serde::{de, Deserialize, Deserializer, Serializer};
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
        humantime::parse_duration(&s).map_err(de::Error::custom)
    }
}

static RESERVED_PORTS: OnceLock<Mutex<HashSet<u16>>> = OnceLock::new();

pub fn get_available_port() -> u16 {
    loop {
        let port = TcpListener::bind("127.0.0.1:0")
            .expect("Failed to bind to address")
            .local_addr()
            .expect("Failed to get local address")
            .port();

        let mut reserved = RESERVED_PORTS
            .get_or_init(|| Mutex::new(HashSet::new()))
            .lock()
            .expect("Poisoned mutex");

        if reserved.insert(port) {
            return port;
        }
    }
}

pub mod serde_atomic_u64 {
    use super::{AtomicU64, Arc, Deserialize, Deserializer, Ordering, Serializer};

    pub fn serialize<S>(val: &Arc<AtomicU64>, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let v = val.load(Ordering::SeqCst);
        serializer.serialize_u64(v)
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<Arc<AtomicU64>, D::Error>
    where
        D: Deserializer<'de>,
    {
        let v = u64::deserialize(deserializer)?;
        Ok(Arc::new(AtomicU64::new(v)))
    }
}
