// Copyright (c) MangoNet Labs Ltd.
// SPDX-License-Identifier: Apache-2.0

#![cfg(all(unix, feature = "mldsa65-poc", not(msim)))]

use anyhow::{ensure, Context, Result};
use fastcrypto::encoding::{Base64, Encoding};
use mgo_json_rpc_types::{MgoObjectDataOptions, MgoTransactionBlockResponseOptions, ObjectChange};
use mgo_protocol_config::{ProtocolVersion, SupportedProtocolVersions};
use mgo_sdk::mldsa65;
use mgo_types::{
    base_types::MgoAddress,
    digests::{CheckpointDigest, TransactionDigest},
    object::Owner,
    transaction::TransactionData,
};
use rand::{rngs::OsRng, RngCore};
use serde_json::Value;
use std::{
    fs::{self, OpenOptions, Permissions},
    io::Write,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::Path,
    time::Duration,
};
use test_cluster::TestClusterBuilder;
use tokio::process::Command;
use zeroize::Zeroizing;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restored_pq_account_submits_a_checkpointed_transaction() -> Result<()> {
    tokio::time::timeout(Duration::from_secs(120), account_flow())
        .await
        .context("The isolated account flow exceeded its time limit")?
}

async fn account_flow() -> Result<()> {
    let dir = tempfile::tempdir()?;
    fs::set_permissions(dir.path(), Permissions::from_mode(0o700))?;
    let local_password = dir.path().join("account-password");
    let backup_password = dir.path().join("backup-password");
    write_password(&local_password)?;
    write_password(&backup_password)?;
    let password = local_password.to_str().context("Invalid temporary path")?;
    let backup_password = backup_password.to_str().context("Invalid temporary path")?;
    let key = dir.path().join("account.key");
    let backup = dir.path().join("account.backup");
    let restored = dir.path().join("restored.key");
    let key = key.to_str().context("Invalid temporary path")?;
    let backup = backup.to_str().context("Invalid temporary path")?;
    let restored = restored.to_str().context("Invalid temporary path")?;

    let created = cli(&[
        "keytool",
        "pq",
        "generate",
        "--out",
        key,
        "--password-file",
        password,
    ])
    .await?;
    let address = created["address"].as_str().context("Missing PQ address")?;
    let author: MgoAddress = serde_json::from_value(created["address"].clone())?;
    assert_eq!(created["profile"], "mldsa65-v1");
    assert!(created["public_key"].as_str().is_some());

    let backed_up = cli(&[
        "keytool",
        "pq",
        "backup",
        "--key-file",
        key,
        "--password-file",
        password,
        "--expected-address",
        address,
        "--out",
        backup,
        "--backup-password-file",
        backup_password,
    ])
    .await?;
    assert_eq!(backed_up, created);
    let recovered = cli(&[
        "keytool",
        "pq",
        "restore",
        "--backup-file",
        backup,
        "--backup-password-file",
        backup_password,
        "--expected-address",
        address,
        "--out",
        restored,
        "--password-file",
        password,
    ])
    .await?;
    assert_eq!(recovered, created);
    assert_ne!(std::fs::read(restored)?, std::fs::read(key)?);
    let inspected = cli(&[
        "keytool",
        "pq",
        "inspect",
        "--key-file",
        restored,
        "--password-file",
        password,
    ])
    .await?;
    assert_eq!(inspected, created);
    // Use only the restored key from this point. Keep the original test fixture private.

    let supported = SupportedProtocolVersions::new_for_testing(1, 5);
    let network = dir.path().join("network");
    std::fs::create_dir(&network)?;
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
    let config = client.read_api().get_protocol_config(None).await?;
    assert_eq!(config.protocol_version.as_u64(), 5);
    assert_eq!(config.feature_flags.get("mldsa65_v1_auth"), Some(&true));
    let previous_config = client
        .read_api()
        .get_protocol_config(Some(4_u64.into()))
        .await?;
    assert_eq!(previous_config.feature_flags.get("mldsa65_v1_auth"), None);
    let genesis = client.read_api().get_checkpoint(0_u64.into()).await?.digest;
    let genesis_text = genesis.to_string();

    let funding = cluster
        .test_transaction_builder()
        .await
        .transfer_mgo(Some(1_000_000_000), author)
        .build();
    assert_eq!(
        cluster
            .sign_and_execute_transaction(&funding)
            .await
            .status_ok(),
        Some(true)
    );
    let gas = client
        .coin_read_api()
        .get_coins(author, None, None, Some(1))
        .await?
        .data
        .into_iter()
        .next()
        .context("The PQ address was not funded")?;
    let recipient = cluster.get_address_1();
    let data = TransactionData::new_transfer_mgo(
        recipient,
        author,
        Some(1_000_000),
        gas.object_ref(),
        100_000_000,
        client.governance_api().get_reference_gas_price().await?,
    );
    let encoded = Base64::encode(bcs::to_bytes(&data)?);
    let mut sign_command = cli_command(&[
        "keytool",
        "pq",
        "sign",
        "--key-file",
        restored,
        "--password-file",
        password,
        "--expected-address",
        address,
        "--genesis",
        &genesis_text,
        "--tx-bytes",
        &encoded,
    ]);
    sign_command
        .current_dir(dir.path())
        .env("RUST_LOG", "info")
        .env("RUST_LOG_FILE", "pq-sign.log");
    let signed = cli_result("keytool pq sign", sign_command.output().await?)?;
    assert_eq!(signed["address"], address);
    let signature = signed["signature"]
        .as_str()
        .context("Missing V1 signature")?;
    let mut sign_log_seen = false;
    for entry in fs::read_dir(dir.path())? {
        let entry = entry?;
        if entry
            .file_name()
            .to_string_lossy()
            .starts_with("pq-sign.log")
        {
            sign_log_seen = true;
            ensure!(
                !fs::read_to_string(entry.path())?.contains(signature),
                "The detached signature was copied to the INFO log"
            );
        }
    }
    ensure!(
        sign_log_seen,
        "The signing log test did not activate file logging"
    );
    let sdk_tx = mldsa65::assemble_transaction(genesis, data, signature)?;
    let expected_digest = *sdk_tx.digest();

    let mut other_genesis = *genesis.inner();
    other_genesis[31] ^= 1;
    let other_genesis = CheckpointDigest::new(other_genesis);
    let unrelated_key = mldsa65::Mldsa65V1KeyPair::from_seed(&[12; 32]);
    let wrong_chain_tx = mldsa65::sign_transaction(
        &unrelated_key,
        other_genesis,
        TransactionData::new_transfer_mgo(
            recipient,
            unrelated_key.address(),
            Some(1),
            gas.object_ref(),
            100_000_000,
            1000,
        ),
    )?;
    let wrong_chain_error = mldsa65::submit_transaction(client, other_genesis, wrong_chain_tx)
        .await
        .expect_err("A matching signature for an unrelated genesis must not be submitted");
    assert!(wrong_chain_error
        .to_string()
        .contains("does not match the configured full genesis"));

    let wallet_config = cluster
        .wallet
        .config
        .path()
        .to_str()
        .context("Invalid wallet config path")?;
    let actual = cli(&[
        "client",
        "--client.config",
        wallet_config,
        "pq-submit",
        "--genesis",
        &genesis_text,
        "--tx-bytes",
        &encoded,
        "--signature",
        signature,
    ])
    .await?;
    let submitted: mgo_json_rpc_types::MgoTransactionBlockResponse =
        serde_json::from_value(actual)?;
    assert_eq!(submitted.digest, expected_digest);
    assert_eq!(submitted.status_ok(), Some(true));
    let coin = submitted
        .object_changes
        .context("Missing transaction object changes")?
        .into_iter()
        .find_map(|change| match change {
            ObjectChange::Created {
                owner: Owner::AddressOwner(owner),
                object_id,
                ..
            } if owner == recipient => Some(object_id),
            _ => None,
        })
        .context("No transfer output was created for the recipient")?;
    let checkpoint = wait_for_checkpoint(client, submitted.digest).await?;
    let held = client
        .read_api()
        .get_object_with_options(coin, MgoObjectDataOptions::new().with_owner())
        .await?
        .data
        .context("Transfer output is missing")?;
    assert_eq!(held.owner, Some(Owner::AddressOwner(recipient)));
    println!(
        "PQ_ACCOUNT_CHECKPOINT digest={} checkpoint={checkpoint} owner={recipient}",
        submitted.digest
    );

    // A later process only sees the restored container on disk: reload it, confirm the same
    // address, and spend again from that address on the same funded chain.
    let reloaded = cli(&[
        "keytool",
        "pq",
        "inspect",
        "--key-file",
        restored,
        "--password-file",
        password,
    ])
    .await?;
    assert_eq!(reloaded, created);
    let second_gas = client
        .coin_read_api()
        .get_coins(author, None, None, Some(1))
        .await?
        .data
        .into_iter()
        .next()
        .context("The PQ address has no remaining gas coin")?;
    let second_data = TransactionData::new_transfer_mgo(
        recipient,
        author,
        Some(500_000),
        second_gas.object_ref(),
        100_000_000,
        client.governance_api().get_reference_gas_price().await?,
    );
    let second_encoded = Base64::encode(bcs::to_bytes(&second_data)?);
    let second_signed = cli_result(
        "keytool pq sign",
        cli_command(&[
            "keytool",
            "pq",
            "sign",
            "--key-file",
            restored,
            "--password-file",
            password,
            "--expected-address",
            address,
            "--genesis",
            &genesis_text,
            "--tx-bytes",
            &second_encoded,
        ])
        .output()
        .await?,
    )?;
    let second_signature = second_signed["signature"]
        .as_str()
        .context("Missing the second V1 signature")?
        .to_string();
    let second_sdk_tx = mldsa65::assemble_transaction(genesis, second_data, &second_signature)?;
    assert_ne!(*second_sdk_tx.digest(), expected_digest);
    let second_actual = cli(&[
        "client",
        "--client.config",
        wallet_config,
        "pq-submit",
        "--genesis",
        &genesis_text,
        "--tx-bytes",
        &second_encoded,
        "--signature",
        &second_signature,
    ])
    .await?;
    let second_submitted: mgo_json_rpc_types::MgoTransactionBlockResponse =
        serde_json::from_value(second_actual)?;
    assert_eq!(second_submitted.digest, *second_sdk_tx.digest());
    assert_eq!(second_submitted.status_ok(), Some(true));
    let second_checkpoint = wait_for_checkpoint(client, second_submitted.digest).await?;
    println!(
        "PQ_ACCOUNT_SECOND_SPEND digest={} checkpoint={second_checkpoint} owner={recipient}",
        second_submitted.digest
    );
    Ok(())
}

async fn cli(args: &[&str]) -> Result<Value> {
    cli_result(args[0], cli_command(args).output().await?)
}

fn cli_command(args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_mgo"));
    command
        .arg(args[0])
        .arg("--json")
        .args(&args[1..])
        .kill_on_drop(true);
    command
}

fn cli_result(command: &str, output: std::process::Output) -> Result<Value> {
    ensure!(
        output.status.success(),
        "mgo {command} failed ({})\n{}\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).context("Expected a single JSON CLI result")
}

fn write_password(path: &Path) -> Result<()> {
    let mut random = Zeroizing::new([0u8; 32]);
    OsRng
        .try_fill_bytes(&mut *random)
        .context("Get test randomness")?;
    let printable = Zeroizing::new(Base64::encode(*random));
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?
        .write_all(printable.as_bytes())?;
    Ok(())
}

async fn wait_for_checkpoint(
    client: &mgo_sdk::MgoClient,
    digest: TransactionDigest,
) -> Result<u64> {
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let response = client
                .read_api()
                .get_transaction_with_options(
                    digest,
                    MgoTransactionBlockResponseOptions::new().with_effects(),
                )
                .await?;
            if let Some(checkpoint) = response.checkpoint {
                ensure!(
                    response.status_ok() == Some(true),
                    "Checkpointed transaction failed"
                );
                return Ok(checkpoint);
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    })
    .await
    .context("The transaction did not reach a checkpoint")?
}
