// Copyright (c) MangoNet Labs Ltd.
// SPDX-License-Identifier: Apache-2.0

#![cfg(all(feature = "mldsa65-poc", not(msim)))]

use anyhow::{ensure, Context, Result};
use mgo_json_rpc_types::{
    MgoObjectDataOptions, MgoTransactionBlockResponse, MgoTransactionBlockResponseOptions,
};
use mgo_protocol_config::{ProtocolVersion, SupportedProtocolVersions};
use mgo_sdk::{
    mldsa65::{sign_transaction, submit_transaction, Mldsa65V1KeyPair},
    MgoClient,
};
use mgo_types::{
    digests::TransactionDigest, message_envelope::Message, object::Owner,
    transaction::TransactionData,
};
use rand::rngs::OsRng;
use serde_json::json;
use std::time::{Duration, Instant};
use test_cluster::TestClusterBuilder;
use tokio::time::{sleep, timeout};

const FUNDING: u64 = 1_000_000_000;
const GAS_BUDGET: u64 = 100_000_000;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fresh_fullnode_replays_classical_and_pq_history_across_activation() -> Result<()> {
    timeout(Duration::from_secs(180), peer_genesis_replay())
        .await
        .context("Timed out testing replay from genesis")?
}

async fn peer_genesis_replay() -> Result<()> {
    let scratch = tempfile::tempdir()?;
    let supported = SupportedProtocolVersions::new_for_testing(1, 5);
    let mut cluster = TestClusterBuilder::new()
        .with_num_validators(4)
        .with_supported_protocol_versions(supported)
        .with_fullnode_supported_protocol_versions_config(supported)
        .with_protocol_version(ProtocolVersion::new(4))
        .with_epoch_duration_ms(600_000)
        .build()
        .await;
    ensure!(cluster.rpc_url().starts_with("http://127.0.0.1:"));
    let client = cluster.mgo_client();
    let genesis = client.read_api().get_checkpoint(0_u64.into()).await?.digest;
    let initial = client.read_api().get_protocol_config(None).await?;
    assert_eq!(initial.protocol_version.as_u64(), 4);
    assert_ne!(initial.feature_flags.get("mldsa65_v1_auth"), Some(&true));
    assert!(!cluster
        .fullnode_handle
        .mgo_node
        .state()
        .epoch_store_for_testing()
        .protocol_config()
        .mldsa65_v1_auth());

    // The public seed and both accounts belong to the disposable cluster.
    let key = Mldsa65V1KeyPair::from_seed(&[58; 32]);
    let recipient = cluster.get_address_1();
    let transfer = cluster
        .test_transaction_builder()
        .await
        .transfer_mgo(Some(FUNDING), key.address())
        .build();
    let funded = cluster.sign_and_execute_transaction(&transfer).await;
    let funding_checkpoint = finalized_receipt(client, funded.digest).await?;
    let coin = client
        .coin_read_api()
        .get_coins(key.address(), None, None, None)
        .await?
        .data
        .into_iter()
        .find(|coin| coin.previous_transaction == funded.digest)
        .context("Missing coin from the classical transaction")?;

    cluster.trigger_reconfiguration().await;
    let active = client.read_api().get_protocol_config(None).await?;
    assert_eq!(active.protocol_version.as_u64(), 5);
    assert_eq!(active.feature_flags.get("mldsa65_v1_auth"), Some(&true));
    let gas_price = client.governance_api().get_reference_gas_price().await?;
    let spend = TransactionData::new_transfer_mgo(
        recipient,
        key.address(),
        None,
        coin.object_ref(),
        GAS_BUDGET,
        gas_price,
    );
    let signed = sign_transaction(&key, genesis, spend)?;
    let expected_pq_bcs = bcs::to_bytes(signed.data())?;
    let spent = submit_transaction(client, genesis, signed).await?;
    let spend_checkpoint = finalized_receipt(client, spent.digest).await?;
    assert_eq!(spend_checkpoint.raw_transaction, expected_pq_bcs);

    cluster.trigger_reconfiguration().await;
    let transfer = cluster
        .test_transaction_builder()
        .await
        .transfer_mgo(Some(1), recipient)
        .build();
    let sentinel = cluster.sign_and_execute_transaction(&transfer).await;
    let last_receipt = finalized_receipt(client, sentinel.digest).await?;
    let target = last_receipt.checkpoint.context("Missing replay target")?;

    let fresh_database = scratch.path().join("peer-replay-db");
    let config = cluster
        .fullnode_config_builder()
        .with_supported_protocol_versions(supported)
        .with_db_path(fresh_database.clone())
        .build(&mut OsRng, cluster.swarm.config());
    ensure!(
        !fresh_database.exists(),
        "Replay must start from an absent database"
    );
    ensure!(
        config.state_archive_read_config.is_empty(),
        "Unexpected archive source"
    );
    ensure!(
        config.p2p_config.seed_peers.len() == 4,
        "Missing validator sync peers"
    );
    let replay_started = Instant::now();
    let peer = cluster.start_fullnode_from_config(config).await;
    ensure!(peer.rpc_url.starts_with("http://127.0.0.1:"));
    assert_ne!(peer.rpc_url, cluster.rpc_url());
    let replay = &peer.mgo_client;
    let executed = timeout(Duration::from_secs(75), async {
        loop {
            let observed = replay
                .read_api()
                .get_latest_checkpoint_sequence_number()
                .await?;
            if observed >= target {
                break Ok::<_, anyhow::Error>(observed);
            }
            sleep(Duration::from_millis(250)).await;
        }
    })
    .await
    .context("Fresh peer did not execute through the target checkpoint")??;
    let replay_elapsed_ms = replay_started.elapsed().as_millis();

    let client = cluster.mgo_client();
    let mut preceding = None;
    let mut epochs = Vec::new();
    let markers = [
        (funding_checkpoint, 0_u64),
        (spend_checkpoint, 1_u64),
        (last_receipt, 2_u64),
    ];
    for sequence in 0..=target {
        let expected = client.read_api().get_checkpoint(sequence.into()).await?;
        let actual = replay.read_api().get_checkpoint(sequence.into()).await?;
        assert_eq!(actual.sequence_number, sequence);
        assert_eq!(actual.previous_digest, preceding);
        assert_eq!(
            actual.digest, expected.digest,
            "Checkpoint digest at {sequence}"
        );
        assert_eq!(
            actual.transactions, expected.transactions,
            "Checkpoint contents at {sequence}"
        );
        if sequence == 0 {
            assert_eq!(actual.digest, genesis);
        }
        if let Some(end) = actual.end_of_epoch_data {
            epochs.push((
                actual.epoch,
                sequence,
                end.next_epoch_protocol_version.as_u64(),
            ));
        }
        for (receipt, epoch) in &markers {
            if receipt.checkpoint == Some(sequence) {
                assert_eq!(actual.epoch, *epoch);
                ensure!(
                    actual.transactions.contains(&receipt.digest),
                    "Missing marked transaction"
                );
            }
        }
        preceding = Some(actual.digest);
    }
    assert_eq!(
        epochs
            .iter()
            .map(|(epoch, _, protocol)| (*epoch, *protocol))
            .collect::<Vec<_>>(),
        [(0, 5), (1, 5)]
    );
    let source_state = cluster.fullnode_handle.mgo_node.state();
    let peer_state = peer.mgo_node.state();
    let peer_checkpoints = peer_state.get_checkpoint_store();
    let mut effects_sizes = Vec::new();
    for (receipt, _) in &markers {
        let actual = finalized_receipt(replay, receipt.digest).await?;
        assert_eq!(actual.checkpoint, receipt.checkpoint);
        assert_eq!(actual.raw_transaction, receipt.raw_transaction);
        let expected_effects = source_state
            .database
            .get_executed_effects(&receipt.digest)?
            .context("Missing locally executed effects at the source")?;
        let actual_effects = peer_state
            .database
            .get_executed_effects(&receipt.digest)?
            .context("Missing locally executed effects at the replayed node")?;
        let encoded = bcs::to_bytes(&actual_effects)?;
        assert_eq!(encoded, bcs::to_bytes(&expected_effects)?);
        let sequence = receipt.checkpoint.context("Missing marked checkpoint")?;
        let checkpoint = peer_checkpoints
            .get_checkpoint_by_sequence_number(sequence)?
            .context("Missing marked checkpoint at the replayed node")?;
        let contents = peer_checkpoints
            .get_checkpoint_contents(&checkpoint.data().content_digest)?
            .context("Missing certified contents at the replayed node")?;
        assert_eq!(*contents.digest(), checkpoint.data().content_digest);
        ensure!(
            contents
                .iter()
                .any(|entry| entry.transaction == receipt.digest
                    && entry.effects == actual_effects.digest()),
            "Executed result does not match the certified checkpoint contents"
        );
        effects_sizes.push(encoded.len());
    }
    let replayed = replay.read_api().get_protocol_config(None).await?;
    assert_eq!(replayed.protocol_version.as_u64(), 5);
    assert_eq!(replayed.feature_flags.get("mldsa65_v1_auth"), Some(&true));

    let options = MgoObjectDataOptions::new()
        .with_owner()
        .with_previous_transaction();
    let original = client
        .read_api()
        .get_object_with_options(coin.coin_object_id, options.clone())
        .await?
        .data
        .context("Missing original transferred coin")?;
    let replayed = replay
        .read_api()
        .get_object_with_options(coin.coin_object_id, options)
        .await?
        .data
        .context("Missing transferred coin after peer replay")?;
    assert_eq!(replayed.digest, original.digest);
    assert_eq!(replayed.version, original.version);
    assert_eq!(replayed.owner, Some(Owner::AddressOwner(recipient)));
    assert_eq!(replayed.owner, original.owner);
    assert_eq!(replayed.previous_transaction, Some(spent.digest));
    println!(
        "PQ_PEER_GENESIS_REPLAY {}",
        json!({
            "genesis": genesis, "checkpoints_compared": target + 1,
            "target_checkpoint": target, "target_checkpoint_digest": preceding,
            "executed_replay_checkpoint": executed, "replay_elapsed_ms": replay_elapsed_ms,
            "epoch_boundaries": epochs, "coin": coin.coin_object_id,
            "owner": recipient, "coin_digest": replayed.digest,
            "markers": markers.iter().zip(effects_sizes).map(|((receipt, epoch), effects_bytes)| json!({
                "digest": receipt.digest, "epoch": epoch, "checkpoint": receipt.checkpoint,
                "signed_bytes": receipt.raw_transaction.len(), "effects_bytes": effects_bytes,
            })).collect::<Vec<_>>(),
        })
    );
    Ok(())
}

async fn finalized_receipt(
    client: &MgoClient,
    digest: TransactionDigest,
) -> Result<MgoTransactionBlockResponse> {
    let options = MgoTransactionBlockResponseOptions::new()
        .with_effects()
        .with_raw_input();
    timeout(Duration::from_secs(30), async {
        loop {
            let receipt = client
                .read_api()
                .get_transaction_with_options(digest, options.clone())
                .await?;
            if receipt.checkpoint.is_some() {
                assert_eq!(receipt.digest, digest);
                assert_eq!(receipt.status_ok(), Some(true));
                ensure!(
                    !receipt.raw_transaction.is_empty(),
                    "Missing signed transaction bytes at {digest}"
                );
                return Ok(receipt);
            }
            sleep(Duration::from_millis(250)).await;
        }
    })
    .await
    .context("Transaction failed to reach a checkpoint")?
}
