// Copyright (c) MangoNet Labs Ltd.
// SPDX-License-Identifier: Apache-2.0

//! One public-address funding fixture for the loopback-only browser rehearsal.

use super::{
    coin, fresh_file, submit, wait_for_checkpointed, CheckpointDigest, Encoding, KeyPair,
    MgoAddress, MgoClient, Transaction, TransactionData, ACTIVATION, GAS_BUDGET,
};
use anyhow::{ensure, Context, Result};
use fastcrypto::encoding::Base64;
use mgo_swarm_config::network_config::NetworkConfig;
use serde_json::json;
use std::{io::Write, path::Path};

const FUNDING: u64 = 1_000_000_000;
const TRANSFER: u64 = 1_000_000;

pub(super) async fn prepare(
    client: &MgoClient,
    network: &NetworkConfig,
    genesis: CheckpointDigest,
    sender: MgoAddress,
    logs: &Path,
) -> Result<()> {
    let protocol = client.read_api().get_protocol_config(None).await?;
    ensure!(
        protocol.feature_flags.get("mldsa65_v1_auth") == Some(&true),
        "The browser fixture requires an active V1 protocol"
    );
    let funding_key = &network.account_keys[0];
    let funder = MgoAddress::from(funding_key.public());
    let recipient = MgoAddress::from(network.account_keys[1].public());
    ensure!(
        sender != funder && sender != recipient,
        "Expected a new disposable browser account"
    );
    let price = client.governance_api().get_reference_gas_price().await?;
    let funder_coin = coin(client, funder, FUNDING).await?;
    let funding = Transaction::from_data_and_signer(
        TransactionData::new_transfer_mgo(
            sender,
            funder,
            Some(FUNDING),
            funder_coin.object_ref(),
            GAS_BUDGET,
            price,
        ),
        vec![funding_key],
    );
    let funded = submit(client, funding)
        .await
        .context("Funding the browser account")?;
    ensure!(
        funded.status_ok() == Some(true),
        "Browser fixture funding failed"
    );
    let funding_checkpoint = wait_for_checkpointed(client, funded.digest).await?;
    let gas = coin(client, sender, TRANSFER).await?;
    let data = TransactionData::new_transfer_mgo(
        recipient,
        sender,
        Some(TRANSFER),
        gas.object_ref(),
        GAS_BUDGET,
        price,
    );
    let plan = json!({
        "genesis":genesis, "protocol":ACTIVATION, "sender":sender, "recipient":recipient,
        "amount":TRANSFER.to_string(), "gas_price":price.to_string(), "gas_budget":GAS_BUDGET.to_string(),
        "gas_coin":{"id":gas.coin_object_id, "version":gas.version.value().to_string(), "digest":gas.digest},
        "funding_checkpoint":funding_checkpoint,"funding_transaction":funded.digest,
        "transaction_data":Base64::encode(bcs::to_bytes(&data)?),
    });
    fresh_file(&logs.join("browser-transfer.json"))?
        .write_all(&serde_json::to_vec_pretty(&plan)?)?;
    Ok(())
}

/// Prepare one more transfer plan for the same funded account, against its current gas
/// coin state. The rehearsal harness triggers this with a `plan-2.request` file after the
/// first browser spend finalizes; the second plan keeps the fixed recipient, amount, gas
/// budget and gas price of `prepare`.
pub(super) async fn prepare_second(
    client: &MgoClient,
    network: &NetworkConfig,
    genesis: CheckpointDigest,
    sender: MgoAddress,
    logs: &Path,
) -> Result<()> {
    let protocol = client.read_api().get_protocol_config(None).await?;
    ensure!(
        protocol.feature_flags.get("mldsa65_v1_auth") == Some(&true),
        "The browser fixture requires an active V1 protocol"
    );
    let recipient = MgoAddress::from(network.account_keys[1].public());
    let first: serde_json::Value =
        serde_json::from_slice(&std::fs::read(logs.join("browser-transfer.json"))?)?;
    ensure!(
        first["genesis"] == json!(genesis) && first["sender"] == json!(sender),
        "The second plan requires the first browser account"
    );
    let funding_checkpoint = first["funding_checkpoint"].clone();
    let funding_transaction = first["funding_transaction"].clone();
    let price = client.governance_api().get_reference_gas_price().await?;
    ensure!(
        price.to_string() == first["gas_price"].as_str().unwrap_or_default(),
        "The fixed gas price changed between the two plans"
    );
    let gas = coin(client, sender, TRANSFER).await?;
    let data = TransactionData::new_transfer_mgo(
        recipient,
        sender,
        Some(TRANSFER),
        gas.object_ref(),
        GAS_BUDGET,
        price,
    );
    let plan = json!({
        "genesis":genesis, "protocol":ACTIVATION, "sender":sender, "recipient":recipient,
        "amount":TRANSFER.to_string(), "gas_price":price.to_string(), "gas_budget":GAS_BUDGET.to_string(),
        "gas_coin":{"id":gas.coin_object_id, "version":gas.version.value().to_string(), "digest":gas.digest},
        "funding_checkpoint":funding_checkpoint,"funding_transaction":funding_transaction,
        "transaction_data":Base64::encode(bcs::to_bytes(&data)?),
    });
    fresh_file(&logs.join("browser-transfer-2.json"))?
        .write_all(&serde_json::to_vec_pretty(&plan)?)?;
    Ok(())
}
