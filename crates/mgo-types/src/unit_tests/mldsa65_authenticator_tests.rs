// Copyright (c) MangoNet Labs Ltd.
// SPDX-License-Identifier: Apache-2.0

use super::*;
use crate::crypto::{get_key_pair, AccountKeyPair, PublicKey, Signature};
use crate::multisig::{MultiSig, MultiSigPublicKey};
use crate::multisig_legacy::{MultiSigLegacy, MultiSigPublicKeyLegacy};
use crate::signature::GenericSignature;
use fastcrypto::traits::{EncodeDecodeBase64, KeyPair};
use shared_crypto::intent::Intent;

fn message() -> IntentMessage<Vec<u8>> {
    IntentMessage::new(Intent::mgo_transaction(), vec![1, 2, 3])
}

#[test]
fn mldsa65_seed_address_and_generic_signature_roundtrip() {
    let key = Mldsa65KeyPair::from_seed(&[11; 32]);
    let same_key = Mldsa65KeyPair::from_seed(&[11; 32]);
    assert_eq!(key.public_key_bytes(), same_key.public_key_bytes());
    assert_eq!(key.address(), same_key.address());
    assert_ne!(
        key.address(),
        Mldsa65KeyPair::from_seed(&[12; 32]).address()
    );
    let auth = key.sign_secure(&message()).unwrap();
    assert_eq!(auth.as_ref().len(), 5262);
    assert_eq!(auth.as_ref()[0], 7);
    assert_eq!(auth.address(), key.address());
    let generic = GenericSignature::from(auth);
    assert!(generic.is_mldsa65());
    assert_eq!(MgoAddress::try_from(&generic).unwrap(), key.address());
    assert_eq!(
        GenericSignature::decode_base64(&generic.encode_base64()).unwrap(),
        generic
    );
    assert_eq!(
        bcs::from_bytes::<GenericSignature>(&bcs::to_bytes(&generic).unwrap()).unwrap(),
        generic
    );
    assert_eq!(
        serde_json::from_str::<GenericSignature>(&serde_json::to_string(&generic).unwrap())
            .unwrap(),
        generic
    );
}

#[test]
fn mldsa65_requires_explicit_policy_and_correct_author() {
    let key = Mldsa65KeyPair::from_seed(&[21; 32]);
    let auth = key.sign_secure(&message()).unwrap();
    assert!(matches!(
        auth.verify_authenticator(&message(), key.address(), Some(0), &VerifyParams::default()),
        Err(MgoError::UnsupportedFeatureError { .. })
    ));
    let params = VerifyParams::default().with_mldsa65(true);
    auth.verify_authenticator(&message(), key.address(), Some(0), &params)
        .unwrap();
    auth.verify_authenticator(&message(), key.address(), Some(1), &params)
        .unwrap();
    assert!(matches!(
        auth.verify_claims(&message(), MgoAddress::ZERO, &params),
        Err(MgoError::InvalidAddress)
    ));
    let mut changed_message = message();
    changed_message.value[0] ^= 1;
    assert!(auth
        .verify_claims(&changed_message, key.address(), &params)
        .is_err());
    let changed_intent = IntentMessage::new(Intent::personal_message(), message().value);
    assert!(auth
        .verify_claims(&changed_intent, key.address(), &params)
        .is_err());
}

#[test]
fn mldsa65_rejects_wrong_context_and_mutated_inputs() {
    let key = Mldsa65KeyPair::from_seed(&[31; 32]);
    let digest = intent_digest(&message()).unwrap();
    let foreign_signature = key
        .private_key
        .try_sign(&digest, b"another-network")
        .unwrap();
    let foreign =
        Mldsa65Authenticator::from_parts(key.public_key_bytes(), &foreign_signature).unwrap();
    let params = VerifyParams::default().with_mldsa65(true);
    assert!(foreign
        .verify_claims(&message(), key.address(), &params)
        .is_err());
    let auth = key.sign_secure(&message()).unwrap();
    for index in [
        1,
        MLDSA65_SIGNATURE_LENGTH,
        MLDSA65_AUTHENTICATOR_LENGTH - 1,
    ] {
        let mut bytes = auth.as_ref().to_vec();
        bytes[index] ^= 0x80;
        let changed = Mldsa65Authenticator::from_bytes(&bytes).unwrap();
        assert!(changed
            .verify_claims(&message(), changed.address(), &params)
            .is_err());
    }
    let zeros = Mldsa65Authenticator::from_parts(&[0; 1952], &[0; 3309]).unwrap();
    assert!(zeros
        .verify_claims(&message(), zeros.address(), &params)
        .is_err());
}

#[test]
fn mldsa65_wire_parser_has_exact_bounds() {
    let mut bytes = vec![0; MLDSA65_AUTHENTICATOR_LENGTH];
    bytes[0] = MLDSA65_FLAG;
    assert!(Mldsa65Authenticator::from_bytes(&bytes).is_ok());
    for len in [0, 1, 97, MLDSA65_AUTHENTICATOR_LENGTH - 1] {
        assert!(Mldsa65Authenticator::from_bytes(&bytes[..len]).is_err());
        assert!(GenericSignature::from_bytes(&bytes[..len]).is_err());
    }
    bytes.push(0);
    assert!(Mldsa65Authenticator::from_bytes(&bytes).is_err());
    assert!(GenericSignature::from_bytes(&bytes).is_err());
    bytes.truncate(MLDSA65_AUTHENTICATOR_LENGTH);
    bytes[0] = 0xff;
    assert!(Mldsa65Authenticator::from_bytes(&bytes).is_err());
    assert!(GenericSignature::from_bytes(&bytes).is_err());
    assert!(Mldsa65Authenticator::from_parts(&[0; 1951], &[0; 3309]).is_err());
    assert!(Mldsa65Authenticator::from_parts(&[0; 1952], &[0; 3310]).is_err());
}

#[test]
fn mldsa65_cannot_enter_classical_multisig_formats() {
    let pq = GenericSignature::from(
        Mldsa65KeyPair::from_seed(&[41; 32])
            .sign_secure(&message())
            .unwrap(),
    );
    assert!(pq.to_public_key().is_err());
    assert!(pq.to_compressed().is_err());
    let (author, classical): (MgoAddress, AccountKeyPair) = get_key_pair();
    let public_key = PublicKey::Ed25519(classical.public().into());
    let multisig = MultiSigPublicKey::new(vec![public_key.clone()], vec![1], 1).unwrap();
    assert!(MultiSig::combine(vec![pq.clone()], multisig).is_err());
    let legacy = MultiSigPublicKeyLegacy::new(vec![public_key], vec![1], 1).unwrap();
    assert!(MultiSigLegacy::combine(vec![pq], legacy).is_err());
    let signature = Signature::new_secure(&message(), &classical);
    let generic = GenericSignature::from(signature);
    assert_eq!(generic.as_ref().len(), 97);
    assert!(!generic.is_mldsa65());
    assert_eq!(MgoAddress::try_from(&generic).unwrap(), author);
    generic
        .verify_claims(&message(), author, &VerifyParams::default())
        .unwrap();
}
