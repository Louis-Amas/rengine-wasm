use borsh::{BorshDeserialize, BorshSerialize};
use serde::{Deserialize, Serialize};
use smol_str::SmolStr;
use std::{
    borrow::{Borrow, Cow},
    convert::Infallible,
    fmt,
    ops::Deref,
    str::FromStr,
};

pub type SharedStr = SmolStr;

macro_rules! define_key_newtype {
    ($name:ident) => {
        #[derive(
            Default,
            Clone,
            Hash,
            Eq,
            PartialEq,
            PartialOrd,
            Ord,
            Serialize,
            Deserialize,
            BorshSerialize,
            BorshDeserialize,
        )]
        #[repr(transparent)]
        #[serde(transparent)]
        pub struct $name(SmolStr);

        impl $name {
            pub fn new(value: impl AsRef<str>) -> Self {
                Self(SmolStr::new(value))
            }

            pub const fn new_static(value: &'static str) -> Self {
                Self(SmolStr::new_static(value))
            }

            pub fn as_str(&self) -> &str {
                self.0.as_str()
            }

            pub fn into_inner(self) -> SmolStr {
                self.0
            }

            pub fn as_smol_str(&self) -> &SmolStr {
                &self.0
            }
        }

        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                fmt::Debug::fmt(&self.0, f)
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(self.0.as_str())
            }
        }

        impl Deref for $name {
            type Target = str;

            fn deref(&self) -> &Self::Target {
                self.0.as_str()
            }
        }

        impl AsRef<str> for $name {
            fn as_ref(&self) -> &str {
                self.0.as_str()
            }
        }

        impl Borrow<str> for $name {
            fn borrow(&self) -> &str {
                self.0.as_str()
            }
        }

        impl From<&str> for $name {
            fn from(value: &str) -> Self {
                Self(SmolStr::from(value))
            }
        }

        impl From<String> for $name {
            fn from(value: String) -> Self {
                Self(SmolStr::from(value))
            }
        }

        impl From<&String> for $name {
            fn from(value: &String) -> Self {
                Self(SmolStr::from(value.as_str()))
            }
        }

        impl From<SmolStr> for $name {
            fn from(value: SmolStr) -> Self {
                Self(value)
            }
        }

        impl From<Cow<'_, str>> for $name {
            fn from(value: Cow<'_, str>) -> Self {
                Self(SmolStr::from(value.as_ref()))
            }
        }

        impl From<$name> for SmolStr {
            fn from(value: $name) -> Self {
                value.0
            }
        }

        impl From<$name> for String {
            fn from(value: $name) -> Self {
                value.0.into()
            }
        }

        impl FromStr for $name {
            type Err = Infallible;

            fn from_str(s: &str) -> Result<Self, Self::Err> {
                Ok(Self(SmolStr::from(s)))
            }
        }

        impl PartialEq<str> for $name {
            fn eq(&self, other: &str) -> bool {
                self.0.as_str() == other
            }
        }

        impl PartialEq<&str> for $name {
            fn eq(&self, other: &&str) -> bool {
                self.0.as_str() == *other
            }
        }

        impl PartialEq<String> for $name {
            fn eq(&self, other: &String) -> bool {
                self.0.as_str() == other.as_str()
            }
        }

        impl PartialEq<SmolStr> for $name {
            fn eq(&self, other: &SmolStr) -> bool {
                self.0 == *other
            }
        }
    };
}

define_key_newtype!(IndicatorKey);
define_key_newtype!(StorageKey);
define_key_newtype!(Instrument);
define_key_newtype!(StrategyId);
define_key_newtype!(TransformerId);
define_key_newtype!(MultiCallId);
define_key_newtype!(ExecutionLock);
define_key_newtype!(Symbol);
define_key_newtype!(Venue);
define_key_newtype!(AccountId);
define_key_newtype!(ClientOrderId);
define_key_newtype!(ExternalOrderId);

pub type OrderId = i64;
pub type TradeId = i64;
