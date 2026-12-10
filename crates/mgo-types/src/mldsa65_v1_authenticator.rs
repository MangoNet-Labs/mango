// Copyright (c) MangoNet Labs Ltd.
// SPDX-License-Identifier: Apache-2.0

//! Local implementation of the RFC 002 draft self-funded transaction profile.

use crate::base_types::MgoAddress;
use crate::committee::EpochId;
use crate::crypto::DefaultHash;
use crate::digests::ChainIdentifier;
use crate::error::{MgoError, MgoResult};
use crate::signature::{AuthenticatorTrait, VerifyParams};
use crate::transaction::{
    TransactionData, TransactionDataAPI, TransactionKind, VersionedProtocolMessage,
};
use fastcrypto::{error::FastCryptoError, hash::HashFunction, traits::ToFromBytes};
use fips204::ml_dsa_65;
use fips204::traits::{KeyGen, SerDes, Signer, Verifier};
use schemars::JsonSchema;
use serde::Serialize;
use shared_crypto::intent::{Intent, IntentMessage};
use std::fmt;

/// Local runtime discriminator. Formal allocation is still pending.
pub const MLDSA65_V1_FLAG: u8 = 0xf1;
const PROFILE_VERSION: u8 = 0x01;
const SELF_FUNDED_ROLE: u8 = 0x00;
const ADDRESS_DOMAIN: &[u8] = b"Mango-Account-MLDSA65-Address-v1\0";
const SIGNING_CONTEXT: &[u8] = b"Mango-Account-MLDSA65-Transaction-v1";
const AUTH_HEADER: [u8; 2] = [MLDSA65_V1_FLAG, PROFILE_VERSION];
// The preview bounds its independent signing/verification API at the local
// protocol's transaction ceiling. Admission also bounds the full envelope.
const MAX_INTENT_BYTES: usize = 128 * 1024;
pub const MLDSA65_V1_AUTHENTICATOR_LENGTH: usize =
    AUTH_HEADER.len() + ml_dsa_65::SIG_LEN + ml_dsa_65::PK_LEN;

pub struct Mldsa65V1KeyPair {
    private_key: ml_dsa_65::PrivateKey,
    public_key: [u8; ml_dsa_65::PK_LEN],
}

impl Mldsa65V1KeyPair {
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

    pub fn public_key_bytes(&self) -> &[u8; ml_dsa_65::PK_LEN] {
        &self.public_key
    }

    /// Sign a complete self-funded transaction for the selected full genesis identity.
    pub fn sign_transaction(
        &self,
        chain: &ChainIdentifier,
        tx: &TransactionData,
    ) -> MgoResult<Mldsa65V1Authenticator> {
        check_transaction(tx, self.address())?;
        let intent = encode_intent(&IntentMessage::new(Intent::mgo_transaction(), tx))?;
        let signature = self
            .private_key
            .try_sign(&frame_message(chain, &intent)?, SIGNING_CONTEXT)
            .map_err(|_| invalid_signature("ML-DSA-65 V1 signing failed"))?;
        Mldsa65V1Authenticator::from_parts(&self.public_key, &signature)
            .map_err(|_| invalid_signature("ML-DSA-65 V1 serialization failed"))
    }
}

#[derive(Clone, PartialEq, Eq, Hash, JsonSchema)]
pub struct Mldsa65V1Authenticator {
    #[schemars(with = "String")]
    bytes: Vec<u8>,
}

impl Mldsa65V1Authenticator {
    pub fn from_parts(public_key: &[u8], signature: &[u8]) -> Result<Self, FastCryptoError> {
        if public_key.len() != ml_dsa_65::PK_LEN || signature.len() != ml_dsa_65::SIG_LEN {
            return Err(FastCryptoError::InvalidInput);
        }
        let mut bytes = Vec::with_capacity(MLDSA65_V1_AUTHENTICATOR_LENGTH);
        bytes.extend_from_slice(&AUTH_HEADER);
        bytes.extend_from_slice(signature);
        bytes.extend_from_slice(public_key);
        Ok(Self { bytes })
    }

    pub fn address(&self) -> MgoAddress {
        address_from_public_key(self.public_key_bytes())
    }

    pub fn public_key_bytes(&self) -> &[u8] {
        &self.bytes[AUTH_HEADER.len() + ml_dsa_65::SIG_LEN..]
    }

    pub fn signature_bytes(&self) -> &[u8] {
        &self.bytes[AUTH_HEADER.len()..AUTH_HEADER.len() + ml_dsa_65::SIG_LEN]
    }
}

impl fmt::Debug for Mldsa65V1Authenticator {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Mldsa65V1Authenticator")
            .field("address", &self.address())
            .field("serialized_length", &self.bytes.len())
            .finish()
    }
}

impl ToFromBytes for Mldsa65V1Authenticator {
    fn from_bytes(bytes: &[u8]) -> Result<Self, FastCryptoError> {
        if bytes.len() != MLDSA65_V1_AUTHENTICATOR_LENGTH || !bytes.starts_with(&AUTH_HEADER) {
            return Err(FastCryptoError::InvalidInput);
        }
        Ok(Self {
            bytes: bytes.to_vec(),
        })
    }
}

impl AsRef<[u8]> for Mldsa65V1Authenticator {
    fn as_ref(&self) -> &[u8] {
        &self.bytes
    }
}

impl AuthenticatorTrait for Mldsa65V1Authenticator {
    fn verify_user_authenticator_epoch(&self, _: EpochId) -> MgoResult {
        // The epoch store selects the policy. Transaction expiration is signed.
        Ok(())
    }

    fn verify_uncached_checks<T: Serialize>(
        &self,
        value: &IntentMessage<T>,
        author: MgoAddress,
        params: &VerifyParams,
    ) -> MgoResult {
        if params.mldsa65_v1_chain.is_none() {
            return Err(MgoError::UnsupportedFeatureError {
                error: "ML-DSA-65 V1 authentication is disabled for this verification context"
                    .to_owned(),
            });
        }
        if value.intent != Intent::mgo_transaction() {
            return Err(invalid_signature(
                "ML-DSA-65 V1 requires a transaction intent",
            ));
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
        let chain = params.mldsa65_v1_chain.as_ref().ok_or_else(|| {
            invalid_signature("ML-DSA-65 V1 requires a trusted full genesis identity")
        })?;

        // The trait accepts arbitrary serializable values. This profile commits
        // only to bytes which decode and re-encode as a canonical transaction.
        let intent = encode_intent(value)?;
        let typed: IntentMessage<TransactionData> = bcs::from_bytes(&intent)
            .map_err(|_| invalid_signature("Invalid ML-DSA-65 V1 transaction intent"))?;
        if encode_intent(&typed)? != intent {
            return Err(invalid_signature(
                "Non-canonical ML-DSA-65 V1 transaction intent",
            ));
        }
        check_transaction(&typed.value, author)?;

        let public_key = ml_dsa_65::PublicKey::try_from_bytes(
            self.public_key_bytes()
                .try_into()
                .map_err(|_| invalid_signature("Invalid ML-DSA-65 V1 public key length"))?,
        )
        .map_err(|_| invalid_signature("Invalid ML-DSA-65 V1 public key"))?;
        let signature = self
            .signature_bytes()
            .try_into()
            .map_err(|_| invalid_signature("Invalid ML-DSA-65 V1 signature length"))?;
        if !public_key.verify(&frame_message(chain, &intent)?, signature, SIGNING_CONTEXT) {
            return Err(invalid_signature("Invalid ML-DSA-65 V1 signature"));
        }
        Ok(())
    }
}

fn check_transaction(tx: &TransactionData, author: MgoAddress) -> MgoResult {
    if tx.message_version() != Some(1)
        || !matches!(tx.kind(), TransactionKind::ProgrammableTransaction(_))
    {
        return Err(invalid_signature(
            "ML-DSA-65 V1 requires programmable transaction data V1",
        ));
    }
    if tx.sender() != author || tx.gas_owner() != author {
        return Err(MgoError::InvalidAddress);
    }
    Ok(())
}

fn address_from_public_key(public_key: &[u8]) -> MgoAddress {
    let mut hash = DefaultHash::default();
    hash.update(ADDRESS_DOMAIN);
    hash.update(public_key);
    MgoAddress::from(move_core_types::account_address::AccountAddress::new(
        hash.finalize().digest,
    ))
}

fn encode_intent<T: Serialize>(value: &IntentMessage<T>) -> MgoResult<Vec<u8>> {
    let size =
        bcs::serialized_size(value).map_err(|error| MgoError::TransactionSerializationError {
            error: error.to_string(),
        })?;
    if size > MAX_INTENT_BYTES {
        return Err(invalid_signature(
            "ML-DSA-65 V1 transaction intent exceeds the local size limit",
        ));
    }
    bcs::to_bytes(value).map_err(|error| MgoError::TransactionSerializationError {
        error: error.to_string(),
    })
}

fn frame_message(chain: &ChainIdentifier, intent: &[u8]) -> MgoResult<Vec<u8>> {
    let intent_len = u32::try_from(intent.len())
        .map_err(|_| invalid_signature("ML-DSA-65 V1 transaction intent length exceeds u32"))?;
    let mut message = Vec::with_capacity(38 + intent.len());
    message.push(PROFILE_VERSION);
    message.extend_from_slice(chain.as_bytes());
    message.push(SELF_FUNDED_ROLE);
    message.extend_from_slice(&intent_len.to_le_bytes());
    message.extend_from_slice(intent);
    Ok(message)
}

fn invalid_signature(error: &str) -> MgoError {
    MgoError::InvalidSignature {
        error: error.to_owned(),
    }
}

#[cfg(test)]
#[path = "unit_tests/mldsa65_v1_authenticator_tests.rs"]
mod tests;
