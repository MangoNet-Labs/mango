// Copyright (c) MangoNet Labs Ltd.
// SPDX-License-Identifier: Apache-2.0

use anyhow::{ensure, Context, Result};
use mgo::mldsa65_poc::{sign_transaction_data, verify_transaction_data};
use mgo_json_rpc_types::{MgoObjectDataOptions, MgoTransactionBlockResponseOptions, ObjectChange};
use mgo_protocol_config::{ProtocolVersion, SupportedProtocolVersions};
use mgo_sdk::{error::Error as SdkError, json_rpc_error::Error as JsonRpcError};
use mgo_types::{
    mldsa65_authenticator::{Mldsa65Authenticator, Mldsa65KeyPair},
    object::Owner,
    transaction::{Transaction, TransactionData},
};
use rand::{rngs::OsRng, RngCore};
use serde_json::json;
use shared_crypto::intent::{Intent, IntentMessage};
use std::time::Duration;
use test_cluster::TestClusterBuilder;
use zeroize::Zeroizing;

#[tokio::main]
async fn main() -> Result<()> {
    tokio::time::timeout(Duration::from_secs(180), run())
        .await
        .context("The local ML-DSA-65 transfer exceeded its time limit")?
}

async fn run() -> Result<()> {
    ensure!(
        SupportedProtocolVersions::SYSTEM_DEFAULT.max.as_u64() == 3,
        "The PoC must not change the normal supported protocol range"
    );
    let directory = tempfile::tempdir()?;
    let supported = SupportedProtocolVersions::new_for_testing(1, 4);
    let cluster = TestClusterBuilder::new()
        .with_config_dir(directory.path().to_path_buf())
        .with_num_validators(4)
        .with_supported_protocol_versions(supported)
        .with_fullnode_supported_protocol_versions_config(supported)
        .with_protocol_version(ProtocolVersion::new(4))
        .build()
        .await;

    for node in cluster
        .swarm
        .validator_nodes()
        .chain(cluster.swarm.fullnodes())
    {
        ensure!(
            node.config.json_rpc_address.ip().is_loopback(),
            "A PoC RPC endpoint is not loopback"
        );
        ensure!(
            node.config.metrics_address.ip().is_loopback(),
            "A PoC metrics endpoint is not loopback"
        );
        ensure!(
            node.config.p2p_config.listen_address.ip().is_loopback(),
            "A PoC P2P endpoint is not loopback"
        );
        ensure!(
            node.config
                .network_address
                .to_string()
                .starts_with("/ip4/127.0.0.1/"),
            "A PoC authority endpoint is not loopback"
        );
    }

    let client = cluster.mgo_client();
    let protocol_version = client
        .governance_api()
        .get_latest_mgo_system_state()
        .await?
        .protocol_version;
    ensure!(
        protocol_version == 4,
        "The temporary cluster did not start at PoC protocol version 4"
    );
    let mut seed = Zeroizing::new([0_u8; 32]);
    OsRng
        .try_fill_bytes(&mut *seed)
        .context("Cannot obtain operating-system randomness")?;
    let key = Mldsa65KeyPair::from_seed(&seed);
    let author = key.address();
    let recipient = cluster.get_address_1();
    let funding_data = cluster
        .test_transaction_builder()
        .await
        .transfer_mgo(Some(1_000_000_000), author)
        .build();
    let funding = cluster.sign_and_execute_transaction(&funding_data).await;
    ensure!(
        funding.status_ok() == Some(true),
        "Classical funding failed"
    );
    let gas = client
        .coin_read_api()
        .get_coins(author, None, None, Some(1))
        .await?
        .data
        .into_iter()
        .next()
        .context("The PoC address did not receive a gas coin")?;
    let gas_price = client.governance_api().get_reference_gas_price().await?;
    let data = TransactionData::new_transfer_mgo(
        recipient,
        author,
        Some(1_000_000),
        gas.object_ref(),
        100_000_000,
        gas_price,
    );
    let authenticator = sign_transaction_data(&key, &data)?;
    verify_transaction_data(&data, &authenticator, author)?;

    let wrong_sender_data = TransactionData::new_transfer_mgo(
        recipient,
        recipient,
        Some(1_000_000),
        gas.object_ref(),
        100_000_000,
        gas_price,
    );
    let wrong_sender_auth = key.sign_secure(&IntentMessage::new(
        Intent::mgo_transaction(),
        &wrong_sender_data,
    ))?;
    let wrong_sender =
        Transaction::from_generic_sig_data(wrong_sender_data, vec![wrong_sender_auth.into()]);
    let wrong_sender_rejection = signature_rejection(
        client
            .quorum_driver_api()
            .execute_transaction_block(
                wrong_sender,
                MgoTransactionBlockResponseOptions::new().with_effects(),
                None,
            )
            .await,
    )?;

    let mut tampered_bytes = authenticator.signature_bytes().to_vec();
    tampered_bytes[0] ^= 1;
    let tampered =
        Mldsa65Authenticator::from_parts(authenticator.public_key_bytes(), &tampered_bytes)?;
    let tampered_tx = Transaction::from_generic_sig_data(data.clone(), vec![tampered.into()]);
    let tampered_signature_rejection = signature_rejection(
        client
            .quorum_driver_api()
            .execute_transaction_block(
                tampered_tx,
                MgoTransactionBlockResponseOptions::new().with_effects(),
                None,
            )
            .await,
    )?;

    let signed = Transaction::from_generic_sig_data(data, vec![authenticator.into()]);
    let serialized_length = signed.data().serialized_size()?;
    let response = client
        .quorum_driver_api()
        .execute_transaction_block(
            signed,
            MgoTransactionBlockResponseOptions::new()
                .with_effects()
                .with_object_changes(),
            None,
        )
        .await?;
    ensure!(
        response.status_ok() == Some(true),
        "The ML-DSA-65 transaction did not execute successfully"
    );
    let transferred_coin = response
        .object_changes
        .as_ref()
        .context("Missing object changes")?
        .iter()
        .find_map(|change| match change {
            ObjectChange::Created {
                object_id,
                owner: Owner::AddressOwner(owner),
                ..
            } if *owner == recipient => Some(*object_id),
            _ => None,
        })
        .context("The recipient did not receive the transferred coin")?;
    let gas_owner = client
        .read_api()
        .get_object_with_options(gas.coin_object_id, MgoObjectDataOptions::new().with_owner())
        .await?
        .into_object()?
        .owner
        .context("Missing gas coin owner")?;
    let recipient_owner = client
        .read_api()
        .get_object_with_options(transferred_coin, MgoObjectDataOptions::new().with_owner())
        .await?
        .into_object()?
        .owner
        .context("Missing recipient coin owner")?;
    ensure!(
        gas_owner == Owner::AddressOwner(author),
        "The gas coin owner changed unexpectedly"
    );
    ensure!(
        recipient_owner == Owner::AddressOwner(recipient),
        "The recipient coin has the wrong owner"
    );
    println!(
        "{}",
        serde_json::to_string(&json!({
            "protocol_version": protocol_version,
            "validators": 4,
            "rpc_url": cluster.rpc_url(),
            "funding_digest": funding.digest,
            "transaction_digest": response.digest,
            "status": "success",
            "author": author,
            "recipient": recipient,
            "gas_coin": gas.coin_object_id,
            "gas_owner": gas_owner,
            "transferred_coin": transferred_coin,
            "recipient_coin_owner": recipient_owner,
            "serialized_length": serialized_length,
            "wrong_sender_rejected_by_rpc": true,
            "tampered_signature_rejected_by_rpc": true,
        "wrong_sender_rejection": wrong_sender_rejection,
        "tampered_signature_rejection": tampered_signature_rejection,
        }))?
    );
    Ok(())
}

fn signature_rejection<T>(result: Result<T, SdkError>) -> Result<serde_json::Value> {
    let error = result
        .err()
        .context("The local RPC accepted an invalid signature")?;
    let rpc = match error {
        SdkError::RpcError(error) => JsonRpcError::from(error),
        SdkError::JsonRpcError(error) => error,
        other => anyhow::bail!("Expected a signature rejection from RPC, received {other}"),
    };
    let message = rpc.message.to_ascii_lowercase();
    ensure!(
        rpc.is_execution_error()
            && ["signature", "signer", "sender", "invalid address"]
                .iter()
                .any(|needle| message.contains(needle)),
        "Expected an execution-client signature rejection, received RPC error {}: {}",
        rpc.code,
        rpc.message
    );
    Ok(json!({ "code": rpc.code, "message": rpc.message }))
}
