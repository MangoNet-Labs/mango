// Copyright (c) MangoNet Labs Ltd.
// SPDX-License-Identifier: Apache-2.0

//! One disposable account and one approved native MGO transfer per instance.

use super::{
    frame_message, ml_dsa_65, Keccak256, ADDRESS_DOMAIN, LOCAL_V1_HEADER, REQUEST, SIGNING_CONTEXT,
};
use fips204::traits::{KeyGen, SerDes, Signer};
use sha3::Digest;
use std::cell::RefCell;
use zeroize::{Zeroize, Zeroizing};

#[cfg(feature = "encrypted-backup")]
mod recovery;

const TRANSFER_FIELDS_BYTES: usize = 160;

struct Account {
    key: ml_dsa_65::PrivateKey,
    public_key: [u8; ml_dsa_65::PK_LEN],
    address: [u8; 32],
    #[cfg(feature = "encrypted-backup")]
    backup_seed: Option<Zeroizing<[u8; 32]>>,
}

impl Account {
    fn from_seed(seed: &[u8; 32]) -> Self {
        let (public_key, key) = ml_dsa_65::KG::keygen_from_seed(seed);
        let public_key = public_key.into_bytes();
        let mut hash = Keccak256::new();
        hash.update(ADDRESS_DOMAIN);
        hash.update(public_key);
        let address = hash.finalize().into();
        Self {
            key,
            public_key,
            address,
            #[cfg(feature = "encrypted-backup")]
            backup_seed: None,
        }
    }
}

struct PreparedTransfer {
    genesis: [u8; 32],
    intent: Vec<u8>,
}

#[derive(Default)]
struct Session {
    initialized: bool,
    account: Option<Account>,
    prepared: Option<PreparedTransfer>,
}

thread_local! {
    static SESSION: RefCell<Session> = RefCell::new(Session::default());
}

/// Replace 32 bytes of Web Crypto entropy with the new public account address.
#[no_mangle]
pub extern "C" fn create_disposable_account() -> u32 {
    REQUEST.with_borrow_mut(|buffer| {
        let mut seed = Zeroizing::new([0u8; 32]);
        seed.copy_from_slice(&buffer[..32]);
        buffer[..32].zeroize();
        SESSION.with_borrow_mut(|session| {
            if session.initialized {
                return 0;
            }
            let account = Account::from_seed(&seed);
            #[cfg(feature = "encrypted-backup")]
            let account = Account {
                backup_seed: Some(seed),
                ..account
            };
            buffer[..32].copy_from_slice(&account.address);
            session.account = Some(account);
            session.initialized = true;
            32
        })
    })
}

/// Build the exact self-funded transfer bytes that will be signed after confirmation.
#[no_mangle]
pub extern "C" fn prepare_disposable_transfer(length: u32) -> u32 {
    SESSION.with_borrow_mut(|session| {
        session.prepared = None;
        let Some(account) = session.account.as_ref() else {
            return 0;
        };
        if length as usize != TRANSFER_FIELDS_BYTES {
            return 0;
        }
        REQUEST.with_borrow_mut(|buffer| {
            let Some(prepared) =
                prepare_transfer(&buffer[..TRANSFER_FIELDS_BYTES], &account.address)
            else {
                return 0;
            };
            let transaction = &prepared.intent[3..];
            let size = transaction.len();
            buffer[..size].copy_from_slice(transaction);
            session.prepared = Some(prepared);
            size as u32
        })
    })
}

/// Consume the prepared transfer and the disposable key with fresh Web Crypto entropy.
#[no_mangle]
pub extern "C" fn sign_disposable_transfer() -> u32 {
    REQUEST.with_borrow_mut(|buffer| {
        let mut randomness = Zeroizing::new([0u8; 32]);
        randomness.copy_from_slice(&buffer[..32]);
        buffer[..32].zeroize();
        SESSION.with_borrow_mut(|session| {
            let Some(transfer) = session.prepared.take() else {
                return 0;
            };
            let Some(account) = session.account.take() else {
                return 0;
            };
            let message = frame_message(&transfer.genesis, &transfer.intent);
            let Ok(signature) =
                account
                    .key
                    .try_sign_with_seed(&randomness, &message, SIGNING_CONTEXT)
            else {
                return 0;
            };
            let (header, rest) = buffer.split_at_mut(LOCAL_V1_HEADER.len());
            let (signature_bytes, rest) = rest.split_at_mut(ml_dsa_65::SIG_LEN);
            header.copy_from_slice(&LOCAL_V1_HEADER);
            signature_bytes.copy_from_slice(&signature);
            rest[..ml_dsa_65::PK_LEN].copy_from_slice(&account.public_key);
            (LOCAL_V1_HEADER.len() + ml_dsa_65::SIG_LEN + ml_dsa_65::PK_LEN) as u32
        })
    })
}

#[no_mangle]
pub extern "C" fn discard_disposable_account() {
    SESSION.with_borrow_mut(|session| {
        session.account = None;
        session.prepared = None;
        session.initialized = true;
    });
}

fn prepare_transfer(fields: &[u8], author: &[u8; 32]) -> Option<PreparedTransfer> {
    let genesis = fields[..32].try_into().ok()?;
    let recipient = &fields[32..64];
    let object = &fields[64..96];
    let version = &fields[96..104];
    let digest = &fields[104..136];
    let amount = &fields[136..144];
    let price = &fields[144..152];
    let budget = &fields[152..160];
    if recipient == author
        || [amount, price, budget]
            .iter()
            .any(|value| **value == [0; 8])
    {
        return None;
    }
    let mut intent = Vec::with_capacity(220);
    // Transaction intent, TransactionData V1, programmable kind and two pure inputs.
    intent.extend_from_slice(&[0, 0, 0, 0, 0, 2, 0, 32]);
    intent.extend_from_slice(recipient);
    intent.extend_from_slice(&[0, 8]);
    intent.extend_from_slice(amount);
    // Split gas using input 1, then transfer result 0 to input 0.
    intent.extend_from_slice(&[2, 2, 0, 1, 1, 1, 0, 1, 1, 2, 0, 0, 1, 0, 0]);
    intent.extend_from_slice(author);
    intent.push(1);
    intent.extend_from_slice(object);
    intent.extend_from_slice(version);
    intent.push(32);
    intent.extend_from_slice(digest);
    intent.extend_from_slice(author);
    intent.extend_from_slice(price);
    intent.extend_from_slice(budget);
    intent.push(0); // No transaction expiration.
    Some(PreparedTransfer { genesis, intent })
}
