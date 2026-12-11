// Copyright (c) MangoNet Labs Ltd.
// SPDX-License-Identifier: Apache-2.0

#![cfg(all(feature = "mldsa65-poc", not(msim)))]

mod rosetta_client;

use anyhow::{ensure, Context, Result};
use mgo_json_rpc_types::MgoTransactionBlockResponseOptions;
use mgo_protocol_config::{ProtocolVersion, SupportedProtocolVersions};
use mgo_rosetta::{
    operations::Operations,
    types::{MgoEnv, NetworkIdentifier, TransactionIdentifierResponse},
};
use mgo_sdk::mldsa65::{sign_transaction, Mldsa65V1KeyPair};
use mgo_types::{digests::CheckpointDigest, transaction::TransactionData};
use rosetta_client::{start_rosetta_test_server, RosettaEndpoint};
use serde_json::{json, Value};
use std::time::Duration;
use test_cluster::TestClusterBuilder;
use tokio::time::{sleep, timeout};

const FUNDING: i64 = 1_000_000_000;
const PAYOUT: u64 = 10_000_000;
const GAS_BUDGET: u64 = 100_000_000;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rosetta_classic_construction_and_presigned_pq_relay() -> Result<()> {
    timeout(Duration::from_secs(90), relay_and_verify())
        .await
        .context("Timed out running the isolated Rosetta relay test")?
}

async fn relay_and_verify() -> Result<()> {
    let supported = SupportedProtocolVersions::new_for_testing(1, 5);
    let cluster = TestClusterBuilder::new()
        .with_num_validators(4)
        .with_supported_protocol_versions(supported)
        .with_fullnode_supported_protocol_versions_config(supported)
        .with_protocol_version(ProtocolVersion::new(5))
        .build()
        .await;
    ensure!(cluster.rpc_url().starts_with("http://127.0.0.1:"));
    let client = cluster.mgo_client();
    let genesis = client.read_api().get_checkpoint(0_u64.into()).await?.digest;
    let (rosetta, _servers) = start_rosetta_test_server(client.clone()).await;
    let network = NetworkIdentifier {
        blockchain: "mgo".to_owned(),
        network: MgoEnv::LocalNet,
    };
    // Public seed for this disposable chain only.
    let key = Mldsa65V1KeyPair::from_seed(&[37; 32]);
    let pq_address = key.address();
    let recipient = cluster.get_address_1();
    let operator = cluster.get_address_0();
    let operations: Operations = serde_json::from_value(json!([
        {
            "operation_identifier":{"index":0},
            "type":"PayMgo",
            "account":{"address":pq_address},
            "amount":{"value":FUNDING.to_string(), "currency":{"symbol":"MGO","decimals":9}}
        },
        {
            "operation_identifier":{"index":1},
            "type":"PayMgo",
            "account":{"address":operator},
            "amount":{"value":(-FUNDING).to_string(), "currency":{"symbol":"MGO","decimals":9}}
        }
    ]))?;
    let classic = rosetta
        .rosetta_flow(&operations, &cluster.wallet.config.keystore)
        .await
        .transaction_identifier
        .hash;
    let source_coin = client
        .coin_read_api()
        .get_coins(pq_address, None, None, None)
        .await?
        .data
        .into_iter()
        .find(|coin| coin.previous_transaction == classic)
        .context("Missing coin from classical Rosetta construction")?;
    assert_eq!(source_coin.balance, FUNDING as u64);
    let price = client.governance_api().get_reference_gas_price().await?;
    let transfer = TransactionData::new_transfer_mgo(
        recipient,
        pq_address,
        Some(PAYOUT),
        source_coin.object_ref(),
        GAS_BUDGET,
        price,
    );
    let signed = sign_transaction(&key, genesis, transfer.clone())?;
    let digest = *signed.digest();
    let signed_hex = fastcrypto::encoding::Hex::from_bytes(&bcs::to_bytes(&signed)?);
    let hash: TransactionIdentifierResponse = rosetta
        .call(
            RosettaEndpoint::Hash,
            &json!({"network_identifier": &network, "signed_transaction": &signed_hex}),
        )
        .await;
    assert_eq!(hash.transaction_identifier.hash, digest);

    let parsed: Value = rosetta
        .call(
            RosettaEndpoint::Parse,
            &json!({"network_identifier": &network, "signed": true, "transaction": &signed_hex}),
        )
        .await;
    assert_eq!(
        parsed["account_identifier_signers"],
        json!([{"address":pq_address}])
    );
    ensure!(parsed["operations"]
        .as_array()
        .is_some_and(|ops| !ops.is_empty()));

    let mut different_genesis = genesis.into_inner();
    different_genesis[31] ^= 1;
    let wrong = sign_transaction(&key, CheckpointDigest::new(different_genesis), transfer)?;
    let wrong_hex = fastcrypto::encoding::Hex::from_bytes(&bcs::to_bytes(&wrong)?);
    let rejected: Value = rosetta
        .call(
            RosettaEndpoint::Submit,
            &json!({"network_identifier": &network, "signed_transaction": wrong_hex}),
        )
        .await;
    ensure!(
        rejected["code"].is_number()
            && rejected["transaction_identifier"].is_null()
            && rejected["details"]["error"]
                .as_str()
                .is_some_and(|message| message.to_ascii_lowercase().contains("signature")),
        "Expected a signature rejection for the different genesis"
    );

    let submitted: TransactionIdentifierResponse = rosetta
        .call(
            RosettaEndpoint::Submit,
            &json!({"network_identifier": &network, "signed_transaction": signed_hex}),
        )
        .await;
    assert_eq!(submitted.transaction_identifier.hash, digest);
    let checkpoint = timeout(Duration::from_secs(25), async {
        loop {
            let tx = client
                .read_api()
                .get_transaction_with_options(
                    digest,
                    MgoTransactionBlockResponseOptions::new().with_effects(),
                )
                .await?;
            if let Some(checkpoint) = tx.checkpoint {
                ensure!(tx.status_ok() == Some(true));
                return Ok::<_, anyhow::Error>(checkpoint);
            }
            sleep(Duration::from_millis(250)).await;
        }
    })
    .await
    .context("Relayed transfer never reached a checkpoint")??;
    let paid = client
        .coin_read_api()
        .get_coins(recipient, None, None, None)
        .await?
        .data
        .into_iter()
        .find(|coin| coin.previous_transaction == digest)
        .context("Recipient did not receive the relayed PQ payment")?;
    assert_eq!(paid.balance, PAYOUT);
    println!(
        "PQ_ROSETTA_RELAY genesis={genesis} classical_funding={classic} sender={pq_address} recipient={recipient} transfer={digest} checkpoint={checkpoint} wrong_genesis_rejected=true"
    );
    Ok(())
}
