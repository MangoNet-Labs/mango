// Copyright (c) MangoNet Labs Ltd.
// SPDX-License-Identifier: Apache-2.0

//! Final FIPS 204 external Pure ML-DSA-65 known-answer tests.
//!
//! Seeds and expanded private keys here are trusted, publicly distributed NIST
//! test data. Expanded-key import is confined to tests and is not an application API.
//! Source commits, raw checksums, case IDs, and regeneration instructions are in
//! data/mldsa65/PROVENANCE.json.

use super::Mldsa65KeyPair;
use fastcrypto::encoding::{Base64, Encoding};
use fips204::{
    ml_dsa_65,
    traits::{KeyGen, SerDes, Signer, Verifier},
    CryptoRng, RngCore, RngError,
};
use serde::Deserialize;
use std::{num::NonZeroU32, sync::OnceLock};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct StandardVectors {
    schema: u32,
    parameter_set: String,
    encoding: String,
    keygen: Vec<KeygenVector>,
    siggen: Vec<SiggenVector>,
    sigver: Vec<SigverVector>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct KeygenVector {
    tg_id: u32,
    tc_id: u32,
    seed: String,
    pk: String,
    sk: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SiggenVector {
    tg_id: u32,
    tc_id: u32,
    deterministic: bool,
    sk: String,
    pk: String,
    message: String,
    context: String,
    rnd: String,
    signature: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SigverVector {
    tg_id: u32,
    tc_id: u32,
    pk: String,
    message: String,
    context: String,
    signature: String,
    test_passed: bool,
    reason: String,
}

fn vectors() -> &'static StandardVectors {
    static VECTORS: OnceLock<StandardVectors> = OnceLock::new();
    VECTORS.get_or_init(|| {
        let vectors: StandardVectors =
            serde_json::from_str(include_str!("data/mldsa65/vectors.json"))
                .expect("The checked-in NIST fixture must match its schema");
        assert_eq!(vectors.schema, 1);
        assert_eq!(vectors.parameter_set, "ML-DSA-65");
        assert_eq!(vectors.encoding, "base64");
        assert_eq!(vectors.keygen.len(), 25);
        assert_eq!(vectors.siggen.len(), 30);
        assert_eq!(vectors.sigver.len(), 15);
        vectors
    })
}

fn decoded(encoded: &str) -> Vec<u8> {
    Base64::decode(encoded).expect("NIST fixture must contain canonical Base64 bytes")
}

fn array<const N: usize>(encoded: &str) -> [u8; N] {
    decoded(encoded)
        .try_into()
        .unwrap_or_else(|bytes: Vec<u8>| {
            panic!("NIST fixture expected {N} bytes, received {}", bytes.len())
        })
}

#[test]
fn mldsa65_nist_keygen_exact_bytes() {
    for vector in &vectors().keygen {
        let seed = array::<32>(&vector.seed);
        let expected_pk = array::<1952>(&vector.pk);
        let expected_sk = array::<4032>(&vector.sk);
        let (public, private) = ml_dsa_65::KG::keygen_from_seed(&seed);
        assert!(
            public.into_bytes() == expected_pk,
            "NIST keyGen public key: tgId={} tcId={}",
            vector.tg_id,
            vector.tc_id
        );
        // Avoid printing even public test-secret bytes in assertion diagnostics.
        assert!(
            private.into_bytes() == expected_sk,
            "NIST keyGen private key: tgId={} tcId={}",
            vector.tg_id,
            vector.tc_id
        );
        assert!(
            Mldsa65KeyPair::from_seed(&seed).public_key_bytes() == &expected_pk,
            "Application seed constructor: tgId={} tcId={}",
            vector.tg_id,
            vector.tc_id
        );
    }
}

#[test]
fn mldsa65_nist_external_pure_signatures_exact_bytes() {
    assert_eq!(
        vectors().siggen.iter().filter(|v| v.deterministic).count(),
        15
    );
    for vector in &vectors().siggen {
        // This constructor accepts only trusted public NIST fixtures in this test.
        let private = ml_dsa_65::PrivateKey::try_from_bytes(array(&vector.sk))
            .expect("NIST signing fixture must contain a valid expanded private key");
        let public = ml_dsa_65::PublicKey::try_from_bytes(array(&vector.pk))
            .expect("NIST signing fixture must contain a valid public key");
        let message = decoded(&vector.message);
        let context = decoded(&vector.context);
        let randomness = array::<32>(&vector.rnd);
        if vector.deterministic {
            assert!(randomness == [0; 32]);
        }
        let signature = private
            .try_sign_with_seed(&randomness, &message, &context)
            .expect("NIST external Pure signing must succeed");
        assert!(
            signature == array::<3309>(&vector.signature),
            "NIST external Pure sigGen: tgId={} tcId={}",
            vector.tg_id,
            vector.tc_id
        );
        assert!(public.verify(&message, &signature, &context));
    }
}

#[test]
fn mldsa65_nist_external_pure_accepts_and_rejects() {
    assert_eq!(vectors().sigver.iter().filter(|v| v.test_passed).count(), 3);
    for vector in &vectors().sigver {
        let public = ml_dsa_65::PublicKey::try_from_bytes(array(&vector.pk))
            .expect("NIST verification fixture must contain a valid public key");
        assert_eq!(
            public.verify(
                &decoded(&vector.message),
                &array::<3309>(&vector.signature),
                &decoded(&vector.context),
            ),
            vector.test_passed,
            "NIST external Pure sigVer: tgId={} tcId={} reason={}",
            vector.tg_id,
            vector.tc_id,
            vector.reason
        );
    }
}

struct FailingRng;

impl CryptoRng for FailingRng {}

impl RngCore for FailingRng {
    fn next_u32(&mut self) -> u32 {
        panic!("The library must use fallible randomness")
    }

    fn next_u64(&mut self) -> u64 {
        panic!("The library must use fallible randomness")
    }

    fn fill_bytes(&mut self, _: &mut [u8]) {
        panic!("The library must use fallible randomness")
    }

    fn try_fill_bytes(&mut self, _: &mut [u8]) -> Result<(), RngError> {
        Err(NonZeroU32::new(RngError::CUSTOM_START).unwrap().into())
    }
}

#[test]
fn mldsa65_rng_failure_and_context_boundaries() {
    assert!(ml_dsa_65::KG::try_keygen_with_rng(&mut FailingRng).is_err());
    let (public, private) = ml_dsa_65::KG::keygen_from_seed(&[0x42; 32]);
    assert!(private
        .try_sign_with_rng(&mut FailingRng, b"message", b"context")
        .is_err());
    let context = [0x61; 255];
    let signature = private
        .try_sign_with_seed(&[0; 32], b"message", &context)
        .unwrap();
    assert!(public.verify(b"message", &signature, &context));
    assert!(!public.verify(b"message", &signature, b"different context"));
    assert!(!public.verify(b"different message", &signature, &context));
    assert!(private
        .try_sign_with_seed(&[0; 32], b"message", &[0; 256])
        .is_err());
    assert!(!public.verify(b"message", &signature, &[0; 256]));
}
