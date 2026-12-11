// Copyright (c) MangoNet Labs Ltd.
// SPDX-License-Identifier: Apache-2.0

//! Inspect a stopped lab node's unpruned database using RocksDB secondary handles.

use anyhow::{anyhow, ensure, Context, Result};
use clap::Parser;
use fastcrypto::encoding::{Encoding, Hex};
use mgo_config::{Config, NodeConfig};
use mgo_core::{
    authority::{
        authority_store_tables::AuthorityPerpetualTables,
        epoch_start_configuration::EpochStartConfigTrait,
    },
    checkpoints::{CheckpointStore, CheckpointStoreReadOnly, CheckpointWatermark},
};
use mgo_types::{
    committee::Committee,
    digests::CheckpointDigest,
    messages_checkpoint::CertifiedCheckpointSummary,
    mgo_system_state::{
        epoch_start_mgo_system_state::EpochStartSystemStateTrait, MgoSystemStateTrait,
    },
};
use serde_json::json;
use std::{
    fs,
    path::{Path, PathBuf},
};
use typed_store::{rocks::MetricConf, Map};

#[derive(Parser)]
struct Args {
    db_root: PathBuf,
    node_config: PathBuf,
    expected_genesis_hex: String,
    expected_protocol: u64,
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let args = Args::parse();
    let expected = CheckpointDigest::new(
        Hex::decode(&args.expected_genesis_hex)
            .map_err(|_| anyhow!("Expected genesis digest must be hexadecimal"))?
            .try_into()
            .map_err(|_| anyhow!("Expected genesis digest must contain exactly 32 bytes"))?,
    );
    // Use the same live-database path as the daemon. Redact config parse
    // errors that can include values from the node configuration.
    let config = NodeConfig::load(&args.node_config).map_err(|_| {
        anyhow!(
            "Unable to load trusted node configuration {}",
            args.node_config.display()
        )
    })?;
    ensure!(
        config.db_path == args.db_root,
        "Trusted configuration points to a different database root"
    );
    let live_path = config.db_path();
    let checkpoints_path = live_path.join("checkpoints");
    let authority_path = AuthorityPerpetualTables::path(&live_path.join("store"));
    require_directory(&args.db_root)?;
    require_directory(&live_path)?;
    require_directory(&live_path.join("store"))?;
    for path in [
        &checkpoints_path,
        &authority_path,
        &live_path.join("epochs"),
    ] {
        require_directory(path)?;
        let current = path.join("CURRENT");
        ensure!(
            fs::symlink_metadata(&current)
                .with_context(|| format!("Read RocksDB metadata for {}", current.display()))?
                .is_file(),
            "Expected a regular RocksDB CURRENT file at {}",
            current.display(),
        );
    }

    let scratch = tempfile::tempdir().context("Create scratch for RocksDB secondary handles")?;
    let checkpoints = CheckpointStore::get_read_only_handle(
        checkpoints_path,
        Some(scratch.path().join("checkpoints")),
        None,
        MetricConf::new("legacy_db_inspector_checkpoints"),
    );
    let genesis_checkpoint = checkpoints
        .certified_checkpoints
        .get(&0)?
        .context("Missing embedded genesis checkpoint")?;
    let genesis_checkpoint = genesis_checkpoint.inner();
    let embedded_genesis = *genesis_checkpoint.digest();
    ensure!(
        embedded_genesis == expected,
        "embedded genesis checkpoint digest mismatch: expected {expected}, found {embedded_genesis}",
    );
    ensure!(
        genesis_checkpoint.epoch == 0
            && genesis_checkpoint.sequence_number == 0
            && genesis_checkpoint.previous_digest.is_none()
            && genesis_checkpoint.end_of_epoch_data.is_none(),
        "Invalid embedded genesis checkpoint metadata",
    );

    let genesis = config.genesis().context("Load trusted node genesis")?;
    ensure!(
        *genesis.checkpoint().digest() == expected,
        "Trusted node genesis does not match the expected full digest",
    );
    let mut committee = genesis
        .committee()
        .context("Load trusted genesis committee")?;
    verify_index_and_contents(&checkpoints, genesis_checkpoint, &committee)
        .context("Verify embedded genesis checkpoint")?;

    let (executed_checkpoint, executed_digest) = checkpoints
        .watermarks
        .get(&CheckpointWatermark::HighestExecuted)?
        .context("Missing HighestExecuted checkpoint watermark")?;
    ensure!(
        executed_checkpoint > 0,
        "HighestExecuted checkpoint must be past genesis"
    );

    let authority = AuthorityPerpetualTables::get_read_only_handle(
        authority_path,
        Some(scratch.path().join("authority")),
        None,
        MetricConf::new("legacy_db_inspector_authority"),
    );
    let epoch_configuration = authority
        .epoch_start_configuration
        .get(&())?
        .context("Missing authority epoch start configuration")?;
    let epoch_state = epoch_configuration.epoch_start_state();
    let epoch = epoch_state.epoch();
    let protocol = epoch_state.protocol_version().as_u64();
    ensure!(
        protocol == args.expected_protocol,
        "Authority protocol mismatch: expected {}, found {protocol}",
        args.expected_protocol,
    );

    let mut previous = embedded_genesis;
    let mut epoch_start = embedded_genesis;
    let mut certified_protocol = genesis.mgo_system_object().protocol_version();
    for sequence in 1..=executed_checkpoint {
        let checkpoint = checkpoints
            .certified_checkpoints
            .get(&sequence)?
            .with_context(|| format!("Missing certified checkpoint {sequence}"))?;
        let checkpoint = checkpoint.inner();
        ensure!(
            checkpoint.sequence_number == sequence
                && checkpoint.epoch == committee.epoch()
                && checkpoint.previous_digest == Some(previous),
            "Certified checkpoint {sequence} does not extend its predecessor",
        );
        previous = *checkpoint.digest();
        if sequence == executed_checkpoint {
            ensure!(
                previous == executed_digest,
                "HighestExecuted digest does not match its certified checkpoint",
            );
            verify_index_and_contents(&checkpoints, checkpoint, &committee)
                .context("Verify HighestExecuted checkpoint")?;
        } else {
            checkpoint
                .verify_authority_signatures(&committee)
                .with_context(|| format!("Verify certified checkpoint {sequence}"))?;
        }

        // Reconfiguration can already be durable while HighestExecuted is the closing checkpoint.
        if sequence < executed_checkpoint || epoch != committee.epoch() {
            if let Some(end) = &checkpoint.end_of_epoch_data {
                committee = Committee::new(
                    committee
                        .epoch()
                        .checked_add(1)
                        .context("Invalid checkpoint epoch")?,
                    end.next_epoch_committee.iter().copied().collect(),
                );
                epoch_start = previous;
                certified_protocol = end.next_epoch_protocol_version.as_u64();
            }
        }
    }
    ensure!(
        epoch_state.get_mgo_committee() == committee
            && epoch_configuration.epoch_digest() == epoch_start,
        "Authority epoch configuration does not match the certified checkpoint chain",
    );
    ensure!(
        certified_protocol == protocol,
        "Authority protocol does not match the certified epoch protocol",
    );

    println!(
        "{}",
        json!({
            "genesis": embedded_genesis.base58_encode(),
            "genesis_hex": Hex::encode(embedded_genesis.inner()),
            "executed_checkpoint": executed_checkpoint,
            "executed_digest": executed_digest.base58_encode(),
            "epoch": epoch,
            "protocol": protocol,
        })
    );
    Ok(())
}

fn require_directory(path: &Path) -> Result<()> {
    ensure!(
        fs::symlink_metadata(path)
            .with_context(|| format!("Read database directory metadata for {}", path.display()))?
            .is_dir(),
        "Expected database directory at {}",
        path.display(),
    );
    Ok(())
}

fn verify_index_and_contents(
    store: &CheckpointStoreReadOnly,
    checkpoint: &CertifiedCheckpointSummary,
    committee: &Committee,
) -> Result<()> {
    let indexed = store
        .checkpoint_by_digest
        .get(checkpoint.digest())?
        .context("Missing checkpoint digest index entry")?;
    ensure!(
        indexed.inner().data() == checkpoint.data(),
        "Checkpoint digest index does not match its sequence entry",
    );
    let contents = store
        .checkpoint_content
        .get(&checkpoint.content_digest)?
        .context("Missing checkpoint contents")?;
    checkpoint.verify_with_contents(committee, Some(&contents))?;
    Ok(())
}
