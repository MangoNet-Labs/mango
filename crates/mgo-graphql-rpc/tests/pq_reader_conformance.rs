// Copyright (c) MangoNet Labs Ltd.
// SPDX-License-Identifier: Apache-2.0

#![cfg(all(feature = "pg_integration", feature = "mldsa65-poc", not(msim)))]

use anyhow::{ensure, Context, Result};
use fastcrypto::encoding::{Base64, Encoding};
use mgo_graphql_rpc::{
    client::simple_client::GraphqlQueryVariable,
    config::ConnectionConfig,
    test_infra::cluster::{start_cluster_with_fullnode, Cluster},
};
use mgo_indexer::store::indexer_store_v2::IndexerStoreV2;
use mgo_json_rpc_types::{MgoTransactionBlockResponse, MgoTransactionBlockResponseOptions};
use mgo_protocol_config::{ProtocolVersion, SupportedProtocolVersions};
use mgo_sdk::mldsa65::{sign_transaction, submit_transaction, Mldsa65V1KeyPair};
use mgo_types::{
    base_types::{MgoAddress, ObjectID},
    digests::TransactionDigest,
    transaction::{SenderSignedData, TransactionData},
};
use serde_json::{json, Value};
use std::time::Duration;
use test_cluster::TestClusterBuilder;
use tokio::time::{sleep, timeout};

const AMOUNT: u64 = 1_000_000_000;
const GAS_BUDGET: u64 = 100_000_000;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn classic_and_pq_transactions_survive_indexing() -> Result<()> {
    timeout(Duration::from_secs(150), reader_conformance())
        .await
        .context("Timed out running reader conformance")?
}

async fn reader_conformance() -> Result<()> {
    let supported = SupportedProtocolVersions::new_for_testing(1, 5);
    let nodes = TestClusterBuilder::new()
        .with_num_validators(4)
        .with_supported_protocol_versions(supported)
        .with_fullnode_supported_protocol_versions_config(supported)
        .with_protocol_version(ProtocolVersion::new(5))
        .build()
        .await;
    ensure!(
        nodes.rpc_url().starts_with("http://127.0.0.1:"),
        "Expected loopback fullnode RPC"
    );
    let cluster =
        start_cluster_with_fullnode(ConnectionConfig::ci_integration_test_cfg(), nodes).await;
    let nodes = &cluster.validator_fullnode_handle;
    let client = nodes.mgo_client();
    let genesis = client.read_api().get_checkpoint(0_u64.into()).await?.digest;
    let protocol = client.read_api().get_protocol_config(None).await?;
    assert_eq!(protocol.protocol_version.as_u64(), 5);
    assert_eq!(protocol.feature_flags.get("mldsa65_v1_auth"), Some(&true));

    // Public fixture seed for this disposable network only.
    let key = Mldsa65V1KeyPair::from_seed(&[27; 32]);
    let source = nodes.get_address_0();
    let destination = key.address();
    let recipient = nodes.get_address_1();
    let fund = nodes
        .test_transaction_builder()
        .await
        .transfer_mgo(Some(AMOUNT), destination)
        .build();
    let funded = nodes.sign_and_execute_transaction(&fund).await;
    let classic_receipt = verify_readers(&cluster, funded.digest, source).await?;
    let coin = client
        .coin_read_api()
        .get_coins(destination, None, None, None)
        .await?
        .data
        .into_iter()
        .find(|coin| coin.previous_transaction == funded.digest)
        .context("Missing funded PQ MGO coin")?;
    assert_eq!(coin.balance, AMOUNT);
    verify_graphql_owner(&cluster, coin.coin_object_id, destination).await?;

    let gas_price = client.governance_api().get_reference_gas_price().await?;
    let spend = TransactionData::new_transfer_mgo(
        recipient,
        destination,
        None,
        coin.object_ref(),
        GAS_BUDGET,
        gas_price,
    );
    let signed = sign_transaction(&key, genesis, spend)?;
    let spent = submit_transaction(client, genesis, signed).await?;
    let pq_receipt = verify_readers(&cluster, spent.digest, destination).await?;
    verify_graphql_owner(&cluster, coin.coin_object_id, recipient).await?;
    let forwarded = client
        .coin_read_api()
        .get_coins(recipient, None, None, None)
        .await?
        .data
        .into_iter()
        .find(|item| item.coin_object_id == coin.coin_object_id)
        .context("Fullnode did not observe the forwarded coin")?;
    assert_eq!(forwarded.previous_transaction, spent.digest);
    assert!(pq_receipt.checkpoint > classic_receipt.checkpoint);

    println!(
        "PQ_READER_CONFORMANCE genesis={genesis} classic_digest={} classic_checkpoint={}          pq_digest={} pq_checkpoint={} coin={} owner={recipient} class_bytes={} pq_bytes={}",
        classic_receipt.digest,
        classic_receipt.checkpoint.context("Missing classic checkpoint")?,
        pq_receipt.digest,
        pq_receipt.checkpoint.context("Missing PQ checkpoint")?,
        coin.coin_object_id,
        classic_receipt.raw_transaction.len(),
        pq_receipt.raw_transaction.len()
    );
    Ok(())
}

async fn verify_readers(
    cluster: &Cluster,
    digest: TransactionDigest,
    sender: MgoAddress,
) -> Result<MgoTransactionBlockResponse> {
    let client = cluster.validator_fullnode_handle.mgo_client();
    let options = MgoTransactionBlockResponseOptions::new()
        .with_effects()
        .with_raw_input();
    let receipt = timeout(Duration::from_secs(30), async {
        loop {
            let response = client
                .read_api()
                .get_transaction_with_options(digest, options.clone())
                .await?;
            if response.checkpoint.is_some() {
                return Ok::<_, anyhow::Error>(response);
            }
            sleep(Duration::from_millis(250)).await;
        }
    })
    .await
    .context("Fullnode did not checkpoint the transaction")??;
    let sequence = receipt.checkpoint.context("Missing checkpoint")?;
    assert_eq!(receipt.status_ok(), Some(true));
    let checkpoint = client.read_api().get_checkpoint(sequence.into()).await?;
    ensure!(checkpoint.transactions.contains(&digest));
    timeout(Duration::from_secs(30), async {
        while cluster
            .indexer_store
            .get_latest_tx_checkpoint_sequence_number()
            .await?
            < Some(sequence)
        {
            sleep(Duration::from_millis(250)).await;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await
    .context("Indexer did not reach the transaction checkpoint")??;

    let query = "{ transactionBlock(digest:$dig) { digest sender { address }         bcs signatures effects { status checkpoint { sequenceNumber digest } } } }";
    let variables = vec![GraphqlQueryVariable {
        name: "dig".to_string(),
        ty: "String!".to_string(),
        value: json!(digest),
    }];
    let output = cluster
        .graphql_client
        .execute_to_graphql(query.to_string(), true, variables, vec![])
        .await?;
    let body = output.response_body();
    ensure!(
        body.errors.is_empty(),
        "GraphQL transaction query returned errors"
    );
    let data = body.data.clone().into_json()?;
    let transaction = &data["transactionBlock"];
    assert_eq!(transaction["digest"], digest.to_string());
    assert_eq!(
        serde_json::from_value::<MgoAddress>(transaction["sender"]["address"].clone())?,
        sender
    );
    assert_eq!(transaction["effects"]["status"], "SUCCESS");
    assert_eq!(
        transaction["effects"]["checkpoint"]["sequenceNumber"],
        sequence
    );
    assert_eq!(
        transaction["effects"]["checkpoint"]["digest"],
        checkpoint.digest.to_string()
    );

    let raw = transaction["bcs"].as_str().context("Missing GraphQL BCS")?;
    let raw = Base64::decode(raw).map_err(|_| anyhow::anyhow!("Invalid Base64 in GraphQL BCS"))?;
    ensure!(
        raw == receipt.raw_transaction,
        "GraphQL and fullnode signed bytes differ"
    );
    let signed: SenderSignedData = bcs::from_bytes(&raw)?;
    let signatures: Vec<String> = serde_json::from_value(transaction["signatures"].clone())?;
    ensure!(
        signatures.len() == signed.tx_signatures().len()
            && signatures
                .iter()
                .zip(signed.tx_signatures())
                .all(|(encoded, native)| { encoded == &Base64::encode(native.as_ref()) }),
        "GraphQL signatures differ from the fullnode signed bytes"
    );
    Ok(receipt)
}

async fn verify_graphql_owner(cluster: &Cluster, coin: ObjectID, owner: MgoAddress) -> Result<()> {
    let query =
        "{ object(address:$id) { address owner { ... on AddressOwner { owner { address } } } } }";
    let variables = vec![GraphqlQueryVariable {
        name: "id".to_string(),
        ty: "MgoAddress!".to_string(),
        value: json!(coin),
    }];
    let output = cluster
        .graphql_client
        .execute_to_graphql(query.to_string(), true, variables, vec![])
        .await?;
    let body = output.response_body();
    ensure!(
        body.errors.is_empty(),
        "GraphQL object query returned errors"
    );
    let data: Value = body.data.clone().into_json()?;
    let object = &data["object"];
    assert_eq!(
        serde_json::from_value::<ObjectID>(object["address"].clone())?,
        coin
    );
    let observed =
        serde_json::from_value::<MgoAddress>(object["owner"]["owner"]["address"].clone())?;
    assert_eq!(observed, owner);
    Ok(())
}
