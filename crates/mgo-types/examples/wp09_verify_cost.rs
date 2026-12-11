// Copyright (c) MangoNet Labs Ltd.
// SPDX-License-Identifier: Apache-2.0

//! Local measurement of valid transaction authenticator verification.

use anyhow::Result;
use mgo_types::{
    base_types::{MgoAddress, ObjectID, SequenceNumber},
    crypto::{get_key_pair_from_rng, AccountKeyPair, Signature},
    digests::{CheckpointDigest, ObjectDigest},
    mldsa65_v1_authenticator::Mldsa65V1KeyPair,
    signature::{AuthenticatorTrait, GenericSignature, VerifyParams},
    transaction::TransactionData,
};
use rand::{rngs::StdRng, SeedableRng};
use serde_json::json;
use shared_crypto::intent::{Intent, IntentMessage};
use std::{hint::black_box, time::Instant};

const WARMUP: usize = 128;
const SAMPLES: usize = 2_048;

struct Fixture {
    author: MgoAddress,
    message: IntentMessage<TransactionData>,
    signature: GenericSignature,
}

fn main() -> Result<()> {
    let chain = CheckpointDigest::new([9; 32]).into();
    let params = VerifyParams::default().with_mldsa65_v1(Some(chain));

    // Only deterministic, public fixture keys are used in this example.
    let (author, classic_key): (_, AccountKeyPair) =
        get_key_pair_from_rng(&mut StdRng::seed_from_u64(1));
    let message = transaction(author);
    let classic = Fixture {
        signature: Signature::new_secure(&message, &classic_key).into(),
        author,
        message,
    };

    let pq_key = Mldsa65V1KeyPair::from_seed(&[17; 32]);
    let author = pq_key.address();
    let message = transaction(author);
    let pq = Fixture {
        signature: pq_key.sign_transaction(&chain, &message.value)?.into(),
        author,
        message,
    };

    for _ in 0..WARMUP {
        verify(&classic, &params)?;
        verify(&pq, &params)?;
    }
    let mut classic_ns = Vec::with_capacity(SAMPLES);
    let mut pq_ns = Vec::with_capacity(SAMPLES);
    for index in 0..SAMPLES {
        // Alternate the lead algorithm to reduce order bias within each pair.
        if index % 2 == 0 {
            classic_ns.push(verify(&classic, &params)?);
            pq_ns.push(verify(&pq, &params)?);
        } else {
            pq_ns.push(verify(&pq, &params)?);
            classic_ns.push(verify(&classic, &params)?);
        }
    }

    println!(
        "{}",
        json!({
            "scope": "valid, prebuilt synthetic fixtures; verify_authenticator; no node cache or networking",
            "debug_assertions": cfg!(debug_assertions),
            "warmup_per_algorithm": WARMUP,
            "samples_per_algorithm": SAMPLES,
            "ed25519": summarize(classic_ns, classic.signature.as_ref().len()),
            "mldsa65_v1": summarize(pq_ns, pq.signature.as_ref().len())
        })
    );
    Ok(())
}

fn transaction(author: MgoAddress) -> IntentMessage<TransactionData> {
    let recipient = MgoAddress::from_bytes([0x42; 32]).expect("fixed recipient address");
    let coin = (
        ObjectID::from_single_byte(5),
        SequenceNumber::from_u64(1),
        ObjectDigest::new([0x25; 32]),
    );
    let data = TransactionData::new_transfer_mgo(recipient, author, Some(1), coin, 100_000_000, 1);
    IntentMessage::new(Intent::mgo_transaction(), data)
}

fn verify(fixture: &Fixture, params: &VerifyParams) -> Result<u64> {
    let start = Instant::now();
    black_box(&fixture.signature).verify_authenticator(
        black_box(&fixture.message),
        fixture.author,
        None,
        params,
    )?;
    Ok(start.elapsed().as_nanos().try_into()?)
}

fn summarize(mut samples: Vec<u64>, authenticator_bytes: usize) -> serde_json::Value {
    samples.sort_unstable();
    let percentile = |p: usize| samples[(samples.len() * p).div_ceil(100) - 1];
    let mean = samples.iter().map(|n| *n as f64).sum::<f64>() / samples.len() as f64;
    json!({
        "min_ns": samples[0],
        "median_ns": percentile(50),
        "p95_ns": percentile(95),
        "p99_ns": percentile(99),
        "max_ns": samples[samples.len() - 1],
        "mean_ns": mean,
        "authenticator_bytes": authenticator_bytes
    })
}
