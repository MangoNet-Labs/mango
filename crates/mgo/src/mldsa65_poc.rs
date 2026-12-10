// Copyright (c) MangoNet Labs Ltd.
// SPDX-License-Identifier: Apache-2.0

use anyhow::{ensure, Context, Result};
use clap::Subcommand;
use fastcrypto::{
    encoding::{Base64, Encoding},
    traits::ToFromBytes,
};
use mgo_types::{
    base_types::MgoAddress,
    mldsa65_authenticator::{Mldsa65Authenticator, Mldsa65KeyPair},
    signature::{AuthenticatorTrait, GenericSignature, VerifyParams},
    transaction::{Transaction, TransactionData, TransactionDataAPI},
};
use rand::{rngs::OsRng, RngCore};
use serde_json::{json, Value};
use shared_crypto::intent::{Intent, IntentMessage};
use std::{
    fs::{File, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
};
use zeroize::Zeroizing;

const MAX_TRANSACTION_DATA_BYTES: usize = 128 * 1024;
const MAX_AUTHENTICATOR_BYTES: usize = 16 * 1024;

#[derive(Subcommand)]
pub enum Mldsa65PocCommand {
    #[clap(about = "Create a new private 32-byte seed file with Unix mode 0600")]
    Keygen {
        #[clap(long)]
        out: PathBuf,
    },
    #[clap(about = "Sign Base64 BCS TransactionData offline using the transaction intent")]
    Sign {
        #[clap(long)]
        key_file: PathBuf,
        #[clap(long)]
        tx_bytes: String,
    },
    #[clap(
        about = "Verify offline with the PoC rule enabled; this does not prove network acceptance"
    )]
    Verify {
        #[clap(long)]
        tx_bytes: String,
        #[clap(long, help = "Base64 encoded ML-DSA-65 PoC authenticator")]
        signature: String,
        #[clap(long)]
        author: MgoAddress,
    },
}

impl Mldsa65PocCommand {
    pub fn execute(self) -> Result<()> {
        let output = match self {
            Self::Keygen { out } => generate_key(&out)?,
            Self::Sign { key_file, tx_bytes } => {
                let seed = read_seed(&key_file)?;
                let key = Mldsa65KeyPair::from_seed(&seed);
                let data = decode_transaction_data(&tx_bytes)?;
                let authenticator = sign_transaction_data(&key, &data)?;
                json!({
                    "author": key.address(),
                    "signature": Base64::encode(authenticator.as_ref()),
                })
            }
            Self::Verify {
                tx_bytes,
                signature,
                author,
            } => {
                let data = decode_transaction_data(&tx_bytes)?;
                let bytes = decode_bounded(&signature, MAX_AUTHENTICATOR_BYTES)?;
                let authenticator = Mldsa65Authenticator::from_bytes(&bytes)
                    .context("Invalid ML-DSA-65 PoC authenticator")?;
                verify_transaction_data(&data, &authenticator, author)?;
                json!({
                    "author": author,
                    "valid": true,
                    "validation": "offline-mldsa65-poc",
                })
            }
        };
        println!("{}", serde_json::to_string(&output)?);
        Ok(())
    }
}

fn generate_key(path: &Path) -> Result<Value> {
    let mut seed = Zeroizing::new([0_u8; 32]);
    OsRng
        .try_fill_bytes(&mut *seed)
        .context("Cannot obtain operating-system randomness")?;
    write_seed(path, &seed)?;
    let key = Mldsa65KeyPair::from_seed(&seed);
    Ok(json!({
        "address": key.address(),
        "public_key": Base64::encode(key.public_key_bytes()),
    }))
}

#[cfg(unix)]
fn write_seed(path: &Path, seed: &[u8; 32]) -> Result<()> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .context("Cannot create a new private seed file; existing files are never overwritten")?;
    file.set_permissions(std::fs::Permissions::from_mode(0o600))
        .context("Cannot set private seed file permissions")?;
    file.write_all(seed)
        .context("Cannot write the private seed file")?;
    file.sync_all()
        .context("Cannot synchronize the private seed file")?;
    Ok(())
}

#[cfg(not(unix))]
fn write_seed(_path: &Path, _seed: &[u8; 32]) -> Result<()> {
    anyhow::bail!("PoC key generation requires Unix file permissions")
}

fn read_seed(path: &Path) -> Result<Zeroizing<[u8; 32]>> {
    let initial_metadata = path
        .symlink_metadata()
        .context("Cannot inspect the seed file")?;
    ensure!(
        initial_metadata.file_type().is_file(),
        "The seed must be a regular file, not a symbolic link"
    );
    let mut file = File::open(path).context("Cannot open the seed file")?;
    let metadata = file.metadata().context("Cannot inspect the seed file")?;
    ensure!(
        metadata.is_file() && metadata.len() == 32,
        "The PoC key format is exactly 32 raw seed bytes"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        ensure!(
            initial_metadata.dev() == metadata.dev() && initial_metadata.ino() == metadata.ino(),
            "The seed file changed while it was being opened"
        );
        ensure!(
            metadata.permissions().mode() & 0o077 == 0,
            "The seed file must not be accessible to group or other users"
        );
    }
    let mut seed = Zeroizing::new([0_u8; 32]);
    file.read_exact(&mut *seed)
        .context("Cannot read the complete seed")?;
    let mut excess = Zeroizing::new([0_u8; 1]);
    ensure!(
        file.read(&mut *excess)? == 0,
        "The PoC key format is exactly 32 raw seed bytes"
    );
    Ok(seed)
}

fn decode_bounded(encoded: &str, limit: usize) -> Result<Vec<u8>> {
    ensure!(
        encoded.len() <= ((limit + 2) / 3) * 4,
        "Base64 input exceeds the PoC size limit"
    );
    let decoded = Base64::decode(encoded).map_err(|_| anyhow::anyhow!("Invalid Base64 input"))?;
    ensure!(
        decoded.len() <= limit,
        "Decoded input exceeds the PoC size limit"
    );
    Ok(decoded)
}

pub fn decode_transaction_data(encoded: &str) -> Result<TransactionData> {
    let bytes = decode_bounded(encoded, MAX_TRANSACTION_DATA_BYTES)?;
    bcs::from_bytes(&bytes).context("Expected Base64 encoded BCS TransactionData")
}

pub fn sign_transaction_data(
    key: &Mldsa65KeyPair,
    data: &TransactionData,
) -> Result<Mldsa65Authenticator> {
    ensure!(
        data.sender() == key.address(),
        "The PoC key does not match the transaction sender"
    );
    ensure!(
        data.gas_owner() == data.sender(),
        "The single-signature PoC does not support sponsored transactions"
    );
    let authenticator = key
        .sign_secure(&IntentMessage::new(Intent::mgo_transaction(), data))
        .context("ML-DSA-65 PoC signing failed")?;
    check_signed_size(data, &authenticator)?;
    Ok(authenticator)
}

pub fn verify_transaction_data(
    data: &TransactionData,
    authenticator: &Mldsa65Authenticator,
    author: MgoAddress,
) -> Result<()> {
    ensure!(
        data.sender() == author,
        "The author does not match the transaction sender"
    );
    ensure!(
        data.gas_owner() == author,
        "The single-signature PoC does not support sponsored transactions"
    );
    check_signed_size(data, authenticator)?;
    GenericSignature::from(authenticator.clone())
        .verify_authenticator(
            &IntentMessage::new(Intent::mgo_transaction(), data),
            author,
            None,
            &VerifyParams::default().with_mldsa65(true),
        )
        .context("ML-DSA-65 PoC verification failed")
}

fn check_signed_size(data: &TransactionData, authenticator: &Mldsa65Authenticator) -> Result<()> {
    let transaction = Transaction::from_generic_sig_data(
        data.clone(),
        vec![GenericSignature::from(authenticator.clone())],
    );
    ensure!(
        transaction.data().serialized_size()? <= MAX_TRANSACTION_DATA_BYTES,
        "The complete sender-signed transaction exceeds the 128 KiB PoC size limit"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use mgo_types::base_types::random_object_ref;

    fn data(sender: MgoAddress) -> TransactionData {
        TransactionData::new_transfer_mgo(
            MgoAddress::random_for_testing_only(),
            sender,
            Some(10),
            random_object_ref(),
            100_000_000,
            1000,
        )
    }

    #[test]
    fn transaction_round_trip_rejects_wrong_author_and_tampering() {
        let key = Mldsa65KeyPair::from_seed(&[7; 32]);
        let data = data(key.address());
        let encoded = Base64::encode(bcs::to_bytes(&data).unwrap());
        let decoded = decode_transaction_data(&encoded).unwrap();
        let authenticator = sign_transaction_data(&key, &decoded).unwrap();
        verify_transaction_data(&decoded, &authenticator, key.address()).unwrap();
        assert!(verify_transaction_data(
            &decoded,
            &authenticator,
            MgoAddress::random_for_testing_only()
        )
        .is_err());
        let mut signature = authenticator.signature_bytes().to_vec();
        signature[0] ^= 1;
        let tampered =
            Mldsa65Authenticator::from_parts(authenticator.public_key_bytes(), &signature).unwrap();
        assert!(verify_transaction_data(&decoded, &tampered, key.address()).is_err());
        assert!(
            sign_transaction_data(&key, &self::data(MgoAddress::random_for_testing_only()))
                .is_err()
        );
    }

    #[test]
    fn oversized_and_non_transaction_inputs_are_rejected() {
        assert!(decode_transaction_data("not base64").is_err());
        assert!(decode_transaction_data(&Base64::encode([0_u8; 8])).is_err());
        assert!(decode_transaction_data(&Base64::encode(vec![
            0_u8;
            MAX_TRANSACTION_DATA_BYTES + 1
        ]))
        .is_err());
    }

    #[test]
    fn signature_and_bcs_overhead_count_toward_the_size_limit() {
        use mgo_types::transaction::{CallArg, ProgrammableTransaction};

        let key = Mldsa65KeyPair::from_seed(&[8; 32]);
        let data = TransactionData::new_programmable(
            key.address(),
            vec![random_object_ref()],
            ProgrammableTransaction {
                inputs: vec![CallArg::Pure(vec![0; MAX_TRANSACTION_DATA_BYTES - 1024])],
                commands: vec![],
            },
            100_000_000,
            1000,
        );
        assert!(bcs::serialized_size(&data).unwrap() < MAX_TRANSACTION_DATA_BYTES);
        let authenticator = key
            .sign_secure(&IntentMessage::new(Intent::mgo_transaction(), &data))
            .unwrap();
        assert!(sign_transaction_data(&key, &data).is_err());
        assert!(verify_transaction_data(&data, &authenticator, key.address()).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn keygen_creates_private_seed_and_only_public_output() {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("poc.seed");
        let output = generate_key(&path).unwrap();
        assert_eq!(output.as_object().unwrap().len(), 2);
        assert!(output.get("address").is_some());
        assert_eq!(
            Base64::decode(output["public_key"].as_str().unwrap())
                .unwrap()
                .len(),
            1952
        );
        assert_eq!(path.metadata().unwrap().len(), 32);
        assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        let original = read_seed(&path).unwrap();
        assert!(generate_key(&path).is_err());
        assert!(*read_seed(&path).unwrap() == *original);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(read_seed(&path).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn expanded_keys_and_symbolic_links_are_rejected() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("expanded.key");
        std::fs::write(&path, [0_u8; 64]).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(read_seed(&path).is_err());
        let link = directory.path().join("seed.link");
        symlink(&path, &link).unwrap();
        assert!(read_seed(&link).is_err());
        assert!(write_seed(&link, &[1; 32]).is_err());
    }
}
