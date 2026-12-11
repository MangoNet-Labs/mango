// Copyright (c) MangoNet Labs Ltd.
// SPDX-License-Identifier: Apache-2.0

use super::{
    check_config, coin, connect_with_rpc_timeout, fresh_file, guest_ip, submit,
    wait_for_checkpointed, ChainIdentifier, CheckpointDigest, Daemon, Encoding, Hex, KeyPair,
    MgoAddress, MgoClient, MgoClientBuilder, MgoTransactionBlockResponseOptions, Mldsa65V1KeyPair,
    NodeConfig, OsRng, Owner, Transaction, TransactionData, TransactionDigest, ACTIVATION,
    GAS_BUDGET, POLL, VALIDATORS,
};
use anyhow::{ensure, Context, Result};
use mgo_config::{genesis::Genesis, node::DBCheckpointConfig, p2p::SeedPeer, Config};
use mgo_core::checkpoints::CheckpointStore;
use mgo_json_rpc_types::{Checkpoint, MgoObjectDataOptions, MgoTransactionBlockEffectsAPI};
use mgo_swarm_config::{network_config::NetworkConfig, node_config_builder::FullnodeConfigBuilder};
use mgo_types::{crypto::AccountKeyPair, transaction::SenderSignedData};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    fs,
    io::{self, Write},
    net::{Ipv4Addr, SocketAddr},
    path::Path,
    time::{Duration, Instant},
};
use tokio::{
    process::Command,
    time::{sleep, timeout},
};

const GENESIS_BINDING: &str = ".mldsa65-local-genesis";
const SNAPSHOT_RPC_TIMEOUT: Duration = Duration::from_secs(20);
const WARMUP_WINDOW: Duration = Duration::from_secs(2_100);
const WARMUP_SAMPLE_INTERVAL: Duration = Duration::from_secs(12);
const SNAPSHOT_MAX_PEER_LAG: u64 = 64;
pub(super) const REFRESH_RUNTIME: Duration = Duration::from_secs(2_520);
pub(super) const WRITE_RUNTIME: Duration = Duration::from_secs(420);

#[derive(Default)]
pub(super) struct RecoveryOptions<'a> {
    pub retained_backup: Option<&'a Path>,
    pub refresh_snapshot: bool,
    pub signers: Option<RecoverySigners<'a>>,
}

pub(super) struct RecoverySigners<'a> {
    pub classical: &'a AccountKeyPair,
    pub pq: &'a Mldsa65V1KeyPair,
    pub classical_recipient: MgoAddress,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RecoverySource {
    genesis: Genesis,
    seed_peers: Vec<SeedPeer>,
    rpc: SocketAddr,
    #[serde(skip)]
    guest: Option<Ipv4Addr>,
}

impl RecoverySource {
    pub(super) fn load(
        path: &Path,
        public: bool,
        expected: CheckpointDigest,
        guest: Option<Ipv4Addr>,
    ) -> Result<Self> {
        ensure!(
            guest.is_none_or(|ip| !public && ip == guest_ip(VALIDATORS)),
            "Guest recovery requires the configured private fullnode"
        );
        let source = if public {
            serde_json::from_slice(&fs::read(path)?)?
        } else {
            let mut template = NodeConfig::load(path)?;
            check_config(&mut template, guest)?;
            ensure!(
                template.consensus_config.is_none(),
                "A private fullnode configuration is required"
            );
            Self {
                genesis: template.genesis()?.clone(),
                seed_peers: template.p2p_config.seed_peers,
                rpc: template.json_rpc_address,
                guest,
            }
        };
        ensure!(
            source.rpc.ip().is_loopback(),
            "Recovery RPC must use loopback"
        );
        ensure!(
            !source.seed_peers.is_empty()
                && source
                    .seed_peers
                    .iter()
                    .all(|peer| recovery_peer(&peer.address.to_string(), guest)),
            "Missing or nonlocal validator peers"
        );
        ensure!(
            *source.genesis.checkpoint().digest() == expected,
            "Snapshot request names a different genesis"
        );
        Ok(source)
    }

    pub(super) fn write_public(&self, path: &Path) -> Result<()> {
        fresh_file(path)?.write_all(&serde_json::to_vec(self)?)?;
        Ok(())
    }
}

fn recovery_peer(address: &str, guest: Option<Ipv4Addr>) -> bool {
    if guest.is_some() {
        let Some((host, transport)) = address
            .strip_prefix("/ip4/")
            .and_then(|rest| rest.split_once("/udp/"))
        else {
            return false;
        };
        (0..VALIDATORS).any(|index| host == guest_ip(index).to_string())
            && transport.parse::<u16>().is_ok_and(|port| port != 0)
    } else {
        address.starts_with("/ip4/127.0.0.1/")
    }
}

fn configure_recovery_fullnode(config: &mut NodeConfig, guest: Option<Ipv4Addr>) -> Result<()> {
    if let Some(ip) = guest {
        let endpoint = &mut config.p2p_config.listen_address;
        let port = endpoint.port();
        ensure!(
            port != 0 && port != 9101,
            "The recovery node needs its own P2P port"
        );
        endpoint.set_ip(ip.into());
        config.p2p_config.external_address = Some(format!("/ip4/{ip}/udp/{port}").parse()?);
    }
    check_config(config, guest)
}

pub(super) async fn recover(
    binary: &Path,
    output: &Path,
    template: RecoverySource,
    genesis: CheckpointDigest,
    transaction: TransactionDigest,
    options: RecoveryOptions<'_>,
) -> Result<()> {
    let RecoveryOptions {
        retained_backup,
        refresh_snapshot,
        signers,
    } = options;
    ensure!(
        signers.is_none() || !refresh_snapshot,
        "Write recovery requires a normal peer rejoin"
    );
    let binary = binary.canonicalize()?;
    fs::create_dir(output).context("Native recovery requires a fresh evidence directory")?;
    let output = output.canonicalize()?;
    let scratch = tempfile::tempdir()?;
    let private = scratch.path().canonicalize()?;
    let guest = template.guest;
    let network = NetworkConfig {
        validator_configs: Vec::new(),
        account_keys: Vec::new(),
        genesis: template.genesis,
    };
    let genesis_hex = Hex::encode(ChainIdentifier::from(genesis).as_bytes());
    let source = MgoClientBuilder::default()
        .request_timeout(SNAPSHOT_RPC_TIMEOUT)
        .build(format!("http://{}", template.rpc))
        .await?;
    assert_eq!(
        source.read_api().get_checkpoint(0_u64.into()).await?.digest,
        genesis
    );
    let options = MgoTransactionBlockResponseOptions::new()
        .with_effects()
        .with_raw_input();
    let expected = source
        .read_api()
        .get_transaction_with_options(transaction, options.clone())
        .await?;
    assert_eq!(expected.digest, transaction);
    assert_eq!(expected.status_ok(), Some(true));
    let signed: SenderSignedData = bcs::from_bytes(&expected.raw_transaction)?;
    ensure!(
        signed.tx_signatures().iter().any(|sig| sig.is_mldsa65_v1()),
        "Expected a V1 witness transaction"
    );
    let pq_sequence = expected
        .checkpoint
        .context("A finalized V1 transaction is required")?;
    let pq_checkpoint = source.read_api().get_checkpoint(pq_sequence.into()).await?;
    ensure!(pq_checkpoint.transactions.contains(&transaction));
    let outputs = expected
        .effects
        .as_ref()
        .context("Missing effects for the witness")?
        .created();
    let output_coin = outputs
        .first()
        .context("The V1 witness must create a coin")?;
    let mut processes = fresh_file(&output.join("processes.ndjson"))?;
    let backup = if let Some(retained) = retained_backup {
        retained.canonicalize()?
    } else {
        let boundaries = private.join("db-snapshots");
        let donor_config = FullnodeConfigBuilder::new()
            .with_config_directory(private.clone())
            .with_db_checkpoint_config(DBCheckpointConfig {
                perform_db_checkpoints_at_epoch_end: true,
                checkpoint_path: Some(boundaries.clone()),
                perform_index_db_checkpoints_at_epoch_end: Some(true),
                ..Default::default()
            })
            .build(&mut OsRng, &network);
        let mut donor_config = donor_config;
        donor_config.p2p_config.seed_peers = template.seed_peers.clone();
        configure_recovery_fullnode(&mut donor_config, guest)?;
        let mut donor = Daemon::prepare("snapshot-donor".into(), &donor_config, &private)?;
        writeln!(
            processes,
            "{}",
            donor.launch(&binary, Some(&genesis_hex), ACTIVATION, guest, &output)?
        )?;
        let donor_rpc = format!("http://{}", donor_config.json_rpc_address);
        let donor_client = connect_with_rpc_timeout(
            std::slice::from_mut(&mut donor),
            &donor_rpc,
            genesis,
            SNAPSHOT_RPC_TIMEOUT,
        )
        .await?;
        wait_until_executed(&donor_client, pq_sequence, Duration::from_secs(75))
            .await
            .context("Snapshot donor did not catch up to the V1 marker")?;
        let snapshot = boundaries.join(format!("epoch_{}", pq_checkpoint.epoch));
        timeout(Duration::from_secs(100), async {
            while !snapshot.is_dir() {
                super::check_processes(std::slice::from_mut(&mut donor))?;
                sleep(POLL).await;
            }
            Ok::<_, anyhow::Error>(())
        })
        .await
        .context("No native snapshot covered the V1 transaction epoch")??;
        for relative in ["checkpoints", "epochs", "store/perpetual", "indexes"] {
            ensure!(
                snapshot.join(relative).is_dir(),
                "Incomplete native snapshot: {relative}"
            );
        }
        let backup = output.join("native-snapshot");
        fs::create_dir(&backup)?;
        // The guard binds the configured root. RocksDB opens its live child.
        copy_snapshot(&snapshot, &backup.join("live")).await?;
        let binding = fs::read(donor_config.db_path.join(GENESIS_BINDING))
            .context("Reading the donor's local database root binding")?;
        ensure!(
            binding == format!("mldsa65-local-genesis-v1\n{genesis_hex}\n").as_bytes(),
            "Snapshot donor's genesis binding disagrees with its RPC"
        );
        fresh_file(&backup.join(GENESIS_BINDING))?.write_all(&binding)?;
        println!(
            "PQ_NATIVE_SNAPSHOT_CAPTURED genesis={genesis} epoch={} pq_checkpoint={pq_sequence}",
            pq_checkpoint.epoch
        );
        donor
            .stop()
            .await
            .context("Stopping the completed snapshot donor")?;
        backup
    };
    let marker = fs::read(&backup.join(GENESIS_BINDING))?;
    ensure!(
        marker == format!("mldsa65-local-genesis-v1\n{genesis_hex}\n").as_bytes(),
        "The selected backup does not carry the expected local genesis binding"
    );
    let mut restored_config = FullnodeConfigBuilder::new()
        .with_config_directory(private.clone())
        .build(&mut OsRng, &network);
    ensure!(
        restored_config.p2p_config.seed_peers.is_empty(),
        "Restore starts without validator peers"
    );
    configure_recovery_fullnode(&mut restored_config, guest)?;
    copy_snapshot(&backup, &restored_config.db_path).await?;
    let (backed_up_height, _) =
        verify_snapshot_history(&restored_config.db_path(), &pq_checkpoint, transaction)?;
    let mut restored = Daemon::prepare("snapshot-restored".into(), &restored_config, &private)?;
    let restored_rpc = format!("http://{}", restored_config.json_rpc_address);
    let start = Instant::now();
    writeln!(
        processes,
        "{}",
        restored.launch(&binary, Some(&genesis_hex), ACTIVATION, guest, &output)?
    )?;
    let restored_client = connect_with_rpc_timeout(
        std::slice::from_mut(&mut restored),
        &restored_rpc,
        genesis,
        SNAPSHOT_RPC_TIMEOUT,
    )
    .await?;
    let restored_height =
        wait_until_executed(&restored_client, pq_sequence, Duration::from_secs(75)).await?;
    let restored_receipt = restored_client
        .read_api()
        .get_transaction_with_options(transaction, options)
        .await
        .context("Reading the V1 transaction from the restored fullnode")?;
    assert_eq!(restored_receipt.digest, transaction);
    assert_eq!(restored_receipt.checkpoint, expected.checkpoint);
    assert_eq!(restored_receipt.raw_transaction, expected.raw_transaction);
    assert_eq!(
        serde_json::to_value(restored_receipt.effects)?,
        serde_json::to_value(&expected.effects)?
    );
    let restored_pq_checkpoint = restored_client
        .read_api()
        .get_checkpoint(pq_sequence.into())
        .await?;
    assert_eq!(restored_pq_checkpoint.digest, pq_checkpoint.digest);
    let restored_coin = restored_client
        .read_api()
        .get_object_with_options(
            output_coin.reference.object_id,
            MgoObjectDataOptions::new()
                .with_owner()
                .with_previous_transaction(),
        )
        .await
        .context("Reading the V1 output coin from the restored fullnode")?
        .data
        .context("Missing the V1 output coin on the restored fullnode")?;
    assert_eq!(restored_coin.owner, Some(output_coin.owner));
    assert_eq!(restored_coin.digest, output_coin.reference.digest);
    assert_eq!(restored_coin.version, output_coin.reference.version);
    assert_eq!(restored_coin.previous_transaction, Some(transaction));
    ensure!(
        !restored_config.db_path().join("store/epoch_0").exists(),
        "The restored fullnode unexpectedly started at genesis"
    );
    let snapshot_read_ms = start.elapsed().as_millis();
    let snapshot_proof = json!({
        "genesis":genesis, "pq_transaction":transaction, "pq_checkpoint":pq_sequence,
        "pq_checkpoint_digest":pq_checkpoint.digest, "backed_up_height":backed_up_height,
        "restored_height":restored_height, "restored_coin":restored_coin.object_id,
        "restored_owner":restored_coin.owner, "snapshot_readback_ms":snapshot_read_ms,
    });
    fresh_file(&output.join("snapshot-readback.json"))?
        .write_all(serde_json::to_string_pretty(&snapshot_proof)?.as_bytes())?;

    // Rejoin the live namespace only after independently reading the restored history.
    let baseline_height = if refresh_snapshot {
        // The warm-up loop samples the source and peer together before fixing a target.
        restored_height
    } else {
        wait_for_source_tip(&source).await?.max(restored_height)
    };
    let initial_target = baseline_height + 1;
    restored.stop().await?;
    restored_config.p2p_config.seed_peers = template.seed_peers;
    check_config(&mut restored_config, guest)?;
    fs::write(&restored.config, serde_yaml::to_string(&restored_config)?)?;
    let rejoin_started = Instant::now();
    writeln!(
        processes,
        "{}",
        restored.launch(&binary, Some(&genesis_hex), ACTIVATION, guest, &output)?
    )?;
    let client = connect_with_rpc_timeout(
        std::slice::from_mut(&mut restored),
        &restored_rpc,
        genesis,
        SNAPSHOT_RPC_TIMEOUT,
    )
    .await?;
    let rejoin_window = if refresh_snapshot {
        WARMUP_WINDOW
    } else {
        Duration::from_secs(210)
    };
    let rejoin_observation_started = Instant::now();
    let target = if refresh_snapshot {
        wait_for_recent_target(
            &source,
            &client,
            initial_target,
            rejoin_window.saturating_sub(rejoin_observation_started.elapsed()),
        )
        .await?
    } else {
        initial_target
    };
    println!("PQ_SNAPSHOT_REJOIN_TARGET genesis={genesis} prior_height={restored_height} target={target} refresh={refresh_snapshot}");
    let rejoined = wait_until_executed(
        &client,
        target,
        rejoin_window.saturating_sub(rejoin_observation_started.elapsed()),
    )
    .await
    .context("Recovery peer did not catch up to the fixed live checkpoint")?;
    let actual = client.read_api().get_checkpoint(target.into()).await?;
    let expected = source.read_api().get_checkpoint(target.into()).await?;
    assert_eq!(actual.digest, expected.digest);
    let catchup_ms = rejoin_started.elapsed().as_millis();
    let refreshed = if refresh_snapshot {
        let refresh_started = Instant::now();
        let boundaries = private.join("refresh-db-checkpoints");
        let capture_epoch = client
            .read_api()
            .get_checkpoint(rejoined.into())
            .await?
            .epoch
            + 1;
        restored.stop().await?;
        restored_config.db_checkpoint_config = DBCheckpointConfig {
            perform_db_checkpoints_at_epoch_end: true,
            checkpoint_path: Some(boundaries.clone()),
            perform_index_db_checkpoints_at_epoch_end: Some(true),
            ..Default::default()
        };
        fs::write(&restored.config, serde_yaml::to_string(&restored_config)?)?;
        writeln!(
            processes,
            "{}",
            restored.launch(&binary, Some(&genesis_hex), ACTIVATION, guest, &output)?
        )?;
        let native = boundaries.join(format!("epoch_{capture_epoch}"));
        timeout(Duration::from_secs(180), async {
            while !native.is_dir() {
                super::check_processes(std::slice::from_mut(&mut restored))?;
                sleep(POLL).await;
            }
            Ok::<_, anyhow::Error>(())
        })
        .await
        .context("The warmed fullnode did not publish the selected epoch snapshot")??;
        let refresh = output.join("refreshed-snapshot");
        fs::create_dir(&refresh)?;
        for component in ["checkpoints", "epochs", "store/perpetual", "indexes"] {
            ensure!(
                native.join(component).is_dir(),
                "Incomplete refreshed snapshot: {component}"
            );
        }
        copy_snapshot(&native, &refresh.join("live")).await?;
        let binding = fs::read(restored_config.db_path.join(GENESIS_BINDING))?;
        assert_eq!(binding, marker);
        fresh_file(&refresh.join(GENESIS_BINDING))?.write_all(&binding)?;
        let proof = private.join("refresh-proof");
        copy_snapshot(
            &refresh.join("live/checkpoints"),
            &proof.join("checkpoints"),
        )
        .await?;
        let (height, digest) = verify_snapshot_history(&proof, &pq_checkpoint, transaction)?;
        ensure!(
            height >= target,
            "The refreshed backup must include the fixed live target"
        );
        assert_eq!(
            source
                .read_api()
                .get_checkpoint(height.into())
                .await?
                .digest,
            digest
        );
        let source_tip = source
            .read_api()
            .get_latest_checkpoint_sequence_number()
            .await?;
        serde_json::json!({
            "snapshot_epoch":capture_epoch, "checkpoint":height, "checkpoint_digest":digest,
            "source_tip_after_verification":source_tip,
            "capture_and_verification_ms":refresh_started.elapsed().as_millis(),
        })
    } else {
        serde_json::Value::Null
    };
    let write_recovery = if let Some(signers) = signers {
        let mut log = fresh_file(&output.join("recovery-writes.ndjson"))?;
        Some(check_new_writes(&client, &source, genesis, rejoined, signers, &mut log).await?)
    } else {
        None
    };
    restored.stop().await?;
    let result = json!({
        "status":"passed", "mode": if refresh_snapshot { "refresh" } else { "recovery" },
        "genesis":genesis, "pq_transaction":transaction, "snapshot_guest_ip":guest,
        "pq_checkpoint":pq_sequence, "pq_checkpoint_digest":pq_checkpoint.digest,
        "restored_coin":restored_coin.object_id, "restored_owner":restored_coin.owner,
        "witness_epoch":pq_checkpoint.epoch, "backed_up_height":backed_up_height, "restored_height":restored_height,
        "retained_backup":retained_backup.is_some(),
        "restore_to_verified_read_ms":snapshot_read_ms,
        "rejoin_target":target, "rejoin_executed":rejoined, "rejoin_digest":actual.digest,
        "rejoin_to_verified_progress_ms":catchup_ms,
        "refreshed_snapshot":refreshed,
        "write_recovery":write_recovery,
    });
    fresh_file(&output.join("snapshot-result.json"))?
        .write_all(serde_json::to_string_pretty(&result)?.as_bytes())?;
    println!("PQ_NATIVE_SNAPSHOT_RECOVERY {result}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{guest_ip, recovery_peer, VALIDATORS};

    #[test]
    fn recovery_peers_stay_in_the_declared_lab() {
        let guest = Some(guest_ip(VALIDATORS));
        assert!(recovery_peer("/ip4/127.0.0.1/udp/9100", None));
        assert!(!recovery_peer("/ip4/192.0.2.11/udp/9100", None));
        assert!(recovery_peer("/ip4/192.0.2.11/udp/9100", guest));
        assert!(recovery_peer("/ip4/192.0.2.14/udp/9100", guest));
        for address in [
            "/ip4/127.0.0.1/udp/9100",
            "/ip4/192.0.2.15/udp/9100",
            "/ip4/192.0.2.140/udp/9100",
            "/ip4/192.0.2.14/tcp/9100",
            "/ip4/192.0.2.14/udp/0",
            "/ip4/192.0.2.14/udp/9100/http",
        ] {
            assert!(!recovery_peer(address, guest), "{address}");
        }
    }
}

async fn check_new_writes(
    restored: &MgoClient,
    source: &MgoClient,
    genesis: CheckpointDigest,
    rejoined: u64,
    signers: RecoverySigners<'_>,
    log: &mut impl io::Write,
) -> Result<serde_json::Value> {
    let recovery_checkpoint = wait_for_source_tip(source).await?.max(rejoined);
    let price = restored.governance_api().get_reference_gas_price().await?;
    let funder = MgoAddress::from(signers.classical.public());
    let classical_amount = 2_000_000;
    let classical_gas = coin(restored, funder, classical_amount).await?;
    let pq_author = signers.pq.address();
    let pq_amount = 3_000_000;
    let pq_gas = coin(restored, pq_author, pq_amount).await?;
    ensure!(
        funder != signers.classical_recipient
            && classical_gas.coin_object_id != pq_gas.coin_object_id,
        "Recovery writes need distinct inputs and recipients"
    );

    let classical = Transaction::from_data_and_signer(
        TransactionData::new_transfer_mgo(
            signers.classical_recipient,
            funder,
            Some(classical_amount),
            classical_gas.object_ref(),
            GAS_BUDGET,
            price,
        ),
        vec![signers.classical],
    );
    let started = Instant::now();
    let classical_result = submit_recovery_write(
        restored,
        source,
        classical,
        signers.classical_recipient,
        recovery_checkpoint,
        log,
    )
    .await
    .context("Verifying the new classical write after snapshot restore")?;

    let spend = TransactionData::new_transfer_mgo(
        funder,
        pq_author,
        Some(pq_amount),
        pq_gas.object_ref(),
        GAS_BUDGET,
        price,
    );
    let signature = signers
        .pq
        .sign_transaction(&ChainIdentifier::from(genesis), &spend)?;
    let pq = Transaction::from_generic_sig_data(spend, vec![signature.into()]);
    let pq_result = submit_recovery_write(restored, source, pq, funder, recovery_checkpoint, log)
        .await
        .context("Verifying the new ML-DSA-65 write after snapshot restore")?;
    ensure!(classical_result["transaction"] != pq_result["transaction"]);
    Ok(json!({
        "recovery_checkpoint":recovery_checkpoint, "classical":classical_result,
        "mldsa65_v1":pq_result, "write_checks_ms":started.elapsed().as_millis(),
    }))
}

async fn submit_recovery_write(
    restored: &MgoClient,
    source: &MgoClient,
    tx: Transaction,
    recipient: MgoAddress,
    after: u64,
    log: &mut impl io::Write,
) -> Result<serde_json::Value> {
    let digest = *tx.digest();
    let signed = bcs::to_bytes(tx.data())?;
    let start = Instant::now();
    writeln!(
        log,
        "{}",
        json!({"stage":"submitting_once", "transaction":digest, "after":after})
    )?;
    let execution = submit(restored, tx).await?;
    ensure!(execution.digest == digest && execution.status_ok() == Some(true));
    let coin = &execution
        .effects
        .as_ref()
        .context("Missing recovery write effects")?
        .created()
        .iter()
        .find(|created| created.owner == Owner::AddressOwner(recipient))
        .context("Recovery write did not create the expected recipient output")?
        .reference;
    let sequence = wait_for_checkpointed(restored, digest).await?;
    ensure!(
        sequence > after,
        "The write predates the recovery checkpoint"
    );
    wait_until_executed(source, sequence, Duration::from_secs(60)).await?;
    let mut checkpoint_digest = None;
    for endpoint in [restored, source] {
        let read = endpoint.read_api();
        let options = MgoTransactionBlockResponseOptions::new()
            .with_effects()
            .with_raw_input();
        let receipt = read.get_transaction_with_options(digest, options).await?;
        ensure!(
            receipt.digest == digest
                && receipt.status_ok() == Some(true)
                && receipt.raw_transaction == signed
                && receipt.checkpoint == Some(sequence)
                && receipt.effects == execution.effects,
            "Recovery write receipt differs across endpoints"
        );
        let checkpoint = read.get_checkpoint(sequence.into()).await?;
        ensure!(
            checkpoint.transactions.contains(&digest),
            "Recovery checkpoint omitted the write"
        );
        ensure!(
            *checkpoint_digest.get_or_insert(checkpoint.digest) == checkpoint.digest,
            "Recovery write checkpoint differs across endpoints"
        );
        let options = MgoObjectDataOptions::new()
            .with_owner()
            .with_previous_transaction();
        let output = read
            .get_object_with_options(coin.object_id, options)
            .await?
            .into_object()?;
        ensure!(
            output.owner == Some(Owner::AddressOwner(recipient))
                && output.previous_transaction == Some(digest)
                && output.digest == coin.digest
                && output.version == coin.version,
            "Recovery write produced an unexpected output"
        );
    }

    let result = json!({
        "stage":"verified", "transaction":digest, "checkpoint":sequence,
        "checkpoint_digest":checkpoint_digest, "recipient":recipient, "coin":coin.object_id,
        "submission_to_two_endpoint_verification_ms":start.elapsed().as_millis(),
    });
    writeln!(log, "{}", result)?;
    Ok(result)
}

fn verify_snapshot_history(
    db: &Path,
    witness: &Checkpoint,
    transaction: TransactionDigest,
) -> Result<(u64, CheckpointDigest)> {
    // Read the disposable checkpoint database copy before a peer can update it.
    let store = CheckpointStore::new(&db.join("checkpoints"));
    let stored = store
        .get_checkpoint_by_sequence_number(witness.sequence_number)?
        .context("V1 checkpoint was absent in the backup")?;
    assert_eq!(*stored.digest(), witness.digest);
    let contents = store
        .get_checkpoint_contents(&stored.data().content_digest)?
        .context("V1 checkpoint contents were absent in the backup")?;
    assert_eq!(*contents.digest(), stored.data().content_digest);
    ensure!(contents
        .iter()
        .any(|entry| entry.transaction == transaction));
    let executed = store
        .get_highest_executed_checkpoint()?
        .context("Backup did not record an executed checkpoint")?;
    let height = *executed.sequence_number();
    ensure!(height >= witness.sequence_number);
    Ok((height, *executed.digest()))
}

async fn copy_snapshot(source: &Path, destination: &Path) -> Result<()> {
    ensure!(!destination.exists(), "Restore destination must be absent");
    if let Some(parent) = destination.parent() {
        fs::create_dir_all(parent)?;
    }
    ensure!(
        Command::new("/bin/cp")
            .arg("-a")
            .arg(source)
            .arg(destination)
            .status()
            .await?
            .success(),
        "Native snapshot copy failed"
    );
    Ok(())
}

async fn wait_for_source_tip(source: &MgoClient) -> Result<u64> {
    let api = source.read_api();
    timeout(Duration::from_secs(75), async {
        loop {
            match api.get_latest_checkpoint_sequence_number().await {
                Ok(height) => return height,
                Err(error) => eprintln!("Temporary source checkpoint query failure: {error}"),
            }
            sleep(POLL).await;
        }
    })
    .await
    .context("The original fullnode did not return an executed checkpoint")
}

async fn wait_for_recent_target(
    source: &MgoClient,
    warm: &MgoClient,
    minimum_target: u64,
    window: Duration,
) -> Result<u64> {
    let source_read = source.read_api();
    let warm_read = warm.read_api();
    timeout(window, async {
        loop {
            let (source_height, warm_height) = tokio::join!(
                source_read.get_latest_checkpoint_sequence_number(),
                warm_read.get_latest_checkpoint_sequence_number(),
            );
            match (source_height, warm_height) {
                (Ok(source_height), Ok(warm_height)) => {
                    let lag = source_height.saturating_sub(warm_height);
                    println!(
                        "PQ_SNAPSHOT_WARMUP source_height={source_height} warm_height={warm_height} lag={lag}"
                    );
                    if lag <= SNAPSHOT_MAX_PEER_LAG && source_height >= minimum_target {
                        return source_height;
                    }
                }
                (source_error, warm_error) => eprintln!(
                    "Snapshot warm-up could not compare both executed heights: source={source_error:?} warm={warm_error:?}"
                ),
            }
            sleep(WARMUP_SAMPLE_INTERVAL).await;
        }
    })
    .await
    .context("The warmed fullnode did not close the gap to the live chain")
}

async fn wait_until_executed(client: &MgoClient, target: u64, deadline: Duration) -> Result<u64> {
    timeout(deadline, async {
        loop {
            match client
                .read_api()
                .get_latest_checkpoint_sequence_number()
                .await
            {
                Ok(height) if height >= target => return Ok(height),
                Ok(_) => {}
                Err(error) => eprintln!(
                    "Checkpoint height temporarily unavailable while waiting for {target}: {error}"
                ),
            }
            sleep(POLL).await;
        }
    })
    .await
    .context("Fullnode did not execute through the required checkpoint")?
}
