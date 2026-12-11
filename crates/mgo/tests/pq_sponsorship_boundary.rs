// Copyright (c) MangoNet Labs Ltd.
// SPDX-License-Identifier: Apache-2.0

#![cfg(all(feature = "mldsa65-poc", not(msim)))]

use anyhow::{ensure, Context, Result};
use fastcrypto::encoding::{Base64, Encoding};
use mgo_json_rpc_types::{MgoObjectDataOptions, MgoTransactionBlockEffectsAPI};
use mgo_keys::keystore::AccountKeystore;
use mgo_protocol_config::{ProtocolVersion, SupportedProtocolVersions};
use mgo_sdk::mldsa65::{assemble_transaction, sign_transaction, Mldsa65V1KeyPair};
use mgo_types::{
    error::MgoError,
    object::Owner,
    programmable_transaction_builder::ProgrammableTransactionBuilder,
    transaction::{Transaction, TransactionData, TransactionDataAPI},
};
use shared_crypto::intent::Intent;
use std::time::Duration;
use test_cluster::TestClusterBuilder;
use tokio::time::{sleep, timeout};

const GAS_BUDGET: u64 = 100_000_000;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_v1_keeps_classical_sponsorship_and_rejects_pq_sponsorship() -> Result<()> {
    timeout(Duration::from_secs(90), exercise_sponsorship()).await?
}

async fn exercise_sponsorship() -> Result<()> {
    let supported = SupportedProtocolVersions::new_for_testing(1, 5);
    let cluster = TestClusterBuilder::new()
        .with_num_validators(4)
        .with_supported_protocol_versions(supported)
        .with_fullnode_supported_protocol_versions_config(supported)
        .with_protocol_version(ProtocolVersion::new(5))
        .build()
        .await;
    ensure!(cluster.rpc_url().starts_with("http://127.0.0.1:"));
    let client = cluster.mgo_client();
    let config = client.read_api().get_protocol_config(None).await?;
    assert_eq!(config.feature_flags.get("mldsa65_v1_auth"), Some(&true));
    let genesis = client.read_api().get_checkpoint(0_u64.into()).await?.digest;
    let gas_price = client.governance_api().get_reference_gas_price().await?;
    let sender = cluster.get_address_0();
    let sponsor = cluster.get_address_1();
    let recipient = cluster.get_address_2();
    let source_coin = cluster
        .test_transaction_builder_with_sender(sender)
        .await
        .gas_object();
    let sponsor_coin = cluster
        .test_transaction_builder_with_sender(sponsor)
        .await
        .gas_object();
    assert_ne!(source_coin.0, sponsor_coin.0);

    let mut transfer = ProgrammableTransactionBuilder::new();
    transfer.transfer_object(recipient, source_coin)?;
    let sponsored = TransactionData::new_programmable_allow_sponsor(
        sender,
        vec![sponsor_coin],
        transfer.finish(),
        GAS_BUDGET,
        gas_price,
        sponsor,
    );
    let keystore = &cluster.wallet.config.keystore;
    let sender_signature = keystore.sign_secure(&sender, &sponsored, Intent::mgo_transaction())?;
    let sponsor_signature =
        keystore.sign_secure(&sponsor, &sponsored, Intent::mgo_transaction())?;
    let signed = Transaction::from_generic_sig_data(
        sponsored,
        vec![sender_signature.into(), sponsor_signature.into()],
    );
    let classical = cluster.execute_transaction(signed).await;
    assert_eq!(classical.status_ok(), Some(true));
    let effects = classical
        .effects
        .context("Missing effects for classical sponsorship")?;
    assert_eq!(effects.gas_object().reference.object_id, sponsor_coin.0);
    assert_eq!(effects.gas_object().owner, Owner::AddressOwner(sponsor));
    let sponsored_checkpoint = timeout(Duration::from_secs(20), async {
        loop {
            let response = client
                .read_api()
                .get_transaction_with_options(
                    classical.digest,
                    mgo_json_rpc_types::MgoTransactionBlockResponseOptions::new(),
                )
                .await?;
            if let Some(checkpoint) = response.checkpoint {
                return Ok::<_, anyhow::Error>(checkpoint);
            }
            sleep(Duration::from_millis(250)).await;
        }
    })
    .await
    .context("Classical sponsored transfer did not reach a checkpoint")??;
    let moved = client
        .read_api()
        .get_object_with_options(source_coin.0, MgoObjectDataOptions::new().with_owner())
        .await?
        .data
        .context("Transferred object missing")?;
    assert_eq!(moved.owner, Some(Owner::AddressOwner(recipient)));

    // This public seed and transaction data are for the isolated boundary fixture.
    let pq = Mldsa65V1KeyPair::from_seed(&[55; 32]);
    let unsigned = TransactionData::new_transfer_mgo(
        recipient,
        pq.address(),
        Some(1),
        source_coin,
        GAS_BUDGET,
        gas_price,
    );
    let self_funded = sign_transaction(&pq, genesis, unsigned.clone())?;
    assert_eq!(self_funded.data().tx_signatures().len(), 1);
    let authenticator = Base64::encode(self_funded.data().tx_signatures()[0].as_ref());
    let mut sponsored = unsigned;
    let TransactionData::V1(data) = &mut sponsored;
    data.gas_data.owner = sponsor;
    assert_ne!(sponsored.sender(), sponsored.gas_owner());
    let signing_error = sign_transaction(&pq, genesis, sponsored.clone()).unwrap_err();
    assert!(matches!(
        signing_error.root_cause().downcast_ref::<MgoError>(),
        Some(MgoError::InvalidAddress)
    ));
    let assembly_error = assemble_transaction(genesis, sponsored, &authenticator).unwrap_err();
    assert!(matches!(
        assembly_error.root_cause().downcast_ref::<MgoError>(),
        Some(MgoError::UnsupportedFeatureError { error }) if error.contains("self-funded")
    ));
    println!("PQ_SPONSORSHIP_BOUNDARY genesis={genesis} classical_tx={} classical_checkpoint={sponsored_checkpoint} classical_sponsor={sponsor} pq_signing_rejected=true pq_assembly_rejected=true", classical.digest);
    Ok(())
}
