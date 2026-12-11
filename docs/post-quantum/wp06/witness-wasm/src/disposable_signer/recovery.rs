// Copyright (c) MangoNet Labs Ltd.
// SPDX-License-Identifier: Apache-2.0

use super::{Account, REQUEST, SESSION};
use crate::key_container::{self, MAX_PASSWORD_BYTES, MIN_PASSWORD_BYTES};
use zeroize::{Zeroize, Zeroizing};

const SALT_BYTES: usize = 16;
const NONCE_BYTES: usize = 12;
const CONTAINER_BYTES: usize = 128;

/// Turn the one-use backup seed into a native V1 encrypted container.
/// Request order is salt, nonce, password. The returned bytes are ciphertext.
#[no_mangle]
pub extern "C" fn backup_disposable_account(length: u32) -> u32 {
    REQUEST.with_borrow_mut(|buffer| {
        let Some(password) = take_password(buffer, SALT_BYTES + NONCE_BYTES, length as usize)
        else {
            return 0;
        };
        let salt = buffer[..SALT_BYTES].try_into().unwrap();
        let nonce = buffer[SALT_BYTES..SALT_BYTES + NONCE_BYTES]
            .try_into()
            .unwrap();
        SESSION.with_borrow_mut(|session| {
            if session.prepared.is_some() {
                return 0;
            }
            let Some(account) = session.account.as_mut() else {
                return 0;
            };
            let Some(seed) = account.backup_seed.as_ref() else {
                return 0;
            };
            let Ok(container) =
                key_container::encode(seed, &password, account.address, salt, nonce)
            else {
                return 0;
            };
            if container.len() != CONTAINER_BYTES {
                return 0;
            }
            account.backup_seed = None;
            buffer[..CONTAINER_BYTES].copy_from_slice(&container);
            CONTAINER_BYTES as u32
        })
    })
}

/// Resume the expected public address in a fresh browser signing instance.
/// Request order is expected address, native V1 container, password.
#[no_mangle]
pub extern "C" fn restore_disposable_account(length: u32) -> u32 {
    REQUEST.with_borrow_mut(|buffer| {
        let Some(password) = take_password(buffer, 32 + CONTAINER_BYTES, length as usize) else {
            return 0;
        };
        SESSION.with_borrow_mut(|session| {
            if session.initialized {
                return 0;
            }
            let expected = buffer[..32].try_into().unwrap();
            let Ok(opened) =
                key_container::decode(&buffer[32..32 + CONTAINER_BYTES], &password, Some(expected))
            else {
                return 0;
            };
            let account = Account::from_seed(&opened.seed);
            if account.address != opened.address {
                return 0;
            }
            buffer[..32].copy_from_slice(&account.address);
            session.account = Some(account);
            session.initialized = true;
            32
        })
    })
}

fn take_password(buffer: &mut [u8], start: usize, end: usize) -> Option<Zeroizing<Vec<u8>>> {
    let bytes = buffer.get_mut(start..end)?;
    if !(MIN_PASSWORD_BYTES..=MAX_PASSWORD_BYTES).contains(&bytes.len()) {
        bytes.zeroize();
        return None;
    }
    let secret = Zeroizing::new(bytes.to_vec());
    bytes.zeroize();
    Some(secret)
}
