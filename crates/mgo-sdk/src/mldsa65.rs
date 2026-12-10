// Copyright (c) MangoNet Labs Ltd.
// SPDX-License-Identifier: Apache-2.0

//! Opt-in ML-DSA-65 V1 support for self-funded programmable transactions.
//!
//! Configure the expected full genesis checkpoint digest from a trusted source.
//! Clients must use a fullnode that serves checkpoint zero and advertises the
//! active experimental authenticator in its protocol configuration.

use anyhow::{ensure, Context, Result};
use fastcrypto::{
    encoding::{Base64, Encoding},
    traits::ToFromBytes,
};
use mgo_json_rpc_types::{MgoTransactionBlockResponse, MgoTransactionBlockResponseOptions};
use mgo_types::{
    digests::CheckpointDigest,
    mldsa65_v1_authenticator::{Mldsa65V1Authenticator, MLDSA65_V1_AUTHENTICATOR_LENGTH},
    signature::{AuthenticatorTrait, GenericSignature, VerifyParams},
    transaction::{Transaction, TransactionData, TransactionDataAPI},
};

use crate::MgoClient;

pub use mgo_types::mldsa65_v1_authenticator::Mldsa65V1KeyPair;

const MAX_SIGNED_TRANSACTION_BYTES: usize = 128 * 1024;

/// Decode a bounded, canonical Base64-encoded BCS `TransactionData`.
pub fn decode_transaction_data(encoded: &str) -> Result<TransactionData> {
    let bytes = decode_bounded(encoded, MAX_SIGNED_TRANSACTION_BYTES)?;
    let data = bcs::from_bytes(&bytes).context("Invalid BCS transaction data")?;
    ensure!(
        bcs::to_bytes(&data)? == bytes,
        "Non-canonical BCS transaction data"
    );
    Ok(data)
}

/// Sign for a trusted full genesis digest. The V1 key enforces the sender and gas owner.
pub fn sign_transaction(
    key: &Mldsa65V1KeyPair,
    genesis: CheckpointDigest,
    data: TransactionData,
) -> Result<Transaction> {
    let authenticator = key
        .sign_transaction(&genesis.into(), &data)
        .context("ML-DSA-65 V1 signing failed")?;
    let transaction = Transaction::from_generic_sig_data(data, vec![authenticator.into()]);
    check_signed_size(&transaction)?;
    Ok(transaction)
}

/// Assemble and verify a transaction from its detached V1 authenticator, before network use.
pub fn assemble_transaction(
    genesis: CheckpointDigest,
    data: TransactionData,
    signature: &str,
) -> Result<Transaction> {
    let bytes = decode_bounded(signature, MLDSA65_V1_AUTHENTICATOR_LENGTH)?;
    let authenticator =
        Mldsa65V1Authenticator::from_bytes(&bytes).context("Invalid ML-DSA-65 V1 authenticator")?;
    let transaction = Transaction::from_generic_sig_data(data, vec![authenticator.into()]);
    verify_transaction(genesis, &transaction)?;
    Ok(transaction)
}

/// Submit a verified V1 transaction and return its successful, locally executed response.
pub async fn submit_transaction(
    client: &MgoClient,
    genesis: CheckpointDigest,
    transaction: Transaction,
) -> Result<MgoTransactionBlockResponse> {
    verify_transaction(genesis, &transaction)?;

    require_active_network(client, genesis).await?;

    let digest = *transaction.digest();
    let response = client
        .quorum_driver_api()
        .execute_transaction_block(
            transaction,
            MgoTransactionBlockResponseOptions::new()
                .with_effects()
                .with_object_changes(),
            None,
        )
        .await?;
    ensure!(
        response.digest == digest,
        "Unexpected transaction response digest"
    );
    ensure!(
        response.status_ok() == Some(true),
        "ML-DSA-65 V1 transaction {digest} did not execute successfully"
    );
    Ok(response)
}

pub(crate) async fn require_full_genesis(
    client: &MgoClient,
    genesis: CheckpointDigest,
) -> Result<()> {
    let checkpoint = client
        .read_api()
        .get_checkpoint(0_u64.into())
        .await
        .context("The fullnode must serve genesis checkpoint 0")?;
    ensure!(
        checkpoint.sequence_number == 0
            && checkpoint.epoch == 0
            && checkpoint.previous_digest.is_none()
            && checkpoint.digest == genesis,
        "The fullnode's genesis checkpoint does not match the configured full genesis digest"
    );
    Ok(())
}

pub(crate) async fn require_active_network(
    client: &MgoClient,
    genesis: CheckpointDigest,
) -> Result<()> {
    require_full_genesis(client, genesis).await?;
    let config = client
        .read_api()
        .get_protocol_config(None)
        .await
        .context("Cannot discover the fullnode's current protocol capability")?;
    ensure!(
        config.feature_flags.get("mldsa65_v1_auth") == Some(&true),
        "The fullnode does not advertise active ML-DSA-65 V1 authentication"
    );

    Ok(())
}

fn verify_transaction(genesis: CheckpointDigest, transaction: &Transaction) -> Result<()> {
    check_signed_size(transaction)?;
    let signed = transaction.data();
    ensure!(
        signed.has_mldsa65_v1_sig(),
        "Expected one ML-DSA-65 V1 authenticator"
    );
    signed.check_mldsa65_v1_shape()?;
    let [GenericSignature::Mldsa65V1Authenticator(authenticator)] = signed.tx_signatures() else {
        anyhow::bail!("Expected one ML-DSA-65 V1 authenticator");
    };
    authenticator
        .verify_authenticator(
            signed.intent_message(),
            signed.transaction_data().sender(),
            None,
            &VerifyParams::default().with_mldsa65_v1(Some(genesis.into())),
        )
        .context("ML-DSA-65 V1 verification failed")
}

fn check_signed_size(transaction: &Transaction) -> Result<()> {
    ensure!(
        transaction.data().serialized_size()? <= MAX_SIGNED_TRANSACTION_BYTES,
        "The complete signed transaction exceeds the 128 KiB preview limit"
    );
    Ok(())
}

fn decode_bounded(encoded: &str, limit: usize) -> Result<Vec<u8>> {
    ensure!(
        encoded.len() <= limit.div_ceil(3) * 4,
        "Base64 input is too large"
    );
    let decoded = Base64::decode(encoded).map_err(|_| anyhow::anyhow!("Invalid Base64 input"))?;
    ensure!(decoded.len() <= limit, "Decoded input is too large");
    ensure!(
        Base64::encode(&decoded) == encoded,
        "Non-canonical Base64 input"
    );
    Ok(decoded)
}

#[cfg(test)]
mod tests {
    use super::*;
    use mgo_types::base_types::{random_object_ref, MgoAddress};

    fn transfer(sender: MgoAddress) -> TransactionData {
        TransactionData::new_transfer_mgo(
            MgoAddress::ZERO,
            sender,
            Some(1),
            random_object_ref(),
            100_000_000,
            1000,
        )
    }

    #[test]
    fn detached_authenticator_round_trip_and_full_genesis_check() -> Result<()> {
        let key = Mldsa65V1KeyPair::from_seed(&[1; 32]);
        let data = transfer(key.address());
        let mut digest = [2; 32];
        let genesis = CheckpointDigest::new(digest);
        let signed = sign_transaction(&key, genesis, data.clone())?;
        let (tx_bytes, signatures) = signed.to_tx_bytes_and_signatures();
        let encoded_data = tx_bytes.encoded();
        let signature = signatures[0].encoded();
        let decoded = decode_transaction_data(&encoded_data)?;
        assert_eq!(decoded, data);
        assert_eq!(assemble_transaction(genesis, decoded, &signature)?, signed);

        digest[31] ^= 1;
        assert!(assemble_transaction(CheckpointDigest::new(digest), data, &signature).is_err());
        Ok(())
    }

    #[test]
    fn wrong_sender_and_oversized_inputs_are_rejected() {
        let key = Mldsa65V1KeyPair::from_seed(&[1; 32]);
        assert!(sign_transaction(
            &key,
            CheckpointDigest::new([2; 32]),
            transfer(MgoAddress::ZERO)
        )
        .is_err());
        let oversized = Base64::encode(vec![0; MAX_SIGNED_TRANSACTION_BYTES + 1]);
        assert!(decode_transaction_data(&oversized).is_err());
    }
}
