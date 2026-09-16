//! Asset and account identity for Relay tracking.
//!
//! Identity is always `network + native asset / token identifier`. Assets are
//! never merged by symbol. Addresses are stored in one canonical form per VM:
//!
//! * EVM: 20 bytes, lowercase `0x`-prefixed hex (matches the Relay DB, which
//!   stores raw bytes and lowercases on the way out).
//! * SVM (Solana): 32 bytes, base58 with case preserved.

use borsh::{BorshDeserialize, BorshSerialize};
use serde::{de::Error as DeError, Deserialize, Deserializer, Serialize, Serializer};
use smol_str::SmolStr;
use std::{fmt, str::FromStr};

/// Numeric chain id as used by Relay (`currencies.chain_id`). Solana is
/// `792703809` in the Relay DB.
pub type ChainId = u64;

/// Relay's chain id for Solana mainnet.
pub const SOLANA_CHAIN_ID: ChainId = 792_703_809;

/// Wrapped SOL mint. Token accounts of this mint are backed 1:1 by lamports
/// held on the token account itself, so the wrapped amount and its backing
/// lamports must never both be counted as SOL holdings.
pub const WRAPPED_SOL_MINT: &str = "So11111111111111111111111111111111111111112";

/// Base58 text of 32 zero bytes: the Relay DB's Solana native-asset sentinel
/// (`SVM_NATIVE_CURRENCY`), which is also the System Program id.
pub const SVM_NATIVE_SENTINEL: &str = "11111111111111111111111111111111";

/// Relay DB EVM native-asset sentinel (`EVM_NATIVE_CURRENCY`).
pub const EVM_NATIVE_SENTINEL: &str = "0x0000000000000000000000000000000000000000";

#[derive(
    Clone,
    Copy,
    Debug,
    PartialEq,
    Eq,
    Hash,
    PartialOrd,
    Ord,
    Serialize,
    Deserialize,
    BorshSerialize,
    BorshDeserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum VmKind {
    Evm,
    Svm,
}

impl VmKind {
    /// Byte length of a canonical address on this VM.
    pub const fn address_len(self) -> usize {
        match self {
            Self::Evm => 20,
            Self::Svm => 32,
        }
    }
}

impl fmt::Display for VmKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Evm => f.write_str("evm"),
            Self::Svm => f.write_str("svm"),
        }
    }
}

impl FromStr for VmKind {
    type Err = AddressError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "evm" => Ok(Self::Evm),
            "svm" => Ok(Self::Svm),
            other => Err(AddressError::UnknownVm(other.to_string())),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error, Serialize, Deserialize)]
pub enum AddressError {
    #[error("empty address")]
    Empty,
    #[error("invalid hex address `{0}`")]
    InvalidHex(String),
    #[error("invalid base58 address `{0}`")]
    InvalidBase58(String),
    #[error("address `{address}` has {got} bytes, expected {expected}")]
    WrongLength {
        address: String,
        expected: usize,
        got: usize,
    },
    #[error("unknown vm `{0}`")]
    UnknownVm(String),
    #[error("cannot infer vm from `{0}`")]
    Ambiguous(String),
}

/// Canonical on-chain account or token address. See the module docs for the
/// per-VM canonical form. Construct through [`Address::evm`],
/// [`Address::svm`], [`Address::from_bytes`] or [`Address::parse`].
#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord, BorshSerialize, BorshDeserialize)]
pub struct Address {
    vm: VmKind,
    canonical: SmolStr,
}

impl Address {
    /// Parse an EVM address from `0x`-prefixed or bare hex of any case.
    pub fn evm(text: &str) -> Result<Self, AddressError> {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Err(AddressError::Empty);
        }
        let hex_part = trimmed
            .strip_prefix("0x")
            .or_else(|| trimmed.strip_prefix("0X"))
            .unwrap_or(trimmed);
        let bytes =
            hex::decode(hex_part).map_err(|_| AddressError::InvalidHex(text.to_string()))?;
        Self::from_bytes(VmKind::Evm, &bytes)
    }

    /// Parse a Solana address (base58, 32 bytes). Case is preserved.
    pub fn svm(text: &str) -> Result<Self, AddressError> {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Err(AddressError::Empty);
        }
        let bytes =
            base58::decode(trimmed).map_err(|_| AddressError::InvalidBase58(text.to_string()))?;
        if bytes.len() != VmKind::Svm.address_len() {
            return Err(AddressError::WrongLength {
                address: text.to_string(),
                expected: VmKind::Svm.address_len(),
                got: bytes.len(),
            });
        }
        // Re-encode so the canonical form is exactly the base58 of the bytes
        // (rejects leading-`1` padding games and keeps case as encoded).
        Ok(Self {
            vm: VmKind::Svm,
            canonical: base58::encode(&bytes).into(),
        })
    }

    /// Parse using the VM's text convention.
    pub fn parse(vm: VmKind, text: &str) -> Result<Self, AddressError> {
        match vm {
            VmKind::Evm => Self::evm(text),
            VmKind::Svm => Self::svm(text),
        }
    }

    /// Build from raw bytes (e.g. a Relay `BYTEA` column).
    pub fn from_bytes(vm: VmKind, bytes: &[u8]) -> Result<Self, AddressError> {
        let expected = vm.address_len();
        if bytes.len() != expected {
            return Err(AddressError::WrongLength {
                address: format!("0x{}", hex::encode(bytes)),
                expected,
                got: bytes.len(),
            });
        }
        let canonical = match vm {
            VmKind::Evm => format!("0x{}", hex::encode(bytes)),
            VmKind::Svm => base58::encode(bytes),
        };
        Ok(Self {
            vm,
            canonical: canonical.into(),
        })
    }

    /// Infer the VM from a *canonical* string produced by [`fmt::Display`]:
    /// `0x` + 40 hex chars is EVM, anything else is tried as base58 SVM.
    /// Only use this on strings this type produced (DB keys, API keys).
    pub fn infer(text: &str) -> Result<Self, AddressError> {
        let trimmed = text.trim();
        if trimmed.starts_with("0x") || trimmed.starts_with("0X") {
            return Self::evm(trimmed);
        }
        Self::svm(trimmed).map_err(|_| AddressError::Ambiguous(text.to_string()))
    }

    pub const fn vm(&self) -> VmKind {
        self.vm
    }

    pub fn as_str(&self) -> &str {
        self.canonical.as_str()
    }

    /// Raw bytes (20 for EVM, 32 for SVM).
    pub fn to_bytes(&self) -> Vec<u8> {
        match self.vm {
            VmKind::Evm => hex::decode(&self.canonical.as_str()[2..])
                .expect("canonical evm address is valid hex"),
            VmKind::Svm => {
                base58::decode(self.canonical.as_str()).expect("canonical svm address is valid")
            }
        }
    }

    /// True if every byte is zero (the Relay native-asset sentinel on both
    /// supported VMs).
    pub fn is_zero(&self) -> bool {
        self.to_bytes().iter().all(|b| *b == 0)
    }
}

impl fmt::Debug for Address {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.vm, self.canonical)
    }
}

impl fmt::Display for Address {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.canonical.as_str())
    }
}

impl Serialize for Address {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.canonical.as_str())
    }
}

impl<'de> Deserialize<'de> for Address {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = <String as Deserialize>::deserialize(deserializer)?;
        Self::infer(&s).map_err(DeError::custom)
    }
}

/// Wallets are plain addresses; the alias documents intent at call sites.
pub type WalletAddress = Address;

/// Native asset or a token contract / mint on a chain.
#[derive(
    Clone,
    Debug,
    PartialEq,
    Eq,
    Hash,
    PartialOrd,
    Ord,
    Serialize,
    Deserialize,
    BorshSerialize,
    BorshDeserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum AssetRef {
    Native,
    Token(Address),
}

impl AssetRef {
    /// Map a Relay DB address (raw `BYTEA`) to an asset reference. The
    /// all-zero address of the VM's length is the native sentinel
    /// (`0x000…000` for EVM, `1111…1111` for SVM).
    pub fn from_relay_bytes(vm: VmKind, bytes: &[u8]) -> Result<Self, AddressError> {
        let address = Address::from_bytes(vm, bytes)?;
        Ok(if address.is_zero() {
            Self::Native
        } else {
            Self::Token(address)
        })
    }

    /// Same as [`Self::from_relay_bytes`] but for text columns
    /// (`app_fee_claims.currency`, JSON payloads).
    pub fn from_relay_text(vm: VmKind, text: &str) -> Result<Self, AddressError> {
        let address = Address::parse(vm, text)?;
        Ok(if address.is_zero() {
            Self::Native
        } else {
            Self::Token(address)
        })
    }

    pub const fn is_native(&self) -> bool {
        matches!(self, Self::Native)
    }

    pub const fn token(&self) -> Option<&Address> {
        match self {
            Self::Native => None,
            Self::Token(address) => Some(address),
        }
    }
}

impl fmt::Display for AssetRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Native => f.write_str("native"),
            Self::Token(address) => fmt::Display::fmt(address, f),
        }
    }
}

/// Asset identity: `chain_id` + native/token reference.
///
/// Textual form (used as DB / API key): `<chain_id>:native` or
/// `<chain_id>:<canonical address>`.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, BorshSerialize, BorshDeserialize)]
pub struct AssetId {
    pub chain_id: ChainId,
    pub asset: AssetRef,
}

impl AssetId {
    pub const fn native(chain_id: ChainId) -> Self {
        Self {
            chain_id,
            asset: AssetRef::Native,
        }
    }

    pub const fn token(chain_id: ChainId, address: Address) -> Self {
        Self {
            chain_id,
            asset: AssetRef::Token(address),
        }
    }

    pub const fn is_native(&self) -> bool {
        self.asset.is_native()
    }

    /// VM of the token address, if this is a token. Native assets carry no
    /// address so the VM must come from chain configuration.
    pub const fn token_vm(&self) -> Option<VmKind> {
        match &self.asset {
            AssetRef::Native => None,
            AssetRef::Token(address) => Some(address.vm()),
        }
    }
}

impl fmt::Display for AssetId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.chain_id, self.asset)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AssetIdParseError {
    #[error("asset id `{0}` must look like `<chain_id>:<native|address>`")]
    Shape(String),
    #[error("invalid chain id in `{0}`")]
    ChainId(String),
    #[error(transparent)]
    Address(#[from] AddressError),
}

impl FromStr for AssetId {
    type Err = AssetIdParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let (chain, asset) = s
            .split_once(':')
            .ok_or_else(|| AssetIdParseError::Shape(s.to_string()))?;
        let chain_id: ChainId = chain
            .trim()
            .parse()
            .map_err(|_| AssetIdParseError::ChainId(s.to_string()))?;
        let asset = if asset.trim() == "native" {
            AssetRef::Native
        } else {
            AssetRef::Token(Address::infer(asset)?)
        };
        Ok(Self { chain_id, asset })
    }
}

impl Serialize for AssetId {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for AssetId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = <String as Deserialize>::deserialize(deserializer)?;
        Self::from_str(&s).map_err(DeError::custom)
    }
}

/// Minimal base58 (Bitcoin alphabet) codec. Kept in-crate so identity types
/// stay dependency-free and usable from wasm plugins.
pub mod base58 {
    const ALPHABET: &[u8; 58] = b"123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz";

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct InvalidBase58;

    fn digit(c: u8) -> Option<u8> {
        ALPHABET.iter().position(|a| *a == c).map(|p| p as u8)
    }

    pub fn encode(bytes: &[u8]) -> String {
        let zeros = bytes.iter().take_while(|b| **b == 0).count();
        // Base-256 -> base-58 long division.
        let mut digits: Vec<u8> = Vec::with_capacity(bytes.len() * 138 / 100 + 1);
        for &byte in &bytes[zeros..] {
            let mut carry = u32::from(byte);
            for d in &mut digits {
                carry += u32::from(*d) << 8;
                *d = (carry % 58) as u8;
                carry /= 58;
            }
            while carry > 0 {
                digits.push((carry % 58) as u8);
                carry /= 58;
            }
        }
        let mut out = String::with_capacity(zeros + digits.len());
        for _ in 0..zeros {
            out.push('1');
        }
        for d in digits.iter().rev() {
            out.push(ALPHABET[*d as usize] as char);
        }
        out
    }

    pub fn decode(text: &str) -> Result<Vec<u8>, InvalidBase58> {
        let bytes = text.as_bytes();
        let zeros = bytes.iter().take_while(|b| **b == b'1').count();
        let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
        for &c in &bytes[zeros..] {
            let mut carry = u32::from(digit(c).ok_or(InvalidBase58)?);
            for byte in &mut out {
                carry += u32::from(*byte) * 58;
                *byte = (carry & 0xff) as u8;
                carry >>= 8;
            }
            while carry > 0 {
                out.push((carry & 0xff) as u8);
                carry >>= 8;
            }
        }
        let mut result = vec![0u8; zeros];
        result.extend(out.iter().rev());
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const USDC_MAINNET: &str = "0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48";
    const USDC_SOLANA: &str = "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v";

    #[test]
    fn evm_addresses_are_lowercased_and_prefixed() {
        let a = Address::evm(USDC_MAINNET).unwrap();
        assert_eq!(a.as_str(), USDC_MAINNET.to_lowercase());
        let b = Address::evm(&USDC_MAINNET[2..]).unwrap();
        assert_eq!(a, b);
        assert_eq!(a.to_bytes().len(), 20);
        assert_eq!(Address::from_bytes(VmKind::Evm, &a.to_bytes()).unwrap(), a);
    }

    #[test]
    fn evm_rejects_wrong_length_or_bad_hex() {
        assert!(matches!(
            Address::evm("0x1234"),
            Err(AddressError::WrongLength { .. })
        ));
        assert!(matches!(
            Address::evm("0xzz0b86991c6218b36c1d19d4a2e9eb0ce3606eb4"),
            Err(AddressError::InvalidHex(_))
        ));
        assert_eq!(Address::evm("  "), Err(AddressError::Empty));
    }

    #[test]
    fn svm_addresses_preserve_case_and_round_trip() {
        let a = Address::svm(USDC_SOLANA).unwrap();
        assert_eq!(a.as_str(), USDC_SOLANA);
        assert_eq!(a.to_bytes().len(), 32);
        assert_eq!(Address::from_bytes(VmKind::Svm, &a.to_bytes()).unwrap(), a);
        // Lowercasing a base58 address is a different (invalid or other) key.
        assert_ne!(
            Address::svm(&USDC_SOLANA.to_lowercase()).ok(),
            Some(a),
            "case must not be normalized away"
        );
    }

    #[test]
    fn svm_rejects_invalid_alphabet_and_length() {
        assert!(matches!(
            Address::svm("0OIl"),
            Err(AddressError::InvalidBase58(_))
        ));
        assert!(matches!(
            Address::svm("3yZe7d"),
            Err(AddressError::WrongLength { .. })
        ));
    }

    #[test]
    fn native_sentinels_map_to_native() {
        assert_eq!(
            AssetRef::from_relay_bytes(VmKind::Evm, &[0u8; 20]).unwrap(),
            AssetRef::Native
        );
        assert_eq!(
            AssetRef::from_relay_bytes(VmKind::Svm, &[0u8; 32]).unwrap(),
            AssetRef::Native
        );
        assert_eq!(
            AssetRef::from_relay_text(VmKind::Evm, EVM_NATIVE_SENTINEL).unwrap(),
            AssetRef::Native
        );
        assert_eq!(
            AssetRef::from_relay_text(VmKind::Svm, SVM_NATIVE_SENTINEL).unwrap(),
            AssetRef::Native
        );
        // A 16-byte zero sentinel (hypevm) is not a supported encoding.
        assert!(AssetRef::from_relay_bytes(VmKind::Evm, &[0u8; 16]).is_err());
    }

    #[test]
    fn asset_id_text_round_trip() {
        let native = AssetId::native(1);
        assert_eq!(native.to_string(), "1:native");
        assert_eq!(native.to_string().parse::<AssetId>().unwrap(), native);

        let usdc = AssetId::token(1, Address::evm(USDC_MAINNET).unwrap());
        let text = usdc.to_string();
        assert_eq!(text, format!("1:{}", USDC_MAINNET.to_lowercase()));
        assert_eq!(text.parse::<AssetId>().unwrap(), usdc);

        let sol_usdc = AssetId::token(SOLANA_CHAIN_ID, Address::svm(USDC_SOLANA).unwrap());
        assert_eq!(sol_usdc.to_string().parse::<AssetId>().unwrap(), sol_usdc);

        assert!("1".parse::<AssetId>().is_err());
        assert!("x:native".parse::<AssetId>().is_err());
    }

    #[test]
    fn asset_id_serde_is_a_string() {
        let usdc = AssetId::token(1, Address::evm(USDC_MAINNET).unwrap());
        let json = serde_json::to_string(&usdc).unwrap();
        assert_eq!(json, format!("\"1:{}\"", USDC_MAINNET.to_lowercase()));
        let back: AssetId = serde_json::from_str(&json).unwrap();
        assert_eq!(back, usdc);
    }

    #[test]
    fn same_address_on_two_chains_is_two_assets() {
        let a = AssetId::token(1, Address::evm(USDC_MAINNET).unwrap());
        let b = AssetId::token(10, Address::evm(USDC_MAINNET).unwrap());
        assert_ne!(a, b);
    }

    #[test]
    fn base58_known_vectors() {
        assert_eq!(base58::encode(&[]), "");
        assert_eq!(base58::encode(&[0]), "1");
        assert_eq!(base58::encode(&[0, 0, 1]), "112");
        assert_eq!(base58::encode(b"hello"), "Cn8eVZg");
        assert_eq!(base58::decode("Cn8eVZg").unwrap(), b"hello");
        assert_eq!(base58::decode("112").unwrap(), vec![0, 0, 1]);
        assert_eq!(base58::encode(&[0u8; 32]), SVM_NATIVE_SENTINEL);
        assert_eq!(
            base58::decode(WRAPPED_SOL_MINT).unwrap().len(),
            32,
            "wrapped sol mint is a 32-byte key"
        );
        assert!(base58::decode("0").is_err());
    }
}
