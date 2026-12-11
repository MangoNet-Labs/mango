// Copyright (c) MangoNet Labs Ltd.
// SPDX-License-Identifier: Apache-2.0

//! S3 slot loopback harness — TEST-ONLY, binds 127.0.0.1 only, never touches any
//! official network (R5). All keys are synthetic, generated in-process (R2).
//!
//! What it does:
//!   1. builds a synthetic 4-validator genesis via `mgo-genesis-builder`
//!      (synthetic keys only), and a synthetic end-of-epoch checkpoint chain
//!      signed by those validators through the real signing/aggregation code
//!      (`Envelope::new_from_keypairs_for_testing`);
//!   2. serves the real `mgo_rest_api::rest_router` on a loopback socket, so the
//!      `mgo-light-client` binary talks to the production REST surface;
//!   3. spawns the actual `mgo-light-client ... sync` binary and records exit
//!      codes / stdout / stderr for the S3 acceptance items:
//!      first-sync / verify / persist / resume / reject-bad-data.
//!
//! The synthetic signature chain exercises the verification CODE PATH only.
//! It is NOT a security conclusion for any real chain (recorded in the S3 doc).

use std::collections::BTreeMap;
use std::fs;
use std::net::TcpListener;
/// Signal number reported by the OS for a finished child, when the platform
/// exposes one. `ExitStatusExt` is Unix-only, so the signal assertion is
/// isolated behind `#[cfg(unix)]` and every other target still builds.
///
/// Evidence scope: this harness is a local Unix-side tool. Its signal assertions
/// are Unix-only and **must not** be used as evidence for a physical Windows node.
#[cfg(unix)]
fn exit_signal(status: &std::process::ExitStatus) -> Option<i32> {
    use std::os::unix::process::ExitStatusExt;
    status.signal()
}

#[cfg(not(unix))]
fn exit_signal(_status: &std::process::ExitStatus) -> Option<i32> {
    None
}
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::{
    body::Body,
    extract::State,
    http::{Method, Request, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    Json, Router,
};
use clap::{Parser, Subcommand};
use fastcrypto::traits::KeyPair;
use mgo_config::genesis::Genesis;
use mgo_config::local_ip_utils;
use mgo_genesis_builder::validator_info::ValidatorInfo;
use mgo_protocol_config::ProtocolVersion;
use mgo_rest_api::rest_router;
use mgo_types::base_types::{AuthorityName, ExecutionDigests, MgoAddress};
use mgo_types::committee::{Committee, StakeUnit};
use mgo_types::crypto::{
    generate_proof_of_possession, get_key_pair, AccountKeyPair, AuthorityKeyPair,
    AuthorityPublicKeyBytes, MgoKeyPair, NetworkKeyPair,
};
use mgo_types::digests::CheckpointDigest;
use mgo_types::gas::GasCostSummary;
use mgo_types::message_envelope::Message;
use mgo_types::messages_checkpoint::{
    CertifiedCheckpointSummary, CheckpointContents, CheckpointSummary, EndOfEpochData,
    VerifiedCheckpoint,
};
use mgo_types::storage::{SharedInMemoryStore, WriteStore};

#[derive(Parser)]
struct Args {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Fresh dir, seed list [1]: first sync must find end-of-epoch ckpts 3 and 5
    /// by binary search, verify 1/3/5 against the committee chain and persist
    /// them. Covers acceptance items: first sync / signature verification (path only) /
    /// persistence.
    FirstSync {
        #[arg(long)]
        dir: PathBuf,
        #[arg(long)]
        client: PathBuf,
    },
    /// Interruption by SIGKILL mid-sync (while blocked on ckpt 3 download),
    /// then restart and resume from persisted state.
    ResumeKill {
        #[arg(long)]
        dir: PathBuf,
        #[arg(long)]
        client: PathBuf,
    },
    /// Interruption by server-side failure (HTTP 500 on ckpt 3) mid-sync,
    /// then restart with the server healed and resume.
    Resume500 {
        #[arg(long)]
        dir: PathBuf,
        #[arg(long)]
        client: PathBuf,
    },
    /// Serve ckpt 3 with content tampered AFTER signing; sync must reject it.
    RejectTampered {
        #[arg(long)]
        dir: PathBuf,
        #[arg(long)]
        client: PathBuf,
    },
    /// Serve ckpt 5 signed by NON-member keys; sync must reject it.
    RejectBadsig {
        #[arg(long)]
        dir: PathBuf,
        #[arg(long)]
        client: PathBuf,
    },
    /// Independent re-check of what sync persisted on disk.
    VerifyPersist { #[arg(long)] dir: PathBuf },
}

struct Chain {
    genesis: Genesis,
    epoch0: u64,
    /// good certified summaries by sequence number
    good: BTreeMap<u64, CertifiedCheckpointSummary>,
    /// ckpt 3 whose content was tampered after signing
    tampered_3: CertifiedCheckpointSummary,
    /// ckpt 5 signed by non-member keys
    badsig_5: CertifiedCheckpointSummary,
}

fn eoe_data(members: &[(AuthorityName, StakeUnit)]) -> EndOfEpochData {
    EndOfEpochData {
        next_epoch_committee: members.to_vec(),
        next_epoch_protocol_version: ProtocolVersion::MAX,
        epoch_commitments: Vec::new(),
    }
}

/// Synthetic genesis (4 validators, synthetic keys) + signed end-of-epoch chain.
/// Epochs: ckp1 = e0 (eoe) / ckp2 = e1 / ckp3 = e1 (eoe) / ckp4 = e2 /
/// ckp5 = e2 (eoe) / ckp6 = e3 (latest, not eoe).
fn build_chain() -> Chain {
    let mut keypairs: Vec<AuthorityKeyPair> = Vec::new();
    let mut builder = mgo_genesis_builder::Builder::new();
    for i in 0..4 {
        let key_pair: AuthorityKeyPair = get_key_pair().1;
        let authority_name: AuthorityPublicKeyBytes = key_pair.public().into();
        let worker_key_pair: NetworkKeyPair = get_key_pair().1;
        let account_key_pair: MgoKeyPair = get_key_pair::<AccountKeyPair>().1.into();
        let network_key_pair: NetworkKeyPair = get_key_pair().1;
        let validator_info = ValidatorInfo {
            name: format!("synthetic-validator-{i}"),
            account_address: MgoAddress::from(&account_key_pair.public()),
            protocol_key: authority_name,
            worker_key: worker_key_pair.public().clone(),
            network_key: network_key_pair.public().clone(),
            gas_price: 1,
            commission_rate: 0,
            network_address: local_ip_utils::new_local_tcp_address_for_testing(),
            p2p_address: local_ip_utils::new_local_udp_address_for_testing(),
            narwhal_primary_address: local_ip_utils::new_local_udp_address_for_testing(),
            narwhal_worker_address: local_ip_utils::new_local_udp_address_for_testing(),
            description: String::new(),
            image_url: String::new(),
            project_url: String::new(),
        };
        let pop = generate_proof_of_possession(&key_pair, (&account_key_pair.public()).into());
        builder = builder.add_validator(validator_info, pop);
        keypairs.push(key_pair);
    }
    for key in &keypairs {
        builder = builder.add_validator_signature(key);
    }
    let genesis = builder.build();

    let genesis_committee = genesis.committee().expect("genesis committee");
    let epoch0 = genesis_committee.epoch();
    let members: Vec<(AuthorityName, StakeUnit)> = genesis_committee.members().cloned().collect();
    let members_map: BTreeMap<AuthorityName, StakeUnit> = members.iter().cloned().collect();

    let contents = CheckpointContents::new_with_digests_and_signatures(
        std::iter::empty::<ExecutionDigests>(),
        Vec::new(),
    );
    let ts: u64 = 1_765_000_000_000;

    let mut summaries: BTreeMap<u64, CheckpointSummary> = BTreeMap::new();
    let mut prev: Option<CheckpointDigest> = None;
    let spec: Vec<(u64, u64, bool)> = vec![
        (1, epoch0, true),
        (2, epoch0 + 1, false),
        (3, epoch0 + 1, true),
        (4, epoch0 + 2, false),
        (5, epoch0 + 2, true),
        (6, epoch0 + 3, false),
    ];
    for (seq, epoch, is_eoe) in spec {
        let eoe = if is_eoe {
            Some(eoe_data(&members))
        } else {
            None
        };
        let s = CheckpointSummary::new(
            epoch,
            seq,
            seq * 10,
            &contents,
            prev,
            GasCostSummary::new(1, 2, 3, 4),
            eoe,
            ts + seq * 1000,
        );
        prev = Some(s.digest());
        summaries.insert(seq, s);
    }

    let committee_for = |epoch: u64| Committee::new(epoch, members_map.clone());

    let mut good = BTreeMap::new();
    for (seq, s) in &summaries {
        let ckp = CertifiedCheckpointSummary::new_from_keypairs_for_testing(
            s.clone(),
            &keypairs,
            &committee_for(s.epoch),
        );
        good.insert(*seq, ckp);
    }

    // Bad checkpoint: content tampered AFTER signing -> signature no longer
    // matches the content digest.
    let mut tampered_summary = summaries[&3].clone();
    tampered_summary.network_total_transactions += 1;
    let tampered_3 = CertifiedCheckpointSummary::new_from_data_and_sig(
        tampered_summary,
        good[&3].auth_sig().clone(),
    );

    // Bad signature: real ckpt-5 content, but signed by NON-member keys.
    let mut wrong_keypairs = Vec::new();
    let mut wrong_members: BTreeMap<AuthorityName, StakeUnit> = BTreeMap::new();
    for _ in 0..4 {
        let kp: AuthorityKeyPair = get_key_pair().1;
        let name: AuthorityPublicKeyBytes = kp.public().into();
        // Committee::new asserts total voting power == TOTAL_VOTING_POWER (10000).
        wrong_members.insert(name, 2500);
        wrong_keypairs.push(kp);
    }
    let wrong_committee = Committee::new(summaries[&5].epoch, wrong_members);
    let wrong_signed = CertifiedCheckpointSummary::new_from_keypairs_for_testing(
        summaries[&5].clone(),
        &wrong_keypairs,
        &wrong_committee,
    );
    let badsig_5 = CertifiedCheckpointSummary::new_from_data_and_sig(
        summaries[&5].clone(),
        wrong_signed.auth_sig().clone(),
    );

    Chain {
        genesis,
        epoch0,
        good,
        tampered_3,
        badsig_5,
    }
}

#[derive(Clone)]
struct Shim {
    store: SharedInMemoryStore,
    /// Served for GET /rest/checkpoints (latest). SharedInMemoryStore's own
    /// `get_latest_checkpoint` is `todo!()`, so the control layer answers it.
    latest: CertifiedCheckpointSummary,
    log: Arc<Mutex<Vec<String>>>,
    delay_seq3_ms: Arc<Mutex<u64>>,
    fail_seq3: Arc<Mutex<bool>>,
}

async fn control_mw(State(shim): State<Shim>, req: Request<Body>, next: Next<Body>) -> Response {
    let path = req.uri().path().to_string();
    shim.log
        .lock()
        .unwrap()
        .push(format!("{} {}", req.method(), path));
    if req.method() == Method::GET && path == "/rest/checkpoints" {
        return Json(shim.latest.clone()).into_response();
    }
    if path == "/rest/checkpoints/3" {
        if *shim.fail_seq3.lock().unwrap() {
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
        let delay = *shim.delay_seq3_ms.lock().unwrap();
        if delay > 0 {
            tokio::time::sleep(Duration::from_millis(delay)).await;
        }
    }
    next.run(req).await
}

/// Serve the production REST router on 127.0.0.1:<ephemeral> under /rest.
fn spawn_shim(chain: &Chain, tamper_3: bool, badsig_5: bool) -> (String, Shim) {
    let store = SharedInMemoryStore::default();
    for (seq, ckp) in &chain.good {
        let ckp = match (*seq, tamper_3, badsig_5) {
            (3, true, _) => chain.tampered_3.clone(),
            (5, _, true) => chain.badsig_5.clone(),
            _ => ckp.clone(),
        };
        WriteStore::insert_checkpoint(&store, &VerifiedCheckpoint::new_unchecked(ckp))
            .expect("seed store with checkpoint");
    }
    let latest = chain
        .good
        .values()
        .max_by_key(|c| c.data().sequence_number)
        .expect("at least one checkpoint")
        .clone();
    let shim = Shim {
        store,
        latest,
        log: Arc::new(Mutex::new(Vec::new())),
        delay_seq3_ms: Arc::new(Mutex::new(0)),
        fail_seq3: Arc::new(Mutex::new(false)),
    };
    let app = Router::new()
        .nest("/rest", rest_router(shim.store.clone()))
        .layer(middleware::from_fn_with_state(shim.clone(), control_mw));
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback socket");
    let addr = listener.local_addr().expect("loopback socket address");
    tokio::spawn(async move {
        axum::Server::from_tcp(listener)
            .expect("wrap loopback listener")
            .serve(app.into_make_service())
            .await
            .expect("loopback server");
    });
    (format!("http://{addr}"), shim)
}

/// Seed a fresh client dir: genesis + checkpoints.yaml + config.yaml, and dump
/// expected BCS/JSON fixtures for the independent verify-persist pass.
fn write_seed(dir: &Path, chain: &Chain, seed: &[u64], base_url: &str) -> PathBuf {
    let ckpt_dir = dir.join("ckpt");
    fs::create_dir_all(&ckpt_dir).expect("create checkpoint dir");
    chain
        .genesis
        .save(ckpt_dir.join("genesis.blob"))
        .expect("save genesis");

    let mut y = String::from("checkpoints:\n");
    for s in seed {
        y.push_str(&format!("  - {s}\n"));
    }
    fs::write(ckpt_dir.join("checkpoints.yaml"), y).expect("write checkpoints.yaml");

    let cfg = format!(
        "full_node_url: '{base_url}'\ncheckpoint_summary_dir: '{}'\ngenesis_filename: 'genesis.blob'\n",
        ckpt_dir.display()
    );
    fs::write(dir.join("config.yaml"), cfg).expect("write config.yaml");

    for (seq, ckp) in &chain.good {
        fs::write(
            dir.join(format!("expect-{seq}.bcs")),
            bcs::to_bytes(ckp).expect("serialize expected summary"),
        )
        .expect("write expected bcs");
        fs::write(
            dir.join(format!("expect-{seq}.json")),
            serde_json::to_vec_pretty(ckp).expect("serialize expected json"),
        )
        .expect("write expected json");
    }
    ckpt_dir
}

struct ClientRun {
    label: String,
    exit_code: Option<i32>,
    signal: Option<i32>,
    killed: bool,
    stdout: String,
    stderr: String,
}

impl ClientRun {
    fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "label": self.label,
            "exit_code": self.exit_code,
            "signal": self.signal,
            "killed_by_harness": self.killed,
            "stdout_tail": tail(&self.stdout, 2500),
            "stderr_tail": tail(&self.stderr, 2500),
        })
    }
}

fn tail(s: &str, n: usize) -> String {
    if s.len() <= n {
        s.to_string()
    } else {
        let mut i = s.len() - n;
        while !s.is_char_boundary(i) {
            i += 1;
        }
        format!("…<truncated>…{}", &s[i..])
    }
}

fn command_for(client: &Path, dir: &Path) -> Command {
    let mut c = Command::new(client);
    c.arg("-c")
        .arg(dir.join("config.yaml"))
        .arg("sync")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    c
}

fn run_client_blocking(label: &str, client: &Path, dir: &Path) -> ClientRun {
    let out = command_for(client, dir).output().expect("spawn client");
    ClientRun {
        label: label.to_string(),
        exit_code: out.status.code(),
        signal: exit_signal(&out.status),
        killed: false,
        stdout: String::from_utf8_lossy(&out.stdout).to_string(),
        stderr: String::from_utf8_lossy(&out.stderr).to_string(),
    }
}

/// Spawn the client, SIGKILL it once `marker` appears (mid-sync), and collect.
fn run_client_kill_at_blocking(label: &str, client: &Path, dir: &Path, marker: &Path) -> ClientRun {
    let mut child = command_for(client, dir).spawn().expect("spawn client");
    let deadline = Instant::now() + Duration::from_secs(90);
    while !marker.exists() && Instant::now() < deadline {
        if let Ok(Some(_)) = child.try_wait() {
            break; // exited on its own before the marker appeared
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    // give it a moment to enter the (delayed) ckpt-3 download
    std::thread::sleep(Duration::from_millis(800));
    let mut killed = false;
    if child.try_wait().expect("try_wait").is_none() {
        let _ = child.kill(); // SIGKILL
        killed = true;
    }
    let out = child.wait_with_output().expect("collect client output");
    ClientRun {
        label: label.to_string(),
        exit_code: out.status.code(),
        signal: exit_signal(&out.status),
        killed,
        stdout: String::from_utf8_lossy(&out.stdout).to_string(),
        stderr: String::from_utf8_lossy(&out.stderr).to_string(),
    }
}

async fn run_client(label: &str, client: &Path, dir: &Path) -> ClientRun {
    let (label, client, dir) = (label.to_string(), client.to_path_buf(), dir.to_path_buf());
    tokio::task::spawn_blocking(move || run_client_blocking(&label, &client, &dir))
        .await
        .expect("join client run")
}

async fn run_client_kill_at(
    label: &str,
    client: &Path,
    dir: &Path,
    marker: &Path,
) -> ClientRun {
    let (label, client, dir, marker) = (
        label.to_string(),
        client.to_path_buf(),
        dir.to_path_buf(),
        marker.to_path_buf(),
    );
    tokio::task::spawn_blocking(move || run_client_kill_at_blocking(&label, &client, &dir, &marker))
        .await
        .expect("join client run")
}

fn files_state(ckpt_dir: &Path) -> serde_json::Value {
    let mut v = serde_json::json!({});
    for name in ["1.yaml", "3.yaml", "5.yaml", "checkpoints.yaml"] {
        let p = ckpt_dir.join(name);
        v[name] = if p.exists() {
            serde_json::json!({"exists": true, "bytes": fs::metadata(&p).map(|m| m.len()).unwrap_or(0)})
        } else {
            serde_json::json!({"exists": false})
        };
    }
    v
}

fn log_dump(shim: &Shim) -> Vec<String> {
    shim.log.lock().unwrap().clone()
}

fn write_receipt(dir: &Path, scenario: &str, mut body: serde_json::Value) {
    body["scenario"] = scenario.into();
    body["harness"] = "loopback_harness (S3, loopback-only, synthetic keys)".into();
    fs::write(
        dir.join(format!("{scenario}.json")),
        serde_json::to_vec_pretty(&body).expect("serialize receipt"),
    )
    .expect("write receipt");
    println!("{}", serde_json::to_string_pretty(&body).expect("print receipt"));
}

fn finish(ok: bool) {
    if ok {
        std::process::exit(0);
    } else {
        eprintln!("SCENARIO EXPECTATION VIOLATED — see the scenario json receipt");
        std::process::exit(2);
    }
}

#[tokio::main]
async fn main() {
    let args = Args::parse();
    match args.cmd {
        Cmd::FirstSync { dir, client } => {
            fs::create_dir_all(&dir).expect("create scenario dir");
            let chain = build_chain();
            let (base_url, shim) = spawn_shim(&chain, false, false);
            let ckpt_dir = write_seed(&dir, &chain, &[1], &base_url);

            let run = run_client("first-sync", &client, &dir).await;
            let files = files_state(&ckpt_dir);
            let list = fs::read_to_string(ckpt_dir.join("checkpoints.yaml")).unwrap_or_default();
            let expected_files = ["1.yaml", "3.yaml", "5.yaml"]
                .iter()
                .all(|f| ckpt_dir.join(f).exists());
            let expected_list = list.contains("- 3") && list.contains("- 5");
            let ok = run.exit_code == Some(0) && expected_files && expected_list;
            write_receipt(
                &dir,
                "first-sync",
                serde_json::json!({
                    "epoch0": chain.epoch0,
                    "client_run": run.to_json(),
                    "ckpt_dir_files": files,
                    "checkpoints_yaml_after": list,
                    "binary_search_extended_list_to_1_3_5": expected_list,
                    "all_verified_summaries_persisted": expected_files,
                    "server_request_log": log_dump(&shim),
                    "expectation_ok": ok,
                }),
            );
            finish(ok);
        }
        Cmd::ResumeKill { dir, client } => {
            fs::create_dir_all(&dir).expect("create scenario dir");
            let chain = build_chain();
            let (base_url, shim) = spawn_shim(&chain, false, false);
            let ckpt_dir = write_seed(&dir, &chain, &[1, 3, 5], &base_url);

            // Phase A: server stalls ckpt-3; the client must be SIGKILLed mid-sync.
            *shim.delay_seq3_ms.lock().unwrap() = 60_000;
            shim.log.lock().unwrap().push("PHASE A".into());
            let run_a = run_client_kill_at("resume-kill-A", &client, &dir, &ckpt_dir.join("1.yaml"))
                .await;
            let files_after_a = files_state(&ckpt_dir);
            let log_a = log_dump(&shim);
            // evaluate phase-A state NOW, before phase B overwrites the dir
            let a_interrupted = run_a.killed && run_a.signal == Some(9);
            let a_partial = files_after_a["1.yaml"]["exists"] == serde_json::json!(true)
                && files_after_a["3.yaml"]["exists"] == serde_json::json!(false);

            // Phase B: server healed; the client resumes from persisted state.
            *shim.delay_seq3_ms.lock().unwrap() = 0;
            shim.log.lock().unwrap().push("PHASE B".into());
            let run_b = run_client("resume-kill-B", &client, &dir).await;
            let files_after_b = files_state(&ckpt_dir);
            let mut log_all = log_dump(&shim);
            let log_b: Vec<String> = {
                let split = log_all
                    .iter()
                    .rposition(|l| l == "PHASE B")
                    .map(|i| i + 1)
                    .unwrap_or(0);
                log_all.split_off(split)
            };

            let b_ok = run_b.exit_code == Some(0)
                && ["1.yaml", "3.yaml", "5.yaml"]
                    .iter()
                    .all(|f| ckpt_dir.join(f).exists());
            let b_skipped_refetch = !log_b.iter().any(|l| l.contains("/checkpoints/1"));
            let ok = a_interrupted && a_partial && b_ok && b_skipped_refetch;
            write_receipt(
                &dir,
                "resume-kill",
                serde_json::json!({
                    "epoch0": chain.epoch0,
                    "phase_a_interrupted_by_sigkill": a_interrupted,
                    "client_run_a": run_a.to_json(),
                    "files_after_a": files_after_a,
                    "server_request_log_a": log_a,
                    "phase_b_resumed_from_disk": b_skipped_refetch,
                    "phase_b_note": "no GET /rest/checkpoints/1 in phase B => ckpt 1 was read back from disk, not re-downloaded",
                    "client_run_b": run_b.to_json(),
                    "files_after_b": files_after_b,
                    "server_request_log_b": log_b,
                    "expectation_ok": ok,
                }),
            );
            finish(ok);
        }
        Cmd::Resume500 { dir, client } => {
            fs::create_dir_all(&dir).expect("create scenario dir");
            let chain = build_chain();
            let (base_url, shim) = spawn_shim(&chain, false, false);
            let ckpt_dir = write_seed(&dir, &chain, &[1, 3, 5], &base_url);

            *shim.fail_seq3.lock().unwrap() = true;
            shim.log.lock().unwrap().push("PHASE A".into());
            let run_a = run_client("resume-500-A", &client, &dir).await;
            let files_after_a = files_state(&ckpt_dir);
            // evaluate phase-A state NOW, before phase B overwrites the dir
            let a_failed = run_a.exit_code == Some(101)
                && files_after_a["1.yaml"]["exists"] == serde_json::json!(true)
                && files_after_a["3.yaml"]["exists"] == serde_json::json!(false);

            *shim.fail_seq3.lock().unwrap() = false;
            shim.log.lock().unwrap().push("PHASE B".into());
            let run_b = run_client("resume-500-B", &client, &dir).await;
            let files_after_b = files_state(&ckpt_dir);
            let mut log_all = log_dump(&shim);
            let log_b: Vec<String> = {
                let split = log_all
                    .iter()
                    .rposition(|l| l == "PHASE B")
                    .map(|i| i + 1)
                    .unwrap_or(0);
                log_all.split_off(split)
            };

            let b_ok = run_b.exit_code == Some(0)
                && ["1.yaml", "3.yaml", "5.yaml"]
                    .iter()
                    .all(|f| ckpt_dir.join(f).exists());
            let b_skipped_refetch = !log_b.iter().any(|l| l.contains("/checkpoints/1"));
            let ok = a_failed && b_ok && b_skipped_refetch;
            write_receipt(
                &dir,
                "resume-500",
                serde_json::json!({
                    "epoch0": chain.epoch0,
                    "client_run_a": run_a.to_json(),
                    "files_after_a": files_after_a,
                    "client_run_b": run_b.to_json(),
                    "files_after_b": files_after_b,
                    "server_request_log_b": log_b,
                    "phase_b_resumed_from_disk": b_skipped_refetch,
                    "expectation_ok": ok,
                }),
            );
            finish(ok);
        }
        Cmd::RejectTampered { dir, client } => {
            fs::create_dir_all(&dir).expect("create scenario dir");
            let chain = build_chain();
            let (base_url, _shim) = spawn_shim(&chain, true, false);
            let ckpt_dir = write_seed(&dir, &chain, &[1, 3, 5], &base_url);

            let run = run_client("reject-tampered", &client, &dir).await;
            let files = files_state(&ckpt_dir);
            let rejected = run.exit_code == Some(101)
                && ckpt_dir.join("1.yaml").exists()
                && !ckpt_dir.join("3.yaml").exists();
            write_receipt(
                &dir,
                "reject-tampered",
                serde_json::json!({
                    "epoch0": chain.epoch0,
                    "badness": "ckpt 3 content tampered AFTER signing (network_total_transactions += 1)",
                    "client_run": run.to_json(),
                    "ckpt_dir_files": files,
                    "good_ckpt_1_accepted_before_rejection": ckpt_dir.join("1.yaml").exists(),
                    "bad_ckpt_3_rejected": rejected,
                    "expectation_ok": rejected,
                }),
            );
            finish(rejected);
        }
        Cmd::RejectBadsig { dir, client } => {
            fs::create_dir_all(&dir).expect("create scenario dir");
            let chain = build_chain();
            let (base_url, _shim) = spawn_shim(&chain, false, true);
            let ckpt_dir = write_seed(&dir, &chain, &[1, 3, 5], &base_url);

            let run = run_client("reject-badsig", &client, &dir).await;
            let files = files_state(&ckpt_dir);
            let rejected = run.exit_code == Some(101)
                && ckpt_dir.join("1.yaml").exists()
                && ckpt_dir.join("3.yaml").exists()
                && !ckpt_dir.join("5.yaml").exists();
            write_receipt(
                &dir,
                "reject-badsig",
                serde_json::json!({
                    "epoch0": chain.epoch0,
                    "badness": "ckpt 5 content correct but signed by NON-member keys",
                    "client_run": run.to_json(),
                    "ckpt_dir_files": files,
                    "good_ckpt_1_3_accepted_before_rejection":
                        ckpt_dir.join("1.yaml").exists() && ckpt_dir.join("3.yaml").exists(),
                    "bad_ckpt_5_rejected": rejected,
                    "expectation_ok": rejected,
                }),
            );
            finish(rejected);
        }
        Cmd::VerifyPersist { dir } => {
            let ckpt_dir = dir.join("ckpt");
            let mut rows = Vec::new();
            let mut ok = true;
            for seq in [1u64, 3, 5] {
                let file = ckpt_dir.join(format!("{seq}.yaml"));
                let expect_file = dir.join(format!("expect-{seq}.bcs"));
                if !file.exists() {
                    ok = false;
                    rows.push(serde_json::json!({"seq": seq, "exists": false}));
                    continue;
                }
                let got = fs::read(&file).expect("read persisted summary");
                let want = fs::read(&expect_file).expect("read expected bcs");
                let byte_equal = got == want;
                let decoded: Result<CertifiedCheckpointSummary, _> = bcs::from_bytes(&got);
                match decoded {
                    Ok(d) => {
                        let semantic_equal = bcs::to_bytes(&d).map(|b| b == want).unwrap_or(false);
                        ok &= byte_equal;
                        rows.push(serde_json::json!({
                            "seq": seq,
                            "exists": true,
                            "bytes": got.len(),
                            "byte_equal_to_expected_bcs": byte_equal,
                            "reencode_equal_to_expected_bcs": semantic_equal,
                            "decoded_epoch": d.data().epoch,
                            "decoded_sequence_number": d.data().sequence_number,
                            "decoded_digest": d.data().digest().to_string(),
                            "auth_sig_epoch": d.auth_sig().epoch,
                            "signers_in_map": d.auth_sig().signers_map.len(),
                        }));
                    }
                    Err(e) => {
                        ok = false;
                        rows.push(serde_json::json!({"seq": seq, "decode_error": e.to_string()}));
                    }
                }
            }
            let list = fs::read_to_string(ckpt_dir.join("checkpoints.yaml")).unwrap_or_default();
            write_receipt(
                &dir,
                "verify-persist",
                serde_json::json!({
                    "persisted_summaries": rows,
                    "checkpoints_yaml": list,
                    "expectation_ok": ok,
                }),
            );
            finish(ok);
        }
    }
}
