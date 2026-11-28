//! Borsh helpers shared by Codama-generated decoder crates.
//!
//! # Components
//!
//! - [`extract_discriminator`] — splits raw bytes into `(discriminator,
//!   payload)`.
//! - [`ArrangeAccounts`] — turns the positional `&[AccountMeta]` of an
//!   instruction into a typed accounts struct.
//! - [`PrefixString`] / [`U64PrefixString`] — newtypes for `String`s serialized
//!   with a 32-bit length prefix (borsh's default) or a 64-bit one.

use std::{
    io::{Error, ErrorKind, Read, Result, Write},
    ops::Deref,
};

pub fn extract_discriminator(length: usize, data: &[u8]) -> Option<(&[u8], &[u8])> {
    if data.len() < length {
        return None;
    }

    Some((&data[..length], &data[length..]))
}

/// Turns the positional `&[AccountMeta]` of an instruction into a typed
/// accounts struct. Generated alongside instruction decoders; rarely
/// implemented by hand.
pub trait ArrangeAccounts {
    type ArrangedAccounts: Clone + Send + Sync + std::fmt::Debug;

    fn arrange_accounts(
        accounts: &[solana_instruction::AccountMeta],
    ) -> Option<Self::ArrangedAccounts>;
}

/// `String` newtype with a 32-bit borsh length prefix (matches the
/// default `String` layout but exposed as a distinct type so generated
/// decoders can opt in explicitly).
#[derive(serde::Serialize, serde::Deserialize, Default, PartialEq, Eq, Clone)]
pub struct PrefixString(pub String);

impl Deref for PrefixString {
    type Target = String;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl From<PrefixString> for String {
    fn from(val: PrefixString) -> Self {
        val.0
    }
}

impl std::fmt::Debug for PrefixString {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_fmt(format_args!("{:?}", self.0))
    }
}

impl crate::borsh::BorshDeserialize for PrefixString {
    #[inline]
    fn deserialize_reader<R: Read>(reader: &mut R) -> Result<Self> {
        // read the length of the String
        let mut buffer = vec![0u8; 4];
        reader.read_exact(&mut buffer)?;
        let length = u32::deserialize(&mut buffer.as_slice())?;
        let mut buffer = vec![0u8; length as usize];
        reader.read_exact(&mut buffer)?;

        Ok(Self(String::from_utf8(buffer).map_err(|_| {
            Error::new(ErrorKind::InvalidData, "invalid utf8")
        })?))
    }
}

impl crate::borsh::BorshSerialize for PrefixString {
    #[inline]
    fn serialize<W: Write>(&self, writer: &mut W) -> Result<()> {
        crate::borsh::BorshSerialize::serialize(&self.0, writer)
    }
}

/// `String` newtype with a 64-bit borsh length prefix. Used by programs
/// that serialise long strings outside `String`'s 4-byte default.
#[derive(serde::Serialize, Default, serde::Deserialize, PartialEq, Eq, Clone, Hash)]
pub struct U64PrefixString(pub String);

impl Deref for U64PrefixString {
    type Target = String;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl From<U64PrefixString> for String {
    fn from(val: U64PrefixString) -> Self {
        val.0
    }
}

impl std::fmt::Debug for U64PrefixString {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_fmt(format_args!("{:?}", self.0))
    }
}

impl crate::borsh::BorshDeserialize for U64PrefixString {
    #[inline]
    fn deserialize_reader<R: Read>(reader: &mut R) -> Result<Self> {
        // read the length of the String
        let mut buffer = vec![0u8; 8];
        reader.read_exact(&mut buffer)?;
        let length = u64::deserialize(&mut buffer.as_slice())?;
        let mut buffer = vec![0u8; length as usize];
        reader.read_exact(&mut buffer)?;

        Ok(Self(String::from_utf8(buffer).map_err(|_| {
            Error::new(ErrorKind::InvalidData, "invalid utf8")
        })?))
    }
}

impl crate::borsh::BorshSerialize for U64PrefixString {
    #[inline]
    fn serialize<W: Write>(&self, writer: &mut W) -> Result<()> {
        writer.write_all(&(self.0.len() as u64).to_le_bytes())?;
        writer.write_all(self.0.as_bytes())
    }
}
