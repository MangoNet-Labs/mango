// Copyright (c) MangoNet Labs Ltd.
// SPDX-License-Identifier: Apache-2.0

//! Generates one public WP02 draft vector and checks its acceptance boundaries.
//! This program has no input, network or key storage interfaces.

use anyhow::{ensure, Result};
use fastcrypto::{
    encoding::{Base64, Encoding, Hex},
    hash::HashFunction,
    traits::ToFromBytes,
};
use fips204::{
    ml_dsa_65,
    traits::{KeyGen, SerDes, Signer, Verifier},
};
use mgo_types::{
    base_types::{MgoAddress, ObjectID},
    crypto::{default_hash, DefaultHash},
    digests::{ChainIdentifier, CheckpointDigest, ObjectDigest},
    signature::GenericSignature,
    transaction::{TransactionData, TransactionDataAPI, TransactionKind},
};
use serde_json::json;
use shared_crypto::intent::{Intent, IntentMessage};

const FIXTURE_FLAG: u8 = 0xff;
const PROFILE: u8 = 1;
const SELF_FUNDED: u8 = 0;
const CONTEXT: &[u8] = b"Mango-Account-MLDSA65-Transaction-v1";
const ADDRESS_DOMAIN: &[u8] = b"Mango-Account-MLDSA65-Address-v1\0";
const RAW_LENGTH: usize = 2 + ml_dsa_65::SIG_LEN + ml_dsa_65::PK_LEN;
const BASE64_LENGTH: usize = RAW_LENGTH.div_ceil(3) * 4;

fn account_address(public_key: &[u8; ml_dsa_65::PK_LEN]) -> MgoAddress {
    let mut hash = DefaultHash::default();
    hash.update(ADDRESS_DOMAIN);
    hash.update(public_key);
    let address = hash.finalize().digest;
    MgoAddress::try_from(address.as_slice()).expect("Keccak-256 is exactly 32 bytes")
}

fn signing_message(chain: &ChainIdentifier, intent: &[u8]) -> Result<Vec<u8>> {
    let mut message = vec![PROFILE];
    message.extend_from_slice(chain.as_bytes());
    message.push(SELF_FUNDED);
    message.extend_from_slice(&u32::try_from(intent.len())?.to_le_bytes());
    message.extend_from_slice(intent);
    Ok(message)
}

fn check_fixture(chain: &ChainIdentifier, tx: &TransactionData, wire: &str) -> Result<()> {
    // The fixture limit applies before decoding. Production also needs request
    // and signed-transaction limits, which are outside this standalone example.
    ensure!(wire.len() == BASE64_LENGTH, "wrong Base64 length");
    let raw = Base64::decode(wire).map_err(|error| anyhow::anyhow!("{error}"))?;
    ensure!(Base64::encode(&raw) == wire, "non-canonical Base64");
    ensure!(raw.len() == RAW_LENGTH, "wrong authenticator length");
    ensure!(
        raw[..2] == [FIXTURE_FLAG, PROFILE],
        "unsupported fixture header"
    );
    let (signature, public_key) = raw[2..].split_at(ml_dsa_65::SIG_LEN);
    let public_key_bytes = public_key.try_into()?;
    let author = account_address(&public_key_bytes);
    ensure!(
        matches!(tx.kind(), TransactionKind::ProgrammableTransaction(_))
            && tx.sender() == author
            && tx.gas_owner() == author,
        "wrong transaction kind, author or gas owner"
    );
    let public_key =
        ml_dsa_65::PublicKey::try_from_bytes(public_key_bytes).map_err(anyhow::Error::msg)?;
    let intent = bcs::to_bytes(&IntentMessage::new(Intent::mgo_transaction(), tx))?;
    ensure!(
        public_key.verify(
            &signing_message(chain, &intent)?,
            signature.try_into()?,
            CONTEXT
        ),
        "signature verification failed"
    );
    Ok(())
}

fn main() -> Result<()> {
    // Disposable public constants for deterministic vectors only.
    let (public, private) = ml_dsa_65::KG::keygen_from_seed(&[0x21; 32]);
    let public_key = public.into_bytes();
    let author = account_address(&public_key);
    let recipient = MgoAddress::try_from([0x31; 32].as_slice())?;
    let gas_id = [0x41; 32];
    let gas_digest = [0x51; 32];
    let gas_sequence = 7_u64;
    let gas_ref = (
        ObjectID::new(gas_id),
        gas_sequence.into(),
        ObjectDigest::new(gas_digest),
    );
    let gas_budget = 100_000_000;
    let gas_price = 1000;
    let tx =
        TransactionData::new_transfer_mgo(recipient, author, None, gas_ref, gas_budget, gas_price);
    let tx_bytes = bcs::to_bytes(&tx)?;
    let intent = bcs::to_bytes(&IntentMessage::new(Intent::mgo_transaction(), &tx))?;
    ensure!(intent[..3] == [0, 0, 0] && intent[3..] == tx_bytes);
    ensure!(bcs::from_bytes::<TransactionData>(&tx_bytes)? == tx);

    let genesis = [0x61; 32];
    let mut alternate_genesis = genesis;
    alternate_genesis[31] = 0x62;
    let chain = ChainIdentifier::from(CheckpointDigest::new(genesis));
    let alternate_chain = ChainIdentifier::from(CheckpointDigest::new(alternate_genesis));
    ensure!(chain.to_string() == alternate_chain.to_string() && chain != alternate_chain);
    let message = signing_message(&chain, &intent)?;
    let signature = private
        .try_sign_with_seed(&[0x71; 32], &message, CONTEXT)
        .map_err(anyhow::Error::msg)?;
    let mut raw = vec![FIXTURE_FLAG, PROFILE];
    raw.extend_from_slice(&signature);
    raw.extend_from_slice(&public_key);
    let wire = Base64::encode(&raw);
    let bcs_wire = bcs::to_bytes(&raw)?;
    ensure!(bcs_wire[..2] == [0x8f, 0x29] && bcs_wire[2..] == raw);
    check_fixture(&chain, &tx, &wire)?;

    let changed_tx = TransactionData::new_transfer_mgo(
        recipient,
        author,
        None,
        gas_ref,
        gas_budget + 1,
        gas_price,
    );
    let wrong_author = TransactionData::new_transfer_mgo(
        recipient, recipient, None, gas_ref, gas_budget, gas_price,
    );
    let sponsored = TransactionData::new_transfer_mgo_allow_sponsor(
        recipient, author, None, gas_ref, gas_budget, gas_price, recipient,
    );
    ensure!(check_fixture(&alternate_chain, &tx, &wire).is_err());
    ensure!(check_fixture(&chain, &changed_tx, &wire).is_err());
    ensure!(check_fixture(&chain, &wrong_author, &wire).is_err());
    ensure!(check_fixture(&chain, &sponsored, &wire).is_err());
    let verifier = ml_dsa_65::PublicKey::try_from_bytes(public_key).map_err(anyhow::Error::msg)?;
    ensure!(!verifier.verify(&message, &signature, b"Mango-MLDSA65-Transaction-v0"));
    ensure!(check_fixture(&chain, &tx, wire.trim_end_matches('=')).is_err());
    ensure!(check_fixture(&chain, &tx, &Base64::encode(&bcs_wire)).is_err());
    for (offset, value) in [(0, 0x07), (1, 2), (2, raw[2] ^ 1)] {
        let mut modified = raw.clone();
        modified[offset] = value;
        ensure!(check_fixture(&chain, &tx, &Base64::encode(&modified)).is_err());
    }
    let mut extended = raw.clone();
    extended.push(0);
    for wrong_length in [&raw[..raw.len() - 1], extended.as_slice()] {
        ensure!(check_fixture(&chain, &tx, &Base64::encode(wrong_length)).is_err());
    }
    // The runtime cannot parse the fixture as a transaction authenticator,
    // even in a build that supports the previous PoC flag 7.
    ensure!(GenericSignature::from_bytes(&raw).is_err());
    ensure!(serde_json::from_value::<GenericSignature>(json!(wire)).is_err());
    ensure!(bcs::from_bytes::<GenericSignature>(&bcs_wire).is_err());

    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "schema": 1,
            "profile": "mango-ml-dsa-65-transaction-draft-v1",
            "context_ascii": std::str::from_utf8(CONTEXT)?,
            "genesis_hex": Hex::encode(genesis),
            "alternate_genesis_hex": Hex::encode(alternate_genesis),
            "sender_address_hex": Hex::encode(author),
            "recipient_address_hex": Hex::encode(recipient),
            "gas_object_id_hex": Hex::encode(gas_id),
            "gas_object_sequence": gas_sequence,
            "gas_object_digest_hex": Hex::encode(gas_digest),
            "gas_price": gas_price,
            "gas_budget": gas_budget,
            "transaction_data_hex": Hex::encode(tx_bytes),
            "intent_message_hex": Hex::encode(intent),
            "signing_message_hex": Hex::encode(message),
            "public_key_hex": Hex::encode(public_key),
            "signature_hex": Hex::encode(signature),
            "authenticator_base64": wire,
            "authenticator_bcs_base64": Base64::encode(bcs_wire),
            "transaction_digest_hex": Hex::encode(default_hash(&tx)),
        }))?
    );
    Ok(())
}
