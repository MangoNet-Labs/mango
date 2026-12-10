// Copyright (c) MangoNet Labs Ltd.
// SPDX-License-Identifier: Apache-2.0

use crate::base_types::MgoAddress;
use crate::committee::EpochId;
use crate::crypto::DefaultHash;
use crate::error::{MgoError, MgoResult};
use crate::signature::{AuthenticatorTrait, VerifyParams};
use fastcrypto::error::FastCryptoError;
use fastcrypto::hash::HashFunction;
use fastcrypto::traits::ToFromBytes;
use fips204::ml_dsa_65;
use fips204::traits::{KeyGen, SerDes, Signer, Verifier};
use schemars::JsonSchema;
use serde::Serialize;
use shared_crypto::intent::IntentMessage;
use std::fmt;

pub const MLDSA65_FLAG: u8 = 0x07;
pub const MLDSA65_PUBLIC_KEY_LENGTH: usize = ml_dsa_65::PK_LEN;
pub const MLDSA65_SIGNATURE_LENGTH: usize = ml_dsa_65::SIG_LEN;
pub const MLDSA65_AUTHENTICATOR_LENGTH: usize =
    1 + MLDSA65_SIGNATURE_LENGTH + MLDSA65_PUBLIC_KEY_LENGTH;
pub const MLDSA65_CONTEXT: &[u8] = b"Mango-MLDSA65-Transaction-v0";

pub struct Mldsa65KeyPair {
    private_key: ml_dsa_65::PrivateKey,
    public_key: [u8; MLDSA65_PUBLIC_KEY_LENGTH],
}

impl Mldsa65KeyPair {
    pub fn from_seed(seed: &[u8; 32]) -> Self {
        let (public_key, private_key) = ml_dsa_65::KG::keygen_from_seed(seed);
        Self {
            private_key,
            public_key: public_key.into_bytes(),
        }
    }

    pub fn address(&self) -> MgoAddress {
        address_from_public_key(&self.public_key)
    }

    pub fn public_key_bytes(&self) -> &[u8; MLDSA65_PUBLIC_KEY_LENGTH] {
        &self.public_key
    }

    pub fn sign_secure<T: Serialize>(
        &self,
        value: &IntentMessage<T>,
    ) -> MgoResult<Mldsa65Authenticator> {
        let signature = self
            .private_key
            .try_sign(&intent_digest(value)?, MLDSA65_CONTEXT)
            .map_err(|_| invalid_signature("ML-DSA-65 signing failed"))?;
        Mldsa65Authenticator::from_parts(&self.public_key, &signature)
            .map_err(|_| invalid_signature("ML-DSA-65 serialization failed"))
    }
}

#[derive(Clone, PartialEq, Eq, Hash, JsonSchema)]
pub struct Mldsa65Authenticator {
    #[schemars(with = "String")]
    bytes: Vec<u8>,
}

impl Mldsa65Authenticator {
    pub fn from_parts(public_key: &[u8], signature: &[u8]) -> Result<Self, FastCryptoError> {
        if public_key.len() != MLDSA65_PUBLIC_KEY_LENGTH
            || signature.len() != MLDSA65_SIGNATURE_LENGTH
        {
            return Err(FastCryptoError::InvalidInput);
        }
        let mut bytes = Vec::with_capacity(MLDSA65_AUTHENTICATOR_LENGTH);
        bytes.push(MLDSA65_FLAG);
        bytes.extend_from_slice(signature);
        bytes.extend_from_slice(public_key);
        Ok(Self { bytes })
    }

    pub fn address(&self) -> MgoAddress {
        address_from_public_key(self.public_key_bytes())
    }

    pub fn public_key_bytes(&self) -> &[u8] {
        &self.bytes[1 + MLDSA65_SIGNATURE_LENGTH..]
    }

    pub fn signature_bytes(&self) -> &[u8] {
        &self.bytes[1..1 + MLDSA65_SIGNATURE_LENGTH]
    }
}

impl fmt::Debug for Mldsa65Authenticator {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Mldsa65Authenticator")
            .field("address", &self.address())
            .field("serialized_length", &self.bytes.len())
            .finish()
    }
}

impl ToFromBytes for Mldsa65Authenticator {
    fn from_bytes(bytes: &[u8]) -> Result<Self, FastCryptoError> {
        if bytes.len() != MLDSA65_AUTHENTICATOR_LENGTH || bytes.first() != Some(&MLDSA65_FLAG) {
            return Err(FastCryptoError::InvalidInput);
        }
        Ok(Self {
            bytes: bytes.to_vec(),
        })
    }
}

impl AsRef<[u8]> for Mldsa65Authenticator {
    fn as_ref(&self) -> &[u8] {
        &self.bytes
    }
}

impl AuthenticatorTrait for Mldsa65Authenticator {
    fn verify_user_authenticator_epoch(&self, _: EpochId) -> MgoResult {
        Ok(())
    }

    fn verify_uncached_checks<T: Serialize>(
        &self,
        _: &IntentMessage<T>,
        author: MgoAddress,
        params: &VerifyParams,
    ) -> MgoResult {
        if !params.allow_mldsa65 {
            return Err(MgoError::UnsupportedFeatureError {
                error: "ML-DSA-65 is restricted to the local experimental protocol".to_owned(),
            });
        }
        if author != self.address() {
            return Err(MgoError::InvalidAddress);
        }
        Ok(())
    }

    fn verify_claims<T: Serialize>(
        &self,
        value: &IntentMessage<T>,
        author: MgoAddress,
        params: &VerifyParams,
    ) -> MgoResult {
        self.verify_uncached_checks(value, author, params)?;
        let public_key = ml_dsa_65::PublicKey::try_from_bytes(
            self.public_key_bytes()
                .try_into()
                .map_err(|_| invalid_signature("Invalid ML-DSA-65 public key length"))?,
        )
        .map_err(|_| invalid_signature("Invalid ML-DSA-65 public key"))?;
        let signature = self
            .signature_bytes()
            .try_into()
            .map_err(|_| invalid_signature("Invalid ML-DSA-65 signature length"))?;
        if !public_key.verify(&intent_digest(value)?, signature, MLDSA65_CONTEXT) {
            return Err(invalid_signature("Invalid ML-DSA-65 signature"));
        }
        Ok(())
    }
}

fn address_from_public_key(public_key: &[u8]) -> MgoAddress {
    let mut hash = DefaultHash::default();
    hash.update([MLDSA65_FLAG]);
    hash.update(public_key);
    MgoAddress::from(move_core_types::account_address::AccountAddress::new(
        hash.finalize().digest,
    ))
}

fn intent_digest<T: Serialize>(value: &IntentMessage<T>) -> MgoResult<[u8; 32]> {
    let bytes = bcs::to_bytes(value).map_err(|error| MgoError::TransactionSerializationError {
        error: error.to_string(),
    })?;
    Ok(DefaultHash::digest(bytes).digest)
}

fn invalid_signature(error: &str) -> MgoError {
    MgoError::InvalidSignature {
        error: error.to_owned(),
    }
}

#[cfg(test)]
#[path = "unit_tests/mldsa65_authenticator_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "unit_tests/mldsa65_standard_vectors_tests.rs"]
mod standard_vectors_tests;
