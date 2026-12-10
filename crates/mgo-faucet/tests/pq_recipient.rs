// Copyright (c) MangoNet Labs Ltd.
// SPDX-License-Identifier: Apache-2.0

#![cfg(all(feature = "mldsa65-poc", not(msim)))]

use anyhow::{ensure, Context, Result};
use mgo_faucet::{FaucetRequest, FaucetResponse};
use mgo_json_rpc_types::{MgoTransactionBlockResponse, MgoTransactionBlockResponseOptions};
use mgo_protocol_config::{ProtocolVersion, SupportedProtocolVersions};
use mgo_sdk::{
    mldsa65::{sign_transaction, submit_transaction, Mldsa65V1KeyPair},
    MgoClient,
};
use mgo_types::{base_types::MgoAddress, digests::TransactionDigest, transaction::TransactionData};
use std::{
    net::{Ipv4Addr, TcpListener},
    path::Path,
    time::Duration,
};
use test_cluster::TestClusterBuilder;
use tokio::{
    process::Command,
    time::{sleep, timeout},
};

const AMOUNT: u64 = 1_000_000_000;
const GAS_BUDGET: u64 = 100_000_000;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn classic_faucet_http_funds_a_post_quantum_recipient() -> Result<()> {
    timeout(Duration::from_secs(90), fund_and_spend())
        .await
        .context("Timed out running faucet recipient acceptance")?
}

async fn fund_and_spend() -> Result<()> {
    let supported = SupportedProtocolVersions::new_for_testing(1, 5);
    let cluster = TestClusterBuilder::new()
        .with_num_validators(4)
        .with_supported_protocol_versions(supported)
        .with_fullnode_supported_protocol_versions_config(supported)
        .with_protocol_version(ProtocolVersion::new(5))
        .build()
        .await;
    ensure!(cluster.rpc_url().starts_with("http://127.0.0.1:"));
    let client = cluster.mgo_client().clone();
    let recipient = cluster.get_address_1();
    let genesis = client.read_api().get_checkpoint(0_u64.into()).await?.digest;

    // Public fixture seed for this disposable network only.
    let key = Mldsa65V1KeyPair::from_seed(&[31; 32]);
    let destination = key.address();
    ensure!(client
        .coin_read_api()
        .get_coins(destination, None, None, None)
        .await?
        .data
        .is_empty());
    let config_dir = cluster
        .wallet
        .config
        .path()
        .parent()
        .context("Missing local wallet config directory")?;
    let funded_response = request_gas(config_dir, destination).await?;
    let sent = funded_response.transferred_gas_objects;
    let [funded] = sent.as_slice() else {
        anyhow::bail!("Faucet did not return exactly one coin");
    };
    assert_eq!(funded.amount, AMOUNT);
    let funding_checkpoint = checkpointed(&client, funded.transfer_tx_digest).await?;
    let received = client
        .coin_read_api()
        .get_coins(destination, None, None, None)
        .await?
        .data
        .into_iter()
        .find(|coin| coin.coin_object_id == funded.id)
        .context("The PQ recipient does not own the funded coin")?;
    assert_eq!(received.balance, AMOUNT);
    assert_eq!(received.previous_transaction, funded.transfer_tx_digest);

    let gas_price = client.governance_api().get_reference_gas_price().await?;
    let spend = TransactionData::new_transfer_mgo(
        recipient,
        destination,
        None,
        received.object_ref(),
        GAS_BUDGET,
        gas_price,
    );
    let spent =
        submit_transaction(&client, genesis, sign_transaction(&key, genesis, spend)?).await?;
    let spend_checkpoint = checkpointed(&client, spent.digest).await?;
    let forwarded = client
        .coin_read_api()
        .get_coins(recipient, None, None, None)
        .await?
        .data
        .into_iter()
        .find(|coin| coin.coin_object_id == received.coin_object_id)
        .context("The spend recipient does not own the funded coin")?;
    assert_eq!(forwarded.previous_transaction, spent.digest);

    println!(
        "PQ_FAUCET_HTTP_RECIPIENT genesis={genesis} funding_digest={} funding_checkpoint={funding_checkpoint}          spend_digest={} spend_checkpoint={spend_checkpoint} coin={} amount={AMOUNT}",
        funded.transfer_tx_digest, spent.digest, funded.id,
    );
    Ok(())
}

async fn request_gas(config_dir: &Path, recipient: MgoAddress) -> Result<FaucetResponse> {
    let port = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?
        .local_addr()?
        .port();
    let base_url = format!("http://127.0.0.1:{port}");
    let wal = tempfile::tempdir()?;
    let mut faucet = Command::new(env!("CARGO_BIN_EXE_mgo-faucet"))
        .env("MGO_CONFIG_DIR", config_dir)
        .args([
            "--host-ip",
            "127.0.0.1",
            "--port",
            &port.to_string(),
            "--write-ahead-log",
        ])
        .arg(wal.path().join("faucet.wal"))
        .kill_on_drop(true)
        .spawn()
        .context("Could not start the local faucet binary")?;
    let http = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(10))
        .build()?;
    timeout(Duration::from_secs(20), async {
        loop {
            ensure!(
                faucet.try_wait()?.is_none(),
                "The faucet exited before accepting HTTP"
            );
            if let Ok(response) = http.get(&base_url).send().await {
                if response.status().is_success() {
                    return Ok::<_, anyhow::Error>(());
                }
            }
            sleep(Duration::from_millis(200)).await;
        }
    })
    .await
    .context("Faucet HTTP readiness timed out")??;

    let gas_url = format!("{base_url}/gas");
    let invalid = http
        .post(&gas_url)
        .json(&FaucetRequest::new_get_batch_send_status_request("fixture"))
        .send()
        .await?;
    assert_eq!(invalid.status(), reqwest::StatusCode::BAD_REQUEST);
    let invalid: FaucetResponse = invalid.json().await?;
    ensure!(invalid.error.is_some() && invalid.transferred_gas_objects.is_empty());

    let response = http
        .post(gas_url)
        .json(&FaucetRequest::new_fixed_amount_request(recipient))
        .send()
        .await?;
    assert_eq!(response.status(), reqwest::StatusCode::CREATED);
    let funded: FaucetResponse = response.json().await?;
    ensure!(funded.error.is_none(), "Faucet reported an error");
    faucet.kill().await?;
    Ok(funded)
}

async fn checkpointed(client: &MgoClient, digest: TransactionDigest) -> Result<u64> {
    let options = MgoTransactionBlockResponseOptions::new().with_effects();
    timeout(Duration::from_secs(25), async {
        loop {
            let receipt: MgoTransactionBlockResponse = client
                .read_api()
                .get_transaction_with_options(digest, options.clone())
                .await?;
            if let Some(checkpoint) = receipt.checkpoint {
                ensure!(
                    receipt.status_ok() == Some(true),
                    "Checkpointed transaction failed"
                );
                return Ok(checkpoint);
            }
            sleep(Duration::from_millis(250)).await;
        }
    })
    .await
    .context("Fullnode did not checkpoint the transaction")?
}
