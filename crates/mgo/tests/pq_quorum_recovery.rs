// Copyright (c) MangoNet Labs Ltd.
// SPDX-License-Identifier: Apache-2.0

#![cfg(all(feature = "mldsa65-poc", not(msim)))]

use anyhow::{ensure, Context, Result};
use mgo_json_rpc_types::{MgoObjectDataOptions, MgoTransactionBlockResponseOptions};
use mgo_protocol_config::{ProtocolVersion, SupportedProtocolVersions};
use mgo_sdk::{
    mldsa65::{sign_transaction, submit_transaction, Mldsa65V1KeyPair},
    MgoClient,
};
use mgo_types::{
    digests::TransactionDigest, message_envelope::Message, object::Owner,
    quorum_driver_types::ExecuteTransactionRequestType, transaction::TransactionData,
};
use serde_json::json;
use std::time::{Duration, Instant};
use test_cluster::{TestCluster, TestClusterBuilder};
use tokio::time::{sleep, timeout};

const POLL: Duration = Duration::from_millis(250);
const STALL_WINDOW: Duration = Duration::from_secs(8);
const GAS_BUDGET: u64 = 100_000_000;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn valid_pq_transfer_waits_for_quorum_and_recovers_on_the_same_chain() -> Result<()> {
    timeout(Duration::from_secs(180), quorum_recovery())
        .await
        .context("Timed out testing loss and recovery of quorum")?
}

async fn quorum_recovery() -> Result<()> {
    let supported = SupportedProtocolVersions::new_for_testing(1, 5);
    let cluster = TestClusterBuilder::new()
        .with_num_validators(4)
        .with_supported_protocol_versions(supported)
        .with_fullnode_supported_protocol_versions_config(supported)
        .with_protocol_version(ProtocolVersion::new(5))
        .with_epoch_duration_ms(600_000)
        .build()
        .await;
    ensure!(cluster.rpc_url().starts_with("http://127.0.0.1:"));
    let client = cluster.mgo_client();
    let genesis = client.read_api().get_checkpoint(0_u64.into()).await?.digest;
    let protocol = client.read_api().get_protocol_config(None).await?;
    assert_eq!(protocol.feature_flags.get("mldsa65_v1_auth"), Some(&true));
    let committee = cluster.committee();
    let quorum = committee.quorum_threshold();
    assert_eq!(committee.num_members(), 4);
    let validator_weight = || {
        committee
            .members()
            .filter(|(name, _)| {
                cluster
                    .swarm
                    .node(name)
                    .is_some_and(|node| node.is_running())
            })
            .map(|(_, weight)| *weight)
            .sum::<u64>()
    };
    assert_eq!(validator_weight(), committee.total_votes());

    // This public fixture key and the coin exist only on the test network.
    let key = Mldsa65V1KeyPair::from_seed(&[59; 32]);
    let recipient = cluster.get_address_1();
    let fund = cluster
        .test_transaction_builder()
        .await
        .transfer_mgo(Some(1_000_000_000), key.address())
        .build();
    let funded = cluster.sign_and_execute_transaction(&fund).await;
    let funding_checkpoint = finalized_checkpoint(client, funded.digest).await?;
    let coin = client
        .coin_read_api()
        .get_coins(key.address(), None, None, None)
        .await?
        .data
        .into_iter()
        .find(|coin| coin.previous_transaction == funded.digest)
        .context("Missing coin from the classical funding transfer")?;
    let gas_price = client.governance_api().get_reference_gas_price().await?;
    let transfer = TransactionData::new_transfer_mgo(
        recipient,
        key.address(),
        None,
        coin.object_ref(),
        GAS_BUDGET,
        gas_price,
    );
    let signed = sign_transaction(&key, genesis, transfer)?;
    let digest = *signed.digest();
    let signed_bytes = bcs::to_bytes(signed.data())?;

    let mut validators = cluster.get_validator_pubkeys();
    validators.sort_unstable();
    let [restart_first, restart_last, _, _] = validators.as_slice() else {
        anyhow::bail!("Expected four validators");
    };
    let first = cluster
        .swarm
        .node(restart_first)
        .context("Missing first validator")?;
    let last = cluster
        .swarm
        .node(restart_last)
        .context("Missing second validator")?;
    first.stop();
    last.stop();
    ensure!(!first.is_running() && !last.is_running());
    let below_quorum_weight = validator_weight();
    ensure!(below_quorum_weight < quorum);

    // Checkpoints already certified before the stops may still be applied.
    let stalled_at = wait_for_quiet_tip(client).await?;
    ensure!(stalled_at >= funding_checkpoint);
    let retained_digest = client
        .read_api()
        .get_checkpoint(stalled_at.into())
        .await?
        .digest;
    let fullnode = cluster.fullnode_handle.mgo_node.state();
    let remaining = cluster
        .swarm
        .active_validators()
        .map(|node| {
            node.get_node_handle()
                .context("Missing active validator handle")
                .map(|handle| handle.state())
        })
        .collect::<Result<Vec<_>>>()?;
    assert_eq!(remaining.len(), 2);

    let observe = async {
        let start = Instant::now();
        let mut samples = 0;
        loop {
            let height = client
                .read_api()
                .get_latest_checkpoint_sequence_number()
                .await?;
            assert_eq!(height, stalled_at, "Chain advanced below quorum");
            for state in std::iter::once(&fullnode).chain(&remaining) {
                assert!(state.database.get_executed_effects(&digest)?.is_none());
            }
            samples += 1;
            if start.elapsed() >= STALL_WINDOW {
                return Ok::<_, anyhow::Error>(samples);
            }
            sleep(POLL).await;
        }
    };
    let attempt = timeout(
        STALL_WINDOW,
        client.quorum_driver_api().execute_transaction_block(
            signed.clone(),
            MgoTransactionBlockResponseOptions::new().with_effects(),
            Some(ExecuteTransactionRequestType::WaitForLocalExecution),
        ),
    );
    let (samples, attempt) = tokio::join!(observe, attempt);
    let samples = samples?;
    let attempt_outcome = match attempt {
        Err(_) => "client_timeout",
        Ok(Err(_)) => "rpc_error",
        Ok(Ok(response)) => anyhow::bail!("Unexpected quorum response for {}", response.digest),
    };
    assert_eq!(validator_weight(), below_quorum_weight);

    let restart = Instant::now();
    first
        .start()
        .await
        .context("Restarting one validator to recover quorum")?;
    let restored_weight = validator_weight();
    ensure!(restored_weight >= quorum && !last.is_running());
    let confirmed = timeout(
        Duration::from_secs(45),
        submit_transaction(client, genesis, signed),
    )
    .await
    .context("Same signed transaction timed out after quorum was restored")??;
    assert_eq!(confirmed.digest, digest);
    let confirmed_checkpoint = finalized_checkpoint(client, digest).await?;
    ensure!(confirmed_checkpoint > stalled_at);
    ensure!(
        !last.is_running(),
        "The transfer must finalize with exactly three validators"
    );
    let finalization_ms = restart.elapsed().as_millis();

    let mut preceding = retained_digest;
    let mut occurrences = 0;
    for sequence in stalled_at + 1..=confirmed_checkpoint {
        let checkpoint = client.read_api().get_checkpoint(sequence.into()).await?;
        assert_eq!(
            checkpoint.previous_digest,
            Some(preceding),
            "History forked at {sequence}"
        );
        occurrences += checkpoint
            .transactions
            .iter()
            .filter(|tx| **tx == digest)
            .count();
        preceding = checkpoint.digest;
    }
    assert_eq!(occurrences, 1);
    assert_eq!(
        client
            .read_api()
            .get_checkpoint(stalled_at.into())
            .await?
            .digest,
        retained_digest,
    );
    let final_tx = client
        .read_api()
        .get_transaction_with_options(
            digest,
            MgoTransactionBlockResponseOptions::new().with_raw_input(),
        )
        .await?;
    assert_eq!(final_tx.raw_transaction, signed_bytes);
    let transferred = client
        .read_api()
        .get_object_with_options(
            coin.coin_object_id,
            MgoObjectDataOptions::new()
                .with_owner()
                .with_previous_transaction(),
        )
        .await?
        .data
        .context("Missing transferred coin after recovery")?;
    assert_eq!(transferred.owner, Some(Owner::AddressOwner(recipient)));
    assert_eq!(transferred.previous_transaction, Some(digest));

    last.start()
        .await
        .context("Restarting the last validator")?;
    assert_eq!(validator_weight(), committee.total_votes());
    let effects = fullnode
        .database
        .get_executed_effects(&digest)?
        .context("Missing final transaction effects")?
        .digest();
    let states = cluster.all_node_handles();
    assert_eq!(states.len(), 5);
    timeout(Duration::from_secs(45), async {
        for handle in states {
            let state = handle.state();
            let store = state.get_checkpoint_store();
            while store.get_highest_executed_checkpoint_seq_number()? < Some(confirmed_checkpoint) {
                sleep(POLL).await;
            }
            let retained = store
                .get_checkpoint_by_sequence_number(stalled_at)?
                .context("Missing retained checkpoint after recovery")?;
            let executed = store
                .get_checkpoint_by_sequence_number(confirmed_checkpoint)?
                .context("Missing recovery checkpoint")?;
            assert_eq!(*retained.digest(), retained_digest);
            assert_eq!(*executed.digest(), preceding);
            assert_eq!(
                state
                    .database
                    .get_executed_effects(&digest)?
                    .context("Missing recovery effects at a peer")?
                    .digest(),
                effects
            );
        }
        Ok::<_, anyhow::Error>(())
    })
    .await
    .context("The restored nodes did not converge")??;

    println!(
        "PQ_QUORUM_RECOVERY {}",
        json!({
            "genesis": genesis, "quorum_weight": quorum,
            "below_quorum_weight": below_quorum_weight, "restored_weight": restored_weight,
            "observation_seconds": STALL_WINDOW.as_secs(), "stall_samples": samples,
            "attempt_outcome": attempt_outcome, "stalled_checkpoint": stalled_at,
            "stalled_checkpoint_digest": retained_digest, "confirmed_checkpoint": confirmed_checkpoint,
            "confirmed_checkpoint_digest": preceding, "confirmed_transaction": digest,
            "effects_digest": effects, "checkpoint_occurrences": occurrences,
            "restart_to_finalization_ms": finalization_ms, "converged_nodes": 5,
        })
    );
    Ok(())
}

async fn finalized_checkpoint(client: &MgoClient, digest: TransactionDigest) -> Result<u64> {
    let options = MgoTransactionBlockResponseOptions::new().with_effects();
    timeout(Duration::from_secs(30), async {
        loop {
            let receipt = client
                .read_api()
                .get_transaction_with_options(digest, options.clone())
                .await?;
            if let Some(checkpoint) = receipt.checkpoint {
                assert_eq!(receipt.digest, digest);
                assert_eq!(receipt.status_ok(), Some(true));
                return Ok(checkpoint);
            }
            sleep(POLL).await;
        }
    })
    .await
    .context("Transaction was not checkpointed")?
}

async fn wait_for_quiet_tip(client: &MgoClient) -> Result<u64> {
    timeout(Duration::from_secs(12), async {
        let mut tip = client
            .read_api()
            .get_latest_checkpoint_sequence_number()
            .await?;
        let mut since = Instant::now();
        loop {
            sleep(POLL).await;
            let height = client
                .read_api()
                .get_latest_checkpoint_sequence_number()
                .await?;
            if height != tip {
                tip = height;
                since = Instant::now();
            }
            if since.elapsed() >= Duration::from_secs(2) {
                return Ok(tip);
            }
        }
    })
    .await
    .context("Certificates from before the outage did not settle")?
}
