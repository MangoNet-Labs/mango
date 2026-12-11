// Copyright (c) MangoNet Labs Ltd.
// SPDX-License-Identifier: Apache-2.0

//! Strengthened loopback round-trip tests for
//! `mgo_rest_api::Client::get_checkpoint_summary` (errata E4).
//!
//! These build on `tests/checkpoint_summary_loopback.rs` and close its stated
//! test-strength gaps:
//!
//! * **non-empty `signers_map`** — three distinct authority indices, so the map's
//!   membership actually has to survive the JSON round trip (an empty bitmap
//!   cannot distinguish "decoded" from "dropped");
//! * **non-empty aggregate signature** — a real two-signer BLS aggregate, checked
//!   for exact byte equality **and** re-parseable structural validity (correct
//!   length + on-curve), so the signature field is exercised for real;
//! * **all four gas fields asserted** — `computation_cost`, `storage_cost`,
//!   `storage_rebate`, `non_refundable_storage_fee`, each with a distinct value;
//! * **field-drop guard** — every field is asserted individually with a
//!   distinctive fixture value, plus a two-way JSON leaf walk that fails if the
//!   decoder silently drops (or invents) any field.
//!
//! Scope boundary: this exercises the JSON **codec** path only. It does not
//! verify the BLS signature cryptographically, does not build a validator
//! `Committee` (so per-signer stake weight is not asserted), and leaves
//! `end_of_epoch_data` at `None`. See `MAINTENANCE-EN.md` for the full list of
//! what is deliberately NOT covered.

use std::net::TcpListener;
use std::sync::{Arc, Mutex};

use axum::{
    extract::{Path, State},
    http::HeaderMap,
    routing::get,
    Json, Router,
};
use mgo_rest_api::{rest_router, Client, APPLICATION_JSON};
use mgo_types::base_types::ExecutionDigests;
use mgo_types::crypto::{
    AggregateAuthenticator, AggregateAuthoritySignature, AuthorityKeyPair, AuthoritySignature,
    AuthorityStrongQuorumSignInfo, KeypairTraits, Signer, ToFromBytes,
};
use mgo_types::digests::CheckpointDigest;
use mgo_types::gas::GasCostSummary;
use mgo_types::messages_checkpoint::{
    CertifiedCheckpointSummary, CheckpointCommitment, CheckpointContents,
    CheckpointSequenceNumber, CheckpointSummary, ECMHLiveObjectSetDigest, VerifiedCheckpoint,
};
use mgo_types::storage::{SharedInMemoryStore, WriteStore};
use rand::rngs::StdRng;
use rand::SeedableRng;
use roaring::RoaringBitmap;
use serde_json::Value;

// ---- distinctive fixture values (so a dropped field reconstructs a *default*
// ---- that differs from the expectation and therefore fails its assert). ----
const EPOCH: u64 = 7;
const SEQUENCE_NUMBER: CheckpointSequenceNumber = 42;
const NETWORK_TOTAL_TRANSACTIONS: u64 = 1_234;
const TIMESTAMP_MS: u64 = 1_765_000_000_000;
const PREVIOUS_DIGEST_BYTES: [u8; 32] = [0x2a; 32];

// Four distinct gas numbers — one per field (E4: "gas only 1/4 asserted").
const GAS_COMPUTATION_COST: u64 = 11;
const GAS_STORAGE_COST: u64 = 22;
const GAS_STORAGE_REBATE: u64 = 33;
const GAS_NON_REFUNDABLE_STORAGE_FEE: u64 = 44;

// Distinctive authority indices present in the non-empty signers map (E4).
const SIGNER_INDICES: [u32; 3] = [1, 3, 5];

// Distinctive opaque extension payload (exercises `version_specific_data`).
const VERSION_SPECIFIC_DATA: [u8; 3] = [0xDE, 0xAD, 0x01];

/// Non-empty signers map holding exactly `SIGNER_INDICES` (>= 2 distinct
/// signers). `RoaringBitmap` records signer **indices**; the quorum stake
/// weight those indices map to is a `Committee` concern and is out of scope
/// here, so we assert the exact index membership and count.
fn nonempty_signers_map() -> RoaringBitmap {
    let mut map = RoaringBitmap::new();
    for i in SIGNER_INDICES {
        map.insert(i);
    }
    assert_eq!(map.len(), SIGNER_INDICES.len() as u64, "signers map cardinality");
    assert!(map.len() >= 2, "must have at least two signers");
    map
}

/// A real, non-empty BLS aggregate signature over two distinct signatures.
/// Deterministic (fixed RNG seed), so runs are reproducible.
fn nonempty_aggregate_signature() -> AggregateAuthoritySignature {
    let mut rng = StdRng::from_seed([7u8; 32]);
    let kp1 = <AuthorityKeyPair as KeypairTraits>::generate(&mut rng);
    let kp2 = <AuthorityKeyPair as KeypairTraits>::generate(&mut rng);
    let s1: AuthoritySignature = kp1.sign(b"mgo checkpoint summary signer one");
    let s2: AuthoritySignature = kp2.sign(b"mgo checkpoint summary signer two");
    AggregateAuthoritySignature::aggregate(&[s1, s2]).expect("aggregate two BLS signatures")
}

fn sample_summary() -> CheckpointSummary {
    let contents =
        CheckpointContents::new_with_digests_and_signatures(std::iter::empty::<ExecutionDigests>(), Vec::new());
    let mut summary = CheckpointSummary::new(
        EPOCH,
        SEQUENCE_NUMBER,
        NETWORK_TOTAL_TRANSACTIONS,
        &contents,
        Some(CheckpointDigest::new(PREVIOUS_DIGEST_BYTES)),
        GasCostSummary::new(
            GAS_COMPUTATION_COST,
            GAS_STORAGE_COST,
            GAS_STORAGE_REBATE,
            GAS_NON_REFUNDABLE_STORAGE_FEE,
        ),
        None,
        TIMESTAMP_MS,
    );
    // Strengthen two more fields beyond the v1 fixture: a non-empty opaque
    // payload and a non-empty commitments vector (drop of either is now visible).
    summary.version_specific_data = VERSION_SPECIFIC_DATA.to_vec();
    summary.checkpoint_commitments =
        vec![CheckpointCommitment::ECMHLiveObjectSetDigest(ECMHLiveObjectSetDigest::default())];
    summary
}

fn sample_certified_summary() -> CertifiedCheckpointSummary {
    let auth_signature = AuthorityStrongQuorumSignInfo {
        epoch: EPOCH,
        signature: nonempty_aggregate_signature(),
        signers_map: nonempty_signers_map(),
    };
    CertifiedCheckpointSummary::new_from_data_and_sig(sample_summary(), auth_signature)
}

/// Serve `app` on an ephemeral loopback socket and return its `http://` base URL.
fn spawn_loopback(app: Router) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback socket");
    let addr = listener.local_addr().expect("loopback socket address");
    tokio::spawn(async move {
        axum::Server::from_tcp(listener)
            .expect("wrap loopback listener")
            .serve(app.into_make_service())
            .await
            .expect("loopback server");
    });
    format!("http://{addr}")
}

/// Per-field equality. Every fixture value is distinctive, so dropping any one
/// field during decode makes its dedicated assert below fail (the reconstructed
/// default will not equal the distinctive expectation).
fn assert_all_fields_match(decoded: &CertifiedCheckpointSummary, expected: &CertifiedCheckpointSummary) {
    let d = decoded.data();
    let e = expected.data();
    assert_eq!(d.epoch, e.epoch, "epoch");
    assert_eq!(d.sequence_number, e.sequence_number, "sequence_number");
    assert_eq!(
        d.network_total_transactions, e.network_total_transactions,
        "network_total_transactions"
    );
    assert_eq!(d.content_digest, e.content_digest, "content_digest");
    assert_eq!(d.previous_digest, e.previous_digest, "previous_digest");
    assert_eq!(d.timestamp_ms, e.timestamp_ms, "timestamp_ms");
    // All FOUR gas fields (E4).
    assert_eq!(
        d.epoch_rolling_gas_cost_summary.computation_cost,
        e.epoch_rolling_gas_cost_summary.computation_cost,
        "gas.computation_cost"
    );
    assert_eq!(
        d.epoch_rolling_gas_cost_summary.storage_cost,
        e.epoch_rolling_gas_cost_summary.storage_cost,
        "gas.storage_cost"
    );
    assert_eq!(
        d.epoch_rolling_gas_cost_summary.storage_rebate,
        e.epoch_rolling_gas_cost_summary.storage_rebate,
        "gas.storage_rebate"
    );
    assert_eq!(
        d.epoch_rolling_gas_cost_summary.non_refundable_storage_fee,
        e.epoch_rolling_gas_cost_summary.non_refundable_storage_fee,
        "gas.non_refundable_storage_fee"
    );
    assert_eq!(d.checkpoint_commitments, e.checkpoint_commitments, "checkpoint_commitments");
    assert_eq!(d.end_of_epoch_data, e.end_of_epoch_data, "end_of_epoch_data");
    assert_eq!(d.version_specific_data, e.version_specific_data, "version_specific_data");

    // auth_sig.epoch
    assert_eq!(decoded.auth_sig().epoch, expected.auth_sig().epoch, "auth_sig.epoch");

    // auth_sig.signers_map: non-empty, exact index membership + count (E4).
    assert_eq!(
        decoded.auth_sig().signers_map.len(),
        expected.auth_sig().signers_map.len(),
        "auth_sig.signers_map.len"
    );
    assert!(decoded.auth_sig().signers_map.len() >= 2, "signers_map must be non-empty (>=2)");
    for i in SIGNER_INDICES {
        assert!(decoded.auth_sig().signers_map.contains(i), "signers_map must contain index {i}");
    }
    assert_eq!(
        decoded.auth_sig().signers_map.iter().collect::<Vec<_>>(),
        expected.auth_sig().signers_map.iter().collect::<Vec<_>>(),
        "auth_sig.signers_map membership"
    );

    // auth_sig.signature: non-empty, byte-exact, and structurally valid (E4).
    let dsig: &[u8] = ToFromBytes::as_bytes(&decoded.auth_sig().signature);
    let esig: &[u8] = ToFromBytes::as_bytes(&expected.auth_sig().signature);
    assert_eq!(dsig, esig, "auth_sig.signature bytes must round-trip exactly");
    assert!(!dsig.is_empty(), "signature must be non-empty");
    let default_agg = AggregateAuthoritySignature::default();
    let default_sig: &[u8] = ToFromBytes::as_bytes(&default_agg);
    assert_ne!(dsig, default_sig, "signature must not be the empty/default signature");
    AggregateAuthoritySignature::from_bytes(dsig)
        .expect("round-tripped signature must re-parse as a valid BLS aggregate (valid length/structure)");
}

/// Two-way JSON leaf walk: every field present in `want` must be present and
/// equal in `have`, and vice-versa. A silently dropped (or invented) field
/// fails here even if the typed asserts above were removed.
fn assert_no_field_dropped(decoded: &CertifiedCheckpointSummary, expected: &CertifiedCheckpointSummary) {
    let dj = serde_json::to_value(decoded).expect("encode decoded summary");
    let ej = serde_json::to_value(expected).expect("encode expected summary");
    json_leaves_present(&ej, &dj, "$");
    json_leaves_present(&dj, &ej, "$");
    assert_eq!(ej, dj, "whole-structure JSON equality");
}

fn json_leaves_present(want: &Value, have: &Value, path: &str) {
    match (want, have) {
        (Value::Object(wm), Value::Object(hm)) => {
            for (k, wv) in wm {
                let hv = hm
                    .get(k)
                    .unwrap_or_else(|| panic!("field {path}.{k} was dropped by the decoder"));
                json_leaves_present(wv, hv, &format!("{path}.{k}"));
            }
        }
        (Value::Array(wa), Value::Array(ha)) => {
            assert_eq!(wa.len(), ha.len(), "array length at {path}");
            for (idx, (wv, hv)) in wa.iter().zip(ha.iter()).enumerate() {
                json_leaves_present(wv, hv, &format!("{path}[{idx}]"));
            }
        }
        (w, h) => assert_eq!(w, h, "value at {path} differs"),
    }
}

/// Round trip through the crate's own REST router, with the strengthened
/// fixture and both the per-field and JSON field-drop guards.
#[tokio::test]
async fn v2_round_trip_all_fields_via_rest_router() {
    let expected = sample_certified_summary();

    let store = SharedInMemoryStore::default();
    let verified = VerifiedCheckpoint::new_unchecked(expected.clone());
    WriteStore::insert_checkpoint(&store, &verified).expect("seed store with checkpoint");

    let client = Client::new(spawn_loopback(rest_router(store)));

    let decoded = client
        .get_checkpoint_summary(SEQUENCE_NUMBER)
        .await
        .expect("get_checkpoint_summary must decode the JSON response");

    assert_all_fields_match(&decoded, &expected);
    assert_no_field_dropped(&decoded, &expected);
}

/// The request must send `Accept: application/json`, and the JSON body must
/// survive field-for-field.
#[tokio::test]
async fn v2_client_sends_json_accept_header() {
    let expected = sample_certified_summary();
    let accept_seen: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));

    #[derive(Clone)]
    struct Probe {
        accept_seen: Arc<Mutex<Option<String>>>,
        body: CertifiedCheckpointSummary,
    }

    async fn probe(
        State(probe): State<Probe>,
        Path(sequence_number): Path<CheckpointSequenceNumber>,
        headers: HeaderMap,
    ) -> Json<CertifiedCheckpointSummary> {
        assert_eq!(sequence_number, SEQUENCE_NUMBER, "request path");
        *probe.accept_seen.lock().unwrap() = headers
            .get(axum::http::header::ACCEPT)
            .map(|value| value.to_str().expect("ASCII Accept header").to_owned());
        Json(probe.body.clone())
    }

    let app = Router::new()
        .route("/checkpoints/:checkpoint", get(probe))
        .with_state(Probe {
            accept_seen: accept_seen.clone(),
            body: expected.clone(),
        });

    let client = Client::new(spawn_loopback(app));

    let decoded = client
        .get_checkpoint_summary(SEQUENCE_NUMBER)
        .await
        .expect("get_checkpoint_summary must decode the JSON response");

    assert_all_fields_match(&decoded, &expected);
    assert_no_field_dropped(&decoded, &expected);
    assert_eq!(
        accept_seen.lock().unwrap().as_deref(),
        Some(APPLICATION_JSON),
        "the client must send Accept: application/json"
    );
}

/// Dedicated field-drop guard: decode once and prove that no field can be
/// silently dropped (or fabricated) without tripping an assertion.
#[tokio::test]
async fn v2_no_field_is_silently_dropped() {
    let expected = sample_certified_summary();

    let store = SharedInMemoryStore::default();
    let verified = VerifiedCheckpoint::new_unchecked(expected.clone());
    WriteStore::insert_checkpoint(&store, &verified).expect("seed store with checkpoint");

    let client = Client::new(spawn_loopback(rest_router(store)));
    let decoded = client
        .get_checkpoint_summary(SEQUENCE_NUMBER)
        .await
        .expect("get_checkpoint_summary must decode the JSON response");

    // If the decoder dropped or changed any single field, either the typed
    // per-field equality or the two-way JSON leaf walk fails.
    assert_all_fields_match(&decoded, &expected);
    assert_no_field_dropped(&decoded, &expected);
}
