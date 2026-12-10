// Copyright (c) MangoNet Labs Ltd.
// SPDX-License-Identifier: Apache-2.0

#![cfg(all(feature = "mldsa65-poc", not(msim)))]

use anyhow::{ensure, Context, Result};
use mgo_json_rpc_types::{MgoTransactionBlockEffectsAPI, MgoTransactionBlockResponseOptions};
use mgo_protocol_config::{ProtocolVersion, SupportedProtocolVersions};
use mgo_sdk::{
    mldsa65::{sign_transaction, Mldsa65V1KeyPair},
    MgoClient, MgoClientBuilder,
};
use mgo_types::{
    base_types::{MgoAddress, ObjectRef},
    digests::{CheckpointDigest, TransactionDigest},
    quorum_driver_types::ExecuteTransactionRequestType,
    transaction::{Transaction, TransactionData},
};
use serde_json::{json, Value};
use std::{
    collections::BTreeSet,
    time::{Duration, Instant},
};
use test_cluster::{TestCluster, TestClusterBuilder};
use tokio::time::{interval, sleep, timeout};

const WARMUP: usize = 2;
const SAMPLES: usize = 16;
const CONCURRENT_SAMPLES_PER_LANE: usize = 16;
const GAS_BUDGET: u64 = 100_000_000;
const SUSTAINED_PQ_GAS: u64 = 200_000_000_000;

struct Sample {
    digest: TransactionDigest,
    elapsed_us: u64,
    signed_bytes: usize,
    computation_cost: u64,
    storage_cost: u64,
}

struct Lane {
    author: MgoAddress,
    recipient: MgoAddress,
    gas: ObjectRef,
    gas_price: u64,
}

impl Lane {
    fn transfer(&self) -> TransactionData {
        TransactionData::new_transfer_mgo(
            self.recipient,
            self.author,
            Some(1),
            self.gas,
            GAS_BUDGET,
            self.gas_price,
        )
    }

    async fn submit(&mut self, client: &MgoClient, signed: Transaction) -> Result<Sample> {
        let signed_bytes = bcs::to_bytes(signed.data())?.len();
        let start = Instant::now();
        let response = client
            .quorum_driver_api()
            .execute_transaction_block(
                signed,
                MgoTransactionBlockResponseOptions::new().with_effects(),
                Some(ExecuteTransactionRequestType::WaitForLocalExecution),
            )
            .await?;
        let elapsed_us = start.elapsed().as_micros().try_into()?;
        ensure!(
            response.status_ok() == Some(true),
            "Measured transaction failed"
        );
        let effects = response.effects.context("Missing transaction effects")?;
        self.gas = effects.gas_object().reference.to_object_ref();
        let cost = effects.gas_cost_summary();
        Ok(Sample {
            digest: response.digest,
            elapsed_us,
            signed_bytes,
            computation_cost: cost.computation_cost,
            storage_cost: cost.storage_cost,
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn profile_classical_and_post_quantum_submissions() -> Result<()> {
    timeout(Duration::from_secs(180), serial_profile())
        .await
        .context("Timed out running the local serial profile")?
}

async fn profile_cluster() -> Result<TestCluster> {
    let supported = SupportedProtocolVersions::new_for_testing(1, 5);
    let cluster = TestClusterBuilder::new()
        .with_num_validators(4)
        .with_supported_protocol_versions(supported)
        .with_fullnode_supported_protocol_versions_config(supported)
        .with_protocol_version(ProtocolVersion::new(5))
        .build()
        .await;
    ensure!(cluster.rpc_url().starts_with("http://127.0.0.1:"));
    let config = cluster
        .mgo_client()
        .read_api()
        .get_protocol_config(None)
        .await?;
    ensure!(
        config.feature_flags.get("mldsa65_v1_auth") == Some(&true),
        "The isolated profile requires V1 admission"
    );
    Ok(cluster)
}

async fn serial_profile() -> Result<()> {
    let cluster = profile_cluster().await?;
    let client = cluster.mgo_client();
    let genesis = client.read_api().get_checkpoint(0_u64.into()).await?.digest;
    let price = client.governance_api().get_reference_gas_price().await?;
    // Deterministic public key for this disposable fixture only.
    let key = Mldsa65V1KeyPair::from_seed(&[53; 32]);
    let funding = cluster
        .test_transaction_builder()
        .await
        .transfer_mgo(Some(2_000_000_000), key.address())
        .build();
    let funded = cluster.sign_and_execute_transaction(&funding).await;
    ensure!(funded.status_ok() == Some(true));
    let pq_gas = client
        .coin_read_api()
        .get_coins(key.address(), None, None, None)
        .await?
        .data
        .into_iter()
        .find(|coin| coin.previous_transaction == funded.digest)
        .context("Missing gas for the PQ fixture")?
        .object_ref();
    let mut classic = Lane {
        author: cluster.get_address_0(),
        recipient: cluster.get_address_1(),
        gas: cluster.test_transaction_builder().await.gas_object(),
        gas_price: price,
    };
    let mut pq = Lane {
        author: key.address(),
        gas: pq_gas,
        ..classic
    };
    let mut classic_samples = Vec::with_capacity(SAMPLES);
    let mut pq_samples = Vec::with_capacity(SAMPLES);
    for index in 0..(WARMUP + SAMPLES) {
        let classic_signed = cluster.sign_transaction(&classic.transfer());
        let pq_signed = sign_transaction(&key, genesis, pq.transfer())?;
        let (a, b) = if index % 2 == 0 {
            (
                classic.submit(client, classic_signed).await?,
                pq.submit(client, pq_signed).await?,
            )
        } else {
            let pq_first = pq.submit(client, pq_signed).await?;
            (classic.submit(client, classic_signed).await?, pq_first)
        };
        if index >= WARMUP {
            classic_samples.push(a);
            pq_samples.push(b);
        }
    }

    require_checkpointed(client, classic_samples.iter().chain(&pq_samples)).await?;

    println!(
        "PQ_NODE_SERIAL_PROFILE {}",
        json!({
            "genesis": genesis,
            "scope": "loopback, one outstanding transaction, four validators, WaitForLocalExecution",
            "warmup_per_algorithm": WARMUP,
            "samples_per_algorithm": SAMPLES,
            "reference_gas_price": price,
            "ed25519": summarize(&classic_samples),
            "mldsa65_v1": summarize(&pq_samples),
        })
    );
    concurrent_profile(&cluster, &key, genesis, price).await?;
    Ok(())
}

async fn concurrent_profile(
    cluster: &TestCluster,
    key: &Mldsa65V1KeyPair,
    genesis: CheckpointDigest,
    gas_price: u64,
) -> Result<()> {
    let client = cluster.mgo_client();
    let classic_author = cluster.get_address_0();
    let pq_author = key.address();
    let recipient = cluster.get_address_1();
    let fund = cluster
        .test_transaction_builder()
        .await
        .transfer_mgo(Some(2_000_000_000), pq_author)
        .build();
    ensure!(
        cluster
            .sign_and_execute_transaction(&fund)
            .await
            .status_ok()
            == Some(true)
    );
    let [classic_a, classic_b] = gas_pair(client, classic_author, 1_000_000_000).await?;
    let [pq_a, pq_b] = gas_pair(client, pq_author, 1_000_000_000).await?;
    let lane = |author, gas| Lane {
        author,
        recipient,
        gas,
        gas_price,
    };

    let cpu_before = cgroup_cpu_usage_us();
    let memory_before = cgroup_memory_bytes();
    let start = Instant::now();
    let classic_sign = |data| Ok(cluster.sign_transaction(&data));
    let pq_sign = |data| sign_transaction(key, genesis, data);
    let (mut classical, classical_b, mut pq, pq_b) = tokio::try_join!(
        drive_lane(client, lane(classic_author, classic_a), classic_sign),
        drive_lane(client, lane(classic_author, classic_b), classic_sign),
        drive_lane(client, lane(pq_author, pq_a), pq_sign),
        drive_lane(client, lane(pq_author, pq_b), pq_sign),
    )?;
    let elapsed = start.elapsed();
    let cpu_after = cgroup_cpu_usage_us();
    let memory_after = cgroup_memory_bytes();
    classical.extend(classical_b);
    pq.extend(pq_b);
    require_checkpointed(client, classical.iter().chain(&pq)).await?;
    let completed = classical.len() + pq.len();

    println!(
        "PQ_NODE_CONCURRENT_PROFILE {}",
        json!({
            "genesis": genesis,
            "scope": "loopback, four persistent gas lanes, four validators, WaitForLocalExecution",
            "configured_in_flight_limit": 4,
            "samples_per_algorithm": classical.len(),
            "completed": completed,
            "elapsed_ms": elapsed.as_millis(),
            "completed_per_second": completed as f64 / elapsed.as_secs_f64(),
            "cgroup_cpu_usage_us": cpu_after.zip(cpu_before).and_then(|(after, before)| after.checked_sub(before)),
            "cgroup_memory_start_bytes": memory_before,
            "cgroup_memory_end_bytes": memory_after,
            "ed25519": summarize(&classical),
            "mldsa65_v1": summarize(&pq),
        })
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "isolated performance profile with fixed observation windows"]
async fn profile_sustained_mixed_submissions_and_validator_recovery() -> Result<()> {
    timeout(Duration::from_secs(330), sustained_profile())
        .await
        .context("Timed out running the sustained local profile")?
}

async fn sustained_profile() -> Result<()> {
    let cluster = profile_cluster().await?;
    let client = cluster.mgo_client();
    let genesis = client.read_api().get_checkpoint(0_u64.into()).await?.digest;
    let gas_price = client.governance_api().get_reference_gas_price().await?;
    let classic = cluster.get_address_0();
    let recipient = cluster.get_address_1();
    // Public seed and gas belong to the disposable workload only.
    let key = Mldsa65V1KeyPair::from_seed(&[54; 32]);
    for _ in 0..2 {
        let funding = cluster
            .test_transaction_builder()
            .await
            .transfer_mgo(Some(SUSTAINED_PQ_GAS), key.address())
            .build();
        ensure!(
            cluster
                .sign_and_execute_transaction(&funding)
                .await
                .status_ok()
                == Some(true)
        );
    }
    let [classic_a, classic_b] = gas_pair(client, classic, SUSTAINED_PQ_GAS).await?;
    let [pq_a, pq_b] = gas_pair(client, key.address(), SUSTAINED_PQ_GAS).await?;
    let lane = |author, gas| Lane {
        author,
        recipient,
        gas,
        gas_price,
    };
    let mut lanes = [
        lane(classic, classic_a),
        lane(classic, classic_b),
        lane(key.address(), pq_a),
        lane(key.address(), pq_b),
    ];

    measure_phase(
        &cluster,
        &key,
        genesis,
        &mut lanes,
        "steady",
        Duration::from_secs(60),
    )
    .await
    .context("Steady profile failed")?;

    let authority = cluster
        .get_validator_pubkeys()
        .into_iter()
        .next()
        .context("Missing validator")?;
    let validator = cluster
        .swarm
        .node(&authority)
        .context("Missing local validator")?;
    let before_stop = validator
        .get_node_handle()
        .context("Validator started stopped")?
        .state()
        .get_checkpoint_store()
        .get_highest_executed_checkpoint_seq_number()?
        .context("Missing validator checkpoint before stop")?;
    validator.stop();
    ensure!(!validator.is_running());
    ensure!(
        cluster
            .swarm
            .validator_nodes()
            .filter(|node| node.is_running())
            .count()
            == 3
    );
    let degraded_checkpoint = measure_phase(
        &cluster,
        &key,
        genesis,
        &mut lanes,
        "validator_down",
        Duration::from_secs(30),
    )
    .await
    .context("One-validator-down profile failed")?;
    ensure!(!validator.is_running() && degraded_checkpoint > before_stop);
    let expected = client
        .read_api()
        .get_checkpoint(degraded_checkpoint.into())
        .await?
        .digest;

    let restart_started = Instant::now();
    validator
        .start()
        .await
        .context("Restarting the local validator")?;
    let store = validator
        .get_node_handle()
        .context("Missing restarted validator")?
        .state()
        .get_checkpoint_store()
        .clone();
    let executed = timeout(Duration::from_secs(45), async {
        loop {
            if let Some(executed) = store.get_highest_executed_checkpoint_seq_number()? {
                if executed >= degraded_checkpoint {
                    let checkpoint = store
                        .get_checkpoint_by_sequence_number(degraded_checkpoint)?
                        .context("Missing checkpoint in the recovered store")?;
                    ensure!(
                        *checkpoint.digest() == expected,
                        "Validator caught up on a different checkpoint"
                    );
                    break Ok(executed);
                }
            }
            sleep(Duration::from_millis(250)).await;
        }
    })
    .await
    .context("Restarted validator did not execute through the checkpoint from its outage")??;
    ensure!(validator.is_running());
    println!(
        "PQ_NODE_VALIDATOR_RECOVERY {}",
        json!({
            "genesis": genesis,
            "before_stop_checkpoint": before_stop,
            "outage_checkpoint": degraded_checkpoint,
            "outage_checkpoint_digest": expected,
            "executed_after_restart": executed,
            "restart_and_catch_up_ms": restart_started.elapsed().as_millis(),
        })
    );

    measure_phase(
        &cluster,
        &key,
        genesis,
        &mut lanes,
        "restored",
        Duration::from_secs(60),
    )
    .await
    .context("Restored profile failed")?;
    ensure!(cluster
        .swarm
        .validator_nodes()
        .all(|node| node.is_running()));
    Ok(())
}

async fn measure_phase(
    cluster: &TestCluster,
    key: &Mldsa65V1KeyPair,
    genesis: CheckpointDigest,
    [classic_a, classic_b, pq_a, pq_b]: &mut [Lane; 4],
    phase: &str,
    duration: Duration,
) -> Result<u64> {
    const LOOPBACK_RX_BYTES: &str = "/sys/class/net/lo/statistics/rx_bytes";
    let client = cluster.mgo_client();
    let checkpoint_before = client
        .read_api()
        .get_latest_checkpoint_sequence_number()
        .await?;
    let classic_sign = |data| Ok(cluster.sign_transaction(&data));
    let pq_sign = |data| sign_transaction(key, genesis, data);
    let cpu_start = cgroup_cpu_usage_us();
    let rx_start = read_counter(LOOPBACK_RX_BYTES);
    let mut memory_observed_max = cgroup_memory_bytes();
    let start = Instant::now();
    let deadline = start + duration;
    let transfers = async {
        tokio::try_join!(
            drive_lane_until(client, classic_a, classic_sign, deadline),
            drive_lane_until(client, classic_b, classic_sign, deadline),
            drive_lane_until(client, pq_a, pq_sign, deadline),
            drive_lane_until(client, pq_b, pq_sign, deadline),
        )
    };
    tokio::pin!(transfers);
    let mut tick = interval(Duration::from_secs(1));
    let (mut classical, classical_b, mut pq, pq_b) = loop {
        tokio::select! {
            samples = &mut transfers => break samples?,
            _ = tick.tick() => {
                memory_observed_max = memory_observed_max.max(cgroup_memory_bytes());
            }
        }
    };
    let elapsed = start.elapsed();
    let cpu_delta = cgroup_cpu_usage_us()
        .zip(cpu_start)
        .and_then(|(end, begin)| end.checked_sub(begin));
    let loopback_rx_delta = read_counter(LOOPBACK_RX_BYTES)
        .zip(rx_start)
        .and_then(|(end, begin)| end.checked_sub(begin));
    memory_observed_max = memory_observed_max.max(cgroup_memory_bytes());
    let lane_counts = [classical.len(), classical_b.len(), pq.len(), pq_b.len()];
    classical.extend(classical_b);
    pq.extend(pq_b);
    let (first, last) = require_checkpointed(client, classical.iter().chain(&pq)).await?;
    ensure!(
        first > checkpoint_before,
        "The phase did not produce new checkpointed transactions"
    );
    let completed = classical.len() + pq.len();
    println!(
        "PQ_NODE_SUSTAINED_PHASE {}",
        json!({
            "genesis": genesis, "phase": phase, "nominal_seconds": duration.as_secs(),
            "elapsed_ms": elapsed.as_millis(), "lane_counts": lane_counts,
            "completed_and_checkpointed": completed,
            "completed_per_second": completed as f64 / elapsed.as_secs_f64(),
            "first_checkpoint": first, "last_checkpoint": last,
            "cgroup_cpu_usage_us": cpu_delta,
            "cgroup_sampled_memory_max_bytes": memory_observed_max,
            "container_loopback_rx_bytes": loopback_rx_delta,
            "ed25519": summarize(&classical), "mldsa65_v1": summarize(&pq),
        })
    );
    Ok(last)
}

async fn drive_lane_until(
    client: &MgoClient,
    lane: &mut Lane,
    sign: impl Fn(TransactionData) -> Result<Transaction>,
    deadline: Instant,
) -> Result<Vec<Sample>> {
    let mut samples = Vec::new();
    while Instant::now() < deadline {
        ensure!(
            samples.len() < 10_000,
            "The local phase exceeded its sample bound"
        );
        let signed = sign(lane.transfer())?;
        samples.push(lane.submit(client, signed).await?);
    }
    ensure!(
        !samples.is_empty(),
        "A lane produced no successful transactions"
    );
    Ok(samples)
}

async fn gas_pair(
    client: &MgoClient,
    author: MgoAddress,
    min_balance: u64,
) -> Result<[ObjectRef; 2]> {
    let coins = client
        .coin_read_api()
        .get_coins(author, None, None, None)
        .await?;
    let mut funded = coins
        .data
        .iter()
        .filter(|coin| coin.balance >= min_balance)
        .map(|coin| coin.object_ref());
    let first = funded
        .next()
        .context("Missing first concurrent gas object")?;
    let second = funded
        .next()
        .context("Missing second concurrent gas object")?;
    ensure!(
        first.0 != second.0,
        "Concurrent lanes must have distinct inputs"
    );
    Ok([first, second])
}

async fn drive_lane(
    client: &MgoClient,
    mut lane: Lane,
    sign: impl Fn(TransactionData) -> Result<Transaction>,
) -> Result<Vec<Sample>> {
    let mut samples = Vec::with_capacity(CONCURRENT_SAMPLES_PER_LANE);
    for _ in 0..CONCURRENT_SAMPLES_PER_LANE {
        let signed = sign(lane.transfer())?;
        samples.push(lane.submit(client, signed).await?);
    }
    Ok(samples)
}

async fn require_checkpointed<'a>(
    client: &MgoClient,
    samples: impl Iterator<Item = &'a Sample>,
) -> Result<(u64, u64)> {
    let digests: Vec<_> = samples.map(|sample| sample.digest).collect();
    ensure!(!digests.is_empty(), "Missing measured transactions");
    ensure!(
        digests.iter().collect::<BTreeSet<_>>().len() == digests.len(),
        "A transaction was counted more than once"
    );
    timeout(Duration::from_secs(30), async {
        let mut first = u64::MAX;
        let mut last = 0;
        for batch in digests.chunks(32) {
            let expected: BTreeSet<_> = batch.iter().copied().collect();
            loop {
                let responses = client
                    .read_api()
                    .multi_get_transactions_with_options(
                        batch.to_vec(),
                        MgoTransactionBlockResponseOptions::new(),
                    )
                    .await?;
                ensure!(
                    responses.len() == batch.len()
                        && responses
                            .iter()
                            .map(|response| response.digest)
                            .collect::<BTreeSet<_>>()
                            == expected,
                    "Checkpoint lookup returned unexpected transaction digests"
                );
                if let Some(checkpoints) = responses
                    .iter()
                    .map(|response| response.checkpoint)
                    .collect::<Option<Vec<_>>>()
                {
                    for checkpoint in checkpoints {
                        first = first.min(checkpoint);
                        last = last.max(checkpoint);
                    }
                    break;
                }
                sleep(Duration::from_millis(250)).await;
            }
        }
        Ok::<_, anyhow::Error>((first, last))
    })
    .await
    .context("Not all measured transactions reached checkpoints")?
}

fn cgroup_cpu_usage_us() -> Option<u64> {
    let stat = std::fs::read_to_string("/sys/fs/cgroup/cpu.stat").ok()?;
    stat.lines()
        .find_map(|line| line.strip_prefix("usage_usec ")?.parse().ok())
}

fn cgroup_memory_bytes() -> Option<u64> {
    read_counter("/sys/fs/cgroup/memory.current")
}

fn read_counter(path: &str) -> Option<u64> {
    std::fs::read_to_string(path).ok()?.trim().parse().ok()
}

fn summarize(samples: &[Sample]) -> Value {
    let mut elapsed: Vec<_> = samples.iter().map(|sample| sample.elapsed_us).collect();
    elapsed.sort_unstable();
    let p = |percent: usize| elapsed[(elapsed.len() * percent).div_ceil(100) - 1];
    json!({
        "submission_median_us": p(50),
        "submission_p95_us": p(95),
        "submission_p99_us": p(99),
        "signed_bytes": samples.iter().map(|sample| sample.signed_bytes).max(),
        "computation_cost_min": samples.iter().map(|sample| sample.computation_cost).min(),
        "computation_cost_max": samples.iter().map(|sample| sample.computation_cost).max(),
        "storage_cost_min": samples.iter().map(|sample| sample.storage_cost).min(),
        "storage_cost_max": samples.iter().map(|sample| sample.storage_cost).max(),
    })
}

// ---------------------------------------------------------------------------
// Round-2 deep-queue / backpressure profile (WP09-02, gap G-5).
//
// Phase design (fixed before the run; see agents/t3/backpressure-run.md):
//   1. steady   30 s, 4 concurrent lanes (comparable with the inherited run)
//   2. backlog  60 s, 64 concurrent lanes
//      surge    20 s, 256 concurrent lanes (the whole pre-funded pool)
//   3. outage   30 s, 64 concurrent lanes; ONE validator is stopped at the
//               fixed phase start and restarted at the fixed phase end
//   4. drain    submissions stop at the restart instant; the run waits until
//               every in-flight request settles and every successful
//               transaction is checkpointed, then 8 serial transfers prove
//               normal writes after recovery.
//
// Fixed workload knobs: 258 pre-funded gas objects (256 lanes + 2 reserved for
// the post-recovery check; capacity bound of one outstanding transaction per
// gas object), 5e9 gas units per object, at most 2000 transactions and 50
// errors per lane, 30 s per-request timeout; every 4th lane signs with
// ML-DSA-65 V1, all other lanes with ED25519. Transactions are ordinary valid
// self-funded transfers on the disposable local chain only.
//
// Queue water level: TransactionManager::inflight_queue_len is pub(crate), so
// the node-side queue depth is not directly readable from this test binary.
// The water level is therefore observed through (a) the client-side
// outstanding request count, (b) per-second AuthorityState::overload_info
// samples from every validator and the full node, (c) submission latency
// distributions, (d) checkpoint progression rate, and (e) classified
// rejection counters (load shedding / overload rejections are dropped
// transactions and are reported, never hidden).
// ---------------------------------------------------------------------------

const DEEP_LANE_COUNT: usize = 256;
const DEEP_RESERVED_LANES: usize = 2;
const DEEP_STEADY_CONCURRENCY: usize = 4;
const DEEP_QUEUE_CONCURRENCY: usize = 64;
const DEEP_SURGE_CONCURRENCY: usize = 256;
const DEEP_STEADY_SECS: u64 = 30;
const DEEP_BACKLOG_SECS: u64 = 60;
const DEEP_SURGE_SECS: u64 = 20;
const DEEP_OUTAGE_SECS: u64 = 30;
const DEEP_DRAIN_TIMEOUT_SECS: u64 = 120;
const DEEP_LANE_FUNDING_UNITS: u64 = 5_000_000_000;
const DEEP_MAX_TXS_PER_LANE: usize = 2_000;
const DEEP_MAX_ERRORS_PER_LANE: usize = 50;
const DEEP_PQ_LANE_MODULO: usize = 4; // lanes 3,7,11,... sign with ML-DSA-65
const DEEP_REQUEST_TIMEOUT_SECS: u64 = 30;
const DEEP_POST_RECOVERY_TRANSFERS: usize = 8;

const DEEP_PHASE_IDLE: u8 = 0;
const DEEP_PHASE_STEADY: u8 = 1;
const DEEP_PHASE_BACKLOG: u8 = 2;
const DEEP_PHASE_SURGE: u8 = 3;
const DEEP_PHASE_OUTAGE: u8 = 4;
const DEEP_PHASE_DRAIN: u8 = 5;

use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

struct DeepSample {
    phase: u8,
    algo: &'static str,
    rpc_us: u64,
    signed_bytes: usize,
    digest: TransactionDigest,
}

#[derive(Default)]
struct DeepShared {
    stop: AtomicBool,
    phase: AtomicU8,
    concurrency: AtomicUsize,
    submitted: AtomicU64,
    ok: AtomicU64,
    errors: AtomicU64,
    overload_rejects: AtomicU64,
    timeouts: AtomicU64,
    conflicts: AtomicU64,
    insufficient_gas: AtomicU64,
    other_errors: AtomicU64,
    lanes_running: AtomicUsize,
    samples: Mutex<Vec<DeepSample>>,
    error_strings: Mutex<Vec<String>>,
}

fn classify_deep_error(message: &str) -> &'static str {
    let m = message.to_lowercase();
    if m.contains("systemoverload")
        || m.contains("system overload")
        || m.contains("toomanytransactionspendingexecution")
        || m.contains("toomanytransactionspendingonobject")
        || m.contains("toooldtransactionpendingonobject")
        || m.contains("overload")
    {
        "overload_reject"
    } else if m.contains("timeout") || m.contains("timed out") {
        "timeout"
    } else if m.contains("version")
        || m.contains("conflict")
        || m.contains("already")
        || m.contains("notexists")
    {
        "conflict"
    } else if m.contains("insufficient") {
        "insufficient_gas"
    } else {
        "other"
    }
}

fn record_deep_error(shared: &DeepShared, phase: u8, message: &str) {
    let class = classify_deep_error(message);
    shared.errors.fetch_add(1, Ordering::Relaxed);
    match class {
        "overload_reject" => {
            shared.overload_rejects.fetch_add(1, Ordering::Relaxed);
        }
        "timeout" => {
            shared.timeouts.fetch_add(1, Ordering::Relaxed);
        }
        "conflict" => {
            shared.conflicts.fetch_add(1, Ordering::Relaxed);
        }
        "insufficient_gas" => {
            shared.insufficient_gas.fetch_add(1, Ordering::Relaxed);
        }
        _ => {
            shared.other_errors.fetch_add(1, Ordering::Relaxed);
        }
    }
    let mut strings = shared.error_strings.lock().unwrap();
    if strings.len() < 40 {
        let entry = format!("phase={} class={} {}", phase, class, message);
        if !strings.contains(&entry) {
            strings.push(entry);
        }
    }
}

// One lane: keeps exactly one transaction in flight on its own gas object and
// re-submits immediately after completion until its phase slot is withdrawn or
// the shared stop flag is set. A failed submission keeps the same gas version,
// so one retry after 200 ms is safe; bounded by DEEP_MAX_ERRORS_PER_LANE.
async fn deep_lane(
    // Shared by all 256 spawned lanes: `TestCluster` is not `Clone`, so the
    // lanes hold an `Arc` instead (the same pattern `RandomNodeRestarter` uses).
    cluster: Arc<TestCluster>,
    key: Option<Arc<Mldsa65V1KeyPair>>,
    genesis: CheckpointDigest,
    author: MgoAddress,
    recipient: MgoAddress,
    mut gas: ObjectRef,
    gas_price: u64,
    lane_index: usize,
    shared: Arc<DeepShared>,
) -> Result<()> {
    let client = cluster.mgo_client().clone();
    let algo = if key.is_some() {
        "mldsa65_v1"
    } else {
        "ed25519"
    };
    let mut lane_errors = 0usize;
    let mut lane_txs = 0usize;
    shared.lanes_running.fetch_add(1, Ordering::Relaxed);
    while !shared.stop.load(Ordering::Relaxed) {
        let phase = shared.phase.load(Ordering::Relaxed);
        if phase == DEEP_PHASE_DRAIN {
            break;
        }
        let concurrency = shared.concurrency.load(Ordering::Relaxed);
        if phase == DEEP_PHASE_IDLE || lane_index >= concurrency {
            sleep(Duration::from_millis(25)).await;
            continue;
        }
        if lane_txs >= DEEP_MAX_TXS_PER_LANE || lane_errors >= DEEP_MAX_ERRORS_PER_LANE {
            break;
        }
        let data = TransactionData::new_transfer_mgo(
            recipient,
            author,
            Some(1),
            gas,
            GAS_BUDGET,
            gas_price,
        );
        let signed = match &key {
            Some(k) => sign_transaction(k, genesis, data)?,
            None => cluster.sign_transaction(&data),
        };
        let signed_bytes = bcs::to_bytes(signed.data())?.len();
        let started = Instant::now();
        shared.submitted.fetch_add(1, Ordering::Relaxed);
        let outcome = timeout(
            Duration::from_secs(DEEP_REQUEST_TIMEOUT_SECS),
            client.quorum_driver_api().execute_transaction_block(
                signed,
                MgoTransactionBlockResponseOptions::new().with_effects(),
                Some(ExecuteTransactionRequestType::WaitForLocalExecution),
            ),
        )
        .await;
        let rpc_us = started.elapsed().as_micros().min(u64::MAX as u128) as u64;
        match outcome {
            Err(_) => {
                record_deep_error(
                    &shared,
                    phase,
                    &format!("client request timeout after {} s", DEEP_REQUEST_TIMEOUT_SECS),
                );
                lane_errors += 1;
                sleep(Duration::from_millis(200)).await;
            }
            Ok(Err(err)) => {
                record_deep_error(&shared, phase, &err.to_string());
                lane_errors += 1;
                sleep(Duration::from_millis(200)).await;
            }
            Ok(Ok(response)) => {
                if response.status_ok() == Some(true) {
                    if let Some(effects) = response.effects.as_ref() {
                        gas = effects.gas_object().reference.to_object_ref();
                    }
                    shared.ok.fetch_add(1, Ordering::Relaxed);
                    lane_txs += 1;
                    shared.samples.lock().unwrap().push(DeepSample {
                        phase,
                        algo,
                        rpc_us,
                        signed_bytes,
                        digest: response.digest,
                    });
                } else {
                    let status = response
                        .effects
                        .as_ref()
                        .map(|effects| format!("{:?}", effects.status()));
                    record_deep_error(
                        &shared,
                        phase,
                        &format!("execution failure: {}", status.unwrap_or_default()),
                    );
                    lane_errors += 1;
                    sleep(Duration::from_millis(200)).await;
                }
            }
        }
    }
    shared.lanes_running.fetch_sub(1, Ordering::Relaxed);
    Ok(())
}

fn deep_percentiles(values: &mut Vec<u64>) -> Value {
    if values.is_empty() {
        return json!({"count": 0});
    }
    values.sort_unstable();
    let p = |percent: usize| values[(values.len() * percent).div_ceil(100) - 1];
    json!({
        "count": values.len(),
        "min_us": values.first(),
        "p50_us": p(50),
        "p95_us": p(95),
        "p99_us": p(99),
        "max_us": values.last(),
    })
}

fn overload_snapshot(cluster: &TestCluster) -> Value {
    let node_view = |state: &std::sync::Arc<mgo_core::authority::AuthorityState>| {
        json!({
            "is_overload": state.overload_info.is_overload.load(Ordering::Relaxed),
            "load_shedding_percentage": state.overload_info.load_shedding_percentage.load(Ordering::Relaxed),
        })
    };
    let validators: Vec<Value> = cluster
        .swarm
        .validator_nodes()
        .map(|node| match node.get_node_handle() {
            Some(handle) => node_view(&handle.state()),
            None => Value::Null,
        })
        .collect();
    json!({
        "validators": validators,
        "fullnode": node_view(&cluster.fullnode_handle.mgo_node.state()),
    })
}

// Runs one fixed observation window: switches the shared phase/concurrency
// gate, samples the water-level observations once per second and returns the
// window summary. Latency samples are attributed to the phase in which the
// submission started.
#[allow(clippy::too_many_arguments)]
async fn run_deep_window(
    cluster: &TestCluster,
    observer: &MgoClient,
    shared: &Arc<DeepShared>,
    phase_code: u8,
    phase_name: &str,
    concurrency: usize,
    duration: Duration,
    water: &mut Vec<Value>,
) -> Result<Value> {
    const LOOPBACK_RX_BYTES: &str = "/sys/class/net/lo/statistics/rx_bytes";
    // Observation reads (checkpoint sampling and the window boundary readings)
    // go through a freshly built `observer` client instead of the lanes' shared
    // client. `MgoClient::clone` only clones an `Arc<RpcClient>`, so the 256
    // lanes' request submissions share one 256-slot pool and a checkpoint read
    // on that same pool can be starved (jsonrpsee `MaxSlotsExceeded`) once the
    // surge window pins every slot. `observer` is built from `rpc_url()` with
    // its own `HttpClient`, giving the observation reads an isolated request
    // pool. Only transaction submission stays on the lanes' client.
    let checkpoint_before = observer
        .read_api()
        .get_latest_checkpoint_sequence_number()
        .await?;
    let cpu_before = cgroup_cpu_usage_us();
    let rx_before = read_counter(LOOPBACK_RX_BYTES);
    let mut mem_max = cgroup_memory_bytes();
    let submitted_before = shared.submitted.load(Ordering::Relaxed);
    let ok_before = shared.ok.load(Ordering::Relaxed);
    let errors_before = shared.errors.load(Ordering::Relaxed);
    let overload_before = (
        shared.overload_rejects.load(Ordering::Relaxed),
        shared.timeouts.load(Ordering::Relaxed),
        shared.conflicts.load(Ordering::Relaxed),
        shared.insufficient_gas.load(Ordering::Relaxed),
        shared.other_errors.load(Ordering::Relaxed),
    );
    shared.phase.store(phase_code, Ordering::Relaxed);
    shared.concurrency.store(concurrency, Ordering::Relaxed);
    let start = Instant::now();
    let deadline = start + duration;
    let mut tick = interval(Duration::from_secs(1));
    let mut outstanding_max = 0u64;
    let mut shed_pct_max = 0u32;
    let mut overload_seen = false;
    loop {
        tick.tick().await;
        let submitted = shared.submitted.load(Ordering::Relaxed);
        let ok = shared.ok.load(Ordering::Relaxed);
        let errors = shared.errors.load(Ordering::Relaxed);
        let outstanding = submitted.saturating_sub(ok + errors);
        outstanding_max = outstanding_max.max(outstanding);
        let overload = overload_snapshot(cluster);
        if let Some(pcts) = overload.get("validators").and_then(|v| v.as_array()) {
            for entry in pcts {
                if let Some(pct) = entry
                    .get("load_shedding_percentage")
                    .and_then(|p| p.as_u64())
                {
                    shed_pct_max = shed_pct_max.max(pct as u32);
                    if pct > 0 {
                        overload_seen = true;
                    }
                }
                if entry.get("is_overload").and_then(|b| b.as_bool()) == Some(true) {
                    overload_seen = true;
                }
            }
        }
        let checkpoint = observer
            .read_api()
            .get_latest_checkpoint_sequence_number()
            .await
            .ok();
        if let Some(bytes) = cgroup_memory_bytes() {
            mem_max = mem_max.max(Some(bytes)).or(Some(bytes));
        }
        water.push(json!({
            "t_s": start.elapsed().as_secs_f64(),
            "phase": phase_name,
            "submitted": submitted,
            "ok": ok,
            "errors": errors,
            "outstanding": outstanding,
            "lanes_running": shared.lanes_running.load(Ordering::Relaxed),
            "checkpoint": checkpoint,
            "cpu_us": cgroup_cpu_usage_us(),
            "mem_bytes": cgroup_memory_bytes(),
            "overload": overload,
        }));
        if Instant::now() >= deadline {
            break;
        }
    }
    let elapsed = start.elapsed();
    let checkpoint_after = observer
        .read_api()
        .get_latest_checkpoint_sequence_number()
        .await?;
    let cpu_delta = cgroup_cpu_usage_us()
        .zip(cpu_before)
        .and_then(|(end, begin)| end.checked_sub(begin));
    let rx_delta = read_counter(LOOPBACK_RX_BYTES)
        .zip(rx_before)
        .and_then(|(end, begin)| end.checked_sub(begin));
    let submitted_delta = shared.submitted.load(Ordering::Relaxed) - submitted_before;
    let ok_delta = shared.ok.load(Ordering::Relaxed) - ok_before;
    let errors_delta = shared.errors.load(Ordering::Relaxed) - errors_before;
    let overload_after = (
        shared.overload_rejects.load(Ordering::Relaxed),
        shared.timeouts.load(Ordering::Relaxed),
        shared.conflicts.load(Ordering::Relaxed),
        shared.insufficient_gas.load(Ordering::Relaxed),
        shared.other_errors.load(Ordering::Relaxed),
    );
    let mut ed: Vec<u64> = Vec::new();
    let mut pq: Vec<u64> = Vec::new();
    let mut ed_bytes = 0usize;
    let mut pq_bytes = 0usize;
    for sample in shared.samples.lock().unwrap().iter() {
        if sample.phase != phase_code {
            continue;
        }
        if sample.algo == "mldsa65_v1" {
            pq.push(sample.rpc_us);
            pq_bytes = pq_bytes.max(sample.signed_bytes);
        } else {
            ed.push(sample.rpc_us);
            ed_bytes = ed_bytes.max(sample.signed_bytes);
        }
    }
    Ok(json!({
        "phase": phase_name,
        "nominal_seconds": duration.as_secs(),
        "elapsed_ms": elapsed.as_millis(),
        "configured_concurrency": concurrency,
        "submitted": submitted_delta,
        "completed_ok": ok_delta,
        "errors": errors_delta,
        "submitted_per_second": submitted_delta as f64 / elapsed.as_secs_f64(),
        "completed_per_second": ok_delta as f64 / elapsed.as_secs_f64(),
        "error_classes": {
            "overload_reject": overload_after.0 - overload_before.0,
            "timeout": overload_after.1 - overload_before.1,
            "conflict": overload_after.2 - overload_before.2,
            "insufficient_gas": overload_after.3 - overload_before.3,
            "other": overload_after.4 - overload_before.4,
        },
        "outstanding_max": outstanding_max,
        "lanes_running_end": shared.lanes_running.load(Ordering::Relaxed),
        "checkpoint_before": checkpoint_before,
        "checkpoint_after": checkpoint_after,
        "checkpoint_delta": checkpoint_after.saturating_sub(checkpoint_before),
        "cgroup_cpu_usage_us": cpu_delta,
        "cgroup_sampled_memory_max_bytes": mem_max,
        "container_loopback_rx_bytes": rx_delta,
        "overload_signal_seen": overload_seen,
        "max_load_shedding_percentage_seen": shed_pct_max,
        "ed25519": deep_percentiles(&mut ed),
        "ed25519_signed_bytes": ed_bytes,
        "mldsa65_v1": deep_percentiles(&mut pq),
        "mldsa65_v1_signed_bytes": pq_bytes,
    }))
}

async fn require_digests_checkpointed(
    client: &MgoClient,
    digests: Vec<TransactionDigest>,
) -> Result<(u64, u64)> {
    ensure!(!digests.is_empty(), "Missing measured transactions");
    ensure!(
        digests.iter().collect::<BTreeSet<_>>().len() == digests.len(),
        "A transaction was counted more than once"
    );
    timeout(Duration::from_secs(120), async {
        let mut first = u64::MAX;
        let mut last = 0;
        for batch in digests.chunks(32) {
            let expected: BTreeSet<_> = batch.iter().copied().collect();
            loop {
                let responses = client
                    .read_api()
                    .multi_get_transactions_with_options(
                        batch.to_vec(),
                        MgoTransactionBlockResponseOptions::new(),
                    )
                    .await?;
                ensure!(
                    responses.len() == batch.len()
                        && responses
                            .iter()
                            .map(|response| response.digest)
                            .collect::<BTreeSet<_>>()
                            == expected,
                    "Checkpoint lookup returned unexpected transaction digests"
                );
                if let Some(checkpoints) = responses
                    .iter()
                    .map(|response| response.checkpoint)
                    .collect::<Option<Vec<_>>>()
                {
                    for checkpoint in checkpoints {
                        first = first.min(checkpoint);
                        last = last.max(checkpoint);
                    }
                    break;
                }
                sleep(Duration::from_millis(250)).await;
            }
        }
        Ok::<_, anyhow::Error>((first, last))
    })
    .await
    .context("Not all measured transactions reached checkpoints")?
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "isolated deep-queue backpressure and recovery profile"]
async fn profile_deep_queue_backpressure_and_recovery() -> Result<()> {
    timeout(Duration::from_secs(900), deep_queue_profile())
        .await
        .context("Timed out running the deep-queue backpressure profile")?
}

async fn deep_queue_profile() -> Result<()> {
    let cluster = Arc::new(profile_cluster().await?);
    let client = cluster.mgo_client().clone();
    // Isolated observer client for every checkpoint-sampling / boundary read.
    // It is built from `rpc_url()` with its own `HttpClient` request pool, so
    // the observation reads are never starved by the 256 lanes' submissions on
    // the shared `cluster.mgo_client()` pool (whose `clone()` does not isolate
    // request slots). Only transaction submission stays on the lanes' client.
    let observer = MgoClientBuilder::default()
        .build(cluster.rpc_url())
        .await
        .context("Building the isolated observer client")?;
    let genesis = client.read_api().get_checkpoint(0_u64.into()).await?.digest;
    let gas_price = client.governance_api().get_reference_gas_price().await?;
    let classic_author = cluster.get_address_2();
    let recipient = cluster.get_address_1();
    // Public seed belongs to this disposable workload only.
    let key = Arc::new(Mldsa65V1KeyPair::from_seed(&[55; 32]));
    let pq_author = key.address();

    // Provision the fixed gas-object pool: one ordinary funding transfer per
    // lane coin (exactly one coin created per transfer).
    let setup_started = Instant::now();
    let mut pool: Vec<(usize, MgoAddress, ObjectRef)> = Vec::new();
    for index in 0..(DEEP_LANE_COUNT + DEEP_RESERVED_LANES) {
        // Lanes 3,7,11,... are ML-DSA-65; the last reserved index (257) is
        // forced to the PQ author so the two reserved post-recovery coins
        // cover one lane per algorithm.
        let is_pq = index % DEEP_PQ_LANE_MODULO == DEEP_PQ_LANE_MODULO - 1
            || index == DEEP_LANE_COUNT + DEEP_RESERVED_LANES - 1;
        let author = if is_pq { pq_author } else { classic_author };
        let funding = cluster
            .test_transaction_builder()
            .await
            .transfer_mgo(Some(DEEP_LANE_FUNDING_UNITS), author)
            .build();
        let funded = cluster.sign_and_execute_transaction(&funding).await;
        ensure!(
            funded.status_ok() == Some(true),
            "Lane funding transaction failed"
        );
        let effects = funded.effects.context("Missing funding effects")?;
        let created = effects.created();
        ensure!(
            created.len() == 1,
            "Lane funding must create exactly one coin object"
        );
        pool.push((index, author, created[0].reference.to_object_ref()));
    }
    println!(
        "PQ_NODE_DEEP_SETUP {}",
        json!({
            "genesis": genesis,
            "lanes": DEEP_LANE_COUNT,
            "pq_lanes": DEEP_LANE_COUNT / DEEP_PQ_LANE_MODULO,
            "reserved_lanes": DEEP_RESERVED_LANES,
            "funding_units_per_lane": DEEP_LANE_FUNDING_UNITS,
            "setup_ms": setup_started.elapsed().as_millis(),
            "fixed_phases": {
                "steady_secs": DEEP_STEADY_SECS,
                "backlog_secs": DEEP_BACKLOG_SECS,
                "surge_secs": DEEP_SURGE_SECS,
                "outage_secs": DEEP_OUTAGE_SECS,
                "steady_concurrency": DEEP_STEADY_CONCURRENCY,
                "queue_concurrency": DEEP_QUEUE_CONCURRENCY,
                "surge_concurrency": DEEP_SURGE_CONCURRENCY,
                "drain_timeout_secs": DEEP_DRAIN_TIMEOUT_SECS,
                "per_request_timeout_secs": DEEP_REQUEST_TIMEOUT_SECS,
                "max_txs_per_lane": DEEP_MAX_TXS_PER_LANE,
                "max_errors_per_lane": DEEP_MAX_ERRORS_PER_LANE,
            },
        })
    );

    let shared = Arc::new(DeepShared::default());
    let mut reserved = pool.split_off(DEEP_LANE_COUNT);
    let mut handles = Vec::new();
    for (index, author, gas) in pool {
        let is_pq = index % DEEP_PQ_LANE_MODULO == DEEP_PQ_LANE_MODULO - 1;
        handles.push(tokio::spawn(deep_lane(
            cluster.clone(),
            if is_pq { Some(key.clone()) } else { None },
            genesis,
            author,
            recipient,
            gas,
            gas_price,
            index,
            shared.clone(),
        )));
    }
    ensure!(reserved.len() == DEEP_RESERVED_LANES, "Reserved lane pool");
    let post_pq_gas = reserved.pop().context("Missing post-recovery PQ gas")?;
    let post_classic_gas = reserved
        .pop()
        .context("Missing post-recovery classic gas")?;

    let mut water: Vec<Value> = Vec::new();
    let load_started = Instant::now();
    let steady = run_deep_window(
        &cluster,
        &observer,
        &shared,
        DEEP_PHASE_STEADY,
        "steady",
        DEEP_STEADY_CONCURRENCY,
        Duration::from_secs(DEEP_STEADY_SECS),
        &mut water,
    )
    .await
    .context("Steady window failed")?;
    let backlog = run_deep_window(
        &cluster,
        &observer,
        &shared,
        DEEP_PHASE_BACKLOG,
        "backlog",
        DEEP_QUEUE_CONCURRENCY,
        Duration::from_secs(DEEP_BACKLOG_SECS),
        &mut water,
    )
    .await
    .context("Backlog window failed")?;
    let surge = run_deep_window(
        &cluster,
        &observer,
        &shared,
        DEEP_PHASE_SURGE,
        "surge",
        DEEP_SURGE_CONCURRENCY,
        Duration::from_secs(DEEP_SURGE_SECS),
        &mut water,
    )
    .await
    .context("Surge window failed")?;

    // Phase 3: fixed stop point at the start of the outage window and fixed
    // restart point at its end.
    let authority = cluster
        .get_validator_pubkeys()
        .into_iter()
        .next()
        .context("Missing validator")?;
    let validator = cluster
        .swarm
        .node(&authority)
        .context("Missing local validator")?;
    let before_stop = validator
        .get_node_handle()
        .context("Validator started stopped")?
        .state()
        .get_checkpoint_store()
        .get_highest_executed_checkpoint_seq_number()?
        .context("Missing validator checkpoint before stop")?;
    validator.stop();
    ensure!(!validator.is_running());
    let outage = run_deep_window(
        &cluster,
        &observer,
        &shared,
        DEEP_PHASE_OUTAGE,
        "outage",
        DEEP_QUEUE_CONCURRENCY,
        Duration::from_secs(DEEP_OUTAGE_SECS),
        &mut water,
    )
    .await
    .context("One-validator-outage window failed")?;
    ensure!(!validator.is_running());
    let degraded_checkpoint = observer
        .read_api()
        .get_latest_checkpoint_sequence_number()
        .await?;
    ensure!(
        degraded_checkpoint > before_stop,
        "The outage window did not produce new checkpoints"
    );
    let expected = observer
        .read_api()
        .get_checkpoint(degraded_checkpoint.into())
        .await?
        .digest;

    // Fixed restart point: submissions stop at the same instant and the
    // backlog drains while the restarted validator catches up.
    shared.phase.store(DEEP_PHASE_DRAIN, Ordering::Relaxed);
    shared.stop.store(true, Ordering::Relaxed);
    let drain_started = Instant::now();
    let restart_started = Instant::now();
    validator
        .start()
        .await
        .context("Restarting the local validator")?;
    let store = validator
        .get_node_handle()
        .context("Missing restarted validator")?
        .state()
        .get_checkpoint_store()
        .clone();
    let executed = timeout(Duration::from_secs(45), async {
        loop {
            if let Some(executed) = store.get_highest_executed_checkpoint_seq_number()? {
                if executed >= degraded_checkpoint {
                    let checkpoint = store
                        .get_checkpoint_by_sequence_number(degraded_checkpoint)?
                        .context("Missing checkpoint in the recovered store")?;
                    ensure!(
                        *checkpoint.digest() == expected,
                        "Validator caught up on a different checkpoint"
                    );
                    break Ok(executed);
                }
            }
            sleep(Duration::from_millis(250)).await;
        }
    })
    .await
    .context("Restarted validator did not execute through the checkpoint from its outage")??;
    ensure!(validator.is_running());
    println!(
        "PQ_NODE_VALIDATOR_RECOVERY_DEEP {}",
        json!({
            "genesis": genesis,
            "before_stop_checkpoint": before_stop,
            "outage_checkpoint": degraded_checkpoint,
            "outage_checkpoint_digest": expected,
            "executed_after_restart": executed,
            "restart_and_catch_up_ms": restart_started.elapsed().as_millis(),
        })
    );

    // Drain: every lane task must settle and every counted transaction must be
    // checkpointed before the phase is considered clear.
    let settle = async {
        let mut lane_failures = 0usize;
        for handle in handles {
            match handle.await {
                Ok(Ok(())) => {}
                Ok(Err(_)) => lane_failures += 1,
                Err(_) => lane_failures += 1,
            }
        }
        lane_failures
    };
    let lane_failures = timeout(Duration::from_secs(DEEP_DRAIN_TIMEOUT_SECS), settle)
        .await
        .context("Drain timeout: in-flight lane requests did not settle")?;
    let settle_ms = drain_started.elapsed().as_millis();
    let digests: Vec<TransactionDigest> = shared
        .samples
        .lock()
        .unwrap()
        .iter()
        .map(|sample| sample.digest)
        .collect();
    let (first_checkpoint, last_checkpoint) =
        require_digests_checkpointed(&observer, digests.clone()).await?;
    let checkpointed_ms = drain_started.elapsed().as_millis();
    println!(
        "PQ_NODE_DEEP_DRAIN {}",
        json!({
            "genesis": genesis,
            "drain_settle_ms": settle_ms,
            "drain_checkpointed_ms": checkpointed_ms,
            "lane_failures": lane_failures,
            "checked_transactions": digests.len(),
            "first_checkpoint": first_checkpoint,
            "last_checkpoint": last_checkpoint,
            "outstanding_end": shared.submitted.load(Ordering::Relaxed)
                - shared.ok.load(Ordering::Relaxed)
                - shared.errors.load(Ordering::Relaxed),
            "error_strings": shared.error_strings.lock().unwrap().clone(),
        })
    );

    // Post-recovery sanity: serial transfers from reserved gas, both
    // algorithms, all must succeed and checkpoint.
    let mut classic_lane = Lane {
        author: classic_author,
        recipient,
        gas: post_classic_gas.2,
        gas_price,
    };
    let mut pq_lane = Lane {
        author: pq_author,
        recipient,
        gas: post_pq_gas.2,
        gas_price,
    };
    let mut post_classic = Vec::new();
    let mut post_pq = Vec::new();
    let post_started = Instant::now();
    for index in 0..DEEP_POST_RECOVERY_TRANSFERS {
        if index % 2 == 0 {
            let signed = cluster.sign_transaction(&classic_lane.transfer());
            post_classic.push(classic_lane.submit(&client, signed).await?);
        } else {
            let signed = sign_transaction(&key, genesis, pq_lane.transfer())?;
            post_pq.push(pq_lane.submit(&client, signed).await?);
        }
    }
    require_checkpointed(&observer, post_classic.iter().chain(&post_pq)).await?;
    println!(
        "PQ_NODE_DEEP_POST_RECOVERY {}",
        json!({
            "genesis": genesis,
            "transfers": DEEP_POST_RECOVERY_TRANSFERS,
            "elapsed_ms": post_started.elapsed().as_millis(),
            "all_succeeded_and_checkpointed": true,
            "ed25519": summarize(&post_classic),
            "mldsa65_v1": summarize(&post_pq),
        })
    );

    let phase_summaries = [steady, backlog, surge, outage];
    for summary in &phase_summaries {
        println!("PQ_NODE_DEEP_PHASE {}", summary);
    }
    println!(
        "PQ_NODE_DEEP_TOTAL {}",
        json!({
            "genesis": genesis,
            "load_elapsed_ms": load_started.elapsed().as_millis(),
            "submitted": shared.submitted.load(Ordering::Relaxed),
            "completed_ok": shared.ok.load(Ordering::Relaxed),
            "errors": shared.errors.load(Ordering::Relaxed),
            "error_classes": {
                "overload_reject": shared.overload_rejects.load(Ordering::Relaxed),
                "timeout": shared.timeouts.load(Ordering::Relaxed),
                "conflict": shared.conflicts.load(Ordering::Relaxed),
                "insufficient_gas": shared.insufficient_gas.load(Ordering::Relaxed),
                "other": shared.other_errors.load(Ordering::Relaxed),
            },
            "lanes_final": shared.lanes_running.load(Ordering::Relaxed),
            "error_strings": shared.error_strings.lock().unwrap().clone(),
        })
    );
    println!("PQ_NODE_DEEP_WATER {}", json!({ "genesis": genesis, "samples": water }));
    Ok(())
}
