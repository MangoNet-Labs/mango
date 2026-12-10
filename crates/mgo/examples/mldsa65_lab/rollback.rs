// Copyright (c) MangoNet Labs Ltd.
// SPDX-License-Identifier: Apache-2.0

use super::{
    check_processes, connect, execute_legacy_transfer, fresh_file, wait_for_progress,
    CheckpointDigest, Daemon, LegacyTransfer, MgoClient, NodeConfig, LEGACY_PROTOCOL, POLL,
    VALIDATORS,
};
use anyhow::{ensure, Context, Result};
use fastcrypto::{
    encoding::{Encoding, Hex},
    hash::{HashFunction, Sha256},
};
use mgo_swarm_config::network_config::NetworkConfig;
use serde_json::{json, Value};
use std::{
    fs::{self, File},
    io::Write,
    path::Path,
};
use tokio::time::{sleep, timeout, Duration, Instant};

pub(super) struct Rehearsal<'a> {
    pub previous: &'a Path,
    pub candidate: &'a Path,
    pub previous_db: &'a Path,
    pub network: &'a NetworkConfig,
    pub rpc: &'a str,
    pub genesis: CheckpointDigest,
    pub genesis_hex: &'a str,
    pub logs: &'a Path,
}

pub(super) struct Completed {
    pub replacement: Daemon,
    pub proof: Proof,
}

pub(super) struct Proof {
    receipt: Value,
    original: LegacyTransfer,
    rollback_write: LegacyTransfer,
}

impl Proof {
    pub(super) async fn verify_activated(self, client: &MgoClient) -> Result<Value> {
        let original = self.original.read_back(client).await?;
        let rollback_write = self.rollback_write.read_back(client).await?;
        ensure!(
            original == self.receipt["original_transaction"]
                && rollback_write == self.receipt["new_classical_write"],
            "The activated fullnode returned different rollback witnesses"
        );
        let candidate_checkpoint = client
            .read_api()
            .get_checkpoint(
                self.receipt["candidate_checkpoint"]
                    .as_u64()
                    .context("Missing candidate checkpoint")?
                    .into(),
            )
            .await?;
        ensure!(
            json!(candidate_checkpoint.digest) == self.receipt["candidate_checkpoint_digest"],
            "Activation changed the checkpoint observed before rollback"
        );
        Ok(json!({
            "receipt": self.receipt,
            "original_transaction_after_activation": original,
            "rollback_write_after_activation": rollback_write,
            "candidate_checkpoint_digest_after_activation": candidate_checkpoint.digest,
        }))
    }
}

/// Establish ownership of the fresh, generated validator paths before either binary runs.
pub(super) fn bind_fresh_validator(config: &NodeConfig, genesis_hex: &str) -> Result<()> {
    let consensus = config
        .consensus_config
        .as_ref()
        .context("Rollback validator requires a consensus database")?;
    for path in [&config.db_path, &consensus.db_path] {
        fs::create_dir_all(path)?;
        ensure!(
            fs::read_dir(path)?.next().is_none(),
            "The rehearsal can bind only an empty validator path"
        );
        let mut marker = fresh_file(&path.join(".mldsa65-local-genesis"))?;
        writeln!(marker, "mldsa65-local-genesis-v1\n{genesis_hex}")?;
        marker.sync_all()?;
    }
    Ok(())
}

impl Rehearsal<'_> {
    pub(super) async fn exercise(
        &self,
        nodes: &mut [Daemon],
        mut replacement: Daemon,
        events: &mut File,
    ) -> Result<Completed> {
        let original_client = connect(nodes, self.rpc, self.genesis).await?;
        require_previous_protocol(&original_client).await?;
        let original = execute_legacy_transfer(&original_client, self.network).await?;
        let original_receipt = original.read_back(&original_client).await?;
        let baseline = original_client
            .read_api()
            .get_latest_checkpoint_sequence_number()
            .await?;
        nodes[VALIDATORS].stop().await?;
        let retained = retained_files(self.previous_db)?;

        writeln!(
            events,
            "{}",
            replacement.start(self.candidate, self.genesis_hex, LEGACY_PROTOCOL, self.logs)?
        )?;
        let candidate_nodes = std::slice::from_mut(&mut replacement);
        let upgraded = connect(candidate_nodes, self.rpc, self.genesis).await?;
        let during_candidate = wait_for_progress(candidate_nodes, &upgraded, baseline).await?;
        require_previous_protocol(&upgraded).await?;
        ensure!(original.read_back(&upgraded).await? == original_receipt);
        let candidate_checkpoint = upgraded
            .read_api()
            .get_checkpoint(during_candidate.into())
            .await?;
        check_processes(&mut nodes[..VALIDATORS])?;

        let rollback_started = Instant::now();
        replacement.stop().await?;
        ensure!(
            retained_files(self.previous_db)? == retained,
            "The candidate changed the stopped previous fullnode database"
        );
        writeln!(
            events,
            "{}",
            nodes[VALIDATORS].start_legacy(self.previous, self.logs)?
        )?;
        let rolled_back = connect(nodes, self.rpc, self.genesis).await?;
        let executed = timeout(Duration::from_secs(60), async {
            loop {
                check_processes(nodes)?;
                let executed = rolled_back
                    .read_api()
                    .get_latest_checkpoint_sequence_number()
                    .await?;
                if executed >= during_candidate {
                    return Ok::<_, anyhow::Error>(executed);
                }
                sleep(POLL).await;
            }
        })
        .await
        .context("Previous fullnode could not recover to the candidate checkpoint")??;
        require_previous_protocol(&rolled_back).await?;
        ensure!(
            rolled_back
                .read_api()
                .get_checkpoint(during_candidate.into())
                .await?
                .digest
                == candidate_checkpoint.digest,
            "The previous fullnode returned a different checkpoint after rollback"
        );
        ensure!(original.read_back(&rolled_back).await? == original_receipt);
        let reader_ready_ms = rollback_started.elapsed().as_millis();
        let rollback_write = execute_legacy_transfer(&rolled_back, self.network).await?;
        ensure!(rollback_write.checkpoint > during_candidate);
        let rollback_receipt = rollback_write.read_back(&rolled_back).await?;
        require_previous_protocol(&rolled_back).await?;
        let receipt = json!({
            "status": "passed", "genesis": self.genesis, "protocol": LEGACY_PROTOCOL,
            "scope": "fullnode rollback with four unchanged previous-release validators",
            "retained_database_files": retained.len(),
            "retained_database_sha256": Hex::encode(Sha256::digest(serde_json::to_vec(&retained)?).as_ref()),
            "baseline_checkpoint": baseline, "candidate_checkpoint": during_candidate,
            "candidate_checkpoint_digest": candidate_checkpoint.digest,
            "previous_after_rollback_executed": executed,
            "original_transaction": original_receipt, "new_classical_write": rollback_receipt,
            "rollback_to_verified_read_ms": reader_ready_ms,
            "rollback_to_verified_write_ms": rollback_started.elapsed().as_millis(),
        });
        fresh_file(&self.logs.join("rollback-result.json"))?
            .write_all(&serde_json::to_vec_pretty(&receipt)?)?;
        Ok(Completed {
            replacement,
            proof: Proof {
                receipt,
                original,
                rollback_write,
            },
        })
    }
}

async fn require_previous_protocol(client: &MgoClient) -> Result<()> {
    let protocol = client.read_api().get_protocol_config(None).await?;
    ensure!(
        protocol.protocol_version.as_u64() == LEGACY_PROTOCOL
            && protocol.feature_flags.get("mldsa65_v1_auth") != Some(&true),
        "The fullnode is outside the previous protocol"
    );
    Ok(())
}

fn retained_files(root: &Path) -> Result<Vec<(String, String)>> {
    let mut pending = vec![root.to_path_buf()];
    let mut files = Vec::new();
    while let Some(directory) = pending.pop() {
        for entry in fs::read_dir(directory)? {
            let entry = entry?;
            let path = entry.path();
            let kind = entry.file_type()?;
            if kind.is_dir() {
                pending.push(path);
            } else {
                ensure!(
                    kind.is_file(),
                    "Unexpected non-file entry in the stopped fullnode database"
                );
                files.push((
                    path.strip_prefix(root)?.to_string_lossy().into_owned(),
                    Hex::encode(Sha256::digest(fs::read(&path)?).as_ref()),
                ));
            }
        }
    }
    ensure!(!files.is_empty(), "The retained previous database is empty");
    files.sort_unstable();
    Ok(files)
}
