// Copyright (c) MangoNet Labs Ltd.
// SPDX-License-Identifier: Apache-2.0

//! Regression tests for the encrypted V1 key container and the `mgo keytool pq` verbs.
//!
//! The container wire layout is mirrored here through BCS structs on purpose: tests tamper
//! with authenticated bytes without widening `pq_keytool::codec` visibility, and
//! `mirror_layout_matches_the_codec_container` pins the mirror to the real codec output.

use super::*;
use crate::{keytool::KeyToolCommand, mgo_commands::MgoCommand};
use clap::Parser;
use serde::{Deserialize, Serialize};
use std::{
    fs,
    os::unix::fs::{symlink, MetadataExt, PermissionsExt},
};

const PASSWORD: &[u8] = b"correct horse battery staple";
const BACKUP_PASSWORD: &[u8] = b"another independent backup password";

// Wire-layout mirrors of the private codec items, pinned by the layout test below.
const MIRROR_MAGIC: [u8; 8] = *b"MGOPQKEY";
const MIRROR_PROFILE: u8 = 1;
const MIRROR_LOG_N: u8 = 15;
const MIRROR_R: u32 = 8;
const MIRROR_P: u32 = 1;
const MIRROR_CIPHERTEXT_BYTES: usize = 48;

#[derive(Serialize, Deserialize)]
struct MirrorHeader {
    magic: [u8; 8],
    version: u8,
    profile: u8,
    log_n: u8,
    r: u32,
    p: u32,
    salt: [u8; 16],
    nonce: [u8; 12],
    address: [u8; 32],
}

#[derive(Serialize, Deserialize)]
struct MirrorContainer {
    header: MirrorHeader,
    ciphertext: Vec<u8>,
}

fn private_file(path: &Path, bytes: &[u8]) {
    fs::write(path, bytes).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
}

fn private_directory() -> tempfile::TempDir {
    let directory = tempfile::tempdir().unwrap();
    fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700)).unwrap();
    directory
}

fn seed_address(seed: &[u8; 32]) -> MgoAddress {
    Mldsa65V1KeyPair::from_seed(seed).address()
}

/// Encode a container for the seed's own address with deterministic test salt and nonce.
fn encode(seed: &[u8; 32], password: &[u8]) -> Vec<u8> {
    encode_as(seed, password, seed_address(seed).to_inner())
}

/// Encode a container whose header carries `address` (possibly not the seed's address).
fn encode_as(seed: &[u8; 32], password: &[u8], address: [u8; 32]) -> Vec<u8> {
    codec::encode(seed, password, address, [3; 16], [4; 12])
        .unwrap()
        .to_vec()
}

fn decode(
    bytes: &[u8],
    password: &[u8],
    expected: Option<MgoAddress>,
) -> Result<codec::DecodedSeed> {
    codec::decode(bytes, password, expected.map(MgoAddress::to_inner))
}

fn mirror(bytes: &[u8]) -> MirrorContainer {
    bcs::from_bytes(bytes).unwrap()
}

fn remirror(container: &MirrorContainer) -> Vec<u8> {
    bcs::to_bytes(container).unwrap()
}

#[test]
fn mirror_layout_matches_the_codec_container() {
    let seed = [29_u8; 32];
    let address = seed_address(&seed);
    let encoded = encode(&seed, PASSWORD);
    let container = mirror(&encoded);
    assert_eq!(container.header.magic, MIRROR_MAGIC);
    assert_eq!(container.header.version, CONTAINER_VERSION);
    assert_eq!(container.header.profile, MIRROR_PROFILE);
    assert_eq!(container.header.log_n, MIRROR_LOG_N);
    assert_eq!(container.header.r, MIRROR_R);
    assert_eq!(container.header.p, MIRROR_P);
    assert_eq!(container.header.salt, [3; 16]);
    assert_eq!(container.header.nonce, [4; 12]);
    assert_eq!(container.header.address, address.to_inner());
    assert_eq!(container.ciphertext.len(), MIRROR_CIPHERTEXT_BYTES);
    assert_eq!(remirror(&container), encoded);
}

#[test]
fn encrypted_container_authenticates_password_ciphertext_and_header() {
    let seed = [29_u8; 32];
    let address = seed_address(&seed);
    let encoded = encode(&seed, PASSWORD);
    let opened = decode(&encoded, PASSWORD, Some(address)).unwrap();
    assert_eq!(*opened.seed, seed);
    assert_eq!(opened.address, address.to_inner());
    assert!(decode(&encoded, b"a different wrong password", Some(address)).is_err());

    let mut changed = mirror(&encoded);
    changed.ciphertext[0] ^= 1;
    assert!(decode(&remirror(&changed), PASSWORD, Some(address)).is_err());

    // The header is authenticated as additional data: tampering fails even without an
    // address expectation, and a tampered address can never match the decrypted seed.
    let mut tampered = mirror(&encoded);
    tampered.header.address = MgoAddress::random_for_testing_only().to_inner();
    assert!(decode(&remirror(&tampered), PASSWORD, None).is_err());
}

#[test]
fn address_binding_refuses_wrong_expectations_and_requires_the_bound_verb_flag() {
    let seed = [31_u8; 32];
    let address = seed_address(&seed);
    let encoded = encode(&seed, PASSWORD);
    // Correct expectation passes; a wrong expectation is refused before decryption.
    assert!(decode(&encoded, PASSWORD, Some(address)).is_ok());
    assert!(decode(&encoded, PASSWORD, Some(MgoAddress::random_for_testing_only())).is_err());

    // Every mutating or signing verb carries a non-optional expected address, so a missing
    // `--expected-address` is rejected at argument parsing and never reaches the codec.
    let address_text = address.to_string();
    let genesis_text = CheckpointDigest::new([7; 32]).to_string();
    let without = [
        vec![
            "mgo",
            "keytool",
            "pq",
            "backup",
            "--key-file",
            "account.pq",
            "--password-file",
            "password",
            "--out",
            "backup.pq",
            "--backup-password-file",
            "backup-password",
        ],
        vec![
            "mgo",
            "keytool",
            "pq",
            "restore",
            "--backup-file",
            "backup.pq",
            "--backup-password-file",
            "backup-password",
            "--out",
            "restored.pq",
            "--password-file",
            "password",
        ],
        vec![
            "mgo",
            "keytool",
            "pq",
            "sign",
            "--key-file",
            "account.pq",
            "--password-file",
            "password",
            "--genesis",
            &genesis_text,
            "--tx-bytes",
            "AA==",
        ],
    ];
    for argv in without {
        assert!(MgoCommand::try_parse_from(&argv).is_err());
        let bound = [&argv[..6], &["--expected-address", &address_text], &argv[6..]].concat();
        assert!(
            MgoCommand::try_parse_from(&bound).is_ok(),
            "expected-address must be accepted for {argv:?}"
        );
    }
}

#[test]
fn container_rejects_versions_profiles_costs_sizes_and_unexpected_address() {
    let seed = [7_u8; 32];
    let encoded = encode(&seed, PASSWORD);
    let invalid = |container: &MirrorContainer| {
        decode(&remirror(container), PASSWORD, None).is_err()
    };

    let mut changed = mirror(&encoded);
    changed.header.magic = *b"BROKEN!!";
    assert!(invalid(&changed));
    let mut changed = mirror(&encoded);
    changed.header.version = CONTAINER_VERSION + 1;
    assert!(invalid(&changed));
    let mut changed = mirror(&encoded);
    changed.header.profile = MIRROR_PROFILE + 1;
    assert!(invalid(&changed));
    for (log_n, r, p) in [
        (MIRROR_LOG_N + 1, MIRROR_R, MIRROR_P),
        (MIRROR_LOG_N, MIRROR_R * 2, MIRROR_P),
        (MIRROR_LOG_N, MIRROR_R, MIRROR_P * 2),
        (14, 8, 1),
    ] {
        let mut changed = mirror(&encoded);
        changed.header.log_n = log_n;
        changed.header.r = r;
        changed.header.p = p;
        assert!(invalid(&changed));
    }

    let mut short = mirror(&encoded);
    short.ciphertext.pop();
    assert!(invalid(&short));
    let mut long = mirror(&encoded);
    long.ciphertext.push(0);
    assert!(invalid(&long));

    // A caller expectation that differs from the authenticated header address is refused.
    assert!(decode(&encoded, PASSWORD, Some(MgoAddress::random_for_testing_only())).is_err());
    assert!(decode(&vec![0; MAX_CONTAINER_BYTES + 1], PASSWORD, None).is_err());
    assert!(decode(&[0; 16], PASSWORD, None).is_err());
}

#[test]
fn load_rejects_a_container_whose_address_does_not_match_its_seed() {
    let directory = private_directory();
    let password = directory.path().join("password");
    private_file(&password, PASSWORD);
    let seed = [11_u8; 32];
    let address = seed_address(&seed);
    let mismatched = directory.path().join("mismatched.pq");
    private_file(
        &mismatched,
        &encode_as(&seed, PASSWORD, MgoAddress::random_for_testing_only().to_inner()),
    );
    // The container authenticates, but its header address cannot match the decrypted seed.
    let error = super::load(&mismatched, &read_password(&password).unwrap(), None).unwrap_err();
    assert!(error.to_string().contains("address mismatch"));
    assert!(
        super::load(&mismatched, &read_password(&password).unwrap(), Some(address)).is_err(),
        "the expected address is checked against the header before decryption"
    );

    // The honest container loads with its own address only.
    let honest = directory.path().join("honest.pq");
    private_file(&honest, &encode(&seed, PASSWORD));
    assert!(super::load(&honest, &read_password(&password).unwrap(), Some(address)).is_ok());
    assert!(
        super::load(&honest, &read_password(&password).unwrap(), Some(MgoAddress::random_for_testing_only()))
            .is_err()
    );
}

#[test]
fn reloading_the_container_after_a_restart_reports_the_same_address() {
    let directory = private_directory();
    let key = directory.path().join("account.pq");
    let password = directory.path().join("password");
    private_file(&password, PASSWORD);
    let generated = PqKeyToolCommand::Generate {
        out: key.clone(),
        password_file: password.clone(),
    }
    .execute()
    .unwrap();
    // Independent later executions only see the file: same address and public key.
    for _ in 0..2 {
        let inspected = PqKeyToolCommand::Inspect {
            key_file: key.clone(),
            password_file: password.clone(),
        }
        .execute()
        .unwrap();
        assert_eq!(inspected, generated);
    }
}

#[test]
fn backup_restore_preserves_expected_identity_with_fresh_encryption() {
    let directory = private_directory();
    let key = directory.path().join("account.pq");
    let backup = directory.path().join("backup.pq");
    let restored = directory.path().join("restored.pq");
    let password = directory.path().join("password");
    let backup_password = directory.path().join("backup-password");
    private_file(&password, PASSWORD);
    private_file(&backup_password, BACKUP_PASSWORD);
    let generated = PqKeyToolCommand::Generate {
        out: key.clone(),
        password_file: password.clone(),
    }
    .execute()
    .unwrap();
    let expected: MgoAddress = serde_json::from_value(generated["address"].clone()).unwrap();
    let backed_up = PqKeyToolCommand::Backup {
        key_file: key.clone(),
        password_file: password.clone(),
        expected_address: expected,
        out: backup.clone(),
        backup_password_file: backup_password.clone(),
    }
    .execute()
    .unwrap();
    let recovered = PqKeyToolCommand::Restore {
        backup_file: backup.clone(),
        backup_password_file: backup_password.clone(),
        expected_address: expected,
        out: restored.clone(),
        password_file: password.clone(),
    }
    .execute()
    .unwrap();
    assert_eq!(generated, backed_up);
    assert_eq!(generated, recovered);
    assert_ne!(fs::read(&key).unwrap(), fs::read(&backup).unwrap());
    assert_ne!(fs::read(&key).unwrap(), fs::read(&restored).unwrap());
    assert_eq!(fs::read(&backup).unwrap().len(), fs::read(&restored).unwrap().len());
    assert_eq!(
        fs::metadata(&restored).unwrap().permissions().mode() & 0o777,
        0o600
    );

    // Password rotation: each copy authenticates only under its own password.
    let restored_bytes = fs::read(&restored).unwrap();
    assert!(decode(&restored_bytes, PASSWORD, Some(expected)).is_ok());
    assert!(decode(&restored_bytes, BACKUP_PASSWORD, Some(expected)).is_err());
    let key_bytes = fs::read(&key).unwrap();
    assert!(decode(&key_bytes, PASSWORD, Some(expected)).is_ok());
    assert!(decode(&key_bytes, BACKUP_PASSWORD, Some(expected)).is_err());

    let inspected = PqKeyToolCommand::Inspect {
        key_file: restored,
        password_file: password.clone(),
    }
    .execute()
    .unwrap();
    assert_eq!(inspected, generated);

    // Wrong expected address or wrong password never publishes a destination file.
    let refused = directory.path().join("unexpected.pq");
    assert!(PqKeyToolCommand::Backup {
        key_file: key.clone(),
        password_file: password.clone(),
        expected_address: MgoAddress::random_for_testing_only(),
        out: refused.clone(),
        backup_password_file: backup_password.clone(),
    }
    .execute()
    .is_err());
    assert!(!refused.exists());
    let refused_restore = directory.path().join("unexpected-restore.pq");
    assert!(PqKeyToolCommand::Restore {
        backup_file: backup.clone(),
        backup_password_file: backup_password.clone(),
        expected_address: MgoAddress::random_for_testing_only(),
        out: refused_restore.clone(),
        password_file: password.clone(),
    }
    .execute()
    .is_err());
    assert!(!refused_restore.exists());
    let refused_password = directory.path().join("wrong-password.pq");
    assert!(PqKeyToolCommand::Restore {
        backup_file: backup,
        backup_password_file: password.clone(),
        expected_address: expected,
        out: refused_password.clone(),
        password_file: password.clone(),
    }
    .execute()
    .is_err());
    assert!(!refused_password.exists());

    // Successful CLI responses publish public identity only.
    assert!(generated.get("seed").is_none() && generated.get("private_key").is_none());
    assert_eq!(generated["profile"], "mldsa65-v1");
    assert_eq!(generated["container_version"], CONTAINER_VERSION);
}

#[test]
fn offline_signing_binds_the_address_and_the_full_genesis() {
    use mgo_types::base_types::random_object_ref;
    use mgo_types::transaction::TransactionData;

    let directory = private_directory();
    let key = directory.path().join("account.pq");
    let password = directory.path().join("password");
    private_file(&password, PASSWORD);
    let generated = PqKeyToolCommand::Generate {
        out: key.clone(),
        password_file: password.clone(),
    }
    .execute()
    .unwrap();
    let address: MgoAddress = serde_json::from_value(generated["address"].clone()).unwrap();
    let data = TransactionData::new_transfer_mgo(
        MgoAddress::random_for_testing_only(),
        address,
        Some(1_000_000),
        random_object_ref(),
        100_000_000,
        1000,
    );
    let tx_bytes = Base64::encode(bcs::to_bytes(&data).unwrap());
    let genesis = CheckpointDigest::new([7; 32]);
    let signed = PqKeyToolCommand::Sign {
        key_file: key.clone(),
        password_file: password.clone(),
        expected_address: address,
        genesis,
        tx_bytes: tx_bytes.clone(),
    }
    .execute()
    .unwrap();
    assert_eq!(signed["address"], generated["address"]);
    assert_eq!(signed["profile"], "mldsa65-v1");
    let signature = signed["signature"].as_str().unwrap();
    let verified = mgo_sdk::mldsa65::assemble_transaction(genesis, data.clone(), signature).unwrap();
    assert!(verified.tx_signatures().len() == 1);

    // The detached signature is bound to the full genesis digest.
    assert!(mgo_sdk::mldsa65::assemble_transaction(
        CheckpointDigest::new([8; 32]),
        data.clone(),
        signature
    )
    .is_err());
    // Signing for a foreign account address is refused.
    assert!(PqKeyToolCommand::Sign {
        key_file: key,
        password_file: password,
        expected_address: MgoAddress::random_for_testing_only(),
        genesis,
        tx_bytes,
    }
    .execute()
    .is_err());
}

#[test]
fn private_inputs_reject_links_permissions_and_oversize_and_normalize_one_line_end() {
    let directory = private_directory();
    let file = directory.path().join("password");
    let link = directory.path().join("password-link");
    private_file(&file, b"correct horse battery staple\r\n");
    assert_eq!(&*read_password(&file).unwrap(), PASSWORD);
    symlink(&file, &link).unwrap();
    assert!(read_password(&link).is_err());
    fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(read_password(&file).is_err());
    private_file(&file, b"short");
    assert!(read_password(&file).is_err());
    private_file(&file, &vec![b'x'; MAX_PASSWORD_BYTES + 3]);
    assert!(read_password(&file).is_err());
    assert!(read_private(directory.path(), MAX_PASSWORD_BYTES).is_err());
}

#[test]
fn atomic_publish_never_replaces_files_or_links_and_removes_temporary_names() {
    let directory = private_directory();
    let target = directory.path().join("account.pq");
    write_private_atomic(&target, b"first encrypted payload").unwrap();
    let original_inode = fs::metadata(&target).unwrap().ino();
    assert!(write_private_atomic(&target, b"replacement").is_err());
    assert_eq!(fs::read(&target).unwrap(), b"first encrypted payload");
    assert_eq!(fs::metadata(&target).unwrap().ino(), original_inode);
    let link = directory.path().join("symlink.pq");
    symlink(&target, &link).unwrap();
    assert!(write_private_atomic(&link, b"replacement").is_err());
    assert_eq!(fs::read(&target).unwrap(), b"first encrypted payload");
    assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 2);
    fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o755)).unwrap();
    assert!(
        write_private_atomic(&directory.path().join("public-directory.pq"), b"payload").is_err()
    );
}

#[tokio::test]
async fn pq_dispatch_bypasses_the_classical_keystore_and_retains_existing_commands() {
    let directory = private_directory();
    let password = directory.path().join("password");
    let output = directory.path().join("account.pq");
    let untouched_keystore = directory.path().join("absent-parent/classical.keystore");
    private_file(&password, PASSWORD);
    MgoCommand::KeyTool {
        keystore_path: Some(untouched_keystore.clone()),
        json: true,
        cmd: KeyToolCommand::Pq {
            cmd: PqKeyToolCommand::Generate {
                out: output.clone(),
                password_file: password,
            },
        },
    }
    .execute()
    .await
    .unwrap();
    assert!(output.is_file());
    assert!(!untouched_keystore.parent().unwrap().exists());
    assert!(MgoCommand::try_parse_from(["mgo", "keytool", "list"]).is_ok());
    assert!(
        MgoCommand::try_parse_from(["mgo", "mldsa65-poc", "keygen", "--out", "unused.seed"]).is_ok()
    );
    assert!(MgoCommand::try_parse_from([
        "mgo",
        "keytool",
        "pq",
        "generate",
        "--out",
        "account.pq",
        "--password",
        "must-never-be-an-argument"
    ])
    .is_err());
}
