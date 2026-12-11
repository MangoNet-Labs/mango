// Copyright (c) MangoNet Labs Ltd.
// SPDX-License-Identifier: Apache-2.0

#![cfg(all(feature = "pg_integration", feature = "mldsa65-poc", not(msim)))]

use anyhow::{ensure, Context, Result};
use diesel::{
    connection::Connection,
    deserialize::QueryableByName,
    pg::PgConnection,
    sql_query,
    sql_types::{BigInt, Bytea, Text},
    RunQueryDsl,
};
use mgo_json_rpc_types::{MgoTransactionBlockResponse, MgoTransactionBlockResponseOptions};
use mgo_protocol_config::{ProtocolVersion, SupportedProtocolVersions};
use mgo_sdk::{
    mldsa65::{sign_transaction, submit_transaction, Mldsa65V1KeyPair},
    MgoClient, MgoClientBuilder,
};
use mgo_types::{
    digests::TransactionDigest,
    transaction::{SenderSignedData, TransactionData},
};
use std::time::Duration;
use test_cluster::TestClusterBuilder;
use tokio::{
    process::{Child, Command},
    time::{sleep, timeout, Instant},
};

const DB_URL: &str = "postgres://postgres:postgrespw@127.0.0.1:5432/mgo_indexer_v2";
const AMOUNT: u64 = 1_000_000_000;
const GAS_BUDGET: u64 = 100_000_000;

#[derive(Debug, PartialEq, Eq, QueryableByName)]
struct IndexedTransaction {
    #[diesel(sql_type = BigInt)]
    checkpoint_sequence_number: i64,
    #[diesel(sql_type = Bytea)]
    raw_transaction: Vec<u8>,
    #[diesel(sql_type = Text)]
    row_transaction_id: String,
}

#[derive(QueryableByName)]
struct IndexedCheckpointCount {
    #[diesel(sql_type = BigInt)]
    count: i64,
}

#[derive(QueryableByName)]
struct IndexedCheckpointHeight {
    #[diesel(sql_type = BigInt)]
    sequence_number: i64,
}

#[derive(QueryableByName)]
struct IndexedCheckpointDigest {
    #[diesel(sql_type = BigInt)]
    sequence_number: i64,
    #[diesel(sql_type = Bytea)]
    checkpoint_digest: Vec<u8>,
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn indexer_restart_catches_up_to_pq_checkpoint_without_resetting_database() -> Result<()> {
    timeout(Duration::from_secs(150), exercise_restart())
        .await
        .context("Timed out running the indexer restart test")?
}

async fn exercise_restart() -> Result<()> {
    // This test resets its fixture DB on initial startup. The runner creates a
    // new isolated loopback database and explicitly opts into that reset.
    ensure!(
        std::env::var("MGO_PQ_DISPOSABLE_POSTGRES").as_deref() == Ok("1"),
        "Start an isolated disposable PostgreSQL fixture before running this test"
    );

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
    let client = nodes.mgo_client();
    let genesis = client.read_api().get_checkpoint(0_u64.into()).await?.digest;
    let mut database = PgConnection::establish(DB_URL)?;
    let mut writer = start_writer(nodes.rpc_url(), true)?;

    // Public fixture seed for this disposable network only.
    let key = Mldsa65V1KeyPair::from_seed(&[29; 32]);
    let destination = key.address();
    let fund = nodes
        .test_transaction_builder()
        .await
        .transfer_mgo(Some(AMOUNT), destination)
        .build();
    let funded = nodes.sign_and_execute_transaction(&fund).await;
    let classic_receipt = checkpointed(client, funded.digest).await?;
    let old_row = wait_for_row(&mut database, &mut writer, &classic_receipt).await?;

    let initial_pid = writer.id().context("Missing initial indexer PID")?;
    writer.kill().await?;
    ensure!(writer.try_wait()?.is_some(), "Initial writer did not exit");

    let coin = client
        .coin_read_api()
        .get_coins(destination, None, None, None)
        .await?
        .data
        .into_iter()
        .find(|coin| coin.previous_transaction == funded.digest)
        .context("Missing funded PQ MGO coin")?;
    let gas_price = client.governance_api().get_reference_gas_price().await?;
    let spend = TransactionData::new_transfer_mgo(
        nodes.get_address_1(),
        destination,
        None,
        coin.object_ref(),
        GAS_BUDGET,
        gas_price,
    );
    let spent =
        submit_transaction(client, genesis, sign_transaction(&key, genesis, spend)?).await?;
    let pq_receipt = checkpointed(client, spent.digest).await?;
    ensure!(
        rows_for_digest(&mut database, spent.digest)?.is_empty(),
        "Stopped writer indexed the PQ transaction"
    );

    let mut restarted = start_writer(nodes.rpc_url(), false)?;
    let restarted_pid = restarted.id().context("Missing restarted indexer PID")?;
    assert_ne!(restarted_pid, initial_pid);
    let pq_row = wait_for_row(&mut database, &mut restarted, &pq_receipt).await?;
    assert!(pq_row.checkpoint_sequence_number > old_row.checkpoint_sequence_number);
    let interval: IndexedCheckpointCount = sql_query(
        "SELECT count(*) AS count FROM checkpoints WHERE sequence_number > $1 AND sequence_number <= $2",
    )
    .bind::<BigInt, _>(old_row.checkpoint_sequence_number)
    .bind::<BigInt, _>(pq_row.checkpoint_sequence_number)
    .get_result(&mut database)?;
    assert_eq!(
        interval.count,
        pq_row.checkpoint_sequence_number - old_row.checkpoint_sequence_number
    );
    let classic_rows = rows_for_digest(&mut database, funded.digest)?;
    ensure!(
        classic_rows == vec![old_row],
        "Restart replaced, lost, or duplicated the classic row"
    );

    restarted.kill().await?;
    println!(
        "PQ_INDEXER_RESTART genesis={genesis} first_pid={initial_pid} resumed_pid={restarted_pid}          classic_digest={} classic_checkpoint={} pq_digest={} pq_checkpoint={} contiguous_checkpoints={} unchanged_classic_row=true",
        funded.digest,
        classic_receipt.checkpoint.context("Missing classic checkpoint")?,
        spent.digest,
        pq_row.checkpoint_sequence_number,
        interval.count,
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires the separate running Mango network and its dedicated PostgreSQL fixture"]
async fn dedicated_chain_indexer_resumes_after_live_checkpoint_progress() -> Result<()> {
    timeout(Duration::from_secs(180), exercise_dedicated_chain())
        .await
        .context("Timed out testing indexer restart on the dedicated chain")?
}

async fn exercise_dedicated_chain() -> Result<()> {
    ensure!(std::env::var("MGO_PQ_DISPOSABLE_POSTGRES").as_deref() == Ok("1"));
    let minimum_offline = Duration::from_secs(outage_setting(
        "MGO_PQ_DEDICATED_OFFLINE_SECONDS",
        0,
        0..=45,
    )?);
    let minimum_progress = outage_setting("MGO_PQ_DEDICATED_MISSED_CHECKPOINTS", 1, 1..=64)?;
    let rpc = std::env::var("MGO_PQ_DEDICATED_RPC").context("Missing dedicated fullnode RPC")?;
    let port = rpc
        .strip_prefix("http://127.0.0.1:")
        .context("Expected a loopback-only fullnode RPC")?
        .parse::<u16>()?;
    ensure!(port != 0, "Expected the dedicated fullnode port");
    let client = MgoClientBuilder::default().build(&rpc).await?;
    let genesis = client.read_api().get_checkpoint(0_u64.into()).await?.digest;
    ensure!(genesis.to_string() == std::env::var("MGO_PQ_DEDICATED_GENESIS")?);
    let protocol = client.read_api().get_protocol_config(None).await?;
    let legacy_projection = outage_setting("MGO_PQ_DEDICATED_LEGACY_PROJECTION", 0, 0..=1)? == 1;
    let advertised = protocol.feature_flags.get("mldsa65_v1_auth").copied();
    ensure!(
        protocol.protocol_version.as_u64() == 5
            && (advertised == Some(true) || (legacy_projection && advertised.is_none())),
        "The dedicated fullnode did not report an accepted v5 projection"
    );
    let classic_digest: TransactionDigest =
        std::env::var("MGO_PQ_DEDICATED_CLASSIC_TX")?.parse()?;
    let pq_digest: TransactionDigest = std::env::var("MGO_PQ_DEDICATED_PQ_TX")?.parse()?;
    let classic = checkpointed(&client, classic_digest).await?;
    let pq = checkpointed(&client, pq_digest).await?;
    assert!(classic.checkpoint < pq.checkpoint);
    for (receipt, expected_pq) in [(&classic, false), (&pq, true)] {
        let signed: SenderSignedData = bcs::from_bytes(&receipt.raw_transaction)?;
        assert_eq!(
            signed.tx_signatures().len(),
            1,
            "The dedicated transfer must have one signer"
        );
        assert_eq!(signed.tx_signatures()[0].is_mldsa65_v1(), expected_pq);
    }

    let advertised = if advertised.is_some() { "true" } else { "absent" };

    let mut database = PgConnection::establish(DB_URL)?;
    let mut writer = start_writer(&rpc, true)?;
    let classic_row = wait_for_row(&mut database, &mut writer, &classic).await?;
    let pq_row = wait_for_row(&mut database, &mut writer, &pq).await?;
    assert!(pq_row.checkpoint_sequence_number > classic_row.checkpoint_sequence_number);
    let before_pid = writer.id().context("Missing initial indexer PID")?;
    writer.kill().await?;
    ensure!(writer.try_wait()?.is_some(), "Initial writer did not exit");
    let stopped_at = Instant::now();
    let indexed_when_stopped = indexed_height(&mut database)?;
    let indexed_sequence = u64::try_from(indexed_when_stopped)?;
    let read = client.read_api();
    let rpc_when_stopped = read.get_latest_checkpoint_sequence_number().await?;
    let minimum_target = rpc_when_stopped
        .max(indexed_sequence)
        .checked_add(minimum_progress)
        .context("Checkpoint target exceeds the sequence range")?;
    let target = timeout(Duration::from_secs(55), async {
        sleep(minimum_offline).await;
        loop {
            let executed = read.get_latest_checkpoint_sequence_number().await?;
            if executed >= minimum_target {
                return Ok::<_, anyhow::Error>(executed);
            }
            sleep(Duration::from_millis(250)).await;
        }
    })
    .await
    .context("The dedicated chain did not advance while the writer was stopped")??;
    assert_eq!(indexed_height(&mut database)?, indexed_when_stopped);
    let expected = read.get_checkpoint(target.into()).await?;
    let restarted_at = Instant::now();
    let offline_ms = restarted_at.duration_since(stopped_at).as_millis();

    let mut restarted = start_writer(&rpc, false)?;
    let after_pid = restarted.id().context("Missing restarted indexer PID")?;
    assert_ne!(before_pid, after_pid);
    let target = i64::try_from(target)?;
    let observed = timeout(Duration::from_secs(55), async {
        loop {
            ensure!(restarted.try_wait()?.is_none(), "Restarted indexer exited");
            let watermark = indexed_height(&mut database)?;
            if watermark >= target {
                return Ok::<_, anyhow::Error>(watermark);
            }
            sleep(Duration::from_millis(250)).await;
        }
    })
    .await
    .context("Restarted indexer did not reach the checkpoint produced while offline")??;
    let indexed: Vec<IndexedCheckpointDigest> = sql_query(
        "SELECT sequence_number, checkpoint_digest FROM checkpoints \
         WHERE sequence_number > $1 AND sequence_number <= $2 ORDER BY sequence_number",
    )
    .bind::<BigInt, _>(indexed_when_stopped)
    .bind::<BigInt, _>(target)
    .load(&mut database)?;
    assert_eq!(
        indexed.len(),
        usize::try_from(target - indexed_when_stopped)?
    );
    assert_eq!(
        indexed
            .last()
            .context("Missing recovery target")?
            .checkpoint_digest,
        expected.digest.into_inner()
    );
    let mut cursor = indexed_sequence;
    for batch in indexed.chunks(50) {
        let page = read
            .get_checkpoints(Some(cursor.into()), Some(batch.len()), false)
            .await?;
        assert_eq!(page.data.len(), batch.len());
        for (row, checkpoint) in batch.iter().zip(page.data) {
            cursor += 1;
            assert_eq!(u64::try_from(row.sequence_number)?, cursor);
            assert_eq!(checkpoint.sequence_number, cursor);
            assert_eq!(row.checkpoint_digest, checkpoint.digest.into_inner());
        }
    }
    assert_eq!(cursor, u64::try_from(target)?);
    assert_eq!(
        rows_for_digest(&mut database, classic_digest)?,
        vec![classic_row]
    );
    assert_eq!(rows_for_digest(&mut database, pq_digest)?, vec![pq_row]);
    let restart_to_verified_ms = restarted_at.elapsed().as_millis();
    restarted.kill().await?;

    println!(
        "PQ_DEDICATED_INDEXER_RESTART genesis={genesis} advertised_pq={advertised} classic_digest={classic_digest} pq_digest={pq_digest} pq_checkpoint={} first_pid={before_pid} resumed_pid={after_pid} stopped_db_checkpoint={indexed_when_stopped} stopped_rpc_checkpoint={rpc_when_stopped} new_checkpoint={target} new_checkpoint_digest={} resumed_db_checkpoint={observed} contiguous_checkpoints={} unchanged_classic_and_pq_rows=true verified_checkpoint_digests={} offline_ms={offline_ms} restart_to_verified_ms={restart_to_verified_ms} new_source_checkpoints={}",
        pq.checkpoint.context("Missing PQ inclusion")?, expected.digest, indexed.len(), indexed.len(),
        cursor - rpc_when_stopped,
    );
    Ok(())
}

fn outage_setting(name: &str, default: u64, allowed: std::ops::RangeInclusive<u64>) -> Result<u64> {
    let value = match std::env::var(name) {
        Ok(value) => value
            .parse::<u64>()
            .with_context(|| format!("{name} must be an integer"))?,
        Err(std::env::VarError::NotPresent) => default,
        Err(error) => return Err(error).with_context(|| format!("Reading {name}")),
    };
    ensure!(
        allowed.contains(&value),
        "{name} must be between {} and {}",
        allowed.start(),
        allowed.end()
    );
    Ok(value)
}

fn indexed_height(database: &mut PgConnection) -> Result<i64> {
    let result: IndexedCheckpointHeight =
        sql_query("SELECT COALESCE(max(sequence_number), -1) AS sequence_number FROM checkpoints")
            .get_result(database)?;
    Ok(result.sequence_number)
}

fn start_writer(rpc: &str, reset: bool) -> Result<Child> {
    let mut command = Command::new(env!("CARGO_BIN_EXE_mgo-indexer"));
    command
        .args([
            "--use-v2",
            "--fullnode-sync-worker",
            "--db-url",
            DB_URL,
            "--rpc-client-url",
            rpc,
            "--client-metric-host",
            "127.0.0.1",
            "--client-metric-port",
            "0",
        ])
        .env("DB_POOL_SIZE", "5")
        .kill_on_drop(true);
    if reset {
        command.arg("--reset-db");
    }
    command.spawn().context("Could not start the indexer")
}

async fn checkpointed(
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
                ensure!(
                    receipt.status_ok() == Some(true),
                    "Checkpointed transaction failed"
                );
                return Ok(receipt);
            }
            sleep(Duration::from_millis(250)).await;
        }
    })
    .await
    .context("Fullnode did not checkpoint the transaction")?
}

async fn wait_for_row(
    database: &mut PgConnection,
    writer: &mut Child,
    receipt: &MgoTransactionBlockResponse,
) -> Result<IndexedTransaction> {
    let expected_sequence = i64::try_from(receipt.checkpoint.context("Missing checkpoint")?)?;
    timeout(Duration::from_secs(45), async {
        loop {
            ensure!(
                writer.try_wait()?.is_none(),
                "Indexer exited before catching up"
            );
            match rows_for_digest(database, receipt.digest) {
                Ok(mut rows) if !rows.is_empty() => {
                    ensure!(
                        rows.len() == 1,
                        "Indexer produced duplicate transaction rows"
                    );
                    let row = rows.pop().context("Missing indexed transaction")?;
                    ensure!(
                        row.checkpoint_sequence_number == expected_sequence,
                        "Wrong indexed checkpoint"
                    );
                    ensure!(
                        row.raw_transaction == receipt.raw_transaction,
                        "Indexed transaction bytes differ from the fullnode"
                    );
                    return Ok(row);
                }
                Err(diesel::result::Error::DatabaseError(_, error))
                    if error.message() == "relation \"transactions\" does not exist" =>
                {
                    // The first child may still be applying its fixture schema.
                }
                Err(error) => return Err(error.into()),
                _ => {}
            }
            sleep(Duration::from_millis(250)).await;
        }
    })
    .await
    .context("Indexer did not reach the transaction checkpoint")?
}

fn rows_for_digest(
    database: &mut PgConnection,
    digest: TransactionDigest,
) -> diesel::QueryResult<Vec<IndexedTransaction>> {
    sql_query(
        "SELECT checkpoint_sequence_number, raw_transaction, xmin::text AS row_transaction_id \
         FROM transactions WHERE transaction_digest = $1",
    )
    .bind::<Bytea, &[u8]>(digest.as_ref())
    .load(database)
}
