// Copyright (c) MangoNet Labs Ltd.
// SPDX-License-Identifier: Apache-2.0

//! X1 hash-domain tags (ruling 1A: two domains coexist, each carries a domain tag).
//!
//! Ruling, as given: Keccak-256 is the historical compatibility domain (real legacy
//! wallet artifacts and official classical vectors); Blake2b-256 is the specification /
//! TS SDK golden-vector domain. Both carry their own domain tag and are never
//! regenerated into one another.
//!
//! Design constraints:
//! * **No digest value changes** -- [`HashDomain::LegacyKeccak256`] uses the same
//!   algorithm as the existing [`crate::crypto::DefaultHash`] (`fastcrypto::hash::Keccak256`)
//!   and is byte-identical for the same input; production derivation entry points only
//!   gain a tag, never a value change.
//! * **Existing formats stay intact** -- the serialization shape of existing protocol
//!   types (`MgoAddress` / `Signature` / `ObjectDigest`, ...) is untouched;
//!   [`DomainTaggedDigest`] is a new annotation-layer type that is written to no existing
//!   serialization shape; its own serde (BCS / JSON) round-trips the domain tag.
//! * **The two domains never contaminate each other** -- a domain tag is produced only
//!   together with a digest computed in that domain; cross-domain reads require an
//!   explicit conversion.

use fastcrypto::encoding::{Encoding, Hex};
use fastcrypto::hash::{Blake2b256, HashFunction, Keccak256};
use serde::{Deserialize, Serialize};
use std::fmt;

/// Domain tag of a 32-byte digest (X1 ruling 1A: two domains coexist).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum HashDomain {
    /// Historical compatibility domain (Keccak-256): the domain actually measured for
    /// real legacy wallet artifacts and official classical vectors; also the current
    /// value domain of every production derivation entry point (address derivation,
    /// intent-message digest, zk cache key).
    LegacyKeccak256,
    /// Specification / TS SDK golden-vector domain (Blake2b-256): the domain of the
    /// twelve golden assertions and the TS SDK vectors.
    SpecBlake2b256,
}

/// Domain tag constant for the current production derivation entry points
/// (address derivation / intent-message digest / zk cache key).
///
/// All derivation entry points currently sit in [`HashDomain::LegacyKeccak256`]
/// (consistent with `crypto.rs:83` `DefaultHash = Keccak256`); tagging changes no
/// digest value.
pub const DEFAULT_HASH_DOMAIN: HashDomain = HashDomain::LegacyKeccak256;

impl HashDomain {
    /// Domain tag string, for logs, tests and evidence labelling.
    pub const fn label(&self) -> &'static str {
        match self {
            HashDomain::LegacyKeccak256 => "legacy-keccak256",
            HashDomain::SpecBlake2b256 => "spec-blake2b-256",
        }
    }

    /// Compute a 32-byte digest inside this domain and return it with the domain tag.
    ///
    /// * [`HashDomain::LegacyKeccak256`]: `fastcrypto::hash::Keccak256`, the same type as
    ///   [`crate::crypto::DefaultHash`], byte-identical output for the same input.
    /// * [`HashDomain::SpecBlake2b256`]: `fastcrypto::hash::Blake2b256` (Blake2b-256).
    pub fn digest(&self, parts: &[&[u8]]) -> DomainTaggedDigest {
        match self {
            HashDomain::LegacyKeccak256 => {
                let mut hasher = Keccak256::default();
                for part in parts {
                    hasher.update(part);
                }
                DomainTaggedDigest {
                    domain: *self,
                    bytes: hasher.finalize().digest,
                }
            }
            HashDomain::SpecBlake2b256 => {
                let mut hasher = Blake2b256::default();
                for part in parts {
                    hasher.update(part);
                }
                DomainTaggedDigest {
                    domain: *self,
                    bytes: hasher.finalize().digest,
                }
            }
        }
    }
}

impl fmt::Display for HashDomain {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// A 32-byte digest carrying its domain tag (annotation-layer type).
///
/// Its serde shape is `{ domain, bytes }` and round-trips the tag (BCS / JSON).
/// It is **not** written to any existing protocol serialization path; doing so would be a
/// protocol behaviour change and requires version gating.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct DomainTaggedDigest {
    domain: HashDomain,
    bytes: [u8; 32],
}

impl DomainTaggedDigest {
    /// Wrap a set of digest bytes with the given domain tag.
    pub const fn new(domain: HashDomain, bytes: [u8; 32]) -> Self {
        Self { domain, bytes }
    }

    /// The domain tag.
    pub const fn domain(&self) -> HashDomain {
        self.domain
    }

    /// The digest bytes (borrowed).
    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.bytes
    }

    /// The digest bytes (by value). Existing type construction always goes through raw
    /// bytes; there is no implicit cross-domain move.
    pub const fn into_bytes(self) -> [u8; 32] {
        self.bytes
    }
}

impl From<DomainTaggedDigest> for [u8; 32] {
    fn from(value: DomainTaggedDigest) -> Self {
        value.bytes
    }
}

impl fmt::Display for DomainTaggedDigest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.domain.label(), Hex::encode(self.bytes))
    }
}

#[cfg(test)]
#[path = "unit_tests/hash_domain_tests.rs"]
mod hash_domain_tests;
