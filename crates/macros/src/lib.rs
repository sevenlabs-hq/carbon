//! Declarative helper macros for decoder authors.
//!
//! [`try_decode_instructions!`] expands to code that names `carbon_core`, so
//! the calling crate needs carbon-core as a dependency.
//!
//! # Components
//!
//! - [`try_decode_instructions!`] — match an instruction's data + accounts
//!   against a list of `(variant, type)` pairs and return the first hit.

#![no_std]

pub mod try_decode_ixs;
