// Copyright (c) MangoNet Labs Ltd.
// SPDX-License-Identifier: Apache-2.0

//! Loopback round-trip tests for `mgo_rest_api::Client::get_checkpoint_summary`.
//!
//! The REST server (`checkpoints::get_checkpoint`) serialises the certified
//! checkpoint summary with axum's `Json`, i.e. as `application/json`. Before the
//! fix the client sent `Accept: application/bcs` and decoded the JSON body as
//! BCS, so every call failed. These tests bind a real HTTP server on a loopback
//! socket, fetch `/checkpoints/{sequence_number}` through the real `Client`,
//! and assert that the decoded `CertifiedCheckpointSummary` matches the served
//! value field-for-field.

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
use mgo_types::crypto::{AggregateAuthoritySignature, AuthorityStrongQuorumSignInfo};
use mgo_types::digests::CheckpointDigest;
use mgo_types::gas::GasCostSummary;
use mgo_types::messages_checkpoint::{
    CertifiedCheckpointSummary, CheckpointContents, CheckpointSequenceNumber, CheckpointSummary,
    VerifiedCheckpoint,
};
use mgo_types::storage::{SharedInMemoryStore, WriteStore};

/// Distinctive fixture values, so a decode that silently drops, reorders or
/// re-encodes fields cannot pass by accident.
const EPOCH: u64 = 7;
const SEQUENCE_NUMBER: CheckpointSequenceNumber = 42;
const NETWORK_TOTAL_TRANSACTIONS: u64 = 1_234;
const TIMESTAMP_MS: u64 = 1_765_000_000_000;
const PREVIOUS_DIGEST_BYTES: [u8; 32] = [0x2a; 32];

fn sample_summary() -> CheckpointSummary {
    let contents =
        CheckpointContents::new_with_digests_and_signatures(std::iter::empty::<ExecutionDigests>(), Vec::new());
    CheckpointSummary::new(
        EPOCH,
        SEQUENCE_NUMBER,
        NETWORK_TOTAL_TRANSACTIONS,
        &contents,
        Some(CheckpointDigest::new(PREVIOUS_DIGEST_BYTES)),
        GasCostSummary::new(1, 2, 3, 4),
        None,
        TIMESTAMP_MS,
    )
}

fn sample_certified_summary() -> CertifiedCheckpointSummary {
    let auth_signature = AuthorityStrongQuorumSignInfo {
        epoch: EPOCH,
        signature: AggregateAuthoritySignature::default(),
        signers_map: roaring::RoaringBitmap::new(),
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

/// Assert that a decoded summary matches the served one field-for-field.
fn assert_fields_match(decoded: &CertifiedCheckpointSummary, expected: &CertifiedCheckpointSummary) {
    assert_eq!(decoded.data().epoch, expected.data().epoch, "epoch");
    assert_eq!(
        decoded.data().sequence_number,
        expected.data().sequence_number,
        "sequence_number"
    );
    assert_eq!(
        decoded.data().network_total_transactions,
        expected.data().network_total_transactions,
        "network_total_transactions"
    );
    assert_eq!(
        decoded.data().content_digest,
        expected.data().content_digest,
        "content_digest"
    );
    assert_eq!(
        decoded.data().previous_digest,
        expected.data().previous_digest,
        "previous_digest"
    );
    assert_eq!(
        decoded.data().timestamp_ms,
        expected.data().timestamp_ms,
        "timestamp_ms"
    );
    assert_eq!(
        decoded.data().epoch_rolling_gas_cost_summary.computation_cost,
        expected.data().epoch_rolling_gas_cost_summary.computation_cost,
        "epoch_rolling_gas_cost_summary.computation_cost"
    );
    assert_eq!(
        decoded.data().checkpoint_commitments,
        expected.data().checkpoint_commitments,
        "checkpoint_commitments"
    );
    assert_eq!(
        decoded.auth_sig().epoch,
        expected.auth_sig().epoch,
        "auth_signature.epoch"
    );
    assert_eq!(
        decoded.auth_sig().signers_map.len(),
        expected.auth_sig().signers_map.len(),
        "auth_signature.signers_map"
    );
    // Whole-structure equality through the same JSON representation the wire uses.
    assert_eq!(
        serde_json::to_value(decoded).expect("re-encode decoded summary"),
        serde_json::to_value(expected).expect("encode expected summary"),
        "every field must survive the JSON round trip"
    );
}

/// Round trip against the crate's own REST router: `GET /checkpoints/{n}` must
/// decode back into the exact `CertifiedCheckpointSummary` that was served.
#[tokio::test]
async fn checkpoint_summary_json_round_trip_via_rest_router() {
    let expected = sample_certified_summary();

    let store = SharedInMemoryStore::default();
    let verified = VerifiedCheckpoint::new_unchecked(expected.clone());
    WriteStore::insert_checkpoint(&store, &verified).expect("seed store with checkpoint");

    let client = Client::new(spawn_loopback(rest_router(store)));

    let decoded = client
        .get_checkpoint_summary(SEQUENCE_NUMBER)
        .await
        .expect("get_checkpoint_summary must decode the JSON response");

    assert_fields_match(&decoded, &expected);
}

/// The request itself must ask for JSON: `Accept: application/json`. The old
/// client asked for `application/bcs` while the handler answers with JSON.
#[tokio::test]
async fn checkpoint_summary_client_sends_json_accept_header() {
    let expected = sample_certified_summary();
    let accept_seen: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));

    #[derive(Clone)]
    struct Probe {
        accept_seen: Arc<Mutex<Option<String>>>,
        body: CertifiedCheckpointSummary,
    }

    /// Minimal stand-in for `checkpoints::get_checkpoint`: records the `Accept`
    /// header and answers with `Json<CertifiedCheckpointSummary>` exactly like
    /// the real handler.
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

    assert_fields_match(&decoded, &expected);
    assert_eq!(
        accept_seen.lock().unwrap().as_deref(),
        Some(APPLICATION_JSON),
        "the client must send Accept: application/json"
    );
}