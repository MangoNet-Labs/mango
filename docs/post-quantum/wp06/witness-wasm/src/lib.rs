// Copyright (c) MangoNet Labs Ltd.
// SPDX-License-Identifier: Apache-2.0

//! Read-side cryptographic verification of the isolated Mango V1 witness.

use fips204::ml_dsa_65;
use fips204::traits::{SerDes, Verifier};
use sha3::{Digest, Keccak256};
use std::cell::RefCell;

#[cfg(feature = "disposable-signer")]
mod disposable_signer;

#[cfg(feature = "encrypted-backup")]
#[path = "../../../../../crates/mgo/src/pq_keytool/codec.rs"]
mod key_container;

const DIGEST_BYTES: usize = 32;
const LOCAL_V1_HEADER: [u8; 2] = [0xf1, 1];
const AUTHENTICATOR_BYTES: usize = LOCAL_V1_HEADER.len() + ml_dsa_65::SIG_LEN + ml_dsa_65::PK_LEN;
const FIXED_BYTES: usize = 3 * DIGEST_BYTES + AUTHENTICATOR_BYTES;
const MAX_INTENT_BYTES: usize = 128 * 1024;
const REQUEST_CAPACITY: usize = FIXED_BYTES + MAX_INTENT_BYTES;
const ADDRESS_DOMAIN: &[u8] = b"Mango-Account-MLDSA65-Address-v1\0";
const SIGNING_CONTEXT: &[u8] = b"Mango-Account-MLDSA65-Transaction-v1";

thread_local! {
    static REQUEST: RefCell<Box<[u8]>> = RefCell::new(vec![0; REQUEST_CAPACITY].into_boxed_slice());
}

/// Address of the browser's request buffer in the WebAssembly instance.
#[no_mangle]
pub extern "C" fn witness_request_ptr() -> *mut u8 {
    REQUEST.with_borrow_mut(|buffer| buffer.as_mut_ptr())
}

/// Maximum write size for the request buffer.
#[no_mangle]
pub extern "C" fn witness_request_capacity() -> u32 {
    REQUEST_CAPACITY as u32
}

/// Request order: genesis, sender, transaction digest, authenticator, intent.
#[no_mangle]
pub extern "C" fn verify_mango_v1_witness(length: u32) -> u32 {
    REQUEST
        .with_borrow(|buffer| u32::from(buffer.get(..length as usize).is_some_and(verify_request)))
}

fn verify_request(request: &[u8]) -> bool {
    if request.len() < FIXED_BYTES + 5 {
        return false;
    }
    let (genesis, rest) = request.split_at(DIGEST_BYTES);
    let (sender, rest) = rest.split_at(DIGEST_BYTES);
    let (transaction_digest, rest) = rest.split_at(DIGEST_BYTES);
    let (authenticator, intent) = rest.split_at(AUTHENTICATOR_BYTES);
    // Three intent fields followed by TransactionData V1 and programmable kind.
    if !authenticator.starts_with(&LOCAL_V1_HEADER) || !intent.starts_with(&[0, 0, 0, 0, 0]) {
        return false;
    }
    let (signature, public_key_bytes) =
        authenticator[LOCAL_V1_HEADER.len()..].split_at(ml_dsa_65::SIG_LEN);
    if !matches_digest(ADDRESS_DOMAIN, public_key_bytes, sender)
        || !matches_digest(b"TransactionData::", &intent[3..], transaction_digest)
    {
        return false;
    }
    let Ok(public_key_bytes) = public_key_bytes.try_into() else {
        return false;
    };
    let Ok(signature) = signature.try_into() else {
        return false;
    };
    let Ok(public_key) = ml_dsa_65::PublicKey::try_from_bytes(public_key_bytes) else {
        return false;
    };
    public_key.verify(&frame_message(genesis, intent), signature, SIGNING_CONTEXT)
}

fn frame_message(genesis: &[u8], intent: &[u8]) -> Vec<u8> {
    let mut message = Vec::with_capacity(38 + intent.len());
    message.push(1);
    message.extend_from_slice(genesis);
    message.push(0);
    message.extend_from_slice(&(intent.len() as u32).to_le_bytes());
    message.extend_from_slice(intent);
    message
}

fn matches_digest(domain: &[u8], bytes: &[u8], expected: &[u8]) -> bool {
    let mut hash = Keccak256::new();
    hash.update(domain);
    hash.update(bytes);
    hash.finalize().as_slice() == expected
}
