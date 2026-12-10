// Copyright (c) MangoNet Labs Ltd.
// SPDX-License-Identifier: Apache-2.0

use anyhow::{ensure, Context, Result};
use clap::Subcommand;
use fastcrypto::encoding::{Base64, Encoding};
use mgo_sdk::mldsa65::{decode_transaction_data, sign_transaction, Mldsa65V1KeyPair};
use mgo_types::{base_types::MgoAddress, digests::CheckpointDigest};
use rand::{rngs::OsRng, RngCore};
use serde_json::{json, Value};
use std::{
    io::Read,
    path::{Path, PathBuf},
};
use zeroize::Zeroizing;

mod codec;

use codec::{CONTAINER_VERSION, MAX_CONTAINER_BYTES, MAX_PASSWORD_BYTES, MIN_PASSWORD_BYTES};

#[derive(Subcommand)]
pub enum PqKeyToolCommand {
    #[clap(about = "Create an encrypted V1 seed container in an owner-private directory")]
    Generate {
        #[clap(long)]
        out: PathBuf,
        #[clap(
            long,
            help = "Owner-private password file (12..1024 bytes; one final LF or CRLF is removed)"
        )]
        password_file: PathBuf,
    },
    #[clap(about = "Authenticate an encrypted container and display its public V1 identity")]
    Inspect {
        #[clap(long)]
        key_file: PathBuf,
        #[clap(long)]
        password_file: PathBuf,
    },
    #[clap(about = "Create a fresh encrypted backup, requiring the expected V1 address")]
    Backup {
        #[clap(long)]
        key_file: PathBuf,
        #[clap(long)]
        password_file: PathBuf,
        #[clap(long)]
        expected_address: MgoAddress,
        #[clap(long)]
        out: PathBuf,
        #[clap(long)]
        backup_password_file: PathBuf,
    },
    #[clap(
        about = "Restore an encrypted backup to a new container with the same expected V1 address"
    )]
    Restore {
        #[clap(long)]
        backup_file: PathBuf,
        #[clap(long)]
        backup_password_file: PathBuf,
        #[clap(long)]
        expected_address: MgoAddress,
        #[clap(long)]
        out: PathBuf,
        #[clap(long)]
        password_file: PathBuf,
    },
    #[clap(
        about = "Sign self-funded TransactionData offline for an explicitly trusted full genesis digest"
    )]
    Sign {
        #[clap(long)]
        key_file: PathBuf,
        #[clap(long)]
        password_file: PathBuf,
        #[clap(long)]
        expected_address: MgoAddress,
        #[clap(long)]
        genesis: CheckpointDigest,
        #[clap(long)]
        tx_bytes: String,
    },
}

impl PqKeyToolCommand {
    pub fn execute(self) -> Result<Value> {
        match self {
            Self::Generate { out, password_file } => {
                let password = read_password(&password_file)?;
                let mut seed = Zeroizing::new([0_u8; 32]);
                random(&mut *seed)?;
                save(&out, &seed, &password)?;
                Ok(public_identity(&seed))
            }
            Self::Inspect {
                key_file,
                password_file,
            } => {
                let seed = load(&key_file, &read_password(&password_file)?, None)?;
                Ok(public_identity(&seed))
            }
            Self::Backup {
                key_file,
                password_file,
                expected_address,
                out,
                backup_password_file,
            } => copy_container(
                &key_file,
                &password_file,
                expected_address,
                &out,
                &backup_password_file,
            ),
            Self::Restore {
                backup_file,
                backup_password_file,
                expected_address,
                out,
                password_file,
            } => copy_container(
                &backup_file,
                &backup_password_file,
                expected_address,
                &out,
                &password_file,
            ),
            Self::Sign {
                key_file,
                password_file,
                expected_address,
                genesis,
                tx_bytes,
            } => {
                let data = decode_transaction_data(&tx_bytes)?;
                let seed = load(
                    &key_file,
                    &read_password(&password_file)?,
                    Some(expected_address),
                )?;
                let key = Mldsa65V1KeyPair::from_seed(&seed);
                let transaction = sign_transaction(&key, genesis, data)?;
                let signature = transaction
                    .data()
                    .tx_signatures()
                    .first()
                    .context("The V1 signing result contains no signature")?;
                Ok(json!({
                    "address": key.address(), "profile": "mldsa65-v1", "genesis": genesis,
                    "signature": Base64::encode(signature.as_ref()),
                }))
            }
        }
    }
}

fn random(output: &mut [u8]) -> Result<()> {
    OsRng
        .try_fill_bytes(output)
        .context("Cannot obtain operating-system randomness")
}

fn public_identity(seed: &[u8; 32]) -> Value {
    let key = Mldsa65V1KeyPair::from_seed(seed);
    json!({"address": key.address(), "public_key": Base64::encode(key.public_key_bytes()),
           "profile": "mldsa65-v1", "container_version": CONTAINER_VERSION})
}

fn read_password(path: &Path) -> Result<Zeroizing<Vec<u8>>> {
    let mut password = read_private(path, MAX_PASSWORD_BYTES + 2)?;
    if password.last() == Some(&b'\n') {
        password.pop();
        if password.last() == Some(&b'\r') {
            password.pop();
        }
    }
    ensure!(
        (MIN_PASSWORD_BYTES..=MAX_PASSWORD_BYTES).contains(&password.len()),
        "Password files must contain 12..1024 password bytes"
    );
    Ok(password)
}

fn load(path: &Path, password: &[u8], expected: Option<MgoAddress>) -> Result<Zeroizing<[u8; 32]>> {
    let opened = codec::decode(
        &read_private(path, MAX_CONTAINER_BYTES)?,
        password,
        expected.map(MgoAddress::to_inner),
    )?;
    ensure!(
        Mldsa65V1KeyPair::from_seed(&opened.seed)
            .address()
            .to_inner()
            == opened.address,
        "Authenticated seed address mismatch"
    );
    Ok(opened.seed)
}

fn save(path: &Path, seed: &[u8; 32], password: &[u8]) -> Result<()> {
    let mut salt = [0; 16];
    let mut nonce = [0; 12];
    random(&mut salt)?;
    random(&mut nonce)?;
    let address = Mldsa65V1KeyPair::from_seed(seed).address().to_inner();
    write_private_atomic(path, &codec::encode(seed, password, address, salt, nonce)?)
}

fn copy_container(
    source: &Path,
    password_file: &Path,
    expected: MgoAddress,
    destination: &Path,
    destination_password_file: &Path,
) -> Result<Value> {
    let seed = load(source, &read_password(password_file)?, Some(expected))?;
    let destination_password = read_password(destination_password_file)?;
    save(destination, &seed, &destination_password)?;
    Ok(public_identity(&seed))
}

pub(crate) fn authenticate_v1_address(
    key_file: &Path,
    password_file: &Path,
    expected_address: MgoAddress,
) -> Result<()> {
    let _seed = load(
        key_file,
        &read_password(password_file)?,
        Some(expected_address),
    )?;
    Ok(())
}

#[cfg(unix)]
pub(crate) fn read_private(path: &Path, limit: usize) -> Result<Zeroizing<Vec<u8>>> {
    use std::{
        fs::OpenOptions,
        os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    };
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
        .context("Cannot open an owner-private regular file without following links")?;
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_file()
            && metadata.uid() == unsafe { libc::geteuid() }
            && matches!(metadata.permissions().mode() & 0o7777, 0o400 | 0o600),
        "Require an owner-owned regular file with mode 0400 or 0600"
    );
    ensure!(
        metadata.len() <= limit as u64,
        "Private input exceeds its size bound"
    );
    let mut bytes = Zeroizing::new(Vec::with_capacity(limit + 1));
    file.take(limit as u64 + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() <= limit,
        "Private input grew beyond its size bound"
    );
    Ok(bytes)
}

#[cfg(unix)]
pub(crate) fn write_private_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::{
        ffi::CString,
        fs::{File, OpenOptions},
        io::Write,
        os::{
            fd::{AsRawFd, FromRawFd},
            unix::{
                ffi::OsStrExt,
                fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
            },
        },
    };
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let directory = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(parent)
        .context("Cannot open the private output directory without following links")?;
    let metadata = directory.metadata()?;
    ensure!(
        metadata.uid() == unsafe { libc::geteuid() } && metadata.permissions().mode() & 0o077 == 0,
        "Create the output directory with owner-only permissions before generating an account"
    );
    let name = CString::new(
        path.file_name()
            .context("A new output filename is required")?
            .as_bytes(),
    )?;
    let mut token = [0_u8; 16];
    random(&mut token)?;
    let temporary = CString::new(format!(
        ".mgo-pq-{}",
        token.iter().map(|b| format!("{b:02x}")).collect::<String>()
    ))?;
    let fd = unsafe {
        libc::openat(
            directory.as_raw_fd(),
            temporary.as_ptr(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o600,
        )
    };
    ensure!(fd >= 0, "Cannot create a new private temporary container");
    struct Cleanup {
        directory: File,
        name: CString,
    }
    impl Drop for Cleanup {
        fn drop(&mut self) {
            unsafe {
                libc::unlinkat(self.directory.as_raw_fd(), self.name.as_ptr(), 0);
            }
        }
    }
    let cleanup = Cleanup {
        directory,
        name: temporary,
    };
    let mut file = unsafe { File::from_raw_fd(fd) };
    file.set_permissions(std::fs::Permissions::from_mode(0o600))
        .context("Cannot set private container permissions")?;
    file.write_all(bytes)
        .context("Cannot write encrypted container")?;
    file.sync_all()
        .context("Cannot synchronize encrypted container")?;
    let result = unsafe {
        libc::linkat(
            cleanup.directory.as_raw_fd(),
            cleanup.name.as_ptr(),
            cleanup.directory.as_raw_fd(),
            name.as_ptr(),
            0,
        )
    };
    if result != 0 {
        return Err(std::io::Error::last_os_error())
            .context("Cannot publish a new container; existing paths are never overwritten");
    }
    cleanup
        .directory
        .sync_all()
        .context("Cannot synchronize private output directory")?;
    Ok(())
}

#[cfg(not(unix))]
pub(crate) fn read_private(_path: &Path, _limit: usize) -> Result<Zeroizing<Vec<u8>>> {
    anyhow::bail!(
        "Encrypted V1 account files currently require Unix owner-private file permissions"
    )
}

#[cfg(not(unix))]
pub(crate) fn write_private_atomic(_path: &Path, _bytes: &[u8]) -> Result<()> {
    anyhow::bail!(
        "Encrypted V1 account files currently require Unix owner-private file permissions"
    )
}

#[cfg(all(test, unix))]
#[path = "unit_tests/pq_keytool_tests.rs"]
mod tests;
