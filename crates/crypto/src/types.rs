#![deny(missing_docs)]

use ethereum_types::H160;
use serde::Deserialize;
use serde::Serialize;
use sha2::Digest;
use sha2::Sha256;

use crate::error::CryptoError as Error;
use crate::error::Result;

/// 20-byte Ethereum-style public-key address (`H160`).
pub type PublicKeyAddress = H160;

/// Hex-encoded 160-bit (`20`-byte) truncated SHA-256 digest string.
#[derive(Deserialize, Serialize, Debug, Clone, Eq, PartialEq)]
pub struct HashStr(pub(crate) String);

impl HashStr {
    /// Create a hash string wrapper from an existing string value.
    pub fn new<T: Into<String>>(s: T) -> Self {
        HashStr(s.into())
    }

    /// Compute the 160-bit (`20`-byte) truncated SHA-256 digest of raw bytes and encode it as
    /// lowercase hex (`40` hex chars, matching Chord `Did` ring geometry, #1410).
    pub fn from_bytes(bytes: &[u8]) -> Self {
        let mut hasher = Sha256::new();
        hasher.update(bytes);
        let [prefix @ .., _, _, _, _, _, _, _, _, _, _, _, _]: [u8; 32] = hasher.finalize().into();
        HashStr(hex::encode(prefix))
    }

    /// Return the wrapped hash string.
    pub fn inner(&self) -> String {
        self.0.clone()
    }
}

impl<T> From<T> for HashStr
where T: Into<String>
{
    fn from(s: T) -> Self {
        let inputs = s.into();
        HashStr::from_bytes(inputs.as_bytes())
    }
}

/// Fixed-width compressed public-key representation (`[u8; SIZE]`).
///
/// Law (Format-Indexed Representation):
/// - Human-readable formats (`is_human_readable() == true`): Base58-check string (`base58_monero`).
/// - Binary formats (`is_human_readable() == false`): fixed `SIZE`-element byte tuple (`[u8; SIZE]`).
#[derive(PartialEq, Eq, Debug, Clone, Copy)]
pub struct PublicKey<const SIZE: usize>(pub [u8; SIZE]);

/// Serde visitor for deserializing [`PublicKey`] from Base58Check strings or fixed byte tuples.
struct PublicKeyVisitor<const SIZE: usize>;

impl<const SIZE: usize> Serialize for PublicKey<SIZE> {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where S: serde::ser::Serializer {
        if serializer.is_human_readable() {
            serializer.serialize_str(
                &base58_monero::encode_check(&self.0[..]).map_err(serde::ser::Error::custom)?,
            )
        } else {
            let mut tuple = serializer.serialize_tuple(SIZE)?;
            for byte in &self.0 {
                serde::ser::SerializeTuple::serialize_element(&mut tuple, byte)?;
            }
            serde::ser::SerializeTuple::end(tuple)
        }
    }
}

impl PublicKey<33> {
    /// trezor style b58
    pub fn try_from_b58t(value: &str) -> Result<PublicKey<33>> {
        let value: Vec<u8> =
            base58::FromBase58::from_base58(value).map_err(|_| Error::PublicKeyBadFormat)?;
        Self::from_u8(value.as_slice())
    }

    /// monero and bitcoin style b58
    pub fn try_from_b58m(value: &str) -> Result<PublicKey<33>> {
        let value: &[u8] =
            &crate::base58_check::decode(value).map_err(|_| Error::PublicKeyBadFormat)?;
        Self::from_u8(value)
    }

    /// Build a 33-byte key from its 32-, 33- or 64-byte external form.
    ///
    /// ```text
    /// 32 bytes  k        ↦ 0x00 ‖ k              an Ed25519 verifying key
    /// 33 bytes  t ‖ x    ↦ t ‖ x                 already in the 33-byte form
    /// 64 bytes  x ‖ y    ↦ (0x02 | y mod 2) ‖ x  SEC1 §2.3.3 point compression
    /// ```
    ///
    /// The prefix `0x00` is the Ed25519 embedding (`From<ed25519_dalek::VerifyingKey>`), not a
    /// curve point with an unknown y-parity: no SEC1 decoder accepts it. For `x ‖ y` on
    /// secp256k1 or P-256 the result equals the library's `to_sec1_point(true)`, so it decodes to
    /// `(x, y)` in any SEC1 consumer.
    pub fn from_u8(value: &[u8]) -> Result<PublicKey<33>> {
        let (tag, x): (u8, &[u8]) = match value.len() {
            32 => (ED25519_TAG, value),
            33 => value
                .split_first()
                .map(|(tag, x)| (*tag, x))
                .ok_or(Error::PublicKeyBadFormat)?,
            64 => {
                let (x, y) = value
                    .split_at_checked(32)
                    .ok_or(Error::PublicKeyBadFormat)?;
                let y_last = y.last().copied().ok_or(Error::PublicKeyBadFormat)?;
                (sec1_compressed_tag(y_last), x)
            }
            _ => return Err(Error::PublicKeyBadFormat),
        };
        let x: [u8; 32] = x.try_into().map_err(|_| Error::PublicKeyBadFormat)?;
        let mut data = [0u8; 33];
        data.iter_mut()
            .zip(std::iter::once(tag).chain(x))
            .for_each(|(slot, byte)| *slot = byte);
        Ok(PublicKey(data))
    }

    /// convert pubkey to base58_string
    pub fn to_base58_string(&self) -> Result<String> {
        Ok(base58::ToBase58::to_base58(&self.0[..]))
    }

    /// convert public_key from hex string
    pub fn from_hex_string(value: &str) -> Result<PublicKey<33>> {
        let v = hex::decode(value)?;
        Self::from_u8(v.as_slice())
    }
}

/// The prefix of the Ed25519 embedding `0x00 ‖ k`: no 33-byte SEC1 encoding starts with it, as
/// the SEC1 identity `0x00` is a single byte.
const ED25519_TAG: u8 = 0x00;

/// The SEC1 §2.3.3 tag of a compressed point whose y-coordinate is even.
const SEC1_TAG_EVEN_Y: u8 = 0x02;

/// The SEC1 §2.3.3 tag of a compressed point whose y-coordinate ends in the byte `y_last`:
/// `0x02` for an even `y`, `0x03` for an odd one (pure).
const fn sec1_compressed_tag(y_last: u8) -> u8 {
    SEC1_TAG_EVEN_Y | (y_last & 1)
}

impl<const SIZE: usize> PublicKey<SIZE> {
    /// Build a public key from exactly `SIZE` bytes.
    pub fn from_exact_u8(value: &[u8]) -> Result<PublicKey<SIZE>> {
        let data: [u8; SIZE] = value.try_into().map_err(|_| Error::PublicKeyBadFormat)?;
        Ok(PublicKey(data))
    }
}

impl<'de, const SIZE: usize> serde::de::Visitor<'de> for PublicKeyVisitor<SIZE> {
    type Value = PublicKey<SIZE>;

    fn expecting(&self, formatter: &mut core::fmt::Formatter) -> core::fmt::Result {
        write!(
            formatter,
            "a base58-check public key or {SIZE} canonical public-key bytes"
        )
    }

    fn visit_str<E>(self, value: &str) -> std::result::Result<Self::Value, E>
    where E: serde::de::Error {
        let value =
            crate::base58_check::decode(value).map_err(|_| E::custom(Error::PublicKeyBadFormat))?;
        if SIZE == 33 {
            let key = PublicKey::<33>::from_u8(&value).map_err(E::custom)?;
            return PublicKey::from_exact_u8(&key.0).map_err(E::custom);
        }
        PublicKey::from_exact_u8(&value).map_err(E::custom)
    }

    fn visit_bytes<E>(self, value: &[u8]) -> std::result::Result<Self::Value, E>
    where E: serde::de::Error {
        PublicKey::from_exact_u8(value).map_err(E::custom)
    }

    fn visit_seq<A>(self, mut seq: A) -> std::result::Result<Self::Value, A::Error>
    where A: serde::de::SeqAccess<'de> {
        let mut data = [0u8; SIZE];
        for (index, slot) in data.iter_mut().enumerate() {
            *slot = seq
                .next_element()?
                .ok_or_else(|| serde::de::Error::invalid_length(index, &self))?;
        }
        Ok(PublicKey(data))
    }
}

impl<'de, const SIZE: usize> Deserialize<'de> for PublicKey<SIZE> {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where D: serde::de::Deserializer<'de> {
        if deserializer.is_human_readable() {
            deserializer.deserialize_str(PublicKeyVisitor)
        } else {
            deserializer.deserialize_tuple(SIZE, PublicKeyVisitor)
        }
    }
}

/// Heap-allocated fixed-width public-key representation (`Box<[u8; SIZE]>`) for wide
/// post-quantum keys (`ML-DSA-44`, `ML-KEM-768`).
///
/// Law (Format-Indexed Heap Representation):
/// - Stack footprint is a single pointer (`size_of::<usize>()`), avoiding `1 MiB` `wasm32` stack
///   frames and accidental implicit `Copy` duplication.
/// - Human-readable formats (`is_human_readable() == true`): Base58-check string (`base58_monero`).
/// - Binary formats (`is_human_readable() == false`): length-checked byte slice (`serialize_bytes`
///   / `deserialize_bytes` of exact length `SIZE`), traced as `BYTES` by `serde-reflection`.
#[derive(PartialEq, Eq, Debug, Clone)]
pub struct BoxedPublicKey<const SIZE: usize>(Box<[u8; SIZE]>);

/// Serde visitor for deserializing [`BoxedPublicKey`] from Base58Check strings or byte slices.
struct BoxedPublicKeyVisitor<const SIZE: usize>;

impl<const SIZE: usize> BoxedPublicKey<SIZE> {
    /// Wrap a heap-allocated fixed-size byte array.
    pub const fn from_boxed(bytes: Box<[u8; SIZE]>) -> Self {
        Self(bytes)
    }

    /// Copy `SIZE` exact public-key bytes onto the heap without staging a `[u8; SIZE]` array on
    /// the caller's stack frame.
    pub fn from_exact_u8(value: &[u8]) -> Result<Self> {
        if value.len() != SIZE {
            return Err(Error::PublicKeyBadFormat);
        }
        let boxed_slice: Box<[u8]> = value.to_vec().into_boxed_slice();
        let boxed_array: Box<[u8; SIZE]> = boxed_slice
            .try_into()
            .map_err(|_| Error::PublicKeyBadFormat)?;
        Ok(Self(boxed_array))
    }

    /// Borrow the canonical `SIZE`-byte slice.
    pub fn as_bytes(&self) -> &[u8; SIZE] {
        &self.0
    }

    /// Encode this public key as Base58-check (`base58_monero`).
    pub fn to_base58_check(&self) -> Result<String> {
        base58_monero::encode_check(self.0.as_slice()).map_err(|_| Error::Encode)
    }
}

impl<const SIZE: usize> Serialize for BoxedPublicKey<SIZE> {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where S: serde::ser::Serializer {
        if serializer.is_human_readable() {
            let encoded = base58_monero::encode_check(self.0.as_slice())
                .map_err(serde::ser::Error::custom)?;
            serializer.serialize_str(&encoded)
        } else {
            serializer.serialize_bytes(self.0.as_slice())
        }
    }
}

impl<'de, const SIZE: usize> serde::de::Visitor<'de> for BoxedPublicKeyVisitor<SIZE> {
    type Value = BoxedPublicKey<SIZE>;

    fn expecting(&self, formatter: &mut core::fmt::Formatter) -> core::fmt::Result {
        write!(
            formatter,
            "a base58-check public key or {SIZE} canonical public-key bytes"
        )
    }

    fn visit_str<E>(self, value: &str) -> std::result::Result<Self::Value, E>
    where E: serde::de::Error {
        let raw =
            crate::base58_check::decode(value).map_err(|_| E::custom(Error::PublicKeyBadFormat))?;
        BoxedPublicKey::from_exact_u8(&raw).map_err(E::custom)
    }

    fn visit_bytes<E>(self, value: &[u8]) -> std::result::Result<Self::Value, E>
    where E: serde::de::Error {
        BoxedPublicKey::from_exact_u8(value).map_err(E::custom)
    }

    fn visit_byte_buf<E>(self, value: Vec<u8>) -> std::result::Result<Self::Value, E>
    where E: serde::de::Error {
        if value.len() != SIZE {
            return Err(E::custom(Error::PublicKeyBadFormat));
        }
        let boxed: Box<[u8; SIZE]> = value
            .into_boxed_slice()
            .try_into()
            .map_err(|_| E::custom(Error::PublicKeyBadFormat))?;
        Ok(BoxedPublicKey(boxed))
    }

    fn visit_seq<A>(self, mut seq: A) -> std::result::Result<Self::Value, A::Error>
    where A: serde::de::SeqAccess<'de> {
        let mut bytes = Vec::with_capacity(SIZE);
        for index in 0..SIZE {
            let byte: u8 = seq
                .next_element()?
                .ok_or_else(|| serde::de::Error::invalid_length(index, &self))?;
            bytes.push(byte);
        }
        if seq.next_element::<serde::de::IgnoredAny>()?.is_some() {
            return Err(serde::de::Error::invalid_length(SIZE + 1, &self));
        }
        let boxed: Box<[u8; SIZE]> = bytes
            .into_boxed_slice()
            .try_into()
            .map_err(|_| serde::de::Error::custom(Error::PublicKeyBadFormat))?;
        Ok(BoxedPublicKey(boxed))
    }
}

impl<'de, const SIZE: usize> Deserialize<'de> for BoxedPublicKey<SIZE> {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where D: serde::de::Deserializer<'de> {
        if deserializer.is_human_readable() {
            deserializer.deserialize_str(BoxedPublicKeyVisitor)
        } else {
            deserializer.deserialize_bytes(BoxedPublicKeyVisitor)
        }
    }
}
