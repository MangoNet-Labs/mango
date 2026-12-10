// Copyright (c) MangoNet Labs Ltd.
// SPDX-License-Identifier: Apache-2.0

//! Exercise a stake-gated protocol upgrade with five separate local processes.

use anyhow::{bail, ensure, Context, Result};
use clap::Parser;
use fastcrypto::{
    encoding::{Encoding, Hex},
    traits::KeyPair,
};
use mgo_config::NodeConfig;
use mgo_json_rpc_types::{
    Checkpoint, Coin, MgoObjectDataOptions, MgoProtocolConfigValue, MgoTransactionBlockResponse,
    MgoTransactionBlockResponseOptions, ObjectChange,
};
use mgo_protocol_config::ProtocolVersion;
use mgo_sdk::{
    error::Error as SdkError, json_rpc_error::Error as RpcError, MgoClient, MgoClientBuilder,
};
use mgo_swarm_config::{
    genesis_config::{GenesisConfig, ValidatorGenesisConfigBuilder},
    network_config_builder::ConfigBuilder,
    node_config_builder::FullnodeConfigBuilder,
};
use mgo_types::{
    base_types::{ExecutionData, MgoAddress, ObjectID},
    digests::{ChainIdentifier, CheckpointDigest, TransactionDigest},
    full_checkpoint_content::CheckpointData,
    messages_checkpoint::FullCheckpointContents,
    mldsa65_v1_authenticator::{Mldsa65V1Authenticator, Mldsa65V1KeyPair},
    object::Owner,
    transaction::{Transaction, TransactionData},
};
use rand::{rngs::OsRng, RngCore};
use serde_json::{json, Value};
use std::{
    collections::HashSet,
    fs::{self, File, OpenOptions},
    io::Write,
    net::{IpAddr, Ipv4Addr},
    num::NonZeroUsize,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{
    process::{Child, Command},
    time::{sleep, timeout, Instant},
};
use zeroize::Zeroizing;

#[path = "mldsa65_lab/browser_transfer.rs"]
mod browser_transfer;

#[path = "mldsa65_lab/rollback.rs"]
mod rollback;

#[path = "mldsa65_lab/snapshot.rs"]
mod snapshot;

const VALIDATORS: usize = 4;
const PRE_ACTIVATION: u64 = 4;
const ACTIVATION: u64 = 5;
const LEGACY_PROTOCOL: u64 = 3;
const GUEST_EXCHANGE: &str = "/mnt/mango-control";
const EPOCH_DURATION_MS: u64 = 30_000;
const GAS_BUDGET: u64 = 100_000_000;
const POLL: Duration = Duration::from_millis(300);

#[derive(Parser)]
struct Args {
    /// Path to the lab-capable standalone node binary.
    #[arg(long)]
    node: PathBuf,
    /// Path to the standalone node built with default features.
    #[arg(long, required_unless_present = "snapshot_source")]
    default_node: Option<PathBuf>,
    /// A fresh output directory for public evidence and subprocess logs.
    #[arg(long)]
    logs: PathBuf,
    /// Export executed checkpoints for a separate old-reader compatibility check.
    #[arg(long)]
    export_checkpoints: bool,
    /// Optional pre-PQ official node for a separately recorded startup comparison.
    #[arg(long)]
    legacy_node: Option<PathBuf>,
    /// Start with the previous v3 binary, rehearse fullnode failback, then upgrade this chain.
    #[arg(long, conflicts_with_all = ["guest_rollout", "legacy_node", "snapshot_source"])]
    rollback_node: Option<PathBuf>,
    /// Use the five private guest supervisors and roll from the unmodified v3 daemon.
    #[arg(long, conflicts_with = "legacy_node")]
    guest_rollout: bool,
    /// Keep the successful local chain live for follow-on checks.
    #[arg(long, default_value_t = 0,
          value_parser = clap::value_parser!(u64).range(0..=86_400))]
    hold_open_seconds: u64,
    /// Fund one browser-generated public address and prepare a local V1 transfer.
    #[arg(long, conflicts_with_all = ["guest_rollout", "snapshot_source"])]
    browser_account: Option<MgoAddress>,
    /// Exercise fresh classical and PQ transfers through a native snapshot restore.
    #[arg(long, conflicts_with = "snapshot_source")]
    recovery_writes: bool,
    /// Pinned standalone fullnode executable inside the isolated fullnode guest.
    #[arg(long, requires_all = ["guest_rollout", "recovery_writes"])]
    guest_recovery_node: Option<PathBuf>,
    /// Use an existing private fullnode configuration as the public genesis and peer source.
    #[arg(long, requires_all = ["snapshot_genesis", "snapshot_transaction"],
          conflicts_with_all = ["guest_rollout", "legacy_node", "export_checkpoints", "hold_open_seconds"])]
    snapshot_source: Option<PathBuf>,
    /// The expected full genesis digest of the running local network.
    #[arg(long, requires = "snapshot_source")]
    snapshot_genesis: Option<CheckpointDigest>,
    /// An existing local V1 transaction that must be recoverable from the snapshot.
    #[arg(long, requires = "snapshot_source")]
    snapshot_transaction: Option<TransactionDigest>,
    /// Restore a retained backup from the same private chain without recapturing it.
    #[arg(long, requires = "snapshot_source")]
    snapshot_backup: Option<PathBuf>,
    /// Prewarm from a retained backup and reserve time to produce a newer backup.
    #[arg(long, requires = "snapshot_backup")]
    refresh_snapshot: bool,
    /// Read just the public fields recorded by --snapshot-export-source.
    #[arg(
        long,
        requires = "snapshot_source",
        conflicts_with = "snapshot_export_source"
    )]
    snapshot_public_source: bool,
    /// Export only this private chain's genesis and loopback peer endpoints.
    #[arg(
        long,
        requires = "snapshot_source",
        conflicts_with = "refresh_snapshot"
    )]
    snapshot_export_source: Option<PathBuf>,
}

struct Daemon {
    name: String,
    config: PathBuf,
    config_dir: PathBuf,
    admin_port: u16,
    generation: usize,
    child: Option<Child>,
}

impl Daemon {
    fn prepare(name: String, config: &NodeConfig, lab_dir: &Path) -> Result<Self> {
        let config_dir = lab_dir.join(&name);
        fs::create_dir(&config_dir)?;
        let config_path = config_dir.join("node.yaml");
        // The YAML includes disposable validator keys. Keep it inside the
        // private temporary directory, separate from retained evidence.
        let mut file = fresh_file(&config_path)?;
        file.write_all(serde_yaml::to_string(config)?.as_bytes())?;
        Ok(Self {
            name,
            config: config_path,
            config_dir,
            admin_port: config.admin_interface_port,
            generation: 0,
            child: None,
        })
    }

    fn start(&mut self, node: &Path, genesis: &str, max: u64, logs: &Path) -> Result<Value> {
        self.launch(node, Some(genesis), max, None, logs)
    }

    fn start_legacy(&mut self, node: &Path, logs: &Path) -> Result<Value> {
        self.launch(node, None, LEGACY_PROTOCOL, None, logs)
    }

    fn launch(
        &mut self,
        node: &Path,
        genesis: Option<&str>,
        max: u64,
        guest: Option<Ipv4Addr>,
        logs: &Path,
    ) -> Result<Value> {
        ensure!(self.child.is_none(), "{} is already running", self.name);
        self.generation += 1;
        let log_name = format!("{}-{}.log", self.name, self.generation);
        let log = fresh_file(&logs.join(&log_name))?;
        let mut command = Command::new(node);
        command.arg("--config-path").arg(&self.config);
        if let Some(genesis) = genesis {
            command.args([
                "--experimental-local-pq",
                "--experimental-local-genesis",
                genesis,
                "--experimental-local-max-protocol",
                &max.to_string(),
            ]);
        }
        if let Some(guest) = guest {
            command.args(["--experimental-local-guest-ip", &guest.to_string()]);
        }
        let child = command
            .env_clear()
            .env("MGO_CONFIG_DIR", &self.config_dir)
            .env("RUST_LOG", "warn,mgo_node=info,mgo_core::authority=info")
            .env("TOKIO_WORKER_THREADS", "1")
            .env("RPC_WORKER_THREAD", "1")
            .env("RAYON_NUM_THREADS", "1")
            .current_dir(&self.config_dir)
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log)
            .kill_on_drop(true)
            .spawn()
            .with_context(|| format!("Starting {}", self.name))?;
        let pid = child.id().context("New process has no PID")?;
        self.child = Some(child);
        Ok(json!({
            "node": self.name, "pid": pid, "advertised_max": max, "log": log_name,
            "legacy_binary": genesis.is_none(),
        }))
    }

    async fn stop(&mut self) -> Result<()> {
        let Some(mut child) = self.child.take() else {
            return Ok(());
        };
        if let Some(pid) = child.id() {
            let signal = Command::new("/bin/kill")
                .args(["-TERM", &pid.to_string()])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .await?;
            ensure!(signal.success(), "Could not stop {} ({pid})", self.name);
        }
        let status = timeout(Duration::from_secs(15), child.wait())
            .await
            .with_context(|| format!("{} did not shut down on SIGTERM", self.name))??;
        ensure!(status.success(), "{} exited with {status}", self.name);
        Ok(())
    }
}

fn fresh_file(path: &Path) -> Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    Ok(options.open(path)?)
}

fn require_only_loopback() -> Result<()> {
    let names = fs::read_dir("/sys/class/net")
        .context("Run this lab in a Linux network namespace")?
        .map(|entry| Ok(entry?.file_name()))
        .collect::<Result<Vec<_>>>()?;
    ensure!(
        names.len() == 1 && names[0] == "lo",
        "The lab requires a loopback-only network namespace"
    );
    Ok(())
}

fn guest_ip(index: usize) -> Ipv4Addr {
    Ipv4Addr::new(192, 0, 2, 11 + index as u8)
}

fn check_config(config: &mut NodeConfig, guest: Option<Ipv4Addr>) -> Result<()> {
    ensure!(
        config.supported_protocol_versions.is_none(),
        "Node YAML must omit supported versions"
    );
    let local = |ip: IpAddr| ip.is_loopback() || guest.map(IpAddr::V4) == Some(ip);
    ensure!(
        config.json_rpc_address.ip().is_loopback()
            && config.metrics_address.ip().is_loopback()
            && local(config.p2p_config.listen_address.ip()),
        "Invalid lab listener"
    );
    let authority_socket = config
        .network_address
        .to_socket_addr()
        .map_err(|error| anyhow::anyhow!("Invalid authority socket: {error}"))?;
    ensure!(
        local(authority_socket.ip()),
        "Invalid lab authority listener"
    );
    for address in config.p2p_config.external_address.iter().chain(
        config
            .p2p_config
            .seed_peers
            .iter()
            .map(|peer| &peer.address),
    ) {
        let address = address.to_string();
        let valid = if guest.is_some() {
            (0..=VALIDATORS).any(|index| address.starts_with(&format!("/ip4/{}/", guest_ip(index))))
        } else {
            address.starts_with("/ip4/127.0.0.1/")
        };
        ensure!(valid, "P2P peer is outside the lab");
    }
    if let Some(consensus) = &config.consensus_config {
        let consensus_socket = consensus
            .address
            .to_socket_addr()
            .map_err(|error| anyhow::anyhow!("Invalid consensus socket: {error}"))?;
        ensure!(
            local(consensus_socket.ip()),
            "Invalid lab consensus listener"
        );
    }
    config.zklogin_oauth_providers.clear();
    config.transaction_kv_store_read_config.base_url.clear();
    Ok(())
}

fn check_processes(nodes: &mut [Daemon]) -> Result<()> {
    for node in nodes {
        let child = node.child.as_mut().context("Lab daemon is not running")?;
        if let Some(status) = child.try_wait()? {
            bail!("{} exited early with {status}", node.name);
        }
    }
    Ok(())
}

async fn connect(nodes: &mut [Daemon], rpc: &str, genesis: CheckpointDigest) -> Result<MgoClient> {
    connect_with_rpc_timeout(nodes, rpc, genesis, Duration::from_secs(5)).await
}

async fn connect_with_rpc_timeout(
    nodes: &mut [Daemon],
    rpc: &str,
    genesis: CheckpointDigest,
    request_timeout: Duration,
) -> Result<MgoClient> {
    let deadline = Instant::now() + Duration::from_secs(45);
    loop {
        check_processes(nodes)?;
        if let Ok(client) = MgoClientBuilder::default()
            .request_timeout(request_timeout)
            .build(rpc)
            .await
        {
            if let Ok(checkpoint) = client.read_api().get_checkpoint(0_u64.into()).await {
                ensure!(
                    checkpoint.digest == genesis,
                    "Fullnode returned the wrong genesis checkpoint"
                );
                return Ok(client);
            }
        }
        ensure!(
            Instant::now() < deadline,
            "Timed out waiting for fullnode RPC"
        );
        sleep(POLL).await;
    }
}

async fn capability_snapshot(
    nodes: &mut [Daemon],
    http: &reqwest::Client,
    high_count: usize,
    initial_version: u64,
    guest_rollout: bool,
) -> Result<String> {
    let url = format!("http://127.0.0.1:{}/capabilities", nodes[0].admin_port);
    let high = format!("max: {:?}", ProtocolVersion::new(ACTIVATION));
    let low = format!("max: {:?}", ProtocolVersion::new(initial_version));
    let deadline = Instant::now() + Duration::from_secs(45);
    loop {
        check_processes(nodes)?;
        let data = if guest_rollout {
            fs::read_to_string(Path::new(GUEST_EXCHANGE).join("validator-0/capabilities.txt")).ok()
        } else {
            match http.get(&url).send().await {
                Ok(response) if response.status().is_success() => Some(response.text().await?),
                _ => None,
            }
        };
        if let Some(data) = data {
            // The current admin route prints its successful result as a
            // single Debug vector. Count entries, not output lines.
            let records: Vec<_> = data.split("AuthorityCapabilities { ").skip(1).collect();
            let matching_limits = records
                .iter()
                .filter(|record| record.contains(&high))
                .count()
                == high_count
                && records
                    .iter()
                    .filter(|record| record.contains(&low))
                    .count()
                    == VALIDATORS - high_count;
            if records.len() == VALIDATORS && matching_limits {
                let package_sets = records
                    .iter()
                    .map(|record| {
                        record
                            .split_once("available_system_packages: [")
                            .and_then(|(_, packages)| packages.split_once("] }"))
                            .map(|(packages, _)| packages)
                    })
                    .collect::<HashSet<_>>();
                ensure!(
                    package_sets.len() == 1
                        && !package_sets.contains(&None)
                        && !package_sets.contains(&Some("")),
                    "Nodes advertise different or empty package sets"
                );
                return Ok(data);
            }
        }
        ensure!(
            Instant::now() < deadline,
            "Timed out waiting for {high_count} v5 capability records"
        );
        sleep(POLL).await;
    }
}

async fn wait_for_progress(nodes: &mut [Daemon], client: &MgoClient, before: u64) -> Result<u64> {
    let deadline = Instant::now() + Duration::from_secs(35);
    loop {
        check_processes(nodes)?;
        let after = client
            .read_api()
            .get_latest_checkpoint_sequence_number()
            .await?;
        if after > before {
            return Ok(after);
        }
        ensure!(
            Instant::now() < deadline,
            "Checkpoint progress stopped at {before}"
        );
        sleep(POLL).await;
    }
}

async fn boundary(
    nodes: &mut [Daemon],
    client: &MgoClient,
    mut cursor: u64,
    target: u64,
) -> Result<Checkpoint> {
    let deadline = Instant::now() + Duration::from_secs(90);
    loop {
        check_processes(nodes)?;
        let latest = client
            .read_api()
            .get_latest_checkpoint_sequence_number()
            .await?;
        while cursor <= latest {
            let checkpoint = client.read_api().get_checkpoint(cursor.into()).await?;
            cursor += 1;
            if let Some(end) = &checkpoint.end_of_epoch_data {
                let next = end.next_epoch_protocol_version.as_u64();
                ensure!(next <= target, "Unexpected upgrade to protocol {next}");
                if next == target {
                    let state = client
                        .governance_api()
                        .get_latest_mgo_system_state()
                        .await?;
                    if state.epoch > checkpoint.epoch {
                        ensure!(
                            state.protocol_version == target,
                            "Executed protocol differs from the boundary"
                        );
                    } else {
                        // A checkpoint can be served before the epoch state is executed.
                        cursor = checkpoint.sequence_number;
                        break;
                    }
                    return Ok(checkpoint);
                }
            }
        }
        ensure!(
            Instant::now() < deadline,
            "Timed out waiting for protocol {target} checkpoint"
        );
        sleep(POLL).await;
    }
}

fn validator_readiness(log: &str, epoch: u64) -> Option<(&str, &str, &str)> {
    let epoch_field = format!("next_epoch={epoch}");
    let protocol_field = format!("current protocol version is now ProtocolVersion({ACTIVATION})");
    let mut lines = log.lines();
    let start = lines.find(|line| {
        line.contains("About to reconfigure the system.")
            && line.split_whitespace().any(|field| field == epoch_field)
    })?;
    let protocol = lines.find(|line| line.contains(&protocol_field))?;
    let end = lines.find(|line| line.contains("Reconfiguration finished"))?;
    Some((start, protocol, end))
}

async fn wait_for_validator_readiness(nodes: &mut [Daemon], logs: &Path, epoch: u64) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(25);
    loop {
        check_processes(nodes)?;
        let mut ready = Vec::new();
        for node in &nodes[..VALIDATORS] {
            let log_name = format!("{}-{}.log", node.name, node.generation);
            let text = fs::read_to_string(logs.join(&log_name))?;
            if let Some((begin, protocol, end)) = validator_readiness(&text, epoch) {
                ready.push(json!({
                    "node": node.name,
                    "log": log_name,
                    "epoch": epoch,
                    "protocol": ACTIVATION,
                    "begin": begin,
                    "configured": protocol,
                    "completed": end,
                }));
            }
        }
        if ready.len() == VALIDATORS {
            serde_json::to_writer_pretty(
                fresh_file(&logs.join("validator-readiness.json"))?,
                &ready,
            )?;
            return Ok(());
        }
        ensure!(
            Instant::now() < deadline,
            "Only {} of {VALIDATORS} validators completed reconfiguration to epoch {epoch}",
            ready.len()
        );
        sleep(POLL).await;
    }
}

async fn coin(client: &MgoClient, owner: MgoAddress, amount: u64) -> Result<Coin> {
    let minimum = GAS_BUDGET
        .checked_add(amount)
        .context("Gas and amount overflow")?;
    let mut cursor = None;
    let mut seen = HashSet::new();
    loop {
        let page = client
            .coin_read_api()
            .get_coins(owner, None, cursor, Some(50))
            .await?;
        if let Some(coin) = page.data.into_iter().find(|coin| coin.balance >= minimum) {
            return Ok(coin);
        }
        ensure!(
            page.has_next_page,
            "No disposable gas coin covers {minimum} MIST"
        );
        let next = page
            .next_cursor
            .context("The gas coin page is missing its next cursor")?;
        ensure!(seen.insert(next), "The gas coin cursor repeated");
        cursor = Some(next);
    }
}

async fn submit(
    client: &MgoClient,
    tx: Transaction,
) -> std::result::Result<MgoTransactionBlockResponse, SdkError> {
    client
        .quorum_driver_api()
        .execute_transaction_block(
            tx,
            MgoTransactionBlockResponseOptions::new()
                .with_effects()
                .with_object_changes(),
            None,
        )
        .await
}

async fn owner(client: &MgoClient, id: ObjectID) -> Result<Owner> {
    client
        .read_api()
        .get_object_with_options(id, MgoObjectDataOptions::new().with_owner())
        .await?
        .into_object()?
        .owner
        .context("Missing object owner")
}

fn rejection(
    result: std::result::Result<MgoTransactionBlockResponse, SdkError>,
    fragments: &[&str],
) -> Result<Value> {
    let err = result
        .err()
        .context("RPC accepted a transaction that should be rejected")?;
    let rpc = match err {
        SdkError::RpcError(error) => RpcError::from(error),
        SdkError::JsonRpcError(error) => error,
        other => bail!("Expected a transaction rejection, received {other}"),
    };
    let message = rpc.message.to_ascii_lowercase();
    ensure!(
        rpc.is_execution_error() && fragments.iter().any(|part| message.contains(part)),
        "Unexpected RPC rejection {}: {}",
        rpc.code,
        rpc.message
    );
    Ok(json!({"code": rpc.code, "message": rpc.message}))
}

async fn check_default_binary(
    path: &Path,
    scratch: &Path,
    genesis: &str,
    logs: &Path,
) -> Result<Value> {
    let result = timeout(
        Duration::from_secs(10),
        Command::new(path)
            .args(["--config-path"])
            .arg(scratch.join("unused.yaml"))
            .args([
                "--experimental-local-pq",
                "--experimental-local-genesis",
                genesis,
            ])
            .env_clear()
            .current_dir(scratch)
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await??;
    fresh_file(&logs.join("default-lab-flag.stderr"))?.write_all(&result.stderr)?;
    let err = String::from_utf8_lossy(&result.stderr);
    ensure!(
        result.status.code() == Some(2)
            && err.contains("unexpected argument")
            && err.contains("--experimental-local-pq"),
        "Default binary did not reject the local flag in its argument parser"
    );
    Ok(json!({"exit": result.status.code(), "check": "default CLI rejects local lab opt-in"}))
}

async fn wait_for_checkpointed(client: &MgoClient, digest: TransactionDigest) -> Result<u64> {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let response = client
            .read_api()
            .get_transaction_with_options(
                digest,
                MgoTransactionBlockResponseOptions::new().with_effects(),
            )
            .await?;
        ensure!(
            response.status_ok() == Some(true),
            "PQ transaction did not execute"
        );
        if let Some(sequence) = response.checkpoint {
            let checkpoint = client.read_api().get_checkpoint(sequence.into()).await?;
            ensure!(
                checkpoint.transactions.contains(&digest),
                "Checkpoint does not include the PQ transaction"
            );
            return Ok(sequence);
        }
        ensure!(
            Instant::now() < deadline,
            "Timed out waiting for a finalized PQ checkpoint"
        );
        sleep(POLL).await;
    }
}

struct LegacyTransfer {
    transaction: TransactionDigest,
    checkpoint: u64,
    checkpoint_digest: CheckpointDigest,
    object: ObjectID,
    recipient: MgoAddress,
}

impl LegacyTransfer {
    async fn read_back(&self, client: &MgoClient) -> Result<Value> {
        let checkpoint = client
            .read_api()
            .get_checkpoint(self.checkpoint.into())
            .await?;
        ensure!(
            checkpoint.digest == self.checkpoint_digest
                && checkpoint.transactions.contains(&self.transaction)
                && wait_for_checkpointed(client, self.transaction).await? == self.checkpoint
                && owner(client, self.object).await? == Owner::AddressOwner(self.recipient),
            "Legacy transaction, checkpoint or output owner changed"
        );
        Ok(json!({
            "transaction": self.transaction,
            "checkpoint": self.checkpoint,
            "checkpoint_digest": self.checkpoint_digest,
            "object": self.object,
            "recipient": self.recipient,
        }))
    }
}

async fn execute_legacy_transfer(
    client: &MgoClient,
    network: &mgo_swarm_config::network_config::NetworkConfig,
) -> Result<LegacyTransfer> {
    let funding_key = &network.account_keys[0];
    let sender = MgoAddress::from(funding_key.public());
    let recipient = MgoAddress::from(network.account_keys[1].public());
    let amount = 1_000_000;
    let gas = coin(client, sender, amount).await?;
    let price = client.governance_api().get_reference_gas_price().await?;
    let transaction = Transaction::from_data_and_signer(
        TransactionData::new_transfer_mgo(
            recipient,
            sender,
            Some(amount),
            gas.object_ref(),
            GAS_BUDGET,
            price,
        ),
        vec![funding_key],
    );
    let response = submit(client, transaction).await?;
    ensure!(response.status_ok() == Some(true), "Legacy transfer failed");
    let object = response
        .object_changes
        .as_ref()
        .context("Missing legacy transfer object changes")?
        .iter()
        .find_map(|change| match change {
            ObjectChange::Created {
                object_id,
                owner: Owner::AddressOwner(address),
                ..
            } if *address == recipient => Some(*object_id),
            _ => None,
        })
        .context("Missing legacy transfer output")?;
    let checkpoint = wait_for_checkpointed(client, response.digest).await?;
    let certified = client.read_api().get_checkpoint(checkpoint.into()).await?;
    Ok(LegacyTransfer {
        transaction: response.digest,
        checkpoint,
        checkpoint_digest: certified.digest,
        object,
        recipient,
    })
}

fn export_checkpoint(
    logs: &Path,
    label: &str,
    sequence: u64,
    expected_digest: CheckpointDigest,
    expected_transaction: Option<TransactionDigest>,
) -> Result<()> {
    let root = logs.join("checkpoints");
    fs::create_dir_all(&root)?;
    let destination = root.join(label);
    fs::create_dir(&destination)?;
    let original = fs::read(logs.join("ingestion").join(format!("{sequence}.chk")))?;
    let (encoding, data) = original
        .split_first()
        .context("Missing checkpoint blob encoding")?;
    ensure!(*encoding == 1, "Unexpected checkpoint blob encoding");
    let checkpoint: CheckpointData = bcs::from_bytes(data)?;
    let summary = &checkpoint.checkpoint_summary;
    ensure!(
        summary.sequence_number == sequence && *summary.digest() == expected_digest,
        "Export does not match the checkpoint observed through RPC"
    );
    if let Some(digest) = expected_transaction {
        ensure!(
            checkpoint
                .transactions
                .iter()
                .any(|tx| *tx.transaction.digest() == digest),
            "Export does not contain the selected transaction"
        );
    }
    let full = FullCheckpointContents::from_contents_and_execution_data(
        checkpoint.checkpoint_contents.clone(),
        checkpoint
            .transactions
            .into_iter()
            .map(|tx| ExecutionData::new(tx.transaction, tx.effects)),
    );
    full.verify_digests(summary.content_digest)?;
    for (name, bytes) in [
        ("checkpoint.chk", original),
        ("summary.bcs", bcs::to_bytes(summary)?),
        (
            "contents.bcs",
            bcs::to_bytes(&checkpoint.checkpoint_contents)?,
        ),
        ("full.bcs", bcs::to_bytes(&full)?),
    ] {
        fresh_file(&destination.join(name))?.write_all(&bytes)?;
    }
    let metadata = json!({
        "sequence": sequence, "digest": expected_digest, "epoch": summary.epoch,
        "target_transaction": expected_transaction,
    });
    fresh_file(&destination.join("sample.json"))?
        .write_all(serde_json::to_string_pretty(&metadata)?.as_bytes())?;
    Ok(())
}

async fn compare_legacy_startup(
    legacy: &Path,
    v4_network: &mgo_swarm_config::network_config::NetworkConfig,
    directory: &Path,
    logs: &Path,
) -> Result<Value> {
    let v3_dir = directory.join("legacy-v3");
    fs::create_dir(&v3_dir)?;
    let v3_network = ConfigBuilder::new(&v3_dir)
        .committee_size(NonZeroUsize::new(VALIDATORS).unwrap())
        .with_genesis_config(GenesisConfig::custom_genesis(2, 1))
        .with_protocol_version(ProtocolVersion::new(3))
        .with_epoch_duration(EPOCH_DURATION_MS)
        .build();
    let mut results = Vec::new();
    for (version, network) in [(3, &v3_network), (4, v4_network)] {
        let mut config = FullnodeConfigBuilder::new()
            .with_config_directory(directory.to_owned())
            .with_db_path(directory.join(format!("legacy-probe-db-{version}")))
            .build(&mut OsRng, network);
        check_config(&mut config, None)?;
        let daemon = Daemon::prepare(format!("legacy-probe-{version}"), &config, directory)?;
        let log_name = format!("legacy-probe-{version}.log");
        let log = fresh_file(&logs.join(&log_name))?;
        let mut child = Command::new(legacy)
            .arg("--config-path")
            .arg(&daemon.config)
            .env_clear()
            .env("MGO_CONFIG_DIR", &daemon.config_dir)
            .env("RUST_LOG", "warn,mgo_node=info")
            .env("TOKIO_WORKER_THREADS", "1")
            .env("RPC_WORKER_THREAD", "1")
            .env("RAYON_NUM_THREADS", "1")
            .current_dir(&daemon.config_dir)
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log)
            .kill_on_drop(true)
            .spawn()
            .context("Run the pre-PQ daemon")?;
        let expected = *network.genesis.checkpoint().digest();
        let rpc = format!("http://{}", config.json_rpc_address);
        let mut ready = false;
        let mut rpc_attempts = 0;
        let deadline = Instant::now() + Duration::from_secs(25);
        let status = loop {
            rpc_attempts += 1;
            if let Ok(client) = MgoClientBuilder::default()
                .request_timeout(Duration::from_secs(2))
                .build(&rpc)
                .await
            {
                if let Ok(checkpoint) = client.read_api().get_checkpoint(0_u64.into()).await {
                    ensure!(
                        version == 3,
                        "Legacy v4 probe unexpectedly reached checkpoint RPC"
                    );
                    ensure!(
                        checkpoint.digest == expected,
                        "Legacy control returned wrong genesis"
                    );
                    ready = true;
                    let pid = child.id().context("Legacy control lost its PID")?;
                    let signal = Command::new("/bin/kill")
                        .args(["-TERM", &pid.to_string()])
                        .status()
                        .await?;
                    ensure!(signal.success(), "Could not stop the legacy control");
                    break timeout(Duration::from_secs(15), child.wait()).await??;
                }
            }
            if let Some(status) = child.try_wait()? {
                break status;
            }
            ensure!(
                Instant::now() < deadline,
                "Legacy probe {version} did not reach an outcome"
            );
            sleep(POLL).await;
        };
        if version == 3 {
            ensure!(
                ready && status.success(),
                "Legacy v3 control did not serve checkpoint 0"
            );
        } else {
            let output = fs::read_to_string(logs.join(&log_name))?;
            ensure!(
                output.contains("ProtocolVersion(4)")
                    && output.contains("panicked at crates/mgo-protocol-config/")
                    && !output.contains("MgoNode started!"),
                "Legacy v4 probe did not record the expected protocol-version rejection"
            );
        }
        results.push(json!({
            "genesis_protocol": version, "genesis_checkpoint": expected,
            "served_checkpoint_zero": ready, "exit_code": status.code(),
            "termination": status.to_string(), "log": log_name, "rpc_attempts": rpc_attempts,
        }));
    }
    Ok(json!(results))
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let args = Args::parse();
    ensure!(
        !(args.guest_rollout && args.recovery_writes) || args.guest_recovery_node.is_some(),
        "Recovery in the fullnode guest requires the pinned standalone guest executable"
    );
    if args.guest_rollout && args.hold_open_seconds > 0 {
        ensure!(
            args.guest_recovery_node.is_some() && (15..=600).contains(&args.hold_open_seconds),
            "Guest hold requires successful snapshot recovery and a window of 15 to 600 seconds"
        );
    }
    if args.browser_account.is_some() {
        ensure!(
            (60..=600).contains(&args.hold_open_seconds),
            "Browser rehearsal requires a hold window of 60 to 600 seconds"
        );
    }
    if let Some(source) = args.snapshot_source.as_deref() {
        require_only_loopback()?;
        let genesis = args
            .snapshot_genesis
            .context("Missing snapshot genesis digest")?;
        let source =
            snapshot::RecoverySource::load(source, args.snapshot_public_source, genesis, None)?;
        if let Some(output) = args.snapshot_export_source.as_deref() {
            return source.write_public(output);
        }
        let runtime = if args.refresh_snapshot {
            snapshot::REFRESH_RUNTIME
        } else {
            Duration::from_secs(320)
        };
        return timeout(
            runtime,
            snapshot::recover(
                &args.node,
                &args.logs,
                source,
                genesis,
                args.snapshot_transaction
                    .context("Missing snapshot transaction")?,
                snapshot::RecoveryOptions {
                    retained_backup: args.snapshot_backup.as_deref(),
                    refresh_snapshot: args.refresh_snapshot,
                    ..Default::default()
                },
            ),
        )
        .await
        .context("Native snapshot recovery timed out")?;
    }
    let limit = if args.guest_rollout {
        ensure!(
            fs::read_to_string("/sys/class/net/eth0/type")?.trim() == "1"
                && Path::new(GUEST_EXCHANGE)
                    .join("fullnode/guest-evidence.txt")
                    .is_file(),
            "The guest controller must run inside the isolated fullnode guest"
        );
        360
    } else if args.rollback_node.is_some() {
        require_only_loopback()?;
        410
    } else {
        require_only_loopback()?;
        240
    };
    let deadline = Duration::from_secs(limit + args.hold_open_seconds)
        + args
            .recovery_writes
            .then_some(snapshot::WRITE_RUNTIME)
            .unwrap_or_default();
    timeout(deadline, lab(args))
        .await
        .context("Standalone lab timed out")?
}

async fn lab(args: Args) -> Result<()> {
    let node = args.node.canonicalize()?;
    let default_node = args
        .default_node
        .context("Missing default guard binary")?
        .canonicalize()?;
    ensure!(
        node != default_node,
        "Use separately built default and lab node binaries"
    );
    let previous = args
        .rollback_node
        .as_ref()
        .map(|path| path.canonicalize())
        .transpose()?;
    ensure!(
        previous
            .as_ref()
            .is_none_or(|path| path != &node && path != &default_node),
        "The pinned previous artifact must be separate from the current builds"
    );
    fs::create_dir(&args.logs).context("The log directory must be a fresh path")?;
    let logs = args.logs.canonicalize()?;
    let temporary = tempfile::tempdir()?;
    let directory = temporary.path().canonicalize()?;
    let initial_version = if args.guest_rollout || previous.is_some() {
        LEGACY_PROTOCOL
    } else {
        PRE_ACTIVATION
    };
    let builder = ConfigBuilder::new(&directory)
        .with_genesis_config(GenesisConfig::custom_genesis(2, 1))
        .with_protocol_version(ProtocolVersion::new(initial_version))
        .with_epoch_duration(EPOCH_DURATION_MS);
    let network = if args.guest_rollout {
        let validators = (0..VALIDATORS)
            .map(|index| {
                let mut validator = ValidatorGenesisConfigBuilder::new()
                    .with_ip(guest_ip(index).to_string())
                    .with_p2p_listen_ip_address(guest_ip(index).into())
                    .with_deterministic_ports(9100)
                    .build(&mut OsRng);
                // The deterministic test helper adds an HTTP suffix even
                // to UDP endpoints. Publish the actual datagram addresses.
                for address in [
                    &mut validator.p2p_address,
                    &mut validator.narwhal_primary_address,
                    &mut validator.narwhal_worker_address,
                ] {
                    if address.to_string().ends_with("/http") {
                        address.pop();
                    }
                }
                validator
            })
            .collect();
        builder.with_validators(validators).build()
    } else {
        builder
            .committee_size(NonZeroUsize::new(VALIDATORS).unwrap())
            .build()
    };
    let genesis = *network.genesis.checkpoint().digest();
    let chain = ChainIdentifier::from(genesis);
    let genesis_hex = Hex::encode(chain.as_bytes());
    let default_guard =
        check_default_binary(&default_node, &directory, &genesis_hex, &logs).await?;
    let guest_recovery_node = args
        .guest_recovery_node
        .as_ref()
        .map(|path| path.canonicalize())
        .transpose()?;
    if let Some(recovery) = &guest_recovery_node {
        ensure!(
            recovery == Path::new("/mnt/mangolab/guest-node")
                && recovery != &node
                && recovery != &default_node,
            "Use the pinned guest-node executable on the read-only fullnode guest share"
        );
    }
    let mut configs = network.validator_configs().to_vec();
    let fullnode = VALIDATORS;
    let fullnode_builder = FullnodeConfigBuilder::new().with_config_directory(directory.clone());
    let fullnode_builder = if args.guest_rollout {
        let ip = guest_ip(fullnode);
        fullnode_builder
            .with_p2p_listen_address((ip, 9101).into())
            .with_p2p_external_address(format!("/ip4/{ip}/udp/9101").parse()?)
    } else {
        fullnode_builder
    };
    configs.push(fullnode_builder.build(&mut OsRng, &network));
    if args.export_checkpoints {
        configs[fullnode]
            .checkpoint_executor_config
            .data_ingestion_dir = Some(logs.join("ingestion"));
    }
    let rpc = format!("http://{}", configs[fullnode].json_rpc_address);
    let mut db_paths = HashSet::new();
    let mut nodes = Vec::new();
    let mut previous_fullnode_db = None;
    let mut candidate_fullnode = None;
    for (index, config) in configs.iter_mut().enumerate() {
        let name = if index == fullnode {
            "fullnode".into()
        } else {
            format!("validator-{index}")
        };
        let db_root = if args.guest_rollout {
            let base = Path::new("/var/lib/mango-lab").join(&name);
            config.db_path = base.join("db");
            config.admin_interface_port = 9211;
            config.metrics_address = "127.0.0.1:9102".parse()?;
            if let Some(consensus) = &mut config.consensus_config {
                consensus.db_path = base.join("consensus");
                consensus.narwhal_config.prometheus_metrics.socket_addr =
                    "/ip4/127.0.0.1/tcp/9103".parse()?;
            }
            base
        } else {
            directory.clone()
        };
        check_config(config, args.guest_rollout.then(|| guest_ip(index)))?;
        ensure!(
            config.db_path.starts_with(&db_root) && db_paths.insert(config.db_path.clone()),
            "Node database must be distinct and inside the lab directory"
        );
        if let Some(consensus) = &config.consensus_config {
            ensure!(
                consensus.db_path.starts_with(&db_root)
                    && db_paths.insert(consensus.db_path.clone()),
                "Consensus database must be distinct and inside the lab directory"
            );
        }
        if previous.is_some() && index == fullnode {
            let mut previous_config = config.clone();
            let previous_db = directory.join("rollback-previous-db");
            ensure!(db_paths.insert(previous_db.clone()));
            previous_config.db_path = previous_db.clone();
            previous_config
                .checkpoint_executor_config
                .data_ingestion_dir = None;
            previous_fullnode_db = Some(previous_db);
            candidate_fullnode = Some(Daemon::prepare(name, config, &directory)?);
            nodes.push(Daemon::prepare(
                "previous-fullnode".into(),
                &previous_config,
                &directory,
            )?);
        } else {
            if previous.is_some() {
                rollback::bind_fresh_validator(config, &genesis_hex)?;
            }
            nodes.push(Daemon::prepare(name, config, &directory)?);
        }
    }
    let mut events = fresh_file(&logs.join("processes.ndjson"))?;
    for (index, daemon) in nodes.iter_mut().enumerate() {
        if let Some(previous) = &previous {
            writeln!(events, "{}", daemon.start_legacy(previous, &logs)?)?;
            continue;
        }
        let max = if args.guest_rollout {
            LEGACY_PROTOCOL
        } else if index < 2 || index == fullnode {
            ACTIVATION
        } else {
            PRE_ACTIVATION
        };
        writeln!(events, "{}", daemon.start(&node, &genesis_hex, max, &logs)?)?;
    }

    let rollback = if let Some(previous) = &previous {
        Some(
            rollback::Rehearsal {
                previous,
                candidate: &node,
                previous_db: previous_fullnode_db
                    .as_deref()
                    .context("Missing previous fullnode database")?,
                network: &network,
                rpc: &rpc,
                genesis,
                genesis_hex: &genesis_hex,
                logs: &logs,
            }
            .exercise(
                &mut nodes,
                candidate_fullnode.context("Missing candidate fullnode")?,
                &mut events,
            )
            .await?,
        )
    } else {
        None
    };
    let result = exercise(
        &mut nodes,
        &network,
        &node,
        &rpc,
        genesis,
        &genesis_hex,
        &logs,
        &mut events,
        args.guest_rollout,
        args.recovery_writes
            .then_some(guest_recovery_node.as_deref().unwrap_or(&node)),
        rollback,
    )
    .await;
    let lab = result?;
    let legacy_startup = if let Some(legacy) = args.legacy_node {
        Some(compare_legacy_startup(&legacy.canonicalize()?, &network, &directory, &logs).await?)
    } else {
        None
    };
    if let Some(sender) = args.browser_account {
        let client = connect(&mut nodes, &rpc, genesis).await?;
        timeout(
            Duration::from_secs(45),
            browser_transfer::prepare(&client, &network, genesis, sender, &logs),
        )
        .await
        .context("Browser funding fixture timed out")??;
    }
    if args.hold_open_seconds > 0 {
        hold_open(
            &mut nodes,
            &logs,
            &rpc,
            genesis,
            Duration::from_secs(args.hold_open_seconds),
            args.browser_account
                .map(|sender| (&network, sender)),
        )
        .await?;
    }
    for node in &mut nodes {
        node.stop().await?;
    } // Kill-on-drop also handles failures and bounded cancellation.
    let result = json!({
        "default_guard": default_guard, "lab": lab, "legacy_startup": legacy_startup,
    });
    let report = serde_json::to_string_pretty(&result)?;
    fresh_file(&logs.join("result.json"))?.write_all(report.as_bytes())?;
    println!("{report}");
    Ok(())
}

#[cfg(unix)]
async fn hold_open(
    nodes: &mut [Daemon],
    logs: &Path,
    rpc: &str,
    genesis: CheckpointDigest,
    duration: Duration,
    browser: Option<(&mgo_swarm_config::network_config::NetworkConfig, MgoAddress)>,
) -> Result<()> {
    use tokio::signal::unix::{signal, SignalKind};
    let mut terminate = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    let client = connect(nodes, rpc, genesis).await?;
    let checkpoint = client
        .read_api()
        .get_latest_checkpoint_sequence_number()
        .await?;
    let ready = json!({
        "status": "ready", "genesis_checkpoint": genesis, "rpc_url": rpc,
        "protocol": ACTIVATION, "executed_checkpoint": checkpoint,
        "validators": VALIDATORS, "fullnodes": 1, "hold_open_seconds": duration.as_secs(),
    });
    // Rename only after the readiness record is complete. It has no signing material.
    let temporary_ready = logs.join("ready.json.tmp");
    fresh_file(&temporary_ready)?.write_all(serde_json::to_string_pretty(&ready)?.as_bytes())?;
    fs::rename(temporary_ready, logs.join("ready.json"))?;
    let mut health = tokio::time::interval(Duration::from_secs(2));
    let expired = sleep(duration);
    tokio::pin!(expired);
    let request = logs.join("plan-2.request");
    let mut second_plan = false;
    loop {
        tokio::select! {
            _ = terminate.recv() => break,
            _ = interrupt.recv() => break,
            _ = &mut expired => break,
            _ = health.tick() => {
                check_processes(nodes)?;
                // One harness-triggered second plan for the same recovered browser account.
                if let Some((network, sender)) = browser {
                    if !second_plan && request.exists() {
                        timeout(
                            Duration::from_secs(45),
                            browser_transfer::prepare_second(&client, network, genesis, sender, logs),
                        )
                        .await
                        .context("The second browser plan timed out")??;
                        second_plan = true;
                    }
                }
            }
        }
    }
    Ok(())
}

#[cfg(not(unix))]
async fn hold_open(
    _nodes: &mut [Daemon],
    _logs: &Path,
    _rpc: &str,
    _genesis: CheckpointDigest,
    _duration: Duration,
    _browser: Option<(&mgo_swarm_config::network_config::NetworkConfig, MgoAddress)>,
) -> Result<()> {
    bail!("Holding the isolated lab open requires Unix signals")
}

async fn exercise(
    nodes: &mut [Daemon],
    network: &mgo_swarm_config::network_config::NetworkConfig,
    node: &Path,
    rpc: &str,
    genesis: CheckpointDigest,
    genesis_hex: &str,
    logs: &Path,
    events: &mut File,
    guest_rollout: bool,
    recovery_binary: Option<&Path>,
    rollback: Option<rollback::Completed>,
) -> Result<Value> {
    let mut phases = fresh_file(&logs.join("phases.ndjson"))?;
    let chain = ChainIdentifier::from(genesis);
    let mut client = connect(nodes, rpc, genesis).await?;
    let legacy_rollout = guest_rollout || rollback.is_some();
    let (mut replacement, rollback_proof) = rollback
        .map(|completed| (Some(completed.replacement), Some(completed.proof)))
        .unwrap_or_default();
    let system = client
        .governance_api()
        .get_latest_mgo_system_state()
        .await?;
    ensure!(
        system.protocol_version
            == if legacy_rollout {
                LEGACY_PROTOCOL
            } else {
                PRE_ACTIVATION
            },
        "Lab started at an unexpected protocol"
    );
    let committee = client
        .governance_api()
        .get_committee_info(Some(system.epoch.into()))
        .await?;
    let genesis_committee = network.genesis.committee()?;
    ensure!(
        committee.validators == genesis_committee.voting_rights
            && committee.validators.len() == VALIDATORS
            && committee
                .validators
                .iter()
                .all(|(_, weight)| *weight == 2500),
        "Expected equal 2,500 vote weights for four validators"
    );
    let initial_config = client.read_api().get_protocol_config(None).await?;
    ensure!(
        initial_config.protocol_version.as_u64() == system.protocol_version,
        "Read API returned a different protocol from governance state"
    );
    let Some(Some(MgoProtocolConfigValue::U64(buffer_bps))) = initial_config
        .attributes
        .get("buffer_stake_for_protocol_upgrade_bps")
    else {
        bail!("Missing active upgrade buffer");
    };
    let quorum = genesis_committee.quorum_threshold();
    let buffer = ((genesis_committee.total_votes() - quorum) * buffer_bps).div_ceil(10_000);
    let threshold = quorum + buffer;
    ensure!(
        threshold > 7_500 && threshold <= 10_000,
        "Unexpected upgrade threshold {threshold}"
    );
    let http = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(2))
        .build()?;
    let mut low_cursor = 1;
    let mut legacy_transfer = None;
    if legacy_rollout {
        let before = client
            .read_api()
            .get_latest_checkpoint_sequence_number()
            .await?;
        let chain_head = wait_for_progress(nodes, &client, before).await?;
        writeln!(
            phases,
            "{}",
            json!({
                "phase": "official_v3_cluster_executing", "checkpoint_before": before,
                "checkpoint_after": chain_head, "protocol": system.protocol_version,
            })
        )?;
        let historical = execute_legacy_transfer(&client, network).await?;
        writeln!(
            phases,
            "{}",
            json!({"phase": "legacy_transfer_finalized", "observation": historical.read_back(&client).await?})
        )?;
        for index in [VALIDATORS, 0, 1] {
            let before = client
                .read_api()
                .get_latest_checkpoint_sequence_number()
                .await?;
            nodes[index].stop().await?;
            if index == VALIDATORS {
                if let Some(candidate) = replacement.take() {
                    nodes[index] = candidate;
                }
            }
            writeln!(
                events,
                "{}",
                nodes[index].start(node, genesis_hex, ACTIVATION, logs)?
            )?;
            if index == VALIDATORS {
                client = connect(nodes, rpc, genesis).await?;
            }
            let after = wait_for_progress(nodes, &client, before).await?;
            if index == VALIDATORS {
                writeln!(
                    phases,
                    "{}",
                    json!({"phase": "legacy_transfer_after_copy_startup", "observation": historical.read_back(&client).await?})
                )?;
            }
            writeln!(
                phases,
                "{}",
                json!({
                    "phase": if guest_rollout { "guest_binary_rolled" } else { "loopback_binary_rolled" },
                    "node": nodes[index].name,
                    "checkpoint_before": before, "checkpoint_after": after,
                })
            )?;
        }
        legacy_transfer = Some(historical);
        low_cursor = client
            .read_api()
            .get_latest_checkpoint_sequence_number()
            .await?
            + 1;
    }
    let low_caps =
        capability_snapshot(nodes, &http, 2, system.protocol_version, guest_rollout).await?;
    fresh_file(&logs.join("half-stake-capabilities.txt"))?.write_all(low_caps.as_bytes())?;
    writeln!(
        phases,
        "{}",
        json!({
            "phase": "insufficient_support",
            "genesis_checkpoint": genesis,
            "chain_epoch": system.epoch,
            "protocol": system.protocol_version,
            "committee": committee,
            "ready_votes": 5000,
            "effective_threshold": threshold,
        })
    )?;

    let mut seed = Zeroizing::new([0u8; 32]);
    OsRng
        .try_fill_bytes(&mut *seed)
        .context("Generate a disposable PQ key")?;
    let key = Mldsa65V1KeyPair::from_seed(&seed);
    let author = key.address();
    let funding_key = &network.account_keys[0];
    let funder = MgoAddress::from(funding_key.public());
    let recipient = MgoAddress::from(network.account_keys[1].public());
    let price = client.governance_api().get_reference_gas_price().await?;
    let funding_amount = 1_000_000_000;
    let transfer_amount = 1_000_000;
    let gas = coin(&client, funder, funding_amount).await?;
    let funding = Transaction::from_data_and_signer(
        TransactionData::new_transfer_mgo(
            author,
            funder,
            Some(funding_amount),
            gas.object_ref(),
            GAS_BUDGET,
            price,
        ),
        vec![funding_key],
    );
    let funding = submit(&client, funding).await?;
    ensure!(
        funding.status_ok() == Some(true),
        "Classical funding failed"
    );
    let gas = coin(&client, author, transfer_amount).await?;
    let spend = TransactionData::new_transfer_mgo(
        recipient,
        author,
        Some(transfer_amount),
        gas.object_ref(),
        GAS_BUDGET,
        price,
    );
    let signed = key.sign_transaction(&chain, &spend)?;
    let good = Transaction::from_generic_sig_data(spend.clone(), vec![signed.clone().into()]);
    let blocked = rejection(
        submit(&client, good.clone()).await,
        &["ml-dsa-65 v1 authentication is not enabled"],
    )?;
    let low_boundary = boundary(nodes, &client, low_cursor, system.protocol_version).await?;
    let export = logs.join("ingestion").is_dir();
    if export {
        let sequence = wait_for_checkpointed(&client, funding.digest).await?;
        let checkpoint = client.read_api().get_checkpoint(sequence.into()).await?;
        export_checkpoint(
            logs,
            "v4-classical",
            sequence,
            checkpoint.digest,
            Some(funding.digest),
        )?;
    }
    writeln!(
        phases,
        "{}",
        json!({
            "phase": "pre_activation_protocol_retained",
            "checkpoint": low_boundary,
            "classical_funding_transaction": funding.digest,
            "v1_rejection": blocked,
        })
    )?;

    for (index, high_count) in [(2, 3), (3, 4)] {
        let before = client
            .read_api()
            .get_latest_checkpoint_sequence_number()
            .await?;
        nodes[index].stop().await?;
        writeln!(
            events,
            "{}",
            nodes[index].start(node, genesis_hex, ACTIVATION, logs)?
        )?;
        let capabilities = capability_snapshot(
            nodes,
            &http,
            high_count,
            system.protocol_version,
            guest_rollout,
        )
        .await?;
        fresh_file(&logs.join(format!("{high_count}-ready-capabilities.txt")))?
            .write_all(capabilities.as_bytes())?;
        if legacy_rollout {
            let after = wait_for_progress(nodes, &client, before).await?;
            writeln!(
                phases,
                "{}",
                json!({
                    "phase": if guest_rollout { "guest_binary_rolled" } else { "loopback_binary_rolled" },
                    "node": nodes[index].name,
                    "checkpoint_before": before, "checkpoint_after": after,
                })
            )?;
        }
    }
    let high_cursor = low_boundary.sequence_number + 1;
    let high_boundary = boundary(nodes, &client, high_cursor, ACTIVATION).await?;
    let mut intermediate = None;
    if legacy_rollout {
        // The existing chooser can select both supported protocol advances
        // in the same epoch. Inspect what was committed by the validators.
        for sequence in high_cursor..high_boundary.sequence_number {
            let checkpoint = client.read_api().get_checkpoint(sequence.into()).await?;
            if checkpoint
                .end_of_epoch_data
                .as_ref()
                .is_some_and(|end| end.next_epoch_protocol_version.as_u64() == PRE_ACTIVATION)
            {
                writeln!(
                    phases,
                    "{}",
                    json!({"phase": "v4_activated", "checkpoint": checkpoint})
                )?;
                intermediate = Some(checkpoint);
                break;
            }
        }
    }
    ensure!(
        high_boundary.epoch > low_boundary.epoch,
        "Activation happened before the retained protocol epoch"
    );
    let active_config = client.read_api().get_protocol_config(None).await?;
    ensure!(
        active_config.protocol_version.as_u64() == ACTIVATION,
        "Read API returned a different protocol from the activation boundary"
    );
    writeln!(
        phases,
        "{}",
        json!({
            "phase": "v5_activated",
            "checkpoint": high_boundary,
            "ready_votes": genesis_committee.total_votes(),
            "effective_threshold": threshold,
        })
    )?;

    wait_for_validator_readiness(nodes, logs, high_boundary.epoch + 1).await?;

    if export {
        export_checkpoint(
            logs,
            "v4-to-v5-boundary",
            high_boundary.sequence_number,
            high_boundary.digest,
            None,
        )?;
        let gas = coin(&client, funder, transfer_amount).await?;
        let control = Transaction::from_data_and_signer(
            TransactionData::new_transfer_mgo(
                recipient,
                funder,
                Some(transfer_amount),
                gas.object_ref(),
                GAS_BUDGET,
                price,
            ),
            vec![funding_key],
        );
        let response = submit(&client, control).await?;
        ensure!(
            response.status_ok() == Some(true),
            "The v5 classical control failed"
        );
        let sequence = wait_for_checkpointed(&client, response.digest).await?;
        let checkpoint = client.read_api().get_checkpoint(sequence.into()).await?;
        ensure!(
            checkpoint.epoch > high_boundary.epoch,
            "Control preceded v5"
        );
        export_checkpoint(
            logs,
            "v5-classical",
            sequence,
            checkpoint.digest,
            Some(response.digest),
        )?;
    }

    let mut other = *chain.as_bytes();
    other[31] ^= 1;
    let other_chain = ChainIdentifier::from(CheckpointDigest::new(other));
    let wrong_chain = Transaction::from_generic_sig_data(
        spend.clone(),
        vec![key.sign_transaction(&other_chain, &spend)?.into()],
    );
    let wrong_chain_result = rejection(submit(&client, wrong_chain).await, &["signature"])?;
    let mut changed = signed.signature_bytes().to_vec();
    changed[0] ^= 1;
    let altered = Mldsa65V1Authenticator::from_parts(signed.public_key_bytes(), &changed)?;
    let altered_result = rejection(
        submit(
            &client,
            Transaction::from_generic_sig_data(spend, vec![altered.into()]),
        )
        .await,
        &["signature"],
    )?;
    writeln!(
        phases,
        "{}",
        json!({
            "phase": "v5_invalid_signatures",
            "wrong_full_genesis": wrong_chain_result,
            "altered_signature": altered_result,
        })
    )?;

    let serialized_size = good.data().serialized_size()?;
    let response = submit(&client, good.clone()).await?;
    ensure!(response.status_ok() == Some(true), "The v5 PQ spend failed");
    let transferred = response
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
        .context("Missing coin created for recipient")?;
    let gas_owner = owner(&client, gas.coin_object_id).await?;
    let recipient_owner = owner(&client, transferred).await?;
    ensure!(
        gas_owner == Owner::AddressOwner(author)
            && recipient_owner == Owner::AddressOwner(recipient),
        "PQ transfer produced unexpected owners"
    );
    let sequence = wait_for_checkpointed(&client, response.digest).await?;
    if export {
        let checkpoint = client.read_api().get_checkpoint(sequence.into()).await?;
        export_checkpoint(
            logs,
            "v5-pq",
            sequence,
            checkpoint.digest,
            Some(response.digest),
        )?;
    }
    writeln!(
        phases,
        "{}",
        json!({
            "phase": "v5_transaction_checkpointed",
            "digest": response.digest,
            "checkpoint_sequence": sequence,
            "gas_owner": gas_owner,
            "transferred_coin_owner": recipient_owner,
        })
    )?;
    let repeat = submit(&client, good).await?;
    ensure!(
        repeat.digest == response.digest && repeat.status_ok() == Some(true),
        "Repeat submission did not return the finalized transaction"
    );
    nodes[VALIDATORS].stop().await?;
    writeln!(
        events,
        "{}",
        nodes[VALIDATORS].start(node, genesis_hex, ACTIVATION, logs)?
    )?;
    let restarted = connect(nodes, rpc, genesis).await?;
    let persisted = wait_for_checkpointed(&restarted, response.digest).await?;
    let persisted_owner = owner(&restarted, transferred).await?;
    ensure!(
        persisted == sequence && persisted_owner == recipient_owner,
        "Restart did not preserve transaction or output owner"
    );
    check_processes(nodes)?;
    let legacy_transfer_after_v5_restart = match legacy_transfer {
        Some(historical) => Some(historical.read_back(&restarted).await?),
        None => None,
    };
    let preactivation_rollback = match rollback_proof {
        Some(proof) => Some(proof.verify_activated(&restarted).await?),
        None => None,
    };

    if let Some(recovery_binary) = recovery_binary {
        let guest = guest_rollout.then(|| guest_ip(VALIDATORS));
        let source =
            snapshot::RecoverySource::load(&nodes[VALIDATORS].config, false, genesis, guest)?;
        timeout(
            snapshot::WRITE_RUNTIME,
            snapshot::recover(
                recovery_binary,
                &logs.join("snapshot-write-recovery"),
                source,
                genesis,
                response.digest,
                snapshot::RecoveryOptions {
                    signers: Some(snapshot::RecoverySigners {
                        classical: funding_key,
                        pq: &key,
                        classical_recipient: recipient,
                    }),
                    ..Default::default()
                },
            ),
        )
        .await
        .context("Native snapshot write recovery timed out")??;
        check_processes(nodes)?;
    }

    Ok(json!({
        "status": "passed",
        "preactivation_rollback": preactivation_rollback,
        "snapshot_write_recovery": recovery_binary.map(|_| "snapshot-write-recovery/snapshot-result.json"),
        "scope": if guest_rollout {
            "Four validator VMs and one fullnode VM on an isolated host switch"
        } else {
            "Five separate processes in one loopback-only network namespace"
        },
        "genesis_checkpoint": genesis,
        "initial_committee": committee,
        "insufficient_support_votes": 5000,
        "effective_upgrade_threshold": threshold,
        "initial_epoch": system.epoch,
        "unchanged_boundary": low_boundary,
        "intermediate_boundary": intermediate,
        "activation_boundary": high_boundary,
        "classical_funding_transaction": funding.digest,
        "pq_transaction": response.digest,
        "pq_transaction_checkpoint": sequence,
        "signed_transaction_bytes": serialized_size,
        "author": author,
        "recipient": recipient,
        "gas_coin": gas.coin_object_id,
        "transferred_coin": transferred,
        "gas_coin_owner": gas_owner,
        "transferred_coin_owner": recipient_owner,
        "pre_activation_rejection": blocked,
        "wrong_full_genesis_rejection": wrong_chain_result,
        "altered_signature_rejection": altered_result,
        "repeat_submission_returned_finalized_effects": true,
        "fullnode_restart_preserved_checkpoint_and_owner": true,
        "fullnode_restart_checkpoint": persisted,
        "fullnode_restart_owner": persisted_owner,
        "legacy_transfer_after_v5_restart": legacy_transfer_after_v5_restart,
    }))
}
