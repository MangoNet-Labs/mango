// Copyright (c) MangoNet Labs Ltd.
// SPDX-License-Identifier: Apache-2.0

//! X1 hash-domain dual-domain regression cases (ruling 1A: two domains coexist).
//!
//! Discipline (hard rules):
//! * This file only adds tests. It modifies no existing numeric assertion, deletes or
//!   rewrites nothing, and never turns the twelve held-red assertions green.
//! * The golden literals of the twelve held-red assertions appear in
//!   [`held_red_golden_literals_preserved_verbatim`] purely as a presence guard
//!   (verbatim, not deleted or rewritten), and in
//!   [`held_red_assertions_stay_red_across_domains`] purely as a domain-attribution
//!   check. Nothing is recomputed, restated or changed.
//!
//! Case groups: (1) legacy-wallet address byte-identity in the Keccak domain,
//! (2) TS SDK / spec golden agreement in the Blake2b domain,
//! (3) domain tags survive serialization round-trips, (4) the two domains never
//! contaminate each other, (5) held-red assertions keep their original values.

use crate::base_types::MgoAddress;
use crate::crypto::{DefaultHash, SignatureScheme};
use crate::hash_domain::{DomainTaggedDigest, HashDomain, DEFAULT_HASH_DOMAIN};
use crate::multisig::MultiSigPublicKey;
use crate::utils::keys;
use fastcrypto::encoding::{Encoding, Hex};
use fastcrypto::hash::HashFunction;
use shared_crypto::intent::{Intent, IntentMessage, PersonalMessage};
use std::str::FromStr;

/// Golden for assertion #1 (byte-for-byte literal from `multisig_tests.rs:889-892`,
/// **values unchanged**): the Blake2b-256 / spec-domain digest of
/// BCS(`IntentMessage<PersonalMessage{"Hello"}>`).
const SPEC_INTENT_DIGEST_GOLDEN: [u8; 32] = [
    139, 154, 166, 246, 8, 240, 82, 222, 250, 76, 251, 120, 251, 183, 196, 193, 221, 35, 104,
    163, 77, 17, 102, 70, 39, 119, 168, 24, 30, 124, 91, 181,
];

/// Golden for assertion #5 (verbatim literal from `multisig_tests.rs:350-354`,
/// **values unchanged**): the Blake2b-256 / spec-domain golden of the MultiSig fixture
/// address.
const SPEC_MULTISIG_ADDR_GOLDEN: &str =
    "0xe35c69eb504de34afdbd9f307fb3ca152646c92d549fea00065d26fc422109ea";

/// Measured value of the same fixture in the Keccak-256 / historical compatibility
/// domain (recorded in `X1-HASH-DOMAIN-EVIDENCE.md` section 2 #5: computed
/// `0x624588dc...`, same domain as real legacy wallet artifacts; **values unchanged**).
const LEGACY_MULTISIG_ADDR_MEASURED: &str =
    "0x624588dc42ca37106cc5c0284225ace72b0f8ad4070433cdd3eaca400e4ca295";

/// Measured value of assertion #1 in the Keccak-256 / historical compatibility domain
/// (`X1-HASH-DOMAIN-EVIDENCE.md` section 2 #1 case B: computed Keccak
/// `b37bd5b4...`; **values unchanged**).
const LEGACY_INTENT_DIGEST_MEASURED_HEX: &str =
    "b37bd5b4437cbc405947ccf365d52d2bb7dfafe55cf5efd58bf0c33a7d073e2f";

/// Same fixture source as `multisig_tests.rs::test_multisig_address`
/// (`utils::keys()`, StdRng seed `[0;32]`): 3 public keys, weights 1,2,3, threshold 2.
fn multisig_fixture() -> MultiSigPublicKey {
    let keys = keys();
    MultiSigPublicKey::new(
        vec![keys[0].public(), keys[1].public(), keys[2].public()],
        vec![1, 2, 3],
        2,
    )
    .unwrap()
}

/// MultiSig address derivation preimage
/// (`flag_MultiSig || threshold || flag_i || pk_i || w_i ...`), byte order identical to
/// `impl From<&MultiSigPublicKey> for MgoAddress`.
fn multisig_preimage(multisig_pk: &MultiSigPublicKey) -> Vec<u8> {
    let mut preimage = Vec::new();
    preimage.push(SignatureScheme::MultiSig.flag());
    preimage.extend_from_slice(&multisig_pk.threshold().to_le_bytes());
    multisig_pk.pubkeys().iter().for_each(|(pk, w)| {
        preimage.push(pk.flag());
        preimage.extend_from_slice(pk.as_ref());
        preimage.extend_from_slice(&w.to_le_bytes());
    });
    preimage
}

/// Intent message of the same source as assertion #1:
/// `IntentMessage::new(Intent::mgo_transaction(), PersonalMessage{"Hello"})`.
fn intent_msg_bytes() -> Vec<u8> {
    let msg = IntentMessage::new(
        Intent::mgo_transaction(),
        PersonalMessage {
            message: "Hello".as_bytes().to_vec(),
        },
    );
    bcs::to_bytes(&msg).unwrap()
}

// ---------------------------------------------------------------------------
// (1) Legacy-wallet address byte-identity (Keccak domain = historical domain)
// ---------------------------------------------------------------------------
#[test]
fn legacy_keccak_domain_keeps_legacy_artifacts_byte_identical() {
    let multisig_pk = multisig_fixture();
    let preimage = multisig_preimage(&multisig_pk);

    // Output of the current derivation entry point (now tagged) equals the measured
    // historical-domain value, byte for byte.
    let legacy_addr: MgoAddress = (&multisig_pk).into();
    assert_eq!(
        legacy_addr,
        MgoAddress::from_str(LEGACY_MULTISIG_ADDR_MEASURED).unwrap(),
        "(1) legacy-wallet address must stay byte-identical in the Keccak domain"
    );

    // The tagged entry point and `DefaultHash` are byte-identical for the same input
    // (zero value drift).
    let tagged = DEFAULT_HASH_DOMAIN.digest(&[&preimage]);
    assert_eq!(tagged.domain(), HashDomain::LegacyKeccak256);
    assert_eq!(*tagged.as_bytes(), legacy_addr.to_inner());
    let mut hasher = DefaultHash::default();
    hasher.update(&preimage);
    assert_eq!(hasher.finalize().digest, legacy_addr.to_inner());

    // Intent-message digest: byte-identical to the measured Keccak-domain value.
    let msg_bytes = intent_msg_bytes();
    let legacy_digest = HashDomain::LegacyKeccak256.digest(&[&msg_bytes]);
    assert_eq!(
        legacy_digest.as_bytes().as_slice(),
        Hex::decode(LEGACY_INTENT_DIGEST_MEASURED_HEX)
            .unwrap()
            .as_slice(),
        "(1) intent-message Keccak-domain digest is byte-identical"
    );
}

// ---------------------------------------------------------------------------
// (2) TS SDK / spec golden agreement (Blake2b domain = spec domain)
// ---------------------------------------------------------------------------
#[test]
fn spec_blake2b_domain_goldens_match() {
    // (a) Intent-message golden equals the spec-domain digest (golden literal unchanged).
    let msg_bytes = intent_msg_bytes();
    let spec_digest = HashDomain::SpecBlake2b256.digest(&[&msg_bytes]);
    assert_eq!(
        spec_digest.into_bytes(),
        SPEC_INTENT_DIGEST_GOLDEN,
        "(2) intent-message golden belongs to the Blake2b spec domain"
    );

    // (b) MultiSig address golden equals the spec-domain derivation (golden unchanged).
    let multisig_pk = multisig_fixture();
    let preimage = multisig_preimage(&multisig_pk);
    let spec_addr = MgoAddress::from_bytes(
        HashDomain::SpecBlake2b256.digest(&[&preimage]).into_bytes(),
    )
    .unwrap();
    assert_eq!(
        spec_addr,
        MgoAddress::from_str(SPEC_MULTISIG_ADDR_GOLDEN).unwrap(),
        "(2) MultiSig golden address belongs to the Blake2b spec domain"
    );
}

// ---------------------------------------------------------------------------
// (3) Domain tags survive serialization round-trips (legacy formats intact)
// ---------------------------------------------------------------------------
#[test]
fn domain_tag_round_trips_through_serialization() {
    for domain in [HashDomain::LegacyKeccak256, HashDomain::SpecBlake2b256] {
        let tagged = domain.digest(&[b"x1-domain-tag-round-trip"]);

        // BCS round-trip: both tag and bytes preserved.
        let bcs_bytes = bcs::to_bytes(&tagged).unwrap();
        let back_bcs: DomainTaggedDigest = bcs::from_bytes(&bcs_bytes).unwrap();
        assert_eq!(back_bcs, tagged);
        assert_eq!(back_bcs.domain(), domain);

        // serde_json round-trip: both tag and bytes preserved.
        let json = serde_json::to_string(&tagged).unwrap();
        assert!(json.contains("domain"), "(3) JSON must carry the domain field");
        let other_domain = match domain {
            HashDomain::LegacyKeccak256 => HashDomain::SpecBlake2b256,
            HashDomain::SpecBlake2b256 => HashDomain::LegacyKeccak256,
        };
        assert_ne!(
            json,
            serde_json::to_string(&other_domain.digest(&[b"x1-domain-tag-round-trip"])).unwrap(),
            "(3) the two domains must be distinguishable in JSON"
        );
        let back_json: DomainTaggedDigest = serde_json::from_str(&json).unwrap();
        assert_eq!(back_json, tagged);
        assert_eq!(back_json.domain(), domain);
    }

    // Legacy format intact: the BCS encoding of `MgoAddress` is still 32 raw bytes
    // (no new tag field).
    let addr = MgoAddress::from(&keys()[0].public());
    let addr_bcs = bcs::to_bytes(&addr).unwrap();
    assert_eq!(addr_bcs.len(), 32, "(3) legacy address serialization stays 32 bytes");
    assert_eq!(addr_bcs.as_slice(), addr.as_ref());
}

// ---------------------------------------------------------------------------
// (4) The two domains never contaminate each other
// ---------------------------------------------------------------------------
#[test]
fn dual_domains_do_not_cross_contaminate() {
    let input: &[u8] = b"x1-dual-domain";
    let legacy = HashDomain::LegacyKeccak256.digest(&[input]);
    let spec = HashDomain::SpecBlake2b256.digest(&[input]);

    // Same input, different domain -> different digest; a tag is only produced together
    // with a digest computed in that domain.
    assert_ne!(legacy.as_bytes(), spec.as_bytes(), "(4) the two domains never contaminate each other");
    assert_eq!(legacy.domain(), HashDomain::LegacyKeccak256);
    assert_eq!(spec.domain(), HashDomain::SpecBlake2b256);

    // Legacy domain == code domain `DefaultHash`; spec domain != `DefaultHash`.
    let mut legacy_hasher = DefaultHash::default();
    legacy_hasher.update(input);
    assert_eq!(legacy_hasher.finalize().digest, *legacy.as_bytes());
    let mut default_hasher = DefaultHash::default();
    default_hasher.update(input);
    assert_ne!(default_hasher.finalize().digest, *spec.as_bytes());

    // Domain tag strings are stable.
    assert_eq!(HashDomain::LegacyKeccak256.label(), "legacy-keccak256");
    assert_eq!(HashDomain::SpecBlake2b256.label(), "spec-blake2b-256");
    assert_eq!(DEFAULT_HASH_DOMAIN, HashDomain::LegacyKeccak256);

    // Round-tripping into existing types takes only bytes and never mixes domains.
    let restored = MgoAddress::from_bytes(legacy.into_bytes()).unwrap();
    assert_eq!(
        restored.to_inner(),
        *HashDomain::LegacyKeccak256.digest(&[input]).as_bytes()
    );
}

// ---------------------------------------------------------------------------
// (5) The twelve held-red assertions keep their original values (presence guard;
//     no value change, never turned green)
// ---------------------------------------------------------------------------
#[test]
fn held_red_golden_literals_preserved_verbatim() {
    let multisig_tests = include_str!("multisig_tests.rs");
    let object_rs = include_str!("../object.rs");
    let zklogin_test = include_str!("zk_login_authenticator_test.rs");
    let keytool_tests = include_str!("../../../mgo/src/unit_tests/keytool_tests.rs");

    // #1 multisig_new_hashed_signature (32B golden array of the intent-message digest)
    assert!(multisig_tests.contains("139, 154, 166, 246, 8, 240, 82, 222, 250, 76, 251, 120, 251, 183, 196, 193, 221, 35, 104,"), "#1 golden literal must be preserved verbatim");
    assert!(multisig_tests.contains("163, 77, 17, 102, 70, 39, 119, 168, 24, 30, 124, 91, 181,"), "#1 golden literal must be preserved verbatim");

    // #2 multisig_serde_test (Base64 golden of the 240B MultiSig serialization)
    assert!(multisig_tests.contains("\"AwIAvlJnUP0iJFZL+QTxkKC9FHZGwCa5I4TITHS/QDQ12q1sYW6SMt2Yp3PSNzsAay0Fp2MPVohqyyA02UtdQ2RNAQGH0eLk4ifl9h1I8Uc+4QlRYfJC21dUbP8aFaaRqiM/f32TKKg/4PSsGf9lFTGwKsHJYIMkDoqKwI8Xqr+3apQzAwADAFriILSy9l6XfBLt5hV5/1FwtsIsAGFow3tefGGvAYCDAQECHRUjB8a3Kw7QQYsOcM2A5/UpW42G9XItP1IT+9I5TzYCADtqJ7zOtqQtYqOo0CpvDXNlMhV3HeJDpjrASKGLWdopAwMA\""), "#2 golden literal must be preserved verbatim");

    // #3 multisig_zklogin_scenarios (zkLogin mixed multisig address)
    assert!(multisig_tests.contains("\"0xb9c0780a3943cde13a2409bf1a6f06ae60b0dff2b2f373260cf627aa4f43a588\""), "#3 golden literal must be preserved verbatim");

    // #4 test_derive_multisig_address (dual-ZkLogin multisig address)
    assert!(multisig_tests.contains("\"0x77a9fbf3c695d78dd83449a81a9e70aa79a77dbfd6fb72037bf09201c12052cd\""), "#4 golden literal must be preserved verbatim");

    // #5 test_multisig_address (MultiSig address)
    assert!(multisig_tests.contains("\"0xe35c69eb504de34afdbd9f307fb3ca152646c92d549fea00065d26fc422109ea\""), "#5 golden literal must be preserved verbatim");

    // #6 test_object_digest_and_serialized_format (ObjectDigest display)
    assert!(object_rs.contains("o#59tZq65HVqZjUyNtD7BCGLTD87N5cpayYwEFrtwR4aMz"), "#6 golden literal must be preserved verbatim");

    // #7 test_serde_zk_login_signature (Base64 golden of the 922B zkLogin authenticator)
    assert!(zklogin_test.contains("\"BQNNMTczMTgwODkxMjU5NTI0MjE3MzYzNDIyNjM3MTc5MzI3MTk0Mzc3MTc4NDQyODI0MTAxODc5NTc5ODQ3NTE5Mzk5NDI4OTgyNTEyNTBNMTEzNzM5NjY2NDU0NjkxMjI1ODIwNzQwODIyOTU5ODUzODgyNTg4NDA2ODE2MTgyNjg1OTM5NzY2OTczMjU4OTIyODA5MTU2ODEyMDcBMQMCTDU5Mzk4NzExNDczNDg4MzQ5OTczNjE3MjAxMjIyMzg5ODAxNzcxNTIzMDMyNzQzMTEwNDcyNDk5MDU5NDIzODQ5MTU3Njg2OTA4OTVMNDUzMzU2ODI3MTEzNDc4NTI3ODczMTIzNDU3MDM2MTQ4MjY1MTk5Njc0MDc5MTg4ODI4NTg2NDk2Njg4NDAzMjcxNzA0OTgxMTcwOAJNMTA1NjQzODcyODUwNzE1NTU0Njk3NTM5OTA2NjE0MTA4NDAxMTg2MzU5MjU0NjY1OTcwMzcwMTgwNTg3NzAwNDEzNDc1MTg0NjEzNjhNMTI1OTczMjM1NDcyNzc1NzkxNDQ2OTg0OTYzNzIyNDI2MTUzNjgwODU4MDEzMTMzNDMxNTU3MzU1MTEzMzAwMDM4ODQ3Njc5NTc4NTQCATEBMANNMTU3OTE1ODk0NzI1NTY4MjYyNjMyMzE2NDQ3Mjg4NzMzMzc2MjkwMTUyNjk5ODQ2OTk0MDQwNzM2MjM2MDMzNTI1Mzc2Nzg4MTMxNzFMNDU0Nzg2NjQ5OTI0ODg4MTQ0OTY3NjE2MTE1ODAyNDc0ODA2MDQ4NTM3MzI1MDAyOTQyMzkwNDExMzAxNzQyMjUzOTAzNzE2MjUyNwExMXdpYVhOeklqb2lhSFIwY0hNNkx5OXBaQzUwZDJsMFkyZ3VkSFl2YjJGMWRHZ3lJaXcCMmV5SmhiR2NpT2lKU1V6STFOaUlzSW5SNWNDSTZJa3BYVkNJc0ltdHBaQ0k2SWpFaWZRTTIwNzk0Nzg4NTU5NjIwNjY5NTk2MjA2NDU3MDIyOTY2MTc2OTg2Njg4NzI3ODc2MTI4MjIzNjI4MTEzOTE2MzgwOTI3NTAyNzM3OTExCgAAAAAAAABhAG6Bf8BLuaIEgvF8Lx2jVoRWKKRIlaLlEJxgvqwq5nDX+rvzJxYAUFd7KeQBd9upNx+CHpmINkfgj26jcHbbqAy5xu4WMO8+cRFEpkjbBruyKE9ydM++5T/87lA8waSSAA==\""), "#7 golden literal must be preserved verbatim");

    // #8 test_private_keys_import_export (3 derived private-key addresses)
    assert!(keytool_tests.contains("\"0x90f3e6d73b5730f16974f4df1d3441394ebae62186baf83608599f226455afa7\""), "#8 golden literal must be preserved verbatim");
    assert!(keytool_tests.contains("\"0xfd233cd9a5dd7e577f16fa523427c75fbc382af1583c39fdf1c6747d2ed807a3\""), "#8 golden literal must be preserved verbatim");
    assert!(keytool_tests.contains("\"0x81aaefa4a883e72e8b6ccd3bec307e25fe3d79b14e43b778695c55dcec42f4f0\""), "#8 golden literal must be preserved verbatim");

    // #9 test_mgo_operations_config (static keystore addresses)
    assert!(keytool_tests.contains("\"7d20dcdb2bca4f508ea9613994683eb4e76e9c4ed371169677c1be02aaf0b58e\""), "#9 golden literal must be preserved verbatim");
    assert!(keytool_tests.contains("\"160ef6ce4f395208a12119c5011bf8d8ceb760e3159307c819bd0197d154d384\""), "#9 golden literal must be preserved verbatim");

    // #10 test_mnemonics_ed25519 (mnemonic address)
    assert!(keytool_tests.contains("\"a2d14fad60c56049ecf75246a481934691214ce413e6a8ae2fe6834c173a6133\""), "#10 golden literal must be preserved verbatim");
    assert!(keytool_tests.contains("\"1ada6e6f3f3e4055096f606c746690f1108fcc2ca479055cc434a3e1d3f758aa\""), "#10 golden literal must be preserved verbatim");
    assert!(keytool_tests.contains("\"e69e896ca10f5a77732769803cc2b5707f0ab9d4407afb5e4b4464b89769af14\""), "#10 golden literal must be preserved verbatim");

    // #11 test_mnemonics_secp256k1 (mnemonic address)
    assert!(keytool_tests.contains("\"9e8f732575cc5386f8df3c784cd3ed1b53ce538da79926b2ad54dcc1197d2532\""), "#11 golden literal must be preserved verbatim");
    assert!(keytool_tests.contains("\"9fd5a804ed6b46d36949ff7434247f0fd594673973ece24aede6b86a7b5dae01\""), "#11 golden literal must be preserved verbatim");
    assert!(keytool_tests.contains("\"60287d7c38dee783c2ab1077216124011774be6b0764d62bd05f32c88979d5c5\""), "#11 golden literal must be preserved verbatim");

    // #12 test_mnemonics_secp256r1 (mnemonic address)
    assert!(keytool_tests.contains("\"0x4a822457f1970468d38dae8e63fb60eefdaa497d74d781f581ea2d137ec36f3a\""), "#12 golden literal must be preserved verbatim");
    assert!(keytool_tests.contains("\"0xcd43ecb9dd32249ff5748f5e4d51855b01c9b1b8bbe7f8638bb8ab4cb463b920\""), "#12 golden literal must be preserved verbatim");
    assert!(keytool_tests.contains("\"0x0d9047b7e7b698cc09c955ea97b0c68c2be7fb3aebeb59edcc84b1fb87e0f28e\""), "#12 golden literal must be preserved verbatim");

}

/// held-red stays red (**never turned green**): the current historical-domain computed
/// value differs from each golden (a cross-domain fact). If this guard fails, someone
/// changed the domain or turned held-red green, which the rules treat as a defect.
#[test]
fn held_red_assertions_stay_red_across_domains() {
    let msg_bytes = intent_msg_bytes();
    let legacy_intent = HashDomain::LegacyKeccak256.digest(&[&msg_bytes]).into_bytes();
    let spec_intent = HashDomain::SpecBlake2b256.digest(&[&msg_bytes]).into_bytes();
    assert_eq!(spec_intent, SPEC_INTENT_DIGEST_GOLDEN, "(5) golden original value preserved (spec domain)");
    assert_ne!(
        legacy_intent, SPEC_INTENT_DIGEST_GOLDEN,
        "(5) assertion #1 stays red (Keccak-domain value != golden) and must not go green"
    );

    let multisig_pk = multisig_fixture();
    let preimage = multisig_preimage(&multisig_pk);
    let legacy_addr = MgoAddress::from_bytes(
        HashDomain::LegacyKeccak256.digest(&[&preimage]).into_bytes(),
    )
    .unwrap();
    let spec_addr = MgoAddress::from_bytes(
        HashDomain::SpecBlake2b256.digest(&[&preimage]).into_bytes(),
    )
    .unwrap();
    assert_eq!(
        spec_addr,
        MgoAddress::from_str(SPEC_MULTISIG_ADDR_GOLDEN).unwrap(),
        "(5) golden original value preserved (spec-domain address)"
    );
    assert_ne!(
        legacy_addr,
        MgoAddress::from_str(SPEC_MULTISIG_ADDR_GOLDEN).unwrap(),
        "(5) assertion #5 stays red (Keccak-domain value != golden) and must not go green"
    );
}
