// Copyright (c) MangoNet Labs Ltd.
// SPDX-License-Identifier: Apache-2.0

use super::*;
use crate::digests::CheckpointDigest;
use crate::signature::GenericSignature;
use fastcrypto::encoding::{Base64, Encoding, Hex};
use serde::Deserialize;

#[derive(Deserialize)]
struct DraftVector {
    genesis_hex: String,
    alternate_genesis_hex: String,
    transaction_data_hex: String,
    intent_message_hex: String,
    signing_message_hex: String,
    sender_address_hex: String,
    public_key_hex: String,
    signature_hex: String,
}

fn vector() -> DraftVector {
    serde_json::from_str(include_str!(
        "../../../../docs/post-quantum/wp02/transaction-v1.json"
    ))
    .unwrap()
}

fn chain(hex: &str) -> ChainIdentifier {
    ChainIdentifier::from(CheckpointDigest::new(
        Hex::decode(hex).unwrap().try_into().unwrap(),
    ))
}

#[test]
fn mldsa65_v1_verifies_the_wp02_vector_with_the_local_runtime_header() {
    let vector = vector();
    let tx: TransactionData = bcs::from_bytes(&Hex::decode(&vector.transaction_data_hex).unwrap())
        .expect("valid draft transaction BCS");
    let intent = IntentMessage::new(Intent::mgo_transaction(), tx);
    let auth = Mldsa65V1Authenticator::from_parts(
        &Hex::decode(&vector.public_key_hex).unwrap(),
        &Hex::decode(&vector.signature_hex).unwrap(),
    )
    .unwrap();
    let author = auth.address();
    let expected_author = Hex::decode(&vector.sender_address_hex).unwrap();
    assert_eq!(
        author,
        MgoAddress::try_from(expected_author.as_slice()).unwrap()
    );

    let primary = chain(&vector.genesis_hex);
    let alternate = chain(&vector.alternate_genesis_hex);
    assert_eq!(primary.to_string(), alternate.to_string());
    assert_ne!(primary, alternate);
    let intent_bytes = encode_intent(&intent).unwrap();
    assert!(intent_bytes == Hex::decode(&vector.intent_message_hex).unwrap());
    assert!(
        frame_message(&primary, &intent_bytes).unwrap()
            == Hex::decode(&vector.signing_message_hex).unwrap()
    );

    let params = VerifyParams::default().with_mldsa65_v1(Some(primary));
    assert!(auth.verify_claims(&intent, author, &params).is_ok());
    assert!(auth
        .verify_claims(&intent, author, &VerifyParams::default().with_mldsa65(true))
        .is_err());
    assert!(auth
        .verify_claims(
            &intent,
            author,
            &VerifyParams::default().with_mldsa65_v1(Some(alternate)),
        )
        .is_err());
    assert!(auth
        .verify_claims(&intent, MgoAddress::ZERO, &params)
        .is_err());

    let wire: GenericSignature = auth.into();
    assert!(wire.is_mldsa65_v1());
    assert!(!wire.is_mldsa65());
    assert!(wire.to_compressed().is_err());
    assert!(wire.to_public_key().is_err());
    assert_eq!(MgoAddress::try_from(&wire).unwrap(), author);
    assert_eq!(wire.as_ref().len(), MLDSA65_V1_AUTHENTICATOR_LENGTH);
    assert_eq!(&wire.as_ref()[..2], &[0xf1, 0x01]);
    let bytes = bcs::to_bytes(&wire).unwrap();
    assert_eq!(&bytes[..2], &[0x8f, 0x29]);
    assert!(bcs::from_bytes::<GenericSignature>(&bytes).unwrap() == wire);
    let json = serde_json::to_value(&wire).unwrap();
    assert_eq!(json.as_str().unwrap(), Base64::encode(wire.as_ref()));
    assert!(serde_json::from_value::<GenericSignature>(json).unwrap() == wire);

    let mut noncanonical = wire.as_ref().to_vec();
    noncanonical[0] = 0xff;
    assert!(GenericSignature::from_bytes(&noncanonical).is_err());
    noncanonical[..2].copy_from_slice(&[MLDSA65_V1_FLAG, 2]);
    assert!(GenericSignature::from_bytes(&noncanonical).is_err());
    assert!(GenericSignature::from_bytes(&wire.as_ref()[..wire.as_ref().len() - 1]).is_err());
    let mut extended = wire.as_ref().to_vec();
    extended.push(0);
    assert!(GenericSignature::from_bytes(&extended).is_err());
}

#[test]
fn mldsa65_v1_signing_and_verification_enforce_transaction_scope() {
    let vector = vector();
    let primary = chain(&vector.genesis_hex);
    let tx: TransactionData = bcs::from_bytes(&Hex::decode(&vector.transaction_data_hex).unwrap())
        .expect("valid draft transaction BCS");
    let key = Mldsa65V1KeyPair::from_seed(&[0x21; 32]);
    let auth = key.sign_transaction(&primary, &tx).unwrap();
    let params = VerifyParams::default().with_mldsa65_v1(Some(primary));
    let intent = IntentMessage::new(Intent::mgo_transaction(), &tx);
    assert!(auth.verify_claims(&intent, key.address(), &params).is_ok());

    let wrong_scope = IntentMessage::new(Intent::personal_message(), &tx);
    assert!(auth
        .verify_claims(&wrong_scope, key.address(), &params)
        .is_err());
    let wrong_type = IntentMessage::new(Intent::mgo_transaction(), Vec::<u8>::new());
    assert!(auth
        .verify_claims(&wrong_type, key.address(), &params)
        .is_err());
    let too_large = IntentMessage::new(Intent::mgo_transaction(), vec![0u8; MAX_INTENT_BYTES]);
    assert!(auth
        .verify_claims(&too_large, key.address(), &params)
        .is_err());

    let mut sponsored = tx.clone();
    let TransactionData::V1(data) = &mut sponsored;
    data.gas_data.owner = MgoAddress::ZERO;
    assert!(key.sign_transaction(&primary, &sponsored).is_err());
    let sponsored_intent = IntentMessage::new(Intent::mgo_transaction(), sponsored);
    assert!(auth
        .verify_claims(&sponsored_intent, key.address(), &params)
        .is_err());

    let mut signature = auth.signature_bytes().to_vec();
    signature[0] ^= 1;
    let changed = Mldsa65V1Authenticator::from_parts(auth.public_key_bytes(), &signature).unwrap();
    assert!(changed
        .verify_claims(&intent, key.address(), &params)
        .is_err());
}
