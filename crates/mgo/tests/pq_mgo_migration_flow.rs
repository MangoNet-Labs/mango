// Copyright (c) MangoNet Labs Ltd.
// SPDX-License-Identifier: Apache-2.0

#![cfg(all(unix, feature = "mldsa65-poc", not(msim)))]

use anyhow::{ensure, Context, Result};
use fastcrypto::{
    encoding::{Base64, Encoding, Hex},
    hash::{HashFunction, Sha256},
};
use mgo_json_rpc_types::{
    get_new_package_obj_from_response, Coin, MgoObjectData, MgoObjectDataOptions, MgoRawData,
    MgoTransactionBlockEffectsAPI, MgoTransactionBlockResponse, MgoTransactionBlockResponseOptions,
};
use mgo_protocol_config::{ProtocolVersion, SupportedProtocolVersions};
use mgo_sdk::{
    mgo_client_config::MgoClientConfig,
    pq_migration::{submit_object_batch, ObjectBatchJournal, ObjectBatchPlan, MgoMigrationPlan},
    MgoClient, MgoClientBuilder,
};
use mgo_types::{
    base_types::{MgoAddress, ObjectID, ObjectRef},
    digests::{CheckpointDigest, TransactionDigest},
    object::Owner,
    programmable_transaction_builder::ProgrammableTransactionBuilder,
    transaction::{CallArg, ObjectArg, TransactionData},
};
use rand::{rngs::OsRng, RngCore};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    fs::{self, OpenOptions, Permissions},
    io::Write,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use test_cluster::{TestCluster, TestClusterBuilder};
use tokio::process::Command;
use zeroize::Zeroizing;

#[path = "pq_mgo_migration_flow/reply_loss.rs"]
mod reply_loss;

const AMOUNT: u64 = 1_000_000_000;
const GAS_BUDGET: u64 = 100_000_000;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn classic_mgo_migration_can_be_spent_by_the_restored_pq_account() -> Result<()> {
    tokio::time::timeout(Duration::from_secs(600), migration_flow())
        .await
        .context("The isolated migration flow exceeded its time limit")?
}

async fn migration_flow() -> Result<()> {
    let scratch = tempfile::tempdir()?;
    fs::set_permissions(scratch.path(), Permissions::from_mode(0o700))?;
    let dir = scratch.path().canonicalize()?;
    let destination = restore_destination(&dir).await?;
    let network = dir.join("network");
    fs::create_dir(&network)?;
    let supported = SupportedProtocolVersions::new_for_testing(1, 5);
    let cluster = TestClusterBuilder::new()
        .with_config_dir(network)
        .with_num_validators(4)
        .with_supported_protocol_versions(supported)
        .with_fullnode_supported_protocol_versions_config(supported)
        .with_protocol_version(ProtocolVersion::new(5))
        .build()
        .await;
    ensure!(
        cluster.rpc_url().starts_with("http://127.0.0.1:"),
        "Expected a loopback fullnode"
    );
    let client = cluster.mgo_client();
    let protocol = client.read_api().get_protocol_config(None).await?;
    assert_eq!(protocol.protocol_version.as_u64(), 5);
    assert_eq!(protocol.feature_flags.get("mldsa65_v1_auth"), Some(&true));
    let genesis = client.read_api().get_checkpoint(0_u64.into()).await?.digest;
    let genesis_text = genesis.to_string();
    let source = cluster.get_address_0();
    let source_text = source.to_string();
    let recipient = cluster.get_address_1();
    let recipient_text = recipient.to_string();
    assert_ne!(source, destination.address);
    assert_ne!(recipient, destination.address);
    assert_ne!(source, recipient);
    let target = destination.address.to_string();
    assert!(client
        .coin_read_api()
        .get_coins(destination.address, None, None, None)
        .await?
        .data
        .is_empty());

    let mut source_coins = client
        .coin_read_api()
        .get_coins(source, None, None, None)
        .await?
        .data
        .into_iter()
        .filter(|coin| coin.balance >= AMOUNT + GAS_BUDGET);
    let original = source_coins
        .next()
        .context("Missing migration source coin")?;
    let competing = source_coins
        .next()
        .context("Missing separate coin for the stale preview")?;
    let interrupted = source_coins
        .next()
        .context("Missing separate coin for the interrupted attempt")?;
    let reply_loss_coin = source_coins
        .next()
        .context("Missing separate coin for response-loss recovery")?
        .coin_object_id;
    let original_id = original.coin_object_id.to_string();
    let competing_id = competing.coin_object_id.to_string();
    assert_ne!(original_id, competing_id);

    let cli = MigrationCli {
        dir: &dir,
        config: path_text(cluster.wallet.config.path())?,
        source: &source_text,
        destination: &destination,
    };

    // Keep the short network identifier unchanged so this tests the full digest.
    let mut wrong_genesis = *genesis.inner();
    wrong_genesis[31] ^= 1;
    let wrong_genesis = CheckpointDigest::new(wrong_genesis).to_string();
    let rejected_plan = dir.join("rejected.json");
    reject(
        cli.preview(&wrong_genesis, &target, &original_id, &rejected_plan),
        "full genesis digest",
    )
    .await?;
    assert!(!rejected_plan.exists());
    reject(
        cli.preview(&genesis_text, &recipient_text, &original_id, &rejected_plan),
        "exact migration destination",
    )
    .await?;
    assert!(!rejected_plan.exists());

    let plan = dir.join("migration.json");
    let preview = read_json(
        "migration preview",
        cli.preview(&genesis_text, &target, &original_id, &plan),
    )
    .await?;
    assert_eq!(preview["mode"], "preview");
    let approved: MgoMigrationPlan = serde_json::from_value(preview["plan"].clone())?;
    assert_eq!(approved.genesis, genesis);
    assert_eq!(approved.source, source);
    assert_eq!(approved.destination, destination.address);
    assert_eq!(approved.coin, original.object_ref());
    assert_eq!(approved.amount, AMOUNT);
    assert_eq!(approved.gas_budget, GAS_BUDGET);
    let approval = field(&preview, "approval")?;
    let expected_digest: TransactionDigest = serde_json::from_value(preview["digest"].clone())?;
    let stale_plan = dir.join("stale.json");
    let stale = read_json(
        "separate migration preview",
        cli.preview(&genesis_text, &target, &competing_id, &stale_plan),
    )
    .await?;
    let stale_approval = field(&stale, "approval")?;
    assert_ne!(approval, stale_approval);
    reject(
        cli.execute(&plan, stale_approval),
        "approval does not match",
    )
    .await?;
    let before = read_json("unsubmitted migration status", cli.command("status", &plan)).await?;
    assert_eq!(before["mode"], "status");
    assert_eq!(before["attempt_present"], false);
    assert_eq!(before["status"]["state"], "pending");
    assert_eq!(before["digest"], preview["digest"]);

    let gas_price = client.governance_api().get_reference_gas_price().await?;
    let conflict = TransactionData::new_transfer_mgo(
        recipient,
        source,
        Some(1),
        competing.object_ref(),
        GAS_BUDGET,
        gas_price,
    );
    let conflicting_tx = cluster.sign_and_execute_transaction(&conflict).await;
    assert_eq!(conflicting_tx.status_ok(), Some(true));
    wait_for_checkpoint(client, conflicting_tx.digest).await?;
    let changed = cluster
        .get_latest_object_ref(&competing.coin_object_id)
        .await;
    assert!(changed.1 > competing.version);
    reject(
        cli.execute(&stale_plan, stale_approval),
        "source coin changed since preview",
    )
    .await?;
    let after_rejection = read_json(
        "rejected migration status",
        cli.command("status", &stale_plan),
    )
    .await?;
    assert_eq!(after_rejection["attempt_present"], false);
    assert_eq!(after_rejection["status"]["state"], "pending");

    // Model a stop after publishing the input journal but before submitting.
    let interrupted_plan = dir.join("interrupted.json");
    let interrupted_preview = read_json(
        "interrupted migration preview",
        cli.preview(
            &genesis_text,
            &target,
            &interrupted.coin_object_id.to_string(),
            &interrupted_plan,
        ),
    )
    .await?;
    let interrupted_approval = field(&interrupted_preview, "approval")?;
    let interrupted_digest = field(&interrupted_preview, "digest")?;
    let mut input_domain = b"Mango-PQ-MGO-Migration-Input-Attempt-v1\0".to_vec();
    input_domain.extend_from_slice(&bcs::to_bytes(&(genesis, interrupted.object_ref()))?);
    let input_hash = Hex::encode(Sha256::digest(&input_domain).as_ref());
    let input_marker = dir.join(format!(".pq-mgo-input-{input_hash}.attempt"));
    let marker = format!(
        r#"{{"version":1,"approval":"{interrupted_approval}","digest":"{interrupted_digest}"}}"#
    );
    write_private_fixture(&input_marker, marker.as_bytes())?;
    let pending = read_json(
        "interrupted migration execution",
        cli.execute(&interrupted_plan, interrupted_approval),
    )
    .await?;
    assert_eq!(pending["mode"], "existing-attempt");
    assert_eq!(pending["attempt_present"], true);
    assert_eq!(pending["status"]["state"], "pending");
    assert_eq!(pending["status"]["digest"], interrupted_digest);
    assert_eq!(fs::read(&input_marker)?, marker.as_bytes());
    assert!(!dir.join("interrupted.json.attempt").exists());
    let alternative = dir.join("alternative.json");
    let mut alternative_plan: MgoMigrationPlan =
        serde_json::from_value(interrupted_preview["plan"].clone())?;
    alternative_plan.amount += 1;
    let alternative_approval = alternative_plan.approval()?;
    write_private_fixture(&alternative, &serde_json::to_vec(&alternative_plan)?)?;
    reject(
        cli.execute(&alternative, &alternative_approval),
        "reserved by a different migration plan",
    )
    .await?;
    assert!(!dir.join("alternative.json.attempt").exists());
    assert_eq!(
        cluster
            .get_latest_object_ref(&interrupted.coin_object_id)
            .await,
        interrupted.object_ref()
    );
    assert!(client
        .coin_read_api()
        .get_coins(destination.address, None, None, None)
        .await?
        .data
        .is_empty());

    let submitted = read_json("migration execution", cli.execute(&plan, approval)).await?;
    assert_eq!(submitted["mode"], "submitted");
    assert_eq!(submitted["attempt_present"], true);
    assert_eq!(submitted["digest"], preview["digest"]);
    assert!(matches!(
        submitted["status"]["state"].as_str(),
        Some("pending" | "finalized")
    ));
    let migration_checkpoint = wait_for_checkpoint(client, expected_digest).await?;
    let recorded = read_json("final migration status", cli.command("status", &plan)).await?;
    let receipt = &recorded["status"];
    assert_eq!(recorded["mode"], "status");
    assert_eq!(recorded["attempt_present"], true);
    assert_eq!(receipt["state"], "finalized");
    assert_eq!(receipt["digest"], preview["digest"]);
    assert_eq!(
        serde_json::from_value::<MgoAddress>(receipt["source"].clone())?,
        source
    );
    assert_eq!(
        serde_json::from_value::<MgoAddress>(receipt["destination"].clone())?,
        destination.address
    );
    assert_eq!(receipt["amount"], AMOUNT);
    assert_eq!(receipt["checkpoint"], migration_checkpoint);
    let checkpoint = client
        .read_api()
        .get_checkpoint(migration_checkpoint.into())
        .await?;
    assert!(checkpoint.transactions.contains(&expected_digest));
    assert_eq!(receipt["checkpoint_digest"], checkpoint.digest.to_string());
    let received: ObjectID = serde_json::from_value(receipt["received_coin"].clone())?;
    assert_ne!(received, original.coin_object_id);
    let landed = coin_owned_by(client, destination.address, received).await?;
    assert_eq!(landed.balance, AMOUNT);
    assert_eq!(landed.previous_transaction, expected_digest);

    let repeated = read_json("repeat migration execution", cli.execute(&plan, approval)).await?;
    assert_eq!(repeated["mode"], "existing-attempt");
    assert_eq!(repeated["attempt_present"], true);
    assert_eq!(repeated["status"], *receipt);
    assert_eq!(
        coin_owned_by(client, destination.address, received).await?,
        landed
    );

    migrate_ordinary_objects(
        &cluster,
        &cli,
        genesis,
        recipient,
        &landed,
        gas_price,
        // The response-loss coin must keep its exact reference and balance for
        // the native MGO scenario that runs afterwards.
        &[reply_loss_coin],
    )
    .await?;
    let spend_gas = coin_owned_by(client, destination.address, received).await?;
    let spend = TransactionData::new_transfer_mgo(
        recipient,
        destination.address,
        None,
        spend_gas.object_ref(),
        GAS_BUDGET,
        gas_price,
    );
    let spent = cli.submit_restored(&genesis_text, &spend).await?;
    assert_eq!(spent.status_ok(), Some(true));
    let spend_checkpoint = wait_for_checkpoint(client, spent.digest).await?;
    assert!(spend_checkpoint >= migration_checkpoint);
    let forwarded = coin_owned_by(client, recipient, received).await?;
    assert_eq!(forwarded.previous_transaction, spent.digest);
    let historical = read_json("historical migration status", cli.command("status", &plan)).await?;
    assert_eq!(historical["status"], *receipt);
    println!(
        "PQ_MGO_MIGRATION_CHECKPOINTS genesis={genesis} source={source} destination={target} \
         recipient={recipient} received_coin={received} amount={AMOUNT} \
         migration_digest={expected_digest} migration_checkpoint={migration_checkpoint} \
         spend_digest={} spend_checkpoint={spend_checkpoint} \
         rejections=wrong_genesis,wrong_destination,wrong_approval,stale_coin \
         interrupted_attempt=pending competing_plan=blocked",
        spent.digest
    );
    reconcile_lost_reply(&cluster, &cli, genesis, reply_loss_coin).await?;
    Ok(())
}

async fn reconcile_lost_reply(
    cluster: &TestCluster,
    cli: &MigrationCli<'_>,
    genesis: CheckpointDigest,
    source_coin: ObjectID,
) -> Result<()> {
    let plan = cli.dir.join("reply-loss.json");
    let target = cli.destination.address;
    let approved = read_json(
        "response-loss migration preview",
        cli.preview(
            &genesis.to_string(),
            &target.to_string(),
            &source_coin.to_string(),
            &plan,
        ),
    )
    .await?;
    let approval = field(&approved, "approval")?;
    let digest: TransactionDigest = serde_json::from_value(approved["digest"].clone())?;
    let relay = reply_loss::LostReply::start(cluster.rpc_url(), digest)?;
    let mut config: MgoClientConfig = serde_yaml::from_slice(&fs::read(cli.config)?)?;
    let mut environment = config.get_active_env()?.clone();
    environment.rpc = relay.url.clone();
    environment.ws = None;
    config.envs = vec![environment];
    let config_path = cli.dir.join("reply-loss-client.yaml");
    write_private_fixture(&config_path, serde_yaml::to_string(&config)?.as_bytes())?;
    let interrupted_cli = MigrationCli {
        config: path_text(&config_path)?,
        ..*cli
    };

    reject(
        interrupted_cli.execute(&plan, approval),
        "Migration submission did not complete; the attempt is retained",
    )
    .await?;
    assert_eq!(relay.accepted(), Some(digest));
    assert_eq!(relay.submissions(), 1);

    let client = cluster.mgo_client();
    let height = wait_for_checkpoint(client, digest).await?;
    let checkpoint = client.read_api().get_checkpoint(height.into()).await?;
    assert_eq!(checkpoint.sequence_number, height);
    assert!(checkpoint.transactions.contains(&digest));

    let status = read_json("status after response loss", cli.command("status", &plan)).await?;
    assert_eq!(status["mode"], "status");
    assert_eq!(status["attempt_present"], true);
    let receipt = &status["status"];
    assert_eq!(receipt["state"], "finalized");
    assert_eq!(receipt["digest"], digest.to_string());
    assert_eq!(receipt["checkpoint"], height);
    assert_eq!(receipt["checkpoint_digest"], checkpoint.digest.to_string());
    let output: ObjectID = serde_json::from_value(receipt["received_coin"].clone())?;
    let received = coin_owned_by(client, target, output).await?;
    assert_eq!(received.balance, AMOUNT);
    assert_eq!(received.previous_transaction, digest);

    let retry = read_json(
        "execute after response loss",
        interrupted_cli.execute(&plan, approval),
    )
    .await?;
    assert_eq!(retry["mode"], "existing-attempt");
    assert_eq!(&retry["status"], receipt);
    assert_eq!(relay.submissions(), 1);
    assert_eq!(coin_owned_by(client, target, output).await?, received);
    println!(
        "PQ_MGO_MIGRATION_REPLY_LOSS genesis={genesis} digest={digest} checkpoint={height}          checkpoint_digest={} output={output} submissions=1 resumed=true",
        checkpoint.digest
    );
    Ok(())
}

async fn migrate_ordinary_objects(
    cluster: &TestCluster,
    cli: &MigrationCli<'_>,
    genesis: CheckpointDigest,
    recipient: MgoAddress,
    pq_gas: &Coin,
    gas_price: u64,
    protected_coins: &[ObjectID],
) -> Result<()> {
    let client = cluster.mgo_client();
    let source = cluster.get_address_0();
    let destination = cli.destination.address;
    let genesis_text = genesis.to_string();
    let target_text = destination.to_string();

    // Copy the existing public-transfer fixture into the disposable directory
    // and create five address-owned ordinary Move objects for the journal
    // scenarios below.
    let package_dir = cli.dir.join("object-basics");
    fs::create_dir_all(package_dir.join("sources"))?;
    let framework = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../mgo-framework/packages/mgo-framework")
        .canonicalize()?;
    fs::write(
        package_dir.join("Move.toml"),
        format!(
            "[package]\nname = \"Examples\"\nversion = \"0.0.1\"\n\n[dependencies]\nMgo = {{ local = {framework:?} }}\n\n[addresses]\nexamples = \"0x0\"\n"
        ),
    )?;
    fs::write(
        package_dir.join("sources/object_basics.move"),
        include_str!("../../mgo-core/src/unit_tests/data/object_basics/sources/object_basics.move"),
    )?;
    let publish = cluster
        .test_transaction_builder()
        .await
        .publish(package_dir)
        .build();
    let published = cluster.sign_and_execute_transaction(&publish).await;
    let package = get_new_package_obj_from_response(&published)
        .context("Missing published Move package")?
        .0;
    let mut before = Vec::new();
    for value in [42_u64, 84, 126, 168, 210, 252, 294] {
        let create = cluster
            .test_transaction_builder()
            .await
            .move_call(
                package,
                "object_basics",
                "create",
                vec![
                    CallArg::Pure(bcs::to_bytes(&value)?),
                    CallArg::Pure(bcs::to_bytes(&source)?),
                ],
            )
            .build();
        let created = cluster.sign_and_execute_transaction(&create).await;
        assert_eq!(created.status_ok(), Some(true));
        let effects = created.effects.context("Missing object creation effects")?;
        let [created_object] = effects.created() else {
            anyhow::bail!("Fixture did not create exactly one object");
        };
        let object = read_move_object(client, created_object.reference.object_id, source).await?;
        ensure!(
            !object.is_gas_coin(),
            "Fixture unexpectedly created a gas coin"
        );
        before.push(object);
    }
    let ids: Vec<ObjectID> = before.iter().map(|object| object.object_id).collect();
    assert!(ids.windows(2).all(|pair| pair[0] != pair[1]));

    // One independent gas coin per batch plan. Splitting a large source coin
    // into fresh self-owned coins keeps every batch's gas reference separate,
    // so no batch can invalidate another batch's recorded gas reference.
    let split_amount = GAS_BUDGET + GAS_BUDGET / 2;
    let mut batch_gas = Vec::new();
    while batch_gas.len() < 7 {
        let funding = client
            .coin_read_api()
            .get_coins(source, None, None, None)
            .await?
            .data
            .into_iter()
            .filter(|coin| !protected_coins.contains(&coin.coin_object_id))
            .filter(|coin| !batch_gas.contains(&coin.coin_object_id))
            .max_by_key(|coin| coin.balance)
            .context("Missing a source coin to fund the object batch gas coins")?;
        ensure!(
            funding.balance >= split_amount + 2 * GAS_BUDGET,
            "A source coin cannot fund one independent batch gas coin"
        );
        let split = TransactionData::new_transfer_mgo(
            source,
            source,
            Some(split_amount),
            funding.object_ref(),
            GAS_BUDGET,
            gas_price,
        );
        let minted = cluster.sign_and_execute_transaction(&split).await;
        assert_eq!(minted.status_ok(), Some(true));
        wait_for_checkpoint(client, minted.digest).await?;
        let effects = minted.effects.context("Missing gas split effects")?;
        let [created_coin] = effects.created() else {
            anyhow::bail!("Gas split did not create exactly one coin");
        };
        batch_gas.push(created_coin.reference.object_id);
    }

    // ---- Plan-level rejections run before any journal file exists. ----
    let rejected = cli.dir.join("object-rejected.json");
    reject(
        cli.object_preview(
            &genesis_text,
            &target_text,
            &[ids[0], ids[0]],
            batch_gas[0],
            &rejected,
        ),
        "Duplicate object ID",
    )
    .await?;
    assert!(!rejected.exists());
    let mut wrong_genesis = *genesis.inner();
    wrong_genesis[31] ^= 1;
    reject(
        cli.object_preview(
            &CheckpointDigest::new(wrong_genesis).to_string(),
            &target_text,
            &[ids[0]],
            batch_gas[0],
            &rejected,
        ),
        "full genesis digest",
    )
    .await?;
    assert!(!rejected.exists());
    let recipient_text = recipient.to_string();
    reject(
        cli.object_preview(
            &genesis_text,
            &recipient_text,
            &[ids[0]],
            batch_gas[0],
            &rejected,
        ),
        "exact migration destination",
    )
    .await?;
    assert!(!rejected.exists());

    // Collected per-object receipts for later historical verification.
    let mut receipts: BTreeMap<ObjectID, Value> = BTreeMap::new();
    let mut batch_digests: BTreeMap<ObjectID, TransactionDigest> = BTreeMap::new();

    // ---- P1: two-object batch, canonical approval, concurrent executes. ----
    let p1_plan = cli.dir.join("object-p1.json");
    let p1 = read_json(
        "object batch P1 preview",
        cli.object_preview(&genesis_text, &target_text, &ids[..2], batch_gas[0], &p1_plan),
    )
    .await?;
    assert_eq!(p1["mode"], "preview");
    let p1_approval = field(&p1, "approval")?;
    let p1_digest: TransactionDigest = serde_json::from_value(p1["digest"].clone())?;
    let p1_batch: ObjectBatchPlan = serde_json::from_value(p1["plan"].clone())?;
    assert_eq!(p1_batch.genesis, genesis);
    assert_eq!(p1_batch.source, source);
    assert_eq!(p1_batch.destination, destination);
    assert_eq!(p1_batch.gas.0, batch_gas[0]);
    assert_eq!(p1_batch.gas_budget, GAS_BUDGET);
    assert_eq!(p1_batch.gas_price, gas_price);
    let mut expected_refs = vec![before[0].object_ref(), before[1].object_ref()];
    expected_refs.sort_by_key(|reference| reference.0);
    assert_eq!(p1_batch.objects, expected_refs);
    assert_eq!(p1_digest, p1_batch.digest()?);
    assert_eq!(p1["digest"], serde_json::to_value(p1_digest)?);

    let relay = reply_loss::LostReply::start_with_policy(
        cluster.rpc_url(),
        reply_loss::Policy::ForwardAll,
    )?;
    let relay_config = relay_client_config(cli, &relay.url, "object-p1-relay.yaml")?;
    let relay_cli = MigrationCli {
        config: path_text(&relay_config)?,
        ..*cli
    };
    let (left, right) = tokio::join!(
        read_json(
            "P1 concurrent execute A",
            relay_cli.object_execute(&p1_plan, p1_approval, false)
        ),
        read_json(
            "P1 concurrent execute B",
            relay_cli.object_execute(&p1_plan, p1_approval, false)
        ),
    );
    let (left, right) = (left?, right?);
    assert_eq!(left["digest"], p1["digest"]);
    assert_eq!(right["digest"], p1["digest"]);
    let dispatched = [&left, &right]
        .into_iter()
        .filter(|output| matches!(output["mode"].as_str(), Some("submitted" | "resumed")))
        .count();
    assert_eq!(
        dispatched, 1,
        "exactly one concurrent execute may dispatch: {left:?} / {right:?}"
    );
    let other = if matches!(left["mode"].as_str(), Some("submitted" | "resumed")) {
        &right
    } else {
        &left
    };
    assert!(
        matches!(
            other["mode"].as_str(),
            Some("existing-attempt" | "outcome-unknown")
        ),
        "unexpected concurrent result: {other:?}"
    );
    assert_eq!(
        relay.submissions(),
        1,
        "the exclusive dispatch claim allows one submission"
    );
    assert_eq!(relay.forwards(), 1);
    assert_eq!(relay.accepted(), Some(p1_digest));
    assert_eq!(relay.forwarded(), vec![p1_digest]);

    let p1_status = read_json("P1 status", cli.object_command("status", &p1_plan)).await?;
    assert_eq!(p1_status["mode"], "status");
    assert_eq!(p1_status["classification"], "confirmed");
    assert_eq!(p1_status["attempt_present"], true);
    assert_eq!(p1_status["dispatch_recorded"], true);
    assert_eq!(p1_status["status"]["state"], "finalized");
    assert_eq!(p1_status["status"]["digest"], p1["digest"]);
    let p1_receipt = p1_status["receipt"].clone();
    assert_eq!(p1_receipt["outcome"], "confirmed");
    assert_eq!(p1_receipt["digest"], p1["digest"]);
    assert_eq!(p1_receipt["inputs"].as_array().map(Vec::len), Some(2));
    assert_eq!(p1_receipt["outputs"].as_array().map(Vec::len), Some(2));
    for id in &ids[..2] {
        receipts.insert(*id, p1_receipt.clone());
        batch_digests.insert(*id, p1_digest);
    }
    let repeat = read_json(
        "P1 repeat execute",
        cli.object_execute(&p1_plan, p1_approval, false),
    )
    .await?;
    assert_eq!(repeat["mode"], "existing-attempt");
    assert_eq!(repeat["classification"], "confirmed");
    assert_eq!(repeat["receipt"], p1_receipt);
    assert_eq!(relay.submissions(), 1, "a repeat never resubmits");

    // ---- P2: process kill before any journal write, then a torn claim. ----
    let p2_plan = cli.dir.join("object-p2.json");
    let p2 = read_json(
        "object batch P2 preview",
        cli.object_preview(&genesis_text, &target_text, &ids[2..3], batch_gas[1], &p2_plan),
    )
    .await?;
    let p2_approval = field(&p2, "approval")?;
    let p2_digest: TransactionDigest = serde_json::from_value(p2["digest"].clone())?;
    let p2_batch: ObjectBatchPlan = serde_json::from_value(p2["plan"].clone())?;
    let hold_all =
        reply_loss::LostReply::start_with_policy(cluster.rpc_url(), reply_loss::Policy::HoldAll)?;
    let hold_config = relay_client_config(cli, &hold_all.url, "object-p2-hold.yaml")?;
    let hold_cli = MigrationCli {
        config: path_text(&hold_config)?,
        ..*cli
    };
    let mut child = hold_cli.object_execute(&p2_plan, p2_approval, false).spawn()?;
    wait_until("the interrupted execute's first RPC", || {
        hold_all.requests() > 0
    })
    .await?;
    child.kill().await.context("kill the interrupted execute")?;
    child.wait().await?;
    assert_eq!(
        hold_all.forwards(),
        0,
        "the killed process never reached the network"
    );
    let p2_journal = ObjectBatchJournal::open(&p2_plan, &p2_batch)?;
    assert!(
        !p2_journal.attempt_record_path().exists()
            && !p2_journal.dispatch_record_path().exists(),
        "the process died before any journal write"
    );
    // A crash between reservation writes leaves a torn claim; the restart
    // completes it and continues the very same approval.
    p2_journal.write_attempt_record()?;
    p2_journal.write_transaction_reservation()?;
    let p2_run = read_json(
        "P2 execute after torn reservation",
        cli.object_execute(&p2_plan, p2_approval, false),
    )
    .await?;
    assert_eq!(p2_run["mode"], "resumed", "{p2_run:?}");
    assert_eq!(p2_run["digest"], p2["digest"]);
    assert_eq!(p2_run["classification"], "confirmed");
    let p2_status = read_json("P2 status", cli.object_command("status", &p2_plan)).await?;
    assert_eq!(p2_status["classification"], "confirmed");
    let p2_receipt = p2_status["receipt"].clone();
    assert_eq!(p2_receipt["digest"], p2["digest"]);
    receipts.insert(ids[2], p2_receipt.clone());
    batch_digests.insert(ids[2], p2_digest);

    // A ticket minted for another approval is refused by the submission
    // entry point itself, before any signature check or network work: the
    // persisted dispatch record must match the approved object batch. (The
    // journal-level plan-binding check is covered separately in mgo-sdk.)
    let foreign_ticket = ObjectBatchJournal::open(&p1_plan, &p1_batch)?.dispatch_ticket()?;
    let refused = submit_object_batch(
        client,
        &p2_batch,
        &foreign_ticket,
        mgo_types::crypto::Signature::Ed25519MgoSignature(Default::default()),
    )
    .await
    .expect_err("a ticket from another approval must be refused");
    assert!(
        refused
            .to_string()
            .contains("does not match the approved object batch"),
        "got: {refused}"
    );

    // ---- P3: real confirmation with a lost reply to the submitting CLI. ----
    let p3_plan = cli.dir.join("object-p3.json");
    let p3 = read_json(
        "object batch P3 preview",
        cli.object_preview(&genesis_text, &target_text, &ids[3..4], batch_gas[2], &p3_plan),
    )
    .await?;
    let p3_approval = field(&p3, "approval")?;
    let p3_digest: TransactionDigest = serde_json::from_value(p3["digest"].clone())?;
    let drop_relay = reply_loss::LostReply::start(cluster.rpc_url(), p3_digest)?;
    let drop_config = relay_client_config(cli, &drop_relay.url, "object-p3-relay.yaml")?;
    let drop_cli = MigrationCli {
        config: path_text(&drop_config)?,
        ..*cli
    };
    reject(
        drop_cli.object_execute(&p3_plan, p3_approval, false),
        "attempt is retained",
    )
    .await?;
    assert_eq!(
        drop_relay.accepted(),
        Some(p3_digest),
        "the network really confirmed the original digest"
    );
    assert_eq!(drop_relay.submissions(), 1);
    // Wait for checkpoint finality first: until then the honest
    // classification of an unconfirmed digest is outcome-unknown.
    let p3_checkpoint = wait_for_checkpoint(client, p3_digest).await?;
    let p3_status = read_json(
        "P3 status after response loss",
        cli.object_command("status", &p3_plan),
    )
    .await?;
    assert_eq!(p3_status["classification"], "confirmed");
    assert_eq!(p3_status["status"]["digest"], p3["digest"]);
    assert_eq!(p3_status["status"]["checkpoint"], p3_checkpoint);
    let p3_receipt = p3_status["receipt"].clone();
    receipts.insert(ids[3], p3_receipt.clone());
    batch_digests.insert(ids[3], p3_digest);
    // Restart after the real confirmation: query only, never a replacement.
    let p3_retry = read_json(
        "P3 execute after response loss",
        cli.object_execute(&p3_plan, p3_approval, false),
    )
    .await?;
    assert_eq!(p3_retry["mode"], "existing-attempt");
    assert_eq!(p3_retry["classification"], "confirmed");
    assert_eq!(p3_retry["receipt"], p3_receipt);
    assert_eq!(
        drop_relay.submissions(),
        1,
        "a lost reply never produces a replacement transaction"
    );

    // ---- P4: kill with the dispatch record durable and no answer. ----
    let p4_plan = cli.dir.join("object-p4.json");
    let p4 = read_json(
        "object batch P4 preview",
        cli.object_preview(&genesis_text, &target_text, &ids[4..5], batch_gas[3], &p4_plan),
    )
    .await?;
    let p4_approval = field(&p4, "approval")?;
    let p4_digest: TransactionDigest = serde_json::from_value(p4["digest"].clone())?;
    let p4_batch: ObjectBatchPlan = serde_json::from_value(p4["plan"].clone())?;
    let hold_submit = reply_loss::LostReply::start_with_policy(
        cluster.rpc_url(),
        reply_loss::Policy::HoldFirstSubmit,
    )?;
    let hold_config = relay_client_config(cli, &hold_submit.url, "object-p4-relay.yaml")?;
    let hold_cli = MigrationCli {
        config: path_text(&hold_config)?,
        ..*cli
    };
    let p4_journal = ObjectBatchJournal::open(&p4_plan, &p4_batch)?;
    let mut child = hold_cli.object_execute(&p4_plan, p4_approval, false).spawn()?;
    // The journal must persist its dispatch record before the submission can
    // leave the process; wait for that durable record, then terminate.
    wait_until("the persisted dispatch record", || {
        p4_journal.dispatch_record_path().exists()
    })
    .await?;
    child.kill().await.context("kill the dispatching execute")?;
    child.wait().await?;
    assert_eq!(
        hold_submit.forwards(),
        0,
        "the held submission never reached the network"
    );
    // Restart: a dispatch record without chain evidence is outcome unknown,
    // and no replacement transaction is created.
    let unknown = read_json(
        "P4 execute after kill",
        cli.object_execute(&p4_plan, p4_approval, false),
    )
    .await?;
    assert_eq!(unknown["mode"], "outcome-unknown");
    assert_eq!(unknown["classification"], "unknown");
    assert_eq!(unknown["digest"], p4["digest"]);
    assert_eq!(unknown["resubmitted"], false);
    digest_absent(client, p4_digest).await?;
    let p4_status = read_json("P4 status unknown", cli.object_command("status", &p4_plan)).await?;
    assert_eq!(p4_status["classification"], "unknown");
    let reason = field(&p4_status, "reason")?;
    assert!(
        reason.contains("dispatch record exists"),
        "unexpected unknown reason: {reason}"
    );
    assert_eq!(p4_status["attempt_present"], true);
    assert_eq!(p4_status["dispatch_recorded"], true);
    digest_absent(client, p4_digest).await?;
    // The operator-reviewed continuation re-dispatches the identical digest.
    hold_submit.release_holds();
    let continued = read_json(
        "P4 operator continuation",
        hold_cli.object_execute(&p4_plan, p4_approval, true),
    )
    .await?;
    assert_eq!(continued["mode"], "resubmitted-original");
    assert_eq!(continued["classification"], "confirmed");
    assert_eq!(continued["digest"], p4["digest"]);
    assert_eq!(continued["resubmitted"], true);
    assert!(
        hold_submit
            .forwarded()
            .iter()
            .all(|digest| *digest == p4_digest),
        "only the original approved digest was ever sent: {:?}",
        hold_submit.forwarded()
    );
    assert_eq!(hold_submit.accepted(), Some(p4_digest));
    let p4_status = read_json("P4 status confirmed", cli.object_command("status", &p4_plan)).await?;
    assert_eq!(p4_status["classification"], "confirmed");
    let p4_receipt = p4_status["receipt"].clone();
    receipts.insert(ids[4], p4_receipt.clone());
    batch_digests.insert(ids[4], p4_digest);

    // ---- P5: competing spend changes the recorded object and gas. ----
    let p5_plan = cli.dir.join("object-p5.json");
    let p5 = read_json(
        "object batch P5 preview",
        cli.object_preview(&genesis_text, &target_text, &ids[5..6], batch_gas[4], &p5_plan),
    )
    .await?;
    let p5_approval = field(&p5, "approval")?;
    let p5_digest: TransactionDigest = serde_json::from_value(p5["digest"].clone())?;
    let stale_gas = cluster.get_latest_object_ref(&batch_gas[4]).await;
    let competing = object_batch_transfer(source, source, stale_gas, gas_price, &before[5..6])?;
    let bumped = cluster.sign_and_execute_transaction(&competing).await;
    assert_eq!(bumped.status_ok(), Some(true));
    wait_for_checkpoint(client, bumped.digest).await?;
    reject(
        cli.object_execute(&p5_plan, p5_approval, false),
        "changed since preview",
    )
    .await?;
    // The refused plan left no journal and no transaction behind.
    let p5_status = read_json("P5 status after rejection", cli.object_command("status", &p5_plan)).await?;
    assert_eq!(p5_status["attempt_present"], false);
    assert_eq!(p5_status["dispatch_recorded"], false);
    assert_eq!(p5_status["classification"], "proven_not_dispatched");
    digest_absent(client, p5_digest).await?;
    let stale = read_move_object(client, ids[5], source).await?;
    assert!(stale.version > before[5].version);
    assert_eq!(stale.previous_transaction, Some(bumped.digest));

    // ---- P6: one shared reservation root refuses a second plan for the
    // ---- same object across plan directories and processes.
    let p6a_dir = cli.dir.join("p6a");
    let p6b_dir = cli.dir.join("p6b");
    let p6_root = cli.dir.join("p6-root");
    for directory in [&p6a_dir, &p6b_dir, &p6_root] {
        fs::create_dir(directory)?;
        fs::set_permissions(directory, Permissions::from_mode(0o700))?;
    }
    let p6a_plan = p6a_dir.join("batch.json");
    let p6b_plan = p6b_dir.join("batch.json");
    let p6a = read_json(
        "object batch P6a preview",
        cli.object_preview(&genesis_text, &target_text, &ids[6..7], batch_gas[5], &p6a_plan),
    )
    .await?;
    let p6a_approval = field(&p6a, "approval")?;
    let p6a_batch: ObjectBatchPlan = serde_json::from_value(p6a["plan"].clone())?;
    let p6b = read_json(
        "object batch P6b preview",
        cli.object_preview(&genesis_text, &target_text, &ids[6..7], batch_gas[6], &p6b_plan),
    )
    .await?;
    let p6b_approval = field(&p6b, "approval")?;
    let p6b_batch: ObjectBatchPlan = serde_json::from_value(p6b["plan"].clone())?;
    assert_ne!(p6a_approval, p6b_approval);
    // A crashed process already claimed the shared object in the shared root.
    let p6a_journal = ObjectBatchJournal::open_in(Some(&p6_root), &p6a_plan, &p6a_batch)?;
    p6a_journal.write_attempt_record()?;
    p6a_journal.write_object_reservation(0)?;
    // The second plan is refused in the shared namespace, in every mode.
    reject(
        cli.object_execute_rooted(&p6b_plan, p6b_approval, &p6_root),
        "reserved by a different migration plan",
    )
    .await?;
    reject(
        cli.object_command_rooted("status", &p6b_plan, &p6_root),
        "reserved by a different migration plan",
    )
    .await?;
    let p6b_journal = ObjectBatchJournal::open_in(Some(&p6_root), &p6b_plan, &p6b_batch)?;
    assert!(!p6b_journal.dispatch_record_path().exists());
    assert!(!p6b_journal.attempt_record_path().exists());
    // The original claimant continues its own approval through the CLI.
    let p6a_run = read_json(
        "P6a execute on shared root",
        cli.object_execute_rooted(&p6a_plan, p6a_approval, &p6_root),
    )
    .await?;
    assert_eq!(p6a_run["mode"], "resumed");
    assert_eq!(p6a_run["classification"], "confirmed");
    // A later status without the flag adopts the recorded reservation root.
    let p6a_status = read_json(
        "P6a status adopts recorded root",
        cli.object_command("status", &p6a_plan),
    )
    .await?;
    assert_eq!(p6a_status["classification"], "confirmed");
    assert_eq!(p6a_status["dispatch_recorded"], true);
    let p6a_receipt = p6a_status["receipt"].clone();
    receipts.insert(ids[6], p6a_receipt.clone());
    batch_digests.insert(
        ids[6],
        serde_json::from_value(p6a["digest"].clone())?,
    );
    let p6_object = read_move_object(client, ids[6], destination).await?;
    assert_eq!(p6_object.object_ref(), receipt_output(&p6a_receipt, ids[6])?);

    // ---- Read back every migrated object through the journal receipts. ----
    let resume_client = MgoClientBuilder::default().build(cluster.rpc_url()).await?;
    let mut received = Vec::new();
    for original in &before[..4] {
        let object = read_move_object(&resume_client, original.object_id, destination).await?;
        let receipt = &receipts[&original.object_id];
        assert_eq!(object.object_ref(), receipt_output(receipt, original.object_id)?);
        assert_eq!(
            object.previous_transaction,
            Some(batch_digests[&original.object_id])
        );
        assert!(object.version > original.version);
        assert_eq!(object.type_, original.type_);
        assert_eq!(move_bytes(&object)?, move_bytes(original)?);
        received.push(object);
    }

    // ---- The restored PQ destination signs its own forward spend. ----
    assert!(!ids.contains(&pq_gas.coin_object_id));
    let forward = object_batch_transfer(
        destination,
        recipient,
        pq_gas.object_ref(),
        gas_price,
        &received,
    )?;
    let forward_digest = cli
        .submit_restored(&genesis_text, &forward)
        .await?
        .digest;
    let forwarded = confirm_batch(
        &resume_client,
        &ObjectBatchAttempt {
            genesis,
            digest: forward_digest,
            owner: recipient,
            objects: ids[..4].to_vec(),
        },
    )
    .await?;
    for prior in &received {
        let after = read_move_object(&resume_client, prior.object_id, recipient).await?;
        assert_eq!(after.object_ref(), forwarded.outputs[&prior.object_id]);
        assert_eq!(after.previous_transaction, Some(forward_digest));
        assert!(after.version > prior.version);
        assert_eq!(after.type_, prior.type_);
        assert_eq!(move_bytes(&after)?, move_bytes(prior)?);
    }

    // The archived receipts stay verifiable after the objects moved onward.
    for (plan, expected) in [
        (&p1_plan, &p1_receipt),
        (&p2_plan, &p2_receipt),
        (&p3_plan, &p3_receipt),
        (&p4_plan, &p4_receipt),
    ] {
        let historical = read_json(
            "historical object receipt",
            cli.object_command("status", plan),
        )
        .await?;
        assert_eq!(historical["classification"], "confirmed");
        assert_eq!(historical["receipt"], *expected);
        assert_eq!(historical["status"]["digest"], expected["digest"]);
    }

    for prior in &before[..4] {
        let receipt = &receipts[&prior.object_id];
        println!(
            "PQ_MOVE_OBJECT_MIGRATION genesis={genesis} object={} source={source} destination={destination} \
             recipient={recipient} migration_digest={} migration_checkpoint={} \
             migration_checkpoint_digest={} forward_digest={forward_digest} forward_checkpoint={} \
             forward_checkpoint_digest={} unchanged_contents=true receipt_verified=true",
            prior.object_id,
            batch_digests[&prior.object_id],
            receipt["checkpoint"],
            receipt["checkpoint_digest"],
            forwarded.checkpoint,
            forwarded.checkpoint_digest,
        );
    }
    // NOT EVIDENCE: this summary line is a fixed label string. Several of its
    // fields (p1_concurrent_submissions, p6_shared_root_refusal,
    // replacements, ...) are literals rather than measured values, so never
    // cite it as proof of a count or a flag. The load-bearing results are the
    // assert_eq! calls above (relay.submissions(), dispatch counts,
    // classification, receipt digests); quote those, or derive a printed
    // value from the same variable the assertion checks.
    println!(
        "PQ_OBJECT_JOURNAL genesis={genesis} p1_digest={p1_digest} p1_classification=confirmed \
         p1_concurrent_submissions=1 p2_digest={p2_digest} p2_mode=resumed \
         p2_kill_before_journal=true p3_digest={p3_digest} p3_reply_lost=true \
         p3_classification=confirmed p4_digest={p4_digest} p4_outcome=unknown_then_confirmed \
         p4_operator_continued=true p5_digest={p5_digest} p5_rejected=changed_since_preview \
         p6_shared_root_refusal=true p6_mode=resumed replacements=0"
    );
    Ok(())
}

async fn wait_until(what: &str, mut condition: impl FnMut() -> bool) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < deadline {
        if condition() {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    anyhow::bail!("Timed out waiting for {what}")
}

async fn digest_absent(client: &MgoClient, digest: TransactionDigest) -> Result<()> {
    let observed = client
        .read_api()
        .get_transaction_with_options(
            digest,
            MgoTransactionBlockResponseOptions::new().with_effects(),
        )
        .await;
    ensure!(
        observed.is_err(),
        "Transaction {digest} unexpectedly exists at the fullnode"
    );
    Ok(())
}

fn receipt_output(receipt: &Value, object: ObjectID) -> Result<ObjectRef> {
    let inputs = receipt["inputs"].as_array().context("receipt inputs")?;
    let outputs = receipt["outputs"].as_array().context("receipt outputs")?;
    for (input, output) in inputs.iter().zip(outputs) {
        let recorded: ObjectRef = serde_json::from_value(input.clone())?;
        if recorded.0 == object {
            return Ok(serde_json::from_value(output.clone())?);
        }
    }
    anyhow::bail!("No archived receipt entry for object {object}")
}

fn relay_client_config(cli: &MigrationCli<'_>, relay_url: &str, name: &str) -> Result<PathBuf> {
    let mut config: MgoClientConfig = serde_yaml::from_slice(&fs::read(cli.config)?)?;
    let mut environment = config.get_active_env()?.clone();
    environment.rpc = relay_url.to_owned();
    environment.ws = None;
    config.envs = vec![environment];
    let config_path = cli.dir.join(name);
    write_private_fixture(&config_path, serde_yaml::to_string(&config)?.as_bytes())?;
    Ok(config_path)
}

fn object_batch_transfer(
    sender: MgoAddress,
    recipient: MgoAddress,
    gas: ObjectRef,
    gas_price: u64,
    objects: &[MgoObjectData],
) -> Result<TransactionData> {
    let mut builder = ProgrammableTransactionBuilder::new();
    let args = objects
        .iter()
        .map(|object| builder.obj(ObjectArg::ImmOrOwnedObject(object.object_ref())))
        .collect::<Result<Vec<_>>>()?;
    builder.transfer_args(recipient, args);
    Ok(TransactionData::new_programmable(
        sender,
        vec![gas],
        builder.finish(),
        GAS_BUDGET,
        gas_price,
    ))
}

#[derive(Deserialize, Serialize)]
struct ObjectBatchAttempt {
    genesis: CheckpointDigest,
    digest: TransactionDigest,
    owner: MgoAddress,
    objects: Vec<ObjectID>,
}

#[derive(Debug, PartialEq, Eq)]
struct ConfirmedObjectBatch {
    checkpoint: u64,
    checkpoint_digest: CheckpointDigest,
    outputs: BTreeMap<ObjectID, ObjectRef>,
}

async fn confirm_batch(
    client: &MgoClient,
    attempt: &ObjectBatchAttempt,
) -> Result<ConfirmedObjectBatch> {
    let read = client.read_api();
    assert_eq!(
        read.get_checkpoint(0_u64.into()).await?.digest,
        attempt.genesis
    );
    let sequence = wait_for_checkpoint(client, attempt.digest).await?;
    let checkpoint = read.get_checkpoint(sequence.into()).await?;
    assert_eq!(checkpoint.sequence_number, sequence);
    assert!(checkpoint.transactions.contains(&attempt.digest));
    let outcome = read
        .get_transaction_with_options(
            attempt.digest,
            MgoTransactionBlockResponseOptions::new().with_effects(),
        )
        .await?;
    assert_eq!(outcome.digest, attempt.digest);
    assert_eq!(outcome.checkpoint, Some(sequence));
    assert_eq!(outcome.status_ok(), Some(true));
    let outputs: BTreeMap<_, _> = outcome
        .effects
        .context("Missing batch transfer effects")?
        .mutated()
        .iter()
        .filter(|change| change.owner == Owner::AddressOwner(attempt.owner))
        .map(|change| (change.object_id(), change.reference.to_object_ref()))
        .collect();
    ensure!(
        outputs.len() == attempt.objects.len()
            && attempt.objects.iter().all(|id| outputs.contains_key(id)),
        "Batch effects did not match the recorded object IDs and recipient"
    );
    Ok(ConfirmedObjectBatch {
        checkpoint: sequence,
        checkpoint_digest: checkpoint.digest,
        outputs,
    })
}

async fn read_move_object(
    client: &MgoClient,
    id: ObjectID,
    owner: MgoAddress,
) -> Result<MgoObjectData> {
    let data = client
        .read_api()
        .get_object_with_options(
            id,
            MgoObjectDataOptions::new()
                .with_owner()
                .with_previous_transaction()
                .with_type()
                .with_bcs(),
        )
        .await?
        .data
        .context("Missing Move object")?;
    assert_eq!(data.owner, Some(Owner::AddressOwner(owner)));
    Ok(data)
}

fn move_bytes(object: &MgoObjectData) -> Result<&[u8]> {
    match &object.bcs {
        Some(MgoRawData::MoveObject(move_object)) => Ok(&move_object.bcs_bytes),
        _ => anyhow::bail!("Missing BCS for the Move object"),
    }
}

struct RestoredDestination {
    address: MgoAddress,
    key: String,
    password: String,
}

async fn restore_destination(dir: &Path) -> Result<RestoredDestination> {
    let password = dir.join("account-password");
    let backup_password = dir.join("backup-password");
    for path in [&password, &backup_password] {
        let mut random = Zeroizing::new([0u8; 32]);
        OsRng
            .try_fill_bytes(&mut *random)
            .context("Get test randomness")?;
        let printable = Zeroizing::new(Base64::encode(*random));
        write_private_fixture(path, printable.as_bytes())?;
    }
    let key = dir.join("original.key");
    let backup = dir.join("account.backup");
    let restored = dir.join("restored.key");
    let key = path_text(&key)?;
    let backup = path_text(&backup)?;
    let restored = path_text(&restored)?;
    let password = path_text(&password)?;
    let backup_password = path_text(&backup_password)?;
    let created = read_json(
        "create PQ key",
        subcommand(
            dir,
            "keytool",
            &["pq", "generate", "--out", key, "--password-file", password],
        ),
    )
    .await?;
    let target = field(&created, "address")?;
    let saved = read_json(
        "back up PQ key",
        subcommand(
            dir,
            "keytool",
            &[
                "pq",
                "backup",
                "--key-file",
                key,
                "--password-file",
                password,
                "--expected-address",
                target,
                "--out",
                backup,
                "--backup-password-file",
                backup_password,
            ],
        ),
    )
    .await?;
    assert_eq!(saved, created);
    fs::remove_file(key)?;
    let recovered = read_json(
        "restore PQ key",
        subcommand(
            dir,
            "keytool",
            &[
                "pq",
                "restore",
                "--backup-file",
                backup,
                "--backup-password-file",
                backup_password,
                "--expected-address",
                target,
                "--out",
                restored,
                "--password-file",
                password,
            ],
        ),
    )
    .await?;
    assert_eq!(recovered, created);
    fs::remove_file(backup)?;
    fs::remove_file(backup_password)?;
    Ok(RestoredDestination {
        address: serde_json::from_value(created["address"].clone())?,
        key: restored.to_owned(),
        password: password.to_owned(),
    })
}

struct MigrationCli<'a> {
    dir: &'a Path,
    config: &'a str,
    source: &'a str,
    destination: &'a RestoredDestination,
}

impl MigrationCli<'_> {
    async fn submit_restored(
        &self,
        genesis: &str,
        data: &TransactionData,
    ) -> Result<MgoTransactionBlockResponse> {
        let target = self.destination.address.to_string();
        let encoded = Base64::encode(bcs::to_bytes(data)?);
        let signed = read_json(
            "restored PQ signature",
            subcommand(
                self.dir,
                "keytool",
                &[
                    "pq",
                    "sign",
                    "--key-file",
                    &self.destination.key,
                    "--password-file",
                    &self.destination.password,
                    "--expected-address",
                    &target,
                    "--genesis",
                    genesis,
                    "--tx-bytes",
                    &encoded,
                ],
            ),
        )
        .await?;
        let signature = field(&signed, "signature")?;
        Ok(serde_json::from_value(
            read_json(
                "restored PQ submission",
                subcommand(
                    self.dir,
                    "client",
                    &[
                        "--client.config",
                        self.config,
                        "pq-submit",
                        "--genesis",
                        genesis,
                        "--tx-bytes",
                        &encoded,
                        "--signature",
                        signature,
                    ],
                ),
            )
            .await?,
        )?)
    }

    fn command(&self, action: &str, plan: &Path) -> Command {
        let mut command = subcommand(
            self.dir,
            "client",
            &[
                "--client.config",
                self.config,
                "pq-migrate-mgo",
                action,
                "--plan",
            ],
        );
        command.arg(plan);
        command
    }

    fn preview(&self, genesis: &str, destination: &str, coin: &str, plan: &Path) -> Command {
        let mut command = self.command("preview", plan);
        command.args([
            "--genesis",
            genesis,
            "--source",
            self.source,
            "--destination",
            destination,
            "--coin",
            coin,
            "--amount",
            &AMOUNT.to_string(),
            "--gas-budget",
            &GAS_BUDGET.to_string(),
            "--restored-key-file",
            &self.destination.key,
            "--password-file",
            &self.destination.password,
        ]);
        command
    }

    fn execute(&self, plan: &Path, approval: &str) -> Command {
        let mut command = self.command("execute", plan);
        command.args(["--approve", approval]);
        command
    }

    fn object_command(&self, action: &str, plan: &Path) -> Command {
        let mut command = subcommand(
            self.dir,
            "client",
            &[
                "--client.config",
                self.config,
                "pq-migrate-objects",
                action,
                "--plan",
            ],
        );
        command.arg(plan);
        command
    }

    fn object_preview(
        &self,
        genesis: &str,
        destination: &str,
        objects: &[ObjectID],
        gas: ObjectID,
        plan: &Path,
    ) -> Command {
        let mut command = self.object_command("preview", plan);
        let ids = objects
            .iter()
            .map(|object| object.to_string())
            .collect::<Vec<_>>()
            .join(",");
        command.args([
            "--genesis",
            genesis,
            "--source",
            self.source,
            "--destination",
            destination,
            "--objects",
            &ids,
            "--gas",
            &gas.to_string(),
            "--gas-budget",
            &GAS_BUDGET.to_string(),
            "--restored-key-file",
            &self.destination.key,
            "--password-file",
            &self.destination.password,
        ]);
        command
    }

    fn object_execute(&self, plan: &Path, approval: &str, continue_original: bool) -> Command {
        let mut command = self.object_command("execute", plan);
        command.args(["--approve", approval]);
        if continue_original {
            command.arg("--continue-original-after-review");
        }
        command
    }

    fn object_command_rooted(&self, action: &str, plan: &Path, root: &Path) -> Command {
        let mut command = self.object_command(action, plan);
        command.arg("--reservation-root");
        command.arg(root);
        command
    }

    fn object_execute_rooted(&self, plan: &Path, approval: &str, root: &Path) -> Command {
        let mut command = self.object_command_rooted("execute", plan, root);
        command.args(["--approve", approval]);
        command
    }
}

fn path_text(path: &Path) -> Result<&str> {
    path.to_str().context("Invalid temporary path")
}

fn write_private_fixture(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?
        .write_all(bytes)
}

fn field<'a>(value: &'a Value, name: &str) -> Result<&'a str> {
    value[name]
        .as_str()
        .with_context(|| format!("Missing string field {name}"))
}

fn subcommand(dir: &Path, family: &str, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_mgo"));
    command
        .arg(family)
        .arg("--json")
        .args(args)
        .current_dir(dir)
        .env("RUST_LOG", "off")
        .env_remove("RUST_LOG_FILE")
        .kill_on_drop(true);
    command
}

async fn read_json(operation: &str, mut command: Command) -> Result<Value> {
    let output = command.output().await?;
    ensure!(
        output.status.success(),
        "The {operation} command failed ({}): {}",
        output.status,
        String::from_utf8_lossy(&output.stdout)
            .chars()
            .take(400)
            .collect::<String>()
    );
    serde_json::from_slice(&output.stdout)
        .with_context(|| format!("Expected one JSON result from {operation}"))
}

async fn reject(mut command: Command, expected_error: &str) -> Result<()> {
    let output = command.output().await?;
    // Mango's exit_main sends ordinary command errors to stdout with exit code 1.
    let stdout = String::from_utf8_lossy(&output.stdout);
    ensure!(
        output.status.code() == Some(1)
            && stdout
                .to_ascii_lowercase()
                .contains(&expected_error.to_ascii_lowercase()),
        "Expected CLI rejection containing {expected_error:?} (got {}): {}",
        output.status,
        stdout.chars().take(240).collect::<String>()
    );
    Ok(())
}

async fn wait_for_checkpoint(client: &MgoClient, digest: TransactionDigest) -> Result<u64> {
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let options = MgoTransactionBlockResponseOptions::new().with_effects();
            if let Ok(tx) = client
                .read_api()
                .get_transaction_with_options(digest, options)
                .await
            {
                if let Some(checkpoint) = tx.checkpoint {
                    ensure!(
                        tx.status_ok() == Some(true),
                        "Checkpointed transaction failed"
                    );
                    return Ok(checkpoint);
                }
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    })
    .await
    .with_context(|| format!("Transaction {digest} did not reach a checkpoint"))?
}

async fn coin_owned_by(client: &MgoClient, owner: MgoAddress, coin: ObjectID) -> Result<Coin> {
    let object = client
        .read_api()
        .get_object_with_options(coin, MgoObjectDataOptions::new().with_owner())
        .await?
        .data
        .context("The migrated MGO coin object is missing")?;
    assert_eq!(object.owner, Some(Owner::AddressOwner(owner)));
    client
        .coin_read_api()
        .get_coins(owner, None, None, None)
        .await?
        .data
        .into_iter()
        .find(|item| item.coin_object_id == coin)
        .context("The migrated MGO coin is missing from the owner's coin index")
}
