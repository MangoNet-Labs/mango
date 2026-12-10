// S2 slot — legacy wallet address compatibility tests (PR-1 task 2).
//
// Scope: synthetic mnemonics / synthetic backups ONLY (red line R2). No real
// key material appears in this file. Every phrase below is a published BIP-39
// test vector or an in-repo public test phrase, mirroring the synthetic set
// registered in BASELINE-VECTORS.md (run windows-x13-20261208T070455Z).
//
// Hash-domain labels follow the X1 ruling 1A (dual domains + domain tags):
//   * legacy compatibility domain  = Keccak-256   (real old-wallet artifacts)
//   * spec / TS SDK golden domain  = Blake2b-256  (golden literals in tests)
// These tests only observe and label the two domains; they never rewrite any
// golden literal and never touch the 12 held-red assertions.

use bip32::DerivationPath;
use fastcrypto::hash::{Blake2b256, HashFunction, Keccak256};
use mgo_keys::key_derive::derive_key_pair_from_path;
use mgo_keys::keypair_file::{read_keypair_from_file, write_keypair_to_file};
use mgo_keys::keystore::{AccountKeystore, FileBasedKeystore, InMemKeystore, Keystore};
use mgo_types::base_types::MgoAddress;
use mgo_types::crypto::{MgoKeyPair, MgoSignature, SignatureScheme};
use shared_crypto::intent::{Intent, IntentMessage};
use std::path::PathBuf;
use std::str::FromStr;

// ---------------------------------------------------------------------------
// Synthetic key material (R2: published test vectors, no real wallets).
// ---------------------------------------------------------------------------

/// M1 — BIP-39 all-zero-entropy standard test vector.
const M1: &str = "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";
/// M2 — BIP-39 standard test vector (entropy 0x7f…).
const M2: &str = "legal winner thank year wave sausage worth useful legal winner thank yellow";
/// M3 — in-repo public test phrase (keytool_tests.rs, TS SDK test vector).
const M3: &str = "film crazy soon outside stand loop subway crumble thrive popular green nuclear struggle pistol arm wife phrase warfare march wheat nephew ask sunny firm";

// ---------------------------------------------------------------------------
// Expected addresses — legacy compatibility domain (Keccak-256).
// Recorded values: BASELINE-VECTORS.md §8 (historical run windows-x13-20261208T070455Z,
// produced by a real wallet build). Byte-identity against these values is the
// "same address, byte for byte" acceptance criterion.
// ---------------------------------------------------------------------------

struct Vector {
    label: &'static str,
    phrase: &'static str,
    scheme: SignatureScheme,
    path: &'static str,
    /// Legacy (Keccak-256) domain address, recorded baseline.
    legacy_addr: &'static str,
}

const DOMAIN_A_VECTORS: &[Vector] = &[
    Vector { label: "mnemonic-ed25519-1", phrase: M1, scheme: SignatureScheme::ED25519, path: "m/44'/938'/0'/0'/0'", legacy_addr: "0xd726ecaa9519a2a768e7b9de7a8b2f8bf932a93b7164d528eff3bb9564e9e6ff" },
    Vector { label: "mnemonic-ed25519-2", phrase: M2, scheme: SignatureScheme::ED25519, path: "m/44'/938'/0'/0'/0'", legacy_addr: "0x99605a58fafe9806988e2685e2086546d02d1ae4abc5e09068d4ae0c80c45c57" },
    Vector { label: "mnemonic-ed25519-3", phrase: M3, scheme: SignatureScheme::ED25519, path: "m/44'/938'/0'/0'/0'", legacy_addr: "0xe6cccfecea0c1fbdaf1d8a1295a816f3e86f92846125f184b86d96391b43a107" },
    Vector { label: "mnemonic-secp256k1-4", phrase: M1, scheme: SignatureScheme::Secp256k1, path: "m/54'/938'/0'/0/0", legacy_addr: "0xb3bcf209ecd37543b308631aae1064a0cb19b7b96e2e288a2e139e06f7b7a3e0" },
    Vector { label: "mnemonic-secp256k1-5", phrase: M2, scheme: SignatureScheme::Secp256k1, path: "m/54'/938'/0'/0/0", legacy_addr: "0x0f999ae5ae5c3201a1f7bd8ed9fbe966d2d432c09747c7d421214e11d7366c12" },
    Vector { label: "mnemonic-secp256k1-6", phrase: M3, scheme: SignatureScheme::Secp256k1, path: "m/54'/938'/0'/0/0", legacy_addr: "0x3472ddfdfe91b1156e748aa38f14d65823f7db9dace4c2d3d3ccbbb6836ecc94" },
    Vector { label: "mnemonic-secp256r1-7", phrase: M1, scheme: SignatureScheme::Secp256r1, path: "m/74'/938'/0'/0/0", legacy_addr: "0xf813192b6f3a3c7a11ea461d4b2930e1193136606976044ccc7b1a4d5f4b987a" },
    Vector { label: "mnemonic-secp256r1-8", phrase: M2, scheme: SignatureScheme::Secp256r1, path: "m/74'/938'/0'/0/0", legacy_addr: "0x19608d420c141af73182f91c860ca31ec39df0398de20485c9cafbbd5f42b8e3" },
    Vector { label: "mnemonic-secp256r1-9", phrase: M3, scheme: SignatureScheme::Secp256r1, path: "m/74'/938'/0'/0/0", legacy_addr: "0x5e7d12cce72fffed8511c25a5b84676cc07f2b2b64339122734882a1f2aba573" },
    Vector { label: "mnemonic-index-1", phrase: M1, scheme: SignatureScheme::ED25519, path: "m/44'/938'/0'/0'/1'", legacy_addr: "0xbdc6395ff2586f145a5b58235a1c44f8d73765ea27b37775f447885469a100be" },
    Vector { label: "mnemonic-index-2", phrase: M1, scheme: SignatureScheme::ED25519, path: "m/44'/938'/0'/0'/2'", legacy_addr: "0x10d60b158a16930e083ea445d129898c167f31592e0cb544705e0eb4f27ccf2f" },
];

// ---------------------------------------------------------------------------
// Spec / TS SDK golden domain (Blake2b-256) attribution probes.
//
// These rows pin the PUBLIC fixture key material of the held-red keytool
// goldens (#8 / #10) as public-key constants (no private material) and
// empirically classify which hash domain reproduces each golden literal.
// Golden literals are referenced read-only; nothing here rewrites them and no
// held-red assertion is touched. Attribution basis:
//   * x1repro case C/E (Blake2b-256 match) and
//   * S2 independent pure-Python recomputation (s2-logs/domain-attribution-analysis.log).
// ---------------------------------------------------------------------------

struct SpecGoldenProbe {
    label: &'static str,
    /// Public key of the fixture key material (hex, 32-byte Ed25519).
    pk_hex: &'static str,
    /// Spec (Blake2b-256) domain golden address literal (verbatim, held-red).
    spec_golden: &'static str,
    /// What Keccak-256 (legacy domain) yields for the same fixture key.
    legacy_value: &'static str,
}

const SPEC_GOLDEN_PROBES: &[SpecGoldenProbe] = &[
    SpecGoldenProbe {
        label: "held-red-8-row1 (keytool_tests.rs private-key import family)",
        pk_hex: "954c8803bca9b59671ddb1912ef360ef7e717682b99a844638d0d2445aff6da5",
        spec_golden: "0x90f3e6d73b5730f16974f4df1d3441394ebae62186baf83608599f226455afa7",
        legacy_value: "0xa5e89746faca93d71c40e5c50e11f1cdef7860177adb4928e44124c69fd2780f",
    },
    SpecGoldenProbe {
        label: "held-red-10-row1 (keytool_tests.rs mnemonic ed25519 family)",
        pk_hex: "22647feeef363060bd4205a1671a15f10a1236765918b1b5f638d82f33cfc469",
        spec_golden: "0xa2d14fad60c56049ecf75246a481934691214ce413e6a8ae2fe6834c173a6133",
        legacy_value: "0xddef9463d4ce50080b112387b89805f46f153b915a82c07e1c811dbc8712f6e9",
    },
    SpecGoldenProbe {
        label: "held-red-10-row2",
        pk_hex: "bc6ea1127918348a5d9966bf59a2e2bddd455819311be1df8579325a0b3db8fe",
        spec_golden: "0x1ada6e6f3f3e4055096f606c746690f1108fcc2ca479055cc434a3e1d3f758aa",
        legacy_value: "0x4339df25f903f2941e1d7ffb7a4edbbe2e431a1bf7543fb787c609d09face81a",
    },
    SpecGoldenProbe {
        label: "held-red-10-row3",
        pk_hex: "6ab133785ed4bbdd233f849df8eaf5edcf80f6462f889a4211001b12dd051db5",
        spec_golden: "0xe69e896ca10f5a77732769803cc2b5707f0ab9d4407afb5e4b4464b89769af14",
        legacy_value: "0xa88dd42c85be4b6b6f501773f0b7e5562998056bc957f24fd8084902b48443ca",
    },
];

/// MNEMONIC_FIXTURE_ROWS: the mnemonic family's fixture key material was
/// independently shown to come from SLIP-0010 at coin_type 784 (TS SDK default),
/// while this repository derives at coin_type 938 — recorded for attribution,
/// asserted here only as divergence of the two derivation provenances.
const FIXTURE_PROVENANCE_NOTE: &str =
    "fixture key = SLIP-0010 m/44'/784'/0'/0'/0' of the phrase; repository derivation = coin_type 938";

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn derive(phrase: &str, scheme: &SignatureScheme, path: &str) -> (MgoAddress, MgoKeyPair) {
    let seed = bip39_seed(phrase);
    let dp = DerivationPath::from_str(path).expect("valid derivation path");
    derive_key_pair_from_path(seed.as_bytes(), Some(dp), scheme).expect("derive")
}

fn bip39_seed(phrase: &str) -> bip39::Seed {
    let mnemonic =
        bip39::Mnemonic::from_phrase(phrase, bip39::Language::English).expect("valid mnemonic");
    bip39::Seed::new(&mnemonic, "")
}

fn addr_from_str(s: &str) -> MgoAddress {
    MgoAddress::from_str(s).expect("valid address literal")
}

/// domain-tag probe: hash(flag || pubkey) under one of the two X1 domains.
fn hash_domain_address(fast: &dyn Fn(&[u8]) -> [u8; 32], pk_flag: u8, pk_bytes: &[u8]) -> MgoAddress {
    let mut preimage = Vec::with_capacity(1 + pk_bytes.len());
    preimage.push(pk_flag);
    preimage.extend_from_slice(pk_bytes);
    MgoAddress::from_bytes(fast(&preimage)).expect("32-byte digest")
}

fn hex_to_bytes(h: &str) -> Vec<u8> {
    (0..h.len() / 2)
        .map(|i| u8::from_str_radix(&h[2 * i..2 * i + 2], 16).expect("hex"))
        .collect()
}

fn hex_of(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{:02x}", b)).collect()
}

fn keccak32(data: &[u8]) -> [u8; 32] {
    let mut h = Keccak256::default();
    h.update(data);
    h.finalize().digest
}

fn blake2b32(data: &[u8]) -> [u8; 32] {
    let mut h = Blake2b256::default();
    h.update(data);
    h.finalize().digest
}

// ---------------------------------------------------------------------------
// T1 — synthetic old mnemonic -> same address, byte for byte (both derivation
// entry points agree and match the recorded legacy-domain baseline).
// ---------------------------------------------------------------------------

#[test]
fn s2_synthetic_mnemonic_addresses_match_legacy_baseline_byte_for_byte() {
    for v in DOMAIN_A_VECTORS {
        let expected = addr_from_str(v.legacy_addr);

        // Entry point 1: raw derivation helper.
        let (addr_a, kp) = derive(v.phrase, &v.scheme, v.path);

        // Entry point 2: keystore mnemonic import (wallet import path).
        let mut keystore = Keystore::from(InMemKeystore::new_insecure_for_tests(0));
        let addr_b = keystore
            .import_from_mnemonic(
                v.phrase,
                v.scheme.clone(),
                Some(DerivationPath::from_str(v.path).unwrap()),
            )
            .expect("import_from_mnemonic");

        // Byte-for-byte identity across both entries and the recorded baseline.
        assert_eq!(addr_a.to_vec(), expected.to_vec(), "byte mismatch (derive) {}", v.label);
        assert_eq!(addr_b.to_vec(), expected.to_vec(), "byte mismatch (import) {}", v.label);
        assert_eq!(
            addr_a.to_vec(),
            MgoAddress::from(&kp.public()).to_vec(),
            "keypair->address mismatch {}",
            v.label
        );
        assert!(keystore.addresses().contains(&addr_b), "keystore lost address {}", v.label);

        // Evidence line for the independent pure-Python cross-check.
        let pk = kp.public();
        println!(
            "S2DBG {} scheme={:?} flag={} pk={} addr={}",
            v.label,
            v.scheme,
            pk.flag(),
            hex_of(pk.as_ref()),
            addr_a
        );
    }
}

// ---------------------------------------------------------------------------
// T1 domain labels (X1=1A): the derived address lives in the legacy
// Keccak-256 domain; the spec/TS-SDK golden literals live in the Blake2b-256
// domain; the two never coincide.
// ---------------------------------------------------------------------------

#[test]
fn s2_address_domain_labels_keccak_legacy_vs_blake2b_spec() {
    // (a) Every legacy-baseline vector: address == Keccak256(flag||pk) and
    //     != Blake2b256(flag||pk).
    for v in DOMAIN_A_VECTORS {
        let (addr, kp) = derive(v.phrase, &v.scheme, v.path);
        let pk = kp.public();
        let via_keccak = hash_domain_address(&keccak32, pk.flag(), pk.as_ref());
        let via_blake = hash_domain_address(&blake2b32, pk.flag(), pk.as_ref());
        assert_eq!(via_keccak.to_vec(), addr.to_vec(), "legacy domain mismatch {}", v.label);
        assert_ne!(via_blake.to_vec(), addr.to_vec(), "unexpected spec-domain hit {}", v.label);
    }

    // (b) Spec golden literals: reproduce them under Blake2b-256 over the
    //     fixture PUBLIC key material only — labeling each golden's domain
    //     without rewriting any literal and without touching held-red tests.
    for g in SPEC_GOLDEN_PROBES {
        let pk_bytes = hex_to_bytes(g.pk_hex);
        let mut preimage = Vec::with_capacity(33);
        preimage.push(0u8); // Ed25519 flag
        preimage.extend_from_slice(&pk_bytes);

        let spec_expected = addr_from_str(g.spec_golden);
        let legacy_expected = addr_from_str(g.legacy_value);
        let via_blake = MgoAddress::from_bytes(blake2b32(&preimage)).unwrap();
        let via_keccak = MgoAddress::from_bytes(keccak32(&preimage)).unwrap();

        // Golden belongs to the spec/Blake2b-256 domain (exact byte match).
        assert_eq!(via_blake.to_vec(), spec_expected.to_vec(), "golden domain mismatch {}", g.label);
        // The same fixture key in the legacy/Keccak-256 domain is a different
        // address (this is the value the current derivation code produces).
        assert_eq!(via_keccak.to_vec(), legacy_expected.to_vec(), "legacy domain mismatch {}", g.label);
        // The two domains diverge (dual-domain coexistence, no cross-writes).
        assert_ne!(legacy_expected.to_vec(), spec_expected.to_vec(), "domains must diverge {}", g.label);
        println!(
            "S2DBG-DOMAIN {} spec_golden={} legacy_value={} note={}",
            g.label, g.spec_golden, g.legacy_value, FIXTURE_PROVENANCE_NOTE
        );
    }
}

// ---------------------------------------------------------------------------
// T2 — synthetic old backup -> import -> same address / ownership.
// Three historical backup/export formats are covered:
//   (1) keystore file (JSON list of Base64 flag||privkey),
//   (2) keypair file (Base64 flag||privkey),
//   (3) Bech32 private-key string (mgoprivkey1...).
// Balance is address-scoped state: byte-identical address import implies the
// same balance/ownership surface; on-chain balance and object-ownership
// command paths are exercised separately in crates/mgo/tests/cli_tests.rs
// (test_gas_command / test_objects_command) at this same commit.
// ---------------------------------------------------------------------------

#[test]
fn s2_synthetic_backup_import_restores_address_and_ownership() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (addr, kp) = derive(M1, &SignatureScheme::ED25519, "m/44'/938'/0'/0'/0'");

    // --- produce a synthetic "old wallet" backup in each historical format ---
    // (2) keypair file (Base64 flag||privkey) — written first (borrow only).
    let keypair_path: PathBuf = dir.path().join("mgo.keypair");
    write_keypair_to_file(&kp, &keypair_path).unwrap();

    // (3) Bech32 private-key string — also borrow only.
    let bech32 = kp.encode().expect("bech32 encode");

    // (1) keystore file — consumes the keypair.
    let keystore_path: PathBuf = dir.path().join("mgo.keystore");
    let mut old_wallet = Keystore::File(FileBasedKeystore::new(&keystore_path).unwrap());
    old_wallet.add_key(None, kp).unwrap();
    if let Keystore::File(ks) = &old_wallet {
        ks.save().unwrap();
    }
    assert!(keystore_path.exists(), "backup keystore file written");

    // --- restore/import into fresh wallets, one per format ---
    // (1) keystore file import
    let restored = Keystore::File(FileBasedKeystore::new(&keystore_path).unwrap());
    let addrs1 = restored.addresses();
    assert_eq!(addrs1.len(), 1);
    assert_eq!(addrs1[0].to_vec(), addr.to_vec(), "keystore backup address changed");

    // (2) keypair file import
    let kp2 = read_keypair_from_file(&keypair_path).unwrap();
    let addr2 = MgoAddress::from(&kp2.public());
    assert_eq!(addr2.to_vec(), addr.to_vec(), "keypair-file backup address changed");
    let mut w2 = Keystore::from(InMemKeystore::new_insecure_for_tests(0));
    w2.add_key(None, kp2).unwrap();

    // (3) bech32 string import
    let kp3 = MgoKeyPair::decode(&bech32).expect("bech32 decode");
    let addr3 = MgoAddress::from(&kp3.public());
    assert_eq!(addr3.to_vec(), addr.to_vec(), "bech32 backup address changed");
    let mut w3 = Keystore::from(InMemKeystore::new_insecure_for_tests(0));
    w3.add_key(None, kp3).unwrap();

    // --- ownership: every restored wallet controls the same address ---
    let msg = "s2 synthetic backup ownership probe".to_string();
    let intent = Intent::mgo_transaction();
    for (name, ks, a) in [
        ("keystore-file", &restored, addrs1[0].clone()),
        ("keypair-file", &w2, addr2.clone()),
        ("bech32", &w3, addr3.clone()),
    ] {
        let sig = ks
            .sign_secure(&a, &msg, intent.clone())
            .expect("sign with restored key");
        sig.verify_secure(&IntentMessage::new(intent.clone(), &msg), a.clone(), SignatureScheme::ED25519)
            .unwrap_or_else(|e| panic!("restored wallet {} failed ownership verify: {:?}", name, e));
    }
}

// ---------------------------------------------------------------------------
// T4 — restore, then sign again, then verify.
// ---------------------------------------------------------------------------

#[test]
fn s2_restore_then_sign_again_and_verify() {
    let dir = tempfile::tempdir().expect("tempdir");

    // Wallet A signs once before backup.
    let (addr, kp) = derive(M2, &SignatureScheme::ED25519, "m/44'/938'/0'/0'/0'");
    let mut wallet_a = Keystore::from(InMemKeystore::new_insecure_for_tests(0));
    wallet_a.add_key(Some("legacy".to_string()), kp).unwrap();
    let intent = Intent::personal_message();
    let msg = "s2 sign before backup".to_string();
    let sig_before = wallet_a
        .sign_secure(&addr, &msg, intent.clone())
        .expect("sign before backup");
    sig_before
        .verify_secure(&IntentMessage::new(intent.clone(), &msg), addr.clone(), SignatureScheme::ED25519)
        .expect("verify before backup");

    // Synthetic backup (keystore file), then restore into a fresh wallet.
    let (_addr_again, kp_backup) = derive(M2, &SignatureScheme::ED25519, "m/44'/938'/0'/0'/0'");
    let keystore_path: PathBuf = dir.path().join("backup.keystore");
    let mut backup = Keystore::File(FileBasedKeystore::new(&keystore_path).unwrap());
    backup.add_key(None, kp_backup).unwrap();
    if let Keystore::File(ks) = &backup {
        ks.save().unwrap();
    }
    let wallet_b = Keystore::File(FileBasedKeystore::new(&keystore_path).unwrap());

    // Restore -> sign again -> verify (both a fresh message and the original).
    let msg2 = "s2 sign after restore".to_string();
    let sig_after = wallet_b
        .sign_secure(&addr, &msg2, intent.clone())
        .expect("sign after restore");
    sig_after
        .verify_secure(&IntentMessage::new(intent.clone(), &msg2), addr.clone(), SignatureScheme::ED25519)
        .expect("verify fresh message after restore");

    let sig_again = wallet_b
        .sign_secure(&addr, &msg, intent.clone())
        .expect("re-sign original message after restore");
    sig_again
        .verify_secure(&IntentMessage::new(intent.clone(), &msg), addr.clone(), SignatureScheme::ED25519)
        .expect("verify re-signed original message");

    // Ed25519 is deterministic: the restored wallet reproduces the exact
    // signature bytes of the pre-backup wallet (byte-identical signing power).
    assert_eq!(
        sig_before.as_ref(),
        sig_again.as_ref(),
        "restored key must reproduce the same signature bytes (ed25519)"
    );

    // The mnemonic itself is also a backup: re-derive -> same address -> sign -> verify.
    let (addr_m, _kp_m) = derive(M2, &SignatureScheme::ED25519, "m/44'/938'/0'/0'/0'");
    assert_eq!(addr_m.to_vec(), addr.to_vec(), "mnemonic restore address changed");
    let mut wallet_c = Keystore::from(InMemKeystore::new_insecure_for_tests(0));
    wallet_c.import_from_mnemonic(M2, SignatureScheme::ED25519, None).expect("mnemonic restore");
    let sig_c = wallet_c
        .sign_secure(&addr, &msg2, intent.clone())
        .expect("sign after mnemonic restore");
    sig_c
        .verify_secure(&IntentMessage::new(intent.clone(), &msg2), addr.clone(), SignatureScheme::ED25519)
        .expect("verify after mnemonic restore");
}