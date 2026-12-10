// Copyright (c) MangoNet Labs Ltd.
// SPDX-License-Identifier: Apache-2.0

//! The V1 encrypted seed container shared by the native and browser previews.

use aes_gcm::{
    aead::{Aead, KeyInit, Payload},
    Aes256Gcm, Nonce,
};
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

const CONTAINER_MAGIC: [u8; 8] = *b"MGOPQKEY";
pub(crate) const CONTAINER_VERSION: u8 = 1;
const V1_PROFILE: u8 = 1;
const LOG_N: u8 = 15;
const SCRYPT_R: u32 = 8;
const SCRYPT_P: u32 = 1;
pub(crate) const MAX_CONTAINER_BYTES: usize = 1024;
pub(crate) const MAX_PASSWORD_BYTES: usize = 1024;

pub(crate) const MIN_PASSWORD_BYTES: usize = 12;

pub(crate) struct DecodedSeed {
    pub seed: Zeroizing<[u8; 32]>,
    pub address: [u8; 32],
}

#[derive(Serialize, Deserialize)]
struct Header {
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
struct EncryptedSeed {
    header: Header,
    ciphertext: Vec<u8>,
}

fn derive(password: &[u8], salt: &[u8; 16]) -> Result<Zeroizing<[u8; 32]>> {
    ensure!(
        (MIN_PASSWORD_BYTES..=MAX_PASSWORD_BYTES).contains(&password.len()),
        "Password length is outside the V1 container profile"
    );
    let params = scrypt::Params::new(LOG_N, SCRYPT_R, SCRYPT_P)
        .map_err(|_| anyhow::anyhow!("Invalid fixed scrypt profile"))?;
    let mut key = Zeroizing::new([0_u8; 32]);
    scrypt::scrypt(password, salt, &params, &mut *key)
        .map_err(|_| anyhow::anyhow!("Password derivation failed"))?;
    Ok(key)
}

pub(crate) fn encode(
    seed: &[u8; 32],
    password: &[u8],
    address: [u8; 32],
    salt: [u8; 16],
    nonce: [u8; 12],
) -> Result<Zeroizing<Vec<u8>>> {
    let header = Header {
        magic: CONTAINER_MAGIC,
        version: CONTAINER_VERSION,
        profile: V1_PROFILE,
        log_n: LOG_N,
        r: SCRYPT_R,
        p: SCRYPT_P,
        salt,
        nonce,
        address,
    };
    let derived = derive(password, &header.salt)?;
    let cipher = Aes256Gcm::new_from_slice(&*derived)
        .map_err(|_| anyhow::anyhow!("Invalid encryption key"))?;
    let aad = bcs::to_bytes(&header)?;
    let ciphertext = cipher
        .encrypt(
            Nonce::from_slice(&header.nonce),
            Payload {
                msg: seed,
                aad: &aad,
            },
        )
        .map_err(|_| anyhow::anyhow!("Seed encryption failed"))?;
    Ok(Zeroizing::new(bcs::to_bytes(&EncryptedSeed {
        header,
        ciphertext,
    })?))
}

pub(crate) fn decode(
    bytes: &[u8],
    password: &[u8],
    expected: Option<[u8; 32]>,
) -> Result<DecodedSeed> {
    ensure!(
        bytes.len() <= MAX_CONTAINER_BYTES,
        "Encrypted container exceeds its size bound"
    );
    let container: EncryptedSeed =
        bcs::from_bytes(bytes).context("Invalid encrypted V1 container")?;
    let header = &container.header;
    ensure!(
        header.magic == CONTAINER_MAGIC
            && header.version == CONTAINER_VERSION
            && header.profile == V1_PROFILE,
        "Unsupported encrypted seed container version or profile"
    );
    ensure!(
        (header.log_n, header.r, header.p) == (LOG_N, SCRYPT_R, SCRYPT_P),
        "Unsupported or unbounded KDF parameters"
    );
    ensure!(
        container.ciphertext.len() == 48,
        "Invalid encrypted seed length"
    );
    if let Some(address) = expected {
        ensure!(
            header.address == address,
            "The container does not match the expected address"
        );
    }
    let derived = derive(password, &header.salt)?;
    let cipher = Aes256Gcm::new_from_slice(&*derived)
        .map_err(|_| anyhow::anyhow!("Invalid encryption key"))?;
    let aad = bcs::to_bytes(header)?;
    let plaintext = Zeroizing::new(
        cipher
            .decrypt(
                Nonce::from_slice(&header.nonce),
                Payload {
                    msg: &container.ciphertext,
                    aad: &aad,
                },
            )
            .map_err(|_| {
                anyhow::anyhow!("Container authentication failed: wrong password or damaged file")
            })?,
    );
    ensure!(plaintext.len() == 32, "Invalid decrypted seed length");
    let mut seed = Zeroizing::new([0_u8; 32]);
    seed.copy_from_slice(&plaintext);
    Ok(DecodedSeed {
        seed,
        address: header.address,
    })
}
