// Copyright (c) MangoNet Labs Ltd.
// SPDX-License-Identifier: Apache-2.0

//! Preview and reconcile one self-funded MGO transfer to a new PQ account.
//!
//! The second half of this module migrates ordinary Move objects in one
//! canonical batch and keeps a private journal state machine that always
//! persists its dispatch record before any network submission (WP03).

use anyhow::{bail, ensure, Context, Result};
use fastcrypto::{
    encoding::{Encoding, Hex},
    hash::{HashFunction, Sha256},
};
use jsonrpsee::{
    core::Error as RpcError,
    types::error::{CallError, INVALID_PARAMS_CODE},
};
use mgo_json_rpc_types::{
    BalanceChange, MgoObjectData, MgoObjectDataOptions, MgoTransactionBlockEffectsAPI,
    MgoTransactionBlockResponse, MgoTransactionBlockResponseOptions, ObjectChange,
};
use mgo_types::{
    base_types::{MgoAddress, ObjectID, ObjectRef},
    crypto::Signature,
    digests::{CheckpointDigest, TransactionDigest},
    error::MgoError,
    gas_coin::{GasCoin, GAS},
    messages_checkpoint::CheckpointSequenceNumber,
    object::Owner,
    programmable_transaction_builder::ProgrammableTransactionBuilder,
    quorum_driver_types::ExecuteTransactionRequestType,
    signature::{AuthenticatorTrait, VerifyParams},
    transaction::{ObjectArg, Transaction, TransactionData},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use crate::{
    error::Error,
    mldsa65::{require_active_network, require_full_genesis},
    MgoClient,
};

const PLAN_VERSION: u8 = 1;
const APPROVAL_DOMAIN: &[u8] = b"Mango-MGO-Migration-Preview-v1\0";

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MgoMigrationPlan {
    pub version: u8,
    pub genesis: CheckpointDigest,
    pub source: MgoAddress,
    pub destination: MgoAddress,
    pub coin: ObjectRef,
    pub amount: u64,
    pub gas_budget: u64,
    pub gas_price: u64,
}

impl MgoMigrationPlan {
    pub fn unsigned_transaction(&self) -> Result<TransactionData> {
        ensure!(
            self.version == PLAN_VERSION,
            "Unsupported migration plan version"
        );
        check_addresses(self.source, self.destination)?;
        minimum_balance(self.amount, self.gas_budget)?;
        ensure!(self.gas_price > 0, "Expected a positive gas price");
        Ok(TransactionData::new_transfer_mgo(
            self.destination,
            self.source,
            Some(self.amount),
            self.coin,
            self.gas_budget,
            self.gas_price,
        ))
    }

    /// Approval binds all preview fields, including the full genesis and the coin version.
    pub fn approval(&self) -> Result<String> {
        self.unsigned_transaction()?;
        let mut hash = Sha256::default();
        hash.update(APPROVAL_DOMAIN);
        hash.update(bcs::to_bytes(self)?);
        Ok(Hex::encode(hash.finalize().digest))
    }

    pub fn digest(&self) -> Result<TransactionDigest> {
        let tx = Transaction::from_generic_sig_data(self.unsigned_transaction()?, vec![]);
        Ok(*tx.digest())
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum MigrationStatus {
    Pending {
        digest: TransactionDigest,
    },
    Finalized {
        digest: TransactionDigest,
        checkpoint: CheckpointSequenceNumber,
        checkpoint_digest: CheckpointDigest,
        source: MgoAddress,
        destination: MgoAddress,
        received_coin: ObjectID,
        amount: u64,
    },
    Failed {
        digest: TransactionDigest,
        checkpoint: CheckpointSequenceNumber,
        checkpoint_digest: CheckpointDigest,
    },
}

/// Preview the exact input coin and price and simulate the transfer without a signature.
pub async fn preview_mgo_migration(
    client: &MgoClient,
    genesis: CheckpointDigest,
    source: MgoAddress,
    destination: MgoAddress,
    coin: ObjectID,
    amount: u64,
    gas_budget: u64,
) -> Result<MgoMigrationPlan> {
    check_addresses(source, destination)?;
    let minimum = minimum_balance(amount, gas_budget)?;
    require_active_network(client, genesis).await?;
    let coin = read_source_coin(client, source, coin, minimum).await?;
    let gas_price = client.read_api().get_reference_gas_price().await?;
    let plan = MgoMigrationPlan {
        version: PLAN_VERSION,
        source,
        destination,
        genesis,
        coin,
        amount,
        gas_budget,
        gas_price,
    };
    check_preview(client, &plan, plan.unsigned_transaction()?).await?;
    Ok(plan)
}

/// Refuse a changed coin, price or network before requesting source authorization.
pub async fn revalidate_mgo_migration(
    client: &MgoClient,
    plan: &MgoMigrationPlan,
) -> Result<TransactionData> {
    let data = plan.unsigned_transaction()?;
    require_active_network(client, plan.genesis).await?;
    let coin = read_source_coin(
        client,
        plan.source,
        plan.coin.0,
        minimum_balance(plan.amount, plan.gas_budget)?,
    )
    .await
    .context("Source coin changed since preview or is unavailable")?;
    ensure!(coin == plan.coin, "Source coin changed since preview");
    ensure!(
        client.read_api().get_reference_gas_price().await? == plan.gas_price,
        "Reference gas price changed since preview"
    );
    check_preview(client, plan, data.clone()).await?;
    Ok(data)
}

/// Submit the previously approved classical signature once. Persist the attempt before calling.
pub async fn submit_mgo_migration(
    client: &MgoClient,
    plan: &MgoMigrationPlan,
    signature: Signature,
) -> Result<()> {
    let tx =
        Transaction::from_generic_sig_data(plan.unsigned_transaction()?, vec![signature.into()]);
    tx.data().tx_signatures()[0]
        .verify_authenticator(
            tx.data().intent_message(),
            plan.source,
            None,
            &VerifyParams::default(),
        )
        .context("Invalid classical source authorization")?;
    require_active_network(client, plan.genesis).await?;

    let digest = *tx.digest();
    let response = client
        .quorum_driver_api()
        .execute_transaction_block(
            tx,
            MgoTransactionBlockResponseOptions::new().with_effects(),
            Some(ExecuteTransactionRequestType::WaitForEffectsCert),
        )
        .await?;
    ensure!(
        response.digest == digest,
        "Unexpected migration response digest"
    );
    Ok(())
}

/// Reconcile the original digest without submitting or signing another transaction.
pub async fn migration_status(
    client: &MgoClient,
    plan: &MgoMigrationPlan,
) -> Result<MigrationStatus> {
    let digest = plan.digest()?;
    require_full_genesis(client, plan.genesis).await?;
    let observed = client
        .read_api()
        .get_transaction_with_options(
            digest,
            MgoTransactionBlockResponseOptions::new()
                .with_effects()
                .with_object_changes()
                .with_balance_changes(),
        )
        .await;
    let response = match observed {
        Ok(response) => response,
        Err(Error::RpcError(RpcError::Call(CallError::Custom(error))))
            if error.code() == INVALID_PARAMS_CODE
                && error.message() == (MgoError::TransactionNotFound { digest }).to_string() =>
        {
            return Ok(MigrationStatus::Pending { digest });
        }
        Err(error) => return Err(error).context("Cannot read migration status"),
    };
    ensure!(
        response.digest == digest,
        "Unexpected migration status digest"
    );
    let Some(sequence) = response.checkpoint else {
        return Ok(MigrationStatus::Pending { digest });
    };
    let checkpoint = client.read_api().get_checkpoint(sequence.into()).await?;
    ensure!(
        checkpoint.sequence_number == sequence && checkpoint.transactions.contains(&digest),
        "Migration digest is missing from the reported checkpoint"
    );
    let effects = response
        .effects
        .context("Missing checkpointed migration effects")?;
    ensure!(
        *effects.transaction_digest() == digest,
        "Unexpected migration effects digest"
    );
    if !effects.status().is_ok() {
        return Ok(MigrationStatus::Failed {
            digest,
            checkpoint: sequence,
            checkpoint_digest: checkpoint.digest,
        });
    }
    check_destination_balance(
        plan,
        &response
            .balance_changes
            .context("Missing migration balance changes")?,
    )?;

    let changes = response
        .object_changes
        .context("Missing migration object changes")?;
    let mut outputs = changes.into_iter().filter_map(|change| match change {
        ObjectChange::Created {
            sender,
            owner: Owner::AddressOwner(owner),
            object_type,
            object_id,
            version,
            digest,
            ..
        } if sender == plan.source
            && owner == plan.destination
            && GasCoin::is_gas_coin(&object_type) =>
        {
            Some((object_id, version, digest))
        }
        _ => None,
    });
    let received = outputs
        .next()
        .context("Missing approved destination coin")?;
    ensure!(
        outputs.next().is_none(),
        "Migration output coin is ambiguous"
    );
    ensure!(
        effects
            .created()
            .iter()
            .any(|output| output.reference.to_object_ref() == received
                && output.owner == Owner::AddressOwner(plan.destination)),
        "Migration object changes disagree with the checkpointed execution effects"
    );
    Ok(MigrationStatus::Finalized {
        digest,
        checkpoint: sequence,
        checkpoint_digest: checkpoint.digest,
        source: plan.source,
        destination: plan.destination,
        received_coin: received.0,
        amount: plan.amount,
    })
}

fn check_addresses(source: MgoAddress, destination: MgoAddress) -> Result<()> {
    ensure!(
        source != destination && source != MgoAddress::ZERO && destination != MgoAddress::ZERO,
        "Migration requires distinct nonzero source and destination addresses"
    );
    Ok(())
}

fn minimum_balance(amount: u64, gas_budget: u64) -> Result<u64> {
    ensure!(
        amount > 0 && gas_budget > 0,
        "Amount and gas budget must both be positive"
    );
    amount
        .checked_add(gas_budget)
        .context("Amount and gas budget overflow")
}

async fn read_source_coin(
    client: &MgoClient,
    source: MgoAddress,
    coin: ObjectID,
    minimum: u64,
) -> Result<ObjectRef> {
    let data = client
        .read_api()
        .get_object_with_options(
            coin,
            MgoObjectDataOptions::new()
                .with_type()
                .with_owner()
                .with_content(),
        )
        .await?
        .data
        .context("Source coin is unavailable")?;
    ensure!(
        data.object_id == coin
            && data.owner == Some(Owner::AddressOwner(source))
            && data.is_gas_coin(),
        "Expected an address-owned MGO coin belonging to the source"
    );
    let gas = GasCoin::try_from(&data)?;
    ensure!(
        *gas.id() == coin && gas.value() >= minimum,
        "Source coin does not cover amount and gas budget"
    );
    Ok(data.object_ref())
}

async fn check_preview(
    client: &MgoClient,
    plan: &MgoMigrationPlan,
    data: TransactionData,
) -> Result<()> {
    let report = client
        .read_api()
        .dry_run_transaction_block(data)
        .await
        .context("Migration dry run failed")?;
    ensure!(
        *report.effects.transaction_digest() == plan.digest()?,
        "Migration dry run did not return the approved transaction digest"
    );
    ensure!(
        report.effects.status().is_ok(),
        "Migration dry run did not execute successfully"
    );
    check_destination_balance(plan, &report.balance_changes)
}

fn check_destination_balance(plan: &MgoMigrationPlan, changes: &[BalanceChange]) -> Result<()> {
    let owner = Owner::AddressOwner(plan.destination);
    let mut matches = changes
        .iter()
        .filter(|change| change.owner == owner && GAS::is_gas_type(&change.coin_type));
    let amount = matches.next().map(|change| change.amount);
    ensure!(
        amount == Some(i128::from(plan.amount)) && matches.next().is_none(),
        "Migration receipt does not show the approved MGO amount at the destination"
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// WP03: ordinary Move object batch migration with a persist-before-send
// journal. The journal claims every transaction, object and gas input with
// atomic no-replace file creation before any submission can happen, and a
// submission is only reachable through a persisted dispatch record.
// ---------------------------------------------------------------------------

const OBJECT_PLAN_VERSION: u8 = 1;
const JOURNAL_RECORD_VERSION: u8 = 1;
const OBJECT_APPROVAL_DOMAIN: &[u8] = b"Mango-PQ-Object-Batch-Migration-Preview-v1\0";
const OBJECT_TX_RESERVATION_DOMAIN: &[u8] =
    b"Mango-PQ-Object-Batch-Migration-Tx-Reservation-v1\0";
const OBJECT_INPUT_RESERVATION_DOMAIN: &[u8] =
    b"Mango-PQ-Object-Batch-Migration-Object-Reservation-v1\0";
const OBJECT_GAS_RESERVATION_DOMAIN: &[u8] =
    b"Mango-PQ-Object-Batch-Migration-Gas-Reservation-v1\0";
const MAX_JOURNAL_BYTES: usize = 64 * 1024;

/// One canonical batch of ordinary Move objects moving from a classical
/// source to a restored PQ destination. The list of objects is always sorted
/// by object ID and free of duplicates, so one object set has exactly one
/// canonical approval, one exact `TransactionData` and one transaction digest.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ObjectBatchPlan {
    pub version: u8,
    pub genesis: CheckpointDigest,
    pub source: MgoAddress,
    pub destination: MgoAddress,
    pub objects: Vec<ObjectRef>,
    pub gas: ObjectRef,
    pub gas_budget: u64,
    pub gas_price: u64,
}

impl ObjectBatchPlan {
    /// Build the canonical plan. Object references are sorted by object ID;
    /// duplicated object IDs are rejected rather than silently dropped, and
    /// the gas reference must stay independent of the migrated objects.
    pub fn new(
        genesis: CheckpointDigest,
        source: MgoAddress,
        destination: MgoAddress,
        mut objects: Vec<ObjectRef>,
        gas: ObjectRef,
        gas_budget: u64,
        gas_price: u64,
    ) -> Result<Self> {
        check_addresses(source, destination)?;
        ensure!(
            gas_budget > 0 && gas_price > 0,
            "Expected a positive gas budget and gas price"
        );
        ensure!(
            !objects.is_empty(),
            "An object batch must migrate at least one ordinary Move object"
        );
        objects.sort_by_key(|object| object.0);
        for pair in objects.windows(2) {
            ensure!(
                pair[0].0 != pair[1].0,
                "Duplicate object ID {} in the migration batch",
                pair[0].0
            );
        }
        ensure!(
            objects.iter().all(|object| object.0 != gas.0),
            "The gas reference must be independent of the migrated objects"
        );
        let plan = Self {
            version: OBJECT_PLAN_VERSION,
            genesis,
            source,
            destination,
            objects,
            gas,
            gas_budget,
            gas_price,
        };
        plan.validate_canonical()?;
        Ok(plan)
    }

    fn validate_canonical(&self) -> Result<()> {
        ensure!(
            self.version == OBJECT_PLAN_VERSION,
            "Unsupported object batch plan version"
        );
        check_addresses(self.source, self.destination)?;
        ensure!(
            self.gas_budget > 0 && self.gas_price > 0 && !self.objects.is_empty(),
            "Object batch plans require objects, a gas budget and a gas price"
        );
        let mut sorted = self.objects.clone();
        sorted.sort_by_key(|object| object.0);
        ensure!(
            sorted == self.objects,
            "Object batch plans must list objects in canonical deduplicated order"
        );
        for pair in self.objects.windows(2) {
            ensure!(
                pair[0].0 != pair[1].0,
                "Duplicate object ID {} in the migration batch",
                pair[0].0
            );
        }
        ensure!(
            self.objects.iter().all(|object| object.0 != self.gas.0),
            "The gas reference must be independent of the migrated objects"
        );
        Ok(())
    }

    /// The exact approved transaction: every recorded object reference is an
    /// input of one transfer to the recorded destination.
    pub fn unsigned_transaction(&self) -> Result<TransactionData> {
        self.validate_canonical()?;
        let mut builder = ProgrammableTransactionBuilder::new();
        let args = self
            .objects
            .iter()
            .map(|object| builder.obj(ObjectArg::ImmOrOwnedObject(*object)))
            .collect::<Result<Vec<_>>>()?;
        builder.transfer_args(self.destination, args);
        Ok(TransactionData::new_programmable(
            self.source,
            vec![self.gas],
            builder.finish(),
            self.gas_budget,
            self.gas_price,
        ))
    }

    /// Approval binds the full genesis, source, destination, the sorted
    /// object ID/version/digest list, and the independent gas reference,
    /// price and budget.
    pub fn approval(&self) -> Result<String> {
        self.unsigned_transaction()?;
        let mut hash = Sha256::default();
        hash.update(OBJECT_APPROVAL_DOMAIN);
        hash.update(bcs::to_bytes(self)?);
        Ok(Hex::encode(hash.finalize().digest))
    }

    pub fn digest(&self) -> Result<TransactionDigest> {
        let tx = Transaction::from_generic_sig_data(self.unsigned_transaction()?, vec![]);
        Ok(*tx.digest())
    }

    fn attempt_record(&self) -> Result<ObjectBatchAttempt> {
        Ok(ObjectBatchAttempt {
            version: JOURNAL_RECORD_VERSION,
            approval: self.approval()?,
            digest: self.digest()?,
            genesis: self.genesis,
            source: self.source,
            destination: self.destination,
            objects: self.objects.clone(),
            gas: self.gas,
            gas_budget: self.gas_budget,
            gas_price: self.gas_price,
        })
    }
}

/// The persisted claim for one approved batch. Every reservation file of a
/// batch carries these exact bytes, so within one reservation namespace (the
/// plan directory by default, or a shared `--reservation-root`) a second plan
/// over the same input is refused while re-running the same plan stays
/// idempotent. Two plans reserving the same input in *different* namespaces
/// do not see each other; use one shared reservation root when several plans
/// must contend for the same inputs.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ObjectBatchAttempt {
    pub version: u8,
    pub approval: String,
    pub digest: TransactionDigest,
    pub genesis: CheckpointDigest,
    pub source: MgoAddress,
    pub destination: MgoAddress,
    pub objects: Vec<ObjectRef>,
    pub gas: ObjectRef,
    pub gas_budget: u64,
    pub gas_price: u64,
}

/// Persisted immediately before the first submission. Its existence means a
/// submission may already have happened, so it is the boundary between
/// "proven not dispatched" and "outcome unknown".
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ObjectBatchDispatch {
    pub version: u8,
    pub approval: String,
    pub digest: TransactionDigest,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ObjectBatchReceiptOutcome {
    Confirmed,
    Failed,
}

/// Self-contained archive of one settled batch. It is written after the
/// original digest is verified and stays verifiable from chain history even
/// after the objects are transferred onward.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ObjectBatchReceipt {
    pub version: u8,
    pub approval: String,
    pub digest: TransactionDigest,
    pub genesis: CheckpointDigest,
    pub source: MgoAddress,
    pub destination: MgoAddress,
    pub inputs: Vec<ObjectRef>,
    pub gas: ObjectRef,
    pub gas_budget: u64,
    pub gas_price: u64,
    pub outcome: ObjectBatchReceiptOutcome,
    pub checkpoint: CheckpointSequenceNumber,
    pub checkpoint_digest: CheckpointDigest,
    /// Output reference per recorded input, in input order; empty on failure.
    pub outputs: Vec<ObjectRef>,
}

/// Resume view of a pre-WP03 journal record (written after the fact by the
/// old example path). It is parsed compatibly and treated as dispatch
/// evidence; it is never rewritten in place.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LegacyObjectBatchAttempt {
    pub genesis: CheckpointDigest,
    pub digest: TransactionDigest,
    pub owner: MgoAddress,
    pub objects: Vec<ObjectID>,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum JournalRecord {
    ObjectBatchAttempt(ObjectBatchAttempt),
    ObjectBatchDispatch(ObjectBatchDispatch),
    ObjectBatchReceipt(ObjectBatchReceipt),
}

enum ParsedJournalRecord {
    Modern(JournalRecord),
    Legacy(LegacyObjectBatchAttempt),
}

fn parse_journal_record(bytes: &[u8], label: &str) -> Result<ParsedJournalRecord> {
    if let Ok(record) = serde_json::from_slice::<JournalRecord>(bytes) {
        let supported = match &record {
            JournalRecord::ObjectBatchAttempt(record) => record.version,
            JournalRecord::ObjectBatchDispatch(record) => record.version,
            JournalRecord::ObjectBatchReceipt(record) => record.version,
        };
        ensure!(
            serde_json::to_vec(&record)? == bytes,
            "Migration journal record {label} must use its exact canonical JSON encoding"
        );
        ensure!(
            supported == JOURNAL_RECORD_VERSION,
            "Migration journal record {label} uses journal version {supported}; \
             keep the file and handle it through explicit migration or inspection"
        );
        return Ok(ParsedJournalRecord::Modern(record));
    }
    if let Ok(legacy) = serde_json::from_slice::<LegacyObjectBatchAttempt>(bytes) {
        ensure!(
            serde_json::to_vec(&legacy)? == bytes,
            "Legacy migration journal record {label} must use its exact canonical JSON encoding"
        );
        return Ok(ParsedJournalRecord::Legacy(legacy));
    }
    bail!(
        "Migration journal record {label} is not a supported object batch format; \
         keep the file and handle it through explicit migration or inspection"
    )
}

fn journal_directory(path: &Path) -> Result<&Path> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    Ok(parent)
}

/// Resolve a journal directory to its canonical absolute form. Every
/// reservation namespace is stored, compared and claimed in this form, so a
/// plan's claims stay bound to exactly one directory even when a later
/// process reads the record from a different working directory. The
/// directory must already exist: `check_journal_directory` runs first.
fn canonical_journal_path(path: &Path) -> Result<PathBuf> {
    std::fs::canonicalize(path).with_context(|| {
        format!(
            "Cannot resolve the journal directory {}; it must be an existing directory",
            path.display()
        )
    })
}

/// Journal writes live in an owner-private directory with mode 0700 and are
/// created with atomic no-replace semantics (create_new) at mode 0600. Each
/// write is flushed with `fsync` on the file and its directory before the
/// call returns, so a persisted record is durable before any submission.
#[cfg(unix)]
fn check_journal_directory(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let metadata = std::fs::metadata(path).with_context(|| {
        format!("Cannot inspect the private journal directory {}", path.display())
    })?;
    ensure!(
        metadata.is_dir(),
        "The journal path {} is not a directory",
        path.display()
    );
    let mode = metadata.permissions().mode() & 0o7777;
    ensure!(
        mode == 0o700,
        "The private journal directory {} must use owner-only mode 0700 (found {mode:04o})",
        path.display()
    );
    Ok(())
}

#[cfg(unix)]
fn claim_journal_file(path: &Path, bytes: &[u8]) -> Result<JournalClaim> {
    use std::{
        io::Write,
        os::unix::fs::{OpenOptionsExt, PermissionsExt},
        sync::atomic::{AtomicU64, Ordering},
    };
    static STAGING: AtomicU64 = AtomicU64::new(0);
    let directory = journal_directory(path)?;
    check_journal_directory(directory)?;
    // Stage the complete record in a private temporary file and publish it
    // with an atomic no-replace hard link. A competing process therefore
    // never observes a half-written record: the published name either does
    // not exist yet or already carries the complete bytes.
    for attempt in 0..64_u32 {
        let temporary = directory.join(format!(
            ".pq-journal-{:x}-{:x}-{attempt}.tmp",
            std::process::id(),
            STAGING.fetch_add(1, Ordering::Relaxed),
        ));
        let mut file = match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temporary)
        {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("Cannot stage the private journal file {}", path.display())
                })
            }
        };
        file.write_all(bytes).with_context(|| {
            format!("Cannot write the private journal file {}", path.display())
        })?;
        file.sync_all()
            .with_context(|| format!("Cannot flush the private journal file {}", path.display()))?;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))
            .with_context(|| format!("Cannot restrict the private journal file {}", path.display()))?;
        drop(file);
        let published = std::fs::hard_link(&temporary, path);
        let _ = std::fs::remove_file(&temporary);
        match published {
            Ok(()) => {
                std::fs::File::open(directory)
                    .and_then(|directory| directory.sync_all())
                    .with_context(|| {
                        format!("Cannot synchronize the journal directory {}", path.display())
                    })?;
                let metadata = std::fs::symlink_metadata(path)?;
                ensure!(
                    metadata.is_file() && metadata.permissions().mode() & 0o7777 == 0o600,
                    "The private journal file {} must use mode 0600",
                    path.display()
                );
                return Ok(JournalClaim::Written);
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                return Ok(JournalClaim::AlreadyExists);
            }
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("Cannot publish the private journal file {}", path.display())
                })
            }
        }
    }
    bail!(
        "Cannot stage the private journal file {}",
        path.display()
    )
}

#[cfg(not(unix))]
fn check_journal_directory(_path: &Path) -> Result<()> {
    bail!("Object batch journals currently require Unix owner-private file permissions")
}

#[cfg(not(unix))]
fn claim_journal_file(_path: &Path, _bytes: &[u8]) -> Result<JournalClaim> {
    bail!("Object batch journals currently require Unix owner-private file permissions")
}

#[derive(Debug, Eq, PartialEq)]
enum JournalClaim {
    Written,
    AlreadyExists,
}

#[cfg(unix)]
fn read_journal_file(path: &Path) -> Result<Option<Vec<u8>>> {
    use std::{
        io::Read,
        os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    };
    let link = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error)
                .with_context(|| format!("Cannot inspect the journal file {}", path.display()))
        }
    };
    // Refuse symlinks and other non-regular entries before opening.
    ensure!(
        link.file_type().is_file(),
        "Journal file {} must be a regular file, never a link",
        path.display()
    );
    let directory = std::fs::metadata(journal_directory(path)?)
        .with_context(|| format!("Cannot inspect the journal directory of {}", path.display()))?;
    // The check above and this open are two steps, so open with O_NOFOLLOW:
    // an entry swapped for a symlink in between is refused by the kernel
    // instead of being followed. Same rule the keytool uses for private
    // input; Unix only, where the flag exists on every supported target.
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .with_context(|| {
            format!(
                "Cannot open the journal file {} without following links",
                path.display()
            )
        })?;
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_file()
            && metadata.uid() == directory.uid()
            && matches!(metadata.permissions().mode() & 0o7777, 0o400 | 0o600),
        "Journal file {} must be owned like its journal directory with mode 0400 or 0600",
        path.display()
    );
    ensure!(
        metadata.len() <= MAX_JOURNAL_BYTES as u64,
        "Journal file {} exceeds its size bound",
        path.display()
    );
    let mut bytes = Vec::new();
    file.take(MAX_JOURNAL_BYTES as u64 + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() <= MAX_JOURNAL_BYTES,
        "Journal file {} grew beyond its size bound",
        path.display()
    );
    Ok(Some(bytes))
}

#[cfg(not(unix))]
fn read_journal_file(_path: &Path) -> Result<Option<Vec<u8>>> {
    bail!("Object batch journals currently require Unix owner-private file permissions")
}

/// Read-only view of one plan's journal files.
#[derive(Clone, Debug, Default)]
pub struct ObjectBatchJournalState {
    pub attempt: Option<ObjectBatchAttempt>,
    pub dispatch: Option<ObjectBatchDispatch>,
    pub receipt: Option<ObjectBatchReceipt>,
    pub legacy: Option<LegacyObjectBatchAttempt>,
    pub reservations_present: usize,
}

impl ObjectBatchJournalState {
    /// True when persistent state admits that a submission may have reached
    /// the network. Only a journal without any dispatch evidence can prove
    /// that the approved transaction was never sent.
    pub fn dispatch_recorded(&self) -> bool {
        self.dispatch.is_some() || self.receipt.is_some() || self.legacy.is_some()
    }
}

/// The proof that a dispatch record for this exact approval and digest is
/// persisted. [`submit_object_batch`] consumes it, so no submission can
/// happen before the journal record exists.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DispatchTicket {
    approval: String,
    digest: TransactionDigest,
}

impl DispatchTicket {
    pub fn approval(&self) -> &str {
        &self.approval
    }

    pub fn digest(&self) -> TransactionDigest {
        self.digest
    }
}

/// Result of claiming the dispatch record: exactly one claimant across all
/// processes ever receives `Fresh` for one approval and digest.
#[derive(Clone, Debug)]
pub enum DispatchClaim {
    Fresh(DispatchTicket),
    AlreadyDispatched(DispatchTicket),
}

#[derive(Debug)]
pub struct ReserveOutcome {
    pub newly_written: usize,
    pub preexisting: usize,
}

/// Private journal for one approved object batch.
#[derive(Debug)]
pub struct ObjectBatchJournal {
    plan: ObjectBatchPlan,
    approval: String,
    digest: TransactionDigest,
    attempt_path: PathBuf,
    dispatch_path: PathBuf,
    receipt_path: PathBuf,
    root_record_path: PathBuf,
    namespace: PathBuf,
    record_bytes: Vec<u8>,
    reservation_paths: Vec<PathBuf>,
}

impl ObjectBatchJournal {
    /// Open the journal beside the plan file. The parent directory must use
    /// owner-only mode 0700 before any record is written.
    pub fn open(plan_path: &Path, plan: &ObjectBatchPlan) -> Result<Self> {
        Self::open_in(None, plan_path, plan)
    }

    /// Open the journal with an explicit reservation namespace. The
    /// namespace decides where the content-addressed reservation and dispatch
    /// records live: the plan directory by default, or a shared
    /// owner-private (0700) `reservation_root` when several plans must
    /// contend for the same inputs across processes and directories. A plan
    /// bound to a shared root records it in `<plan>.root` and later opens
    /// adopt the recorded root, so `status` can never look in the wrong
    /// namespace. The namespace cannot change after the first claim.
    ///
    /// Every namespace is resolved to its canonical absolute form here, once,
    /// so neither an explicit root nor a recorded root can drift with the
    /// working directory of the process that opens the journal.
    pub fn open_in(
        reservation_root: Option<&Path>,
        plan_path: &Path,
        plan: &ObjectBatchPlan,
    ) -> Result<Self> {
        plan.validate_canonical()?;
        let plan_directory = journal_directory(plan_path)?.to_path_buf();
        check_journal_directory(&plan_directory)?;
        let plan_directory = canonical_journal_path(&plan_directory)?;
        let root_record_path = journal_sibling(plan_path, "", ".root")?;
        let recorded_root = read_reservation_root(&root_record_path)?;
        let namespace = match (reservation_root, &recorded_root) {
            (Some(explicit), Some(recorded)) => {
                let explicit = canonical_journal_path(explicit)?;
                let recorded = canonical_journal_path(recorded)?;
                ensure!(
                    explicit == recorded,
                    "This plan is bound to reservation root {}; pass the same reservation root",
                    recorded.display()
                );
                explicit
            }
            (Some(explicit), None) => canonical_journal_path(explicit)?,
            (None, Some(recorded)) => canonical_journal_path(recorded)?,
            (None, None) => plan_directory.clone(),
        };
        if namespace != plan_directory {
            check_journal_directory(&namespace)?;
            if recorded_root.is_none() {
                // Switching namespaces after a claim would orphan the earlier
                // reservation records and reopen double dispatch.
                ensure!(
                    !default_namespace_claims_exist(plan_path, plan)?,
                    "This plan already claimed its inputs in the plan directory; \
                     the reservation namespace cannot change after the first claim"
                );
            }
        }
        let approval = plan.approval()?;
        let digest = plan.digest()?;
        let record = plan.attempt_record()?;
        let record_bytes = serde_json::to_vec(&JournalRecord::ObjectBatchAttempt(record))?;
        let transaction_stem = format!(
            "pq-obj-tx-{}",
            Hex::encode(
                Sha256::digest(
                    &[
                        OBJECT_TX_RESERVATION_DOMAIN,
                        &bcs::to_bytes(&(plan.genesis, approval.as_str(), digest))?[..],
                    ]
                    .concat(),
                )
                .as_ref()
            )
        );
        let mut reservation_paths = vec![journal_marker(&namespace, &transaction_stem, ".attempt")];
        for object in &plan.objects {
            reservation_paths.push(journal_marker(
                &namespace,
                &format!(
                    "pq-obj-input-{}",
                    Hex::encode(
                        Sha256::digest(
                            &[
                                OBJECT_INPUT_RESERVATION_DOMAIN,
                                &bcs::to_bytes(&(plan.genesis, *object))?[..],
                            ]
                            .concat(),
                        )
                        .as_ref()
                    )
                ),
                ".attempt",
            ));
        }
        reservation_paths.push(journal_marker(
            &namespace,
            &format!(
                "pq-obj-gas-{}",
                Hex::encode(
                    Sha256::digest(
                        &[
                            OBJECT_GAS_RESERVATION_DOMAIN,
                            &bcs::to_bytes(&(plan.genesis, plan.gas))?[..],
                        ]
                        .concat(),
                    )
                    .as_ref()
                )
            ),
            ".attempt",
        ));
        Ok(Self {
            attempt_path: journal_sibling(plan_path, "", ".attempt")?,
            dispatch_path: journal_marker(&namespace, &transaction_stem, ".dispatch"),
            receipt_path: journal_sibling(plan_path, "", ".receipt")?,
            root_record_path,
            namespace,
            plan: plan.clone(),
            approval,
            digest,
            record_bytes,
            reservation_paths,
        })
    }

    /// Path of the per-plan attempt record.
    pub fn attempt_record_path(&self) -> &Path {
        &self.attempt_path
    }

    /// Path of the content-addressed dispatch record. It is keyed by the
    /// exact approved transaction, so within one reservation namespace two
    /// identical plans share one exclusive dispatch claim and can never both
    /// send.
    pub fn dispatch_record_path(&self) -> &Path {
        &self.dispatch_path
    }

    /// Path of the per-plan archived receipt.
    pub fn receipt_record_path(&self) -> &Path {
        &self.receipt_path
    }

    /// The reservation namespace these claims live in.
    pub fn reservation_namespace(&self) -> &Path {
        &self.namespace
    }

    pub fn plan(&self) -> &ObjectBatchPlan {
        &self.plan
    }

    pub fn approval(&self) -> &str {
        &self.approval
    }

    pub fn digest(&self) -> TransactionDigest {
        self.digest
    }

    /// Read the journal without changing it.
    pub fn read_state(&self) -> Result<ObjectBatchJournalState> {
        let mut state = ObjectBatchJournalState::default();
        for (path, slot) in [
            (&self.attempt_path, JournalSlot::Attempt),
            (&self.dispatch_path, JournalSlot::Dispatch),
            (&self.receipt_path, JournalSlot::Receipt),
        ] {
            let Some(bytes) = read_journal_file(path)? else {
                continue;
            };
            match (parse_journal_record(&bytes, &path.display().to_string())?, slot) {
                (ParsedJournalRecord::Modern(JournalRecord::ObjectBatchAttempt(record)), JournalSlot::Attempt) => {
                    ensure!(
                        record == self.plan.attempt_record()?,
                        "The attempt journal belongs to a different migration plan"
                    );
                    state.attempt = Some(record);
                }
                (ParsedJournalRecord::Modern(JournalRecord::ObjectBatchDispatch(record)), JournalSlot::Dispatch) => {
                    self.check_record(&record.approval, record.digest)?;
                    state.dispatch = Some(record);
                }
                (ParsedJournalRecord::Modern(JournalRecord::ObjectBatchReceipt(record)), JournalSlot::Receipt) => {
                    self.check_record(&record.approval, record.digest)?;
                    state.receipt = Some(record);
                }
                (ParsedJournalRecord::Legacy(legacy), JournalSlot::Attempt) => {
                    ensure!(
                        legacy.genesis == self.plan.genesis && legacy.digest == self.digest,
                        "The legacy journal record belongs to a different migration plan"
                    );
                    state.legacy = Some(legacy);
                }
                _ => bail!(
                    "Migration journal file {} holds a record for another journal slot; \
                     handle it through explicit migration or inspection",
                    path.display()
                ),
            }
        }
        for path in &self.reservation_paths {
            let Some(bytes) = read_journal_file(path)? else {
                continue;
            };
            ensure!(
                bytes == self.record_bytes,
                "This object batch input is already reserved by a different migration plan"
            );
            state.reservations_present += 1;
        }
        Ok(state)
    }

    fn check_record(&self, approval: &str, digest: TransactionDigest) -> Result<()> {
        ensure!(
            approval == self.approval && digest == self.digest,
            "The journal record belongs to a different migration plan"
        );
        Ok(())
    }

    /// Reserve the transaction, every object input and the gas reference
    /// before any submission. Re-running the same plan is idempotent; any
    /// other plan over the same input is refused within the same reservation
    /// namespace (the plan directory by default, or the shared reservation
    /// root), across processes too, because each reservation is created with
    /// atomic no-replace semantics and survives process exit. Plans that
    /// reserve the same input in different namespaces do not see each other.
    pub fn reserve(&self) -> Result<ReserveOutcome> {
        self.bind_namespace()?;
        let mut outcome = ReserveOutcome {
            newly_written: 0,
            preexisting: 0,
        };
        for path in std::iter::once(&self.attempt_path).chain(self.reservation_paths.iter()) {
            match claim_journal_file(path, &self.record_bytes)? {
                JournalClaim::Written => outcome.newly_written += 1,
                JournalClaim::AlreadyExists => {
                    ensure!(
                        read_journal_file(path)?.as_deref() == Some(self.record_bytes.as_slice()),
                        "This object batch input is already reserved by a different migration plan"
                    );
                    outcome.preexisting += 1;
                }
            }
        }
        Ok(outcome)
    }

    /// Record the reservation namespace beside the plan file on the first
    /// claim, so later opens (including `status`) resolve the same namespace.
    fn bind_namespace(&self) -> Result<()> {
        // Compared in canonical form, exactly like `open_in`, so a relative
        // plan path cannot make the default namespace look like a shared one.
        let plan_directory = canonical_journal_path(journal_directory(&self.attempt_path)?)?;
        if self.namespace == plan_directory {
            return Ok(());
        }
        let record = ReservationRootRecord {
            version: JOURNAL_RECORD_VERSION,
            root: self.namespace.clone(),
        };
        let bytes = serde_json::to_vec(&record)?;
        match claim_journal_file(&self.root_record_path, &bytes)? {
            JournalClaim::Written => Ok(()),
            JournalClaim::AlreadyExists => {
                ensure!(
                    read_journal_file(&self.root_record_path)?.as_deref()
                        == Some(bytes.as_slice()),
                    "This plan is bound to a different reservation root"
                );
                Ok(())
            }
        }
    }

    /// Low-level reservation step used to model a crash in the middle of the
    /// reservation sequence. [`Self::reserve`] composes these steps.
    pub fn write_attempt_record(&self) -> Result<()> {
        self.claim_one(&self.attempt_path)
    }

    /// Low-level reservation step for the transaction reservation.
    pub fn write_transaction_reservation(&self) -> Result<()> {
        self.claim_one(&self.reservation_paths[0])
    }

    /// Low-level reservation step for one migrated object input.
    pub fn write_object_reservation(&self, index: usize) -> Result<()> {
        ensure!(
            index < self.plan.objects.len(),
            "Unknown object reservation index"
        );
        self.claim_one(&self.reservation_paths[1 + index])
    }

    /// Low-level reservation step for the independent gas reference.
    pub fn write_gas_reservation(&self) -> Result<()> {
        self.claim_one(self.reservation_paths.last().context("Missing gas reservation")?)
    }

    fn claim_one(&self, path: &Path) -> Result<()> {
        self.bind_namespace()?;
        match claim_journal_file(path, &self.record_bytes)? {
            JournalClaim::Written => Ok(()),
            JournalClaim::AlreadyExists => {
                ensure!(
                    read_journal_file(path)?.as_deref() == Some(self.record_bytes.as_slice()),
                    "This object batch input is already reserved by a different migration plan"
                );
                Ok(())
            }
        }
    }

    /// Persist the dispatch record for the exact approved transaction. This
    /// is the exclusive cross-process claim: at most one caller ever gets
    /// `Fresh`, and only a `Fresh` claimant may submit. Losing this claim is
    /// the journal's lock-acquisition failure and the caller must only query.
    pub fn mark_dispatching(&self) -> Result<DispatchClaim> {
        // Bind the namespace first, exactly like `reserve` and `claim_one`:
        // a dispatch written into a shared root must leave `<plan>.root`
        // behind, or a later default-namespace open would not see this
        // record and a second `Fresh` claimant could exist.
        self.bind_namespace()?;
        let record = ObjectBatchDispatch {
            version: JOURNAL_RECORD_VERSION,
            approval: self.approval.clone(),
            digest: self.digest,
        };
        let bytes = serde_json::to_vec(&JournalRecord::ObjectBatchDispatch(record.clone()))?;
        let ticket = DispatchTicket {
            approval: record.approval.clone(),
            digest: record.digest,
        };
        match claim_journal_file(&self.dispatch_path, &bytes)? {
            JournalClaim::Written => Ok(DispatchClaim::Fresh(ticket)),
            JournalClaim::AlreadyExists => {
                ensure!(
                    read_journal_file(&self.dispatch_path)?.as_deref() == Some(bytes.as_slice()),
                    "The dispatch journal belongs to a different migration plan"
                );
                Ok(DispatchClaim::AlreadyDispatched(ticket))
            }
        }
    }

    /// Recover the ticket of an already persisted dispatch record. This is
    /// the only other route to a submission, and it re-dispatches exactly the
    /// recorded approval and digest, never a replacement transaction.
    pub fn dispatch_ticket(&self) -> Result<DispatchTicket> {
        let state = self.read_state()?;
        let Some(record) = state.dispatch else {
            bail!(
                "No persisted dispatch record exists for this approval; \
                 the journal must persist its dispatch state before any submission"
            )
        };
        Ok(DispatchTicket {
            approval: record.approval,
            digest: record.digest,
        })
    }

    /// Archive the settled result of the approved digest. Existing identical
    /// archives are idempotent; a different result for the same plan fails.
    pub fn archive_receipt(&self, receipt: &ObjectBatchReceipt) -> Result<()> {
        // Same binding rule as every other claim entry point: a plan that
        // archives through a shared root records that root, so later opens
        // resolve one namespace.
        self.bind_namespace()?;
        ensure!(
            receipt.approval == self.approval
                && receipt.digest == self.digest
                && receipt.genesis == self.plan.genesis,
            "The archived receipt does not match the approved object batch"
        );
        let bytes = serde_json::to_vec(&JournalRecord::ObjectBatchReceipt(receipt.clone()))?;
        match claim_journal_file(&self.receipt_path, &bytes)? {
            JournalClaim::Written => Ok(()),
            JournalClaim::AlreadyExists => {
                ensure!(
                    read_journal_file(&self.receipt_path)?.as_deref() == Some(bytes.as_slice()),
                    "A different result is already archived for this migration plan"
                );
                Ok(())
            }
        }
    }
}

enum JournalSlot {
    Attempt,
    Dispatch,
    Receipt,
}

fn journal_sibling(plan_path: &Path, prefix: &str, suffix: &str) -> Result<PathBuf> {
    let filename = plan_path
        .file_name()
        .context("A plan filename is required")?
        .to_string_lossy();
    Ok(plan_path.with_file_name(format!("{prefix}{filename}{suffix}")))
}

/// Hidden per-input reservation markers in the reservation namespace, as
/// `.pq-obj-<kind>-<hash>.<suffix>`.
fn journal_marker(namespace: &Path, stem: &str, suffix: &str) -> PathBuf {
    namespace.join(format!(".{stem}{suffix}"))
}

/// Record binding a plan file to a shared reservation namespace, written on
/// the first claim so later opens (including `status`) look in the same place.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReservationRootRecord {
    version: u8,
    root: PathBuf,
}

fn read_reservation_root(path: &Path) -> Result<Option<PathBuf>> {
    let Some(bytes) = read_journal_file(path)? else {
        return Ok(None);
    };
    let record: ReservationRootRecord = serde_json::from_slice(&bytes)
        .context("Invalid object batch reservation root record")?;
    ensure!(
        record.version == JOURNAL_RECORD_VERSION
            && serde_json::to_vec(&record)? == bytes,
        "Unsupported or non-canonical object batch reservation root record; \
         handle it through explicit migration or inspection"
    );
    // A relative record would be re-resolved against whatever working
    // directory the next process happens to have, which is exactly how a
    // plan's claims used to drift into another directory. Records written by
    // this code are always canonical absolute paths, so a relative record is
    // an incompatible leftover that must be handled explicitly.
    ensure!(
        record.root.is_absolute(),
        "The recorded reservation root {} is a relative path and cannot be resolved \
         safely from a later working directory; handle it through explicit migration \
         or inspection",
        record.root.display()
    );
    Ok(Some(record.root))
}

/// True when this plan already left content-addressed claims in the default
/// (plan directory) namespace.
fn default_namespace_claims_exist(plan_path: &Path, plan: &ObjectBatchPlan) -> Result<bool> {
    let journal = ObjectBatchJournal::open_in(None, plan_path, plan)?;
    for path in std::iter::once(&journal.dispatch_path).chain(journal.reservation_paths.iter()) {
        if path.symlink_metadata().is_ok() {
            return Ok(true);
        }
    }
    Ok(false)
}

// ---------------------------------------------------------------------------
// Chain-side reconciliation for one approved object batch.
// ---------------------------------------------------------------------------

/// Chain observation at the original transaction digest. `NotObserved` is
/// only an observation: a digest the node cannot find never proves that the
/// approved transaction was not dispatched.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ObjectBatchObservation {
    Confirmed(ObjectBatchReceipt),
    SettledFailed(ObjectBatchReceipt),
    SeenNotCheckpointed {
        digest: TransactionDigest,
    },
    BindingMismatch {
        reason: String,
    },
    NotObserved,
    Unavailable {
        reason: String,
    },
}

/// The three-state reconciliation verdict required by WP03, plus the
/// definitive checkpointed failure of the approved digest.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(tag = "classification", rename_all = "snake_case")]
pub enum ObjectBatchReconciliation {
    Confirmed {
        receipt: ObjectBatchReceipt,
    },
    SettledFailed {
        receipt: ObjectBatchReceipt,
    },
    ProvenNotDispatched,
    Unknown {
        reason: String,
    },
}

/// Classify persistent journal state against one chain observation.
///
/// * a verified checkpointed success confirms the batch;
/// * a checkpointed failure is a definitive settlement and is never replaced;
/// * only a journal that never persisted a dispatch record proves that the
///   approved transaction was never sent;
/// * everything else stays unknown. A missing transaction is an observation,
///   not proof, so the approval remains pending operator reconciliation and
///   no replacement transaction is ever derived from a failed response.
pub fn classify_object_batch(
    state: &ObjectBatchJournalState,
    observation: &ObjectBatchObservation,
) -> ObjectBatchReconciliation {
    match observation {
        ObjectBatchObservation::Confirmed(receipt) => ObjectBatchReconciliation::Confirmed {
            receipt: receipt.clone(),
        },
        ObjectBatchObservation::SettledFailed(receipt) => ObjectBatchReconciliation::SettledFailed {
            receipt: receipt.clone(),
        },
        ObjectBatchObservation::BindingMismatch { reason } => ObjectBatchReconciliation::Unknown {
            reason: format!(
                "the checkpointed result does not bind the approved object set: {reason}"
            ),
        },
        ObjectBatchObservation::SeenNotCheckpointed { .. } => ObjectBatchReconciliation::Unknown {
            reason: "the original digest is known to the chain but not yet checkpointed".to_owned(),
        },
        ObjectBatchObservation::NotObserved | ObjectBatchObservation::Unavailable { .. } => {
            if state.dispatch_recorded() {
                let detail = match observation {
                    ObjectBatchObservation::Unavailable { reason } => {
                        format!("chain evidence is unavailable: {reason}")
                    }
                    _ => "the chain reports no transaction at the original digest".to_owned(),
                };
                ObjectBatchReconciliation::Unknown {
                    reason: format!(
                        "a dispatch record exists and {detail}; \
                         absence is only an observation, so the approval stays pending reconciliation"
                    ),
                }
            } else {
                ObjectBatchReconciliation::ProvenNotDispatched
            }
        }
    }
}

/// Human-readable three-state label used by CLI output and tests.
pub fn reconciliation_label(verdict: &ObjectBatchReconciliation) -> &'static str {
    match verdict {
        ObjectBatchReconciliation::Confirmed { .. } => "confirmed",
        ObjectBatchReconciliation::SettledFailed { .. } => "settled_failed",
        ObjectBatchReconciliation::ProvenNotDispatched => "proven_not_dispatched",
        ObjectBatchReconciliation::Unknown { .. } => "unknown",
    }
}

// ---------------------------------------------------------------------------
// Chain-side preview, per-item reconciliation, submission and archival.
// ---------------------------------------------------------------------------

/// Preview one ordinary Move object batch: read the exact current object and
/// gas references, require an ordinary address-owned Move object per input,
/// and dry-run the single approved transfer.
pub async fn preview_object_batch_migration(
    client: &MgoClient,
    genesis: CheckpointDigest,
    source: MgoAddress,
    destination: MgoAddress,
    objects: &[ObjectID],
    gas: ObjectID,
    gas_budget: u64,
) -> Result<ObjectBatchPlan> {
    check_addresses(source, destination)?;
    ensure!(gas_budget > 0, "Expected a positive gas budget");
    ensure!(
        !objects.is_empty(),
        "An object batch must migrate at least one ordinary Move object"
    );
    let mut unique = objects.to_vec();
    unique.sort();
    for pair in unique.windows(2) {
        ensure!(
            pair[0] != pair[1],
            "Duplicate object ID {} in the migration batch",
            pair[0]
        );
    }
    require_active_network(client, genesis).await?;
    let mut references = Vec::with_capacity(objects.len());
    for id in objects {
        let object = read_batch_object(client, source, *id).await?;
        ensure!(
            !object.is_gas_coin(),
            "Gas coins follow the MGO migration path, not the ordinary object batch"
        );
        references.push(object.object_ref());
    }
    let gas_reference = read_source_coin(client, source, gas, gas_budget)
        .await
        .context("Gas reference is unavailable or cannot cover the gas budget")?;
    let gas_price = client.read_api().get_reference_gas_price().await?;
    let plan = ObjectBatchPlan::new(
        genesis,
        source,
        destination,
        references,
        gas_reference,
        gas_budget,
        gas_price,
    )?;
    check_object_preview(client, &plan, plan.unsigned_transaction()?).await?;
    Ok(plan)
}

/// Item-by-item comparison of the recorded inputs against fresh reads. Every
/// deviation stops execution before the journal reserves anything.
pub fn reconcile_recorded_inputs(
    plan: &ObjectBatchPlan,
    observed_objects: &[(ObjectID, ObjectRef, bool)],
    observed_gas: ObjectRef,
    observed_gas_price: u64,
) -> Result<()> {
    ensure!(
        observed_objects.len() == plan.objects.len(),
        "The object batch input count changed since preview"
    );
    for (recorded, (id, reference, is_gas)) in plan.objects.iter().zip(observed_objects) {
        ensure!(
            id == &recorded.0,
            "Object {id} is not the recorded migration input"
        );
        ensure!(
            reference == recorded,
            "Object {} changed since preview (version or digest)",
            recorded.0
        );
        ensure!(
            !is_gas,
            "Object {} became a gas coin after preview",
            recorded.0
        );
    }
    ensure!(observed_gas == plan.gas, "Gas reference changed since preview");
    ensure!(
        observed_gas_price == plan.gas_price,
        "Reference gas price changed since preview"
    );
    Ok(())
}

/// Refuse a changed object, gas reference, price or network before the
/// journal reserves or dispatches anything.
pub async fn revalidate_object_batch_migration(
    client: &MgoClient,
    plan: &ObjectBatchPlan,
) -> Result<TransactionData> {
    let data = plan.unsigned_transaction()?;
    require_active_network(client, plan.genesis).await?;
    let mut observed_objects = Vec::with_capacity(plan.objects.len());
    for expected in &plan.objects {
        let object = read_batch_object(client, plan.source, expected.0).await?;
        observed_objects.push((object.object_id, object.object_ref(), object.is_gas_coin()));
    }
    let gas = read_source_coin(client, plan.source, plan.gas.0, plan.gas_budget)
        .await
        .context("Gas reference changed since preview or is unavailable")?;
    let gas_price = client.read_api().get_reference_gas_price().await?;
    reconcile_recorded_inputs(plan, &observed_objects, gas, gas_price)?;
    check_object_preview(client, plan, data.clone()).await?;
    Ok(data)
}

/// Bind execution effects to the approved object set and destination. A
/// partial or ambiguous effect set never confirms the batch.
pub fn bind_object_batch_outputs(
    plan: &ObjectBatchPlan,
    mutated: &[(Owner, ObjectRef)],
    changes: Option<&[ObjectChange]>,
) -> Result<BTreeMap<ObjectID, ObjectRef>> {
    let destination = Owner::AddressOwner(plan.destination);
    let planned: std::collections::BTreeSet<ObjectID> =
        plan.objects.iter().map(|object| object.0).collect();
    let mut outputs: BTreeMap<ObjectID, ObjectRef> = BTreeMap::new();
    for (owner, reference) in mutated {
        if *owner == destination && planned.contains(&reference.0) {
            ensure!(
                outputs.insert(reference.0, *reference).is_none(),
                "Batch effects report object {} twice",
                reference.0
            );
        }
    }
    ensure!(
        outputs.len() == plan.objects.len(),
        "Batch effects did not match the approved object set and destination"
    );
    if let Some(changes) = changes {
        for object in &plan.objects {
            let mut matches = changes
                .iter()
                .filter(|change| change.object_id() == object.0)
                .filter_map(|change| match change {
                    ObjectChange::Transferred {
                        recipient,
                        version,
                        digest,
                        ..
                    } if *recipient == destination => Some((*version, *digest)),
                    ObjectChange::Mutated {
                        owner,
                        version,
                        digest,
                        ..
                    } if *owner == destination => Some((*version, *digest)),
                    _ => None,
                });
            let observed = matches
                .next()
                .context("Batch object changes did not bind every approved object to the destination")?;
            ensure!(
                matches.next().is_none(),
                "Batch object changes report object {} ambiguously",
                object.0
            );
            let output = outputs[&object.0];
            ensure!(
                observed == (output.1, output.2),
                "Batch object changes disagree with the execution effects for object {}",
                object.0
            );
        }
    }
    Ok(outputs)
}

/// Current per-item state of one approved batch: recorded inputs versus live
/// reads plus the archived outputs, so a restart can reconcile item by item.
#[derive(Clone, Debug, Serialize)]
pub struct ObjectBatchItemReport {
    pub object: ObjectID,
    pub recorded_input: ObjectRef,
    pub current_owner: Option<Owner>,
    pub current_reference: Option<ObjectRef>,
    pub current_previous_transaction: Option<TransactionDigest>,
    pub archived_output: Option<ObjectRef>,
    pub at_recorded_input: bool,
}

pub async fn object_batch_item_reports(
    client: &MgoClient,
    plan: &ObjectBatchPlan,
    receipt: Option<&ObjectBatchReceipt>,
) -> Result<Vec<ObjectBatchItemReport>> {
    let mut reports = Vec::with_capacity(plan.objects.len());
    for (index, recorded) in plan.objects.iter().enumerate() {
        let live = client
            .read_api()
            .get_object_with_options(
                recorded.0,
                MgoObjectDataOptions::new()
                    .with_owner()
                    .with_previous_transaction(),
            )
            .await?
            .data;
        let current = live.map(|object| {
            (
                object.owner,
                object.object_ref(),
                object.previous_transaction,
            )
        });
        reports.push(ObjectBatchItemReport {
            object: recorded.0,
            recorded_input: *recorded,
            current_owner: current.as_ref().and_then(|(owner, ..)| *owner),
            current_reference: current.as_ref().map(|(_, reference, ..)| *reference),
            current_previous_transaction: current
                .as_ref()
                .and_then(|(_, _, previous)| *previous),
            archived_output: receipt.and_then(|receipt| receipt.outputs.get(index).copied()),
            at_recorded_input: current.as_ref().map(|(_, reference, ..)| *reference) == Some(*recorded),
        });
    }
    Ok(reports)
}

/// Observe the original digest on chain and bind checkpoint membership,
/// effects and per-object receipts to the approved plan.
pub async fn observe_object_batch(
    client: &MgoClient,
    plan: &ObjectBatchPlan,
) -> Result<ObjectBatchObservation> {
    let digest = plan.digest()?;
    let genesis_read = client.read_api().get_checkpoint(0_u64.into()).await;
    let checkpoint_zero = match genesis_read {
        Ok(checkpoint) => checkpoint,
        Err(error) => {
            return Ok(ObjectBatchObservation::Unavailable {
                reason: format!("cannot read genesis checkpoint 0: {error}"),
            })
        }
    };
    ensure!(
        checkpoint_zero.sequence_number == 0 && checkpoint_zero.digest == plan.genesis,
        "The fullnode's genesis checkpoint does not match the approved full genesis digest"
    );
    let observed = client
        .read_api()
        .get_transaction_with_options(
            digest,
            MgoTransactionBlockResponseOptions::new()
                .with_effects()
                .with_object_changes(),
        )
        .await;
    let response = match observed {
        Ok(response) => response,
        Err(Error::RpcError(RpcError::Call(CallError::Custom(error))))
            if error.code() == INVALID_PARAMS_CODE
                && error.message() == (MgoError::TransactionNotFound { digest }).to_string() =>
        {
            // Only an observation: absence never proves non-dispatch.
            return Ok(ObjectBatchObservation::NotObserved);
        }
        Err(error) => {
            return Ok(ObjectBatchObservation::Unavailable {
                reason: error.to_string(),
            })
        }
    };
    ensure!(
        response.digest == digest,
        "Unexpected object batch status digest"
    );
    let Some(sequence) = response.checkpoint else {
        return Ok(ObjectBatchObservation::SeenNotCheckpointed { digest });
    };
    observation_from_response(client, plan, response, sequence).await
}

async fn observation_from_response(
    client: &MgoClient,
    plan: &ObjectBatchPlan,
    response: MgoTransactionBlockResponse,
    sequence: CheckpointSequenceNumber,
) -> Result<ObjectBatchObservation> {
    let digest = plan.digest()?;
    let checkpoint = client.read_api().get_checkpoint(sequence.into()).await?;
    ensure!(
        checkpoint.sequence_number == sequence && checkpoint.transactions.contains(&digest),
        "Object batch digest is missing from the reported checkpoint"
    );
    let effects = response
        .effects
        .context("Missing checkpointed object batch effects")?;
    ensure!(
        *effects.transaction_digest() == digest,
        "Unexpected object batch effects digest"
    );
    let mutated: Vec<(Owner, ObjectRef)> = effects
        .mutated()
        .iter()
        .map(|change| (change.owner, change.reference.to_object_ref()))
        .collect();
    let changes = response.object_changes.as_deref();
    let confirmed = effects.status().is_ok();
    let outputs = match bind_object_batch_outputs(plan, &mutated, changes) {
        Ok(map) if confirmed => plan
            .objects
            .iter()
            .map(|object| map[&object.0])
            .collect::<Vec<_>>(),
        Ok(_) => Vec::new(),
        Err(error) if confirmed => {
            return Ok(ObjectBatchObservation::BindingMismatch {
                reason: error.to_string(),
            })
        }
        Err(_) => Vec::new(),
    };
    let receipt = ObjectBatchReceipt {
        version: JOURNAL_RECORD_VERSION,
        approval: plan.approval()?,
        digest,
        genesis: plan.genesis,
        source: plan.source,
        destination: plan.destination,
        inputs: plan.objects.clone(),
        gas: plan.gas,
        gas_budget: plan.gas_budget,
        gas_price: plan.gas_price,
        outcome: if confirmed {
            ObjectBatchReceiptOutcome::Confirmed
        } else {
            ObjectBatchReceiptOutcome::Failed
        },
        checkpoint: sequence,
        checkpoint_digest: checkpoint.digest,
        outputs,
    };
    Ok(if confirmed {
        ObjectBatchObservation::Confirmed(receipt)
    } else {
        ObjectBatchObservation::SettledFailed(receipt)
    })
}

async fn check_object_preview(
    client: &MgoClient,
    plan: &ObjectBatchPlan,
    data: TransactionData,
) -> Result<()> {
    let report = client
        .read_api()
        .dry_run_transaction_block(data)
        .await
        .context("Object batch dry run failed")?;
    ensure!(
        *report.effects.transaction_digest() == plan.digest()?,
        "Object batch dry run did not return the approved transaction digest"
    );
    ensure!(
        report.effects.status().is_ok(),
        "Object batch dry run did not execute successfully"
    );
    let mutated: Vec<(Owner, ObjectRef)> = report
        .effects
        .mutated()
        .iter()
        .map(|change| (change.owner, change.reference.to_object_ref()))
        .collect();
    bind_object_batch_outputs(plan, &mutated, Some(&report.object_changes))?;
    Ok(())
}

async fn read_batch_object(
    client: &MgoClient,
    owner: MgoAddress,
    id: ObjectID,
) -> Result<MgoObjectData> {
    let data = client
        .read_api()
        .get_object_with_options(
            id,
            MgoObjectDataOptions::new()
                .with_owner()
                .with_type()
                .with_previous_transaction(),
        )
        .await?
        .data
        .with_context(|| format!("Object {id} is unavailable since preview"))?;
    ensure!(
        data.object_id == id && data.owner == Some(Owner::AddressOwner(owner)),
        "Object {id} is not an address-owned object of the recorded source"
    );
    Ok(data)
}

/// Submit the previously approved classical signature exactly once. The
/// [`DispatchTicket`] proves the journal persisted its dispatch record first;
/// the caller must have obtained a `Fresh` claim to perform the first send.
/// A lost response is returned as an error: no replacement transaction is
/// built here.
pub async fn submit_object_batch(
    client: &MgoClient,
    plan: &ObjectBatchPlan,
    ticket: &DispatchTicket,
    signature: Signature,
) -> Result<ObjectBatchObservation> {
    let digest = plan.digest()?;
    ensure!(
        ticket.approval == plan.approval()? && ticket.digest == digest,
        "The persisted dispatch record does not match the approved object batch"
    );
    let tx =
        Transaction::from_generic_sig_data(plan.unsigned_transaction()?, vec![signature.into()]);
    tx.data().tx_signatures()[0]
        .verify_authenticator(
            tx.data().intent_message(),
            plan.source,
            None,
            &VerifyParams::default(),
        )
        .context("Invalid classical source authorization")?;
    require_active_network(client, plan.genesis).await?;
    // Effects are requested without balance/object changes: the node rejects
    // `WaitForEffectsCert` whenever changes are required in the response. The
    // complete binding is re-read from the original digest right below.
    let response = client
        .quorum_driver_api()
        .execute_transaction_block(
            tx,
            MgoTransactionBlockResponseOptions::new().with_effects(),
            Some(ExecuteTransactionRequestType::WaitForEffectsCert),
        )
        .await?;
    ensure!(
        response.digest == digest,
        "Unexpected object batch response digest"
    );
    // The original digest is certified now. Wait, boundedly, until its
    // checkpointed result can be verified and archived. No second transaction
    // is ever derived from this point, whatever the outcome is.
    let mut last = ObjectBatchObservation::SeenNotCheckpointed { digest };
    for attempt in 0..60 {
        let observation = observe_object_batch(client, plan).await?;
        if matches!(
            observation,
            ObjectBatchObservation::Confirmed(_)
                | ObjectBatchObservation::SettledFailed(_)
                | ObjectBatchObservation::BindingMismatch { .. }
        ) {
            return Ok(observation);
        }
        last = observation;
        if attempt + 1 < 60 {
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        }
    }
    Ok(last)
}

/// Re-verify an archived receipt from the original digest and checkpoint
/// history. This works after the objects have been transferred onward,
/// because it reads history instead of current object state.
pub async fn verify_archived_receipt(
    client: &MgoClient,
    receipt: &ObjectBatchReceipt,
) -> Result<ObjectBatchObservation> {
    let plan = ObjectBatchPlan {
        version: OBJECT_PLAN_VERSION,
        genesis: receipt.genesis,
        source: receipt.source,
        destination: receipt.destination,
        objects: receipt.inputs.clone(),
        gas: receipt.gas,
        gas_budget: receipt.gas_budget,
        gas_price: receipt.gas_price,
    };
    plan.validate_canonical()?;
    ensure!(
        plan.approval()? == receipt.approval && plan.digest()? == receipt.digest,
        "The archived receipt does not reproduce its approved transaction"
    );
    let observation = observe_object_batch(client, &plan).await?;
    match &observation {
        ObjectBatchObservation::Confirmed(found)
        | ObjectBatchObservation::SettledFailed(found) => {
            ensure!(
                found == receipt,
                "The archived receipt differs from the chain history at the original digest"
            );
        }
        _ => bail!(
            "The archived receipt cannot be re-verified from the chain history at the original digest"
        ),
    }
    Ok(observation)
}

#[cfg(test)]
mod tests {
    use super::*;
    use mgo_types::base_types::{random_object_ref, ObjectDigest};

    fn plan() -> MgoMigrationPlan {
        MgoMigrationPlan {
            version: PLAN_VERSION,
            genesis: CheckpointDigest::new([3; 32]),
            source: MgoAddress::from_bytes([1; 32]).unwrap(),
            destination: MgoAddress::from_bytes([2; 32]).unwrap(),
            coin: random_object_ref(),
            amount: 20,
            gas_budget: 100,
            gas_price: 1,
        }
    }

    #[test]
    fn approval_binds_full_genesis_even_when_classical_digest_does_not() -> Result<()> {
        let original = plan();
        let mut edited = original.clone();
        let mut genesis = [3; 32];
        genesis[31] = 5;
        edited.genesis = CheckpointDigest::new(genesis);
        assert_eq!(original.digest()?, edited.digest()?);
        assert_ne!(original.approval()?, edited.approval()?);
        edited.destination = original.source;
        assert!(edited.approval().is_err());
        Ok(())
    }

    #[test]
    fn overflowing_total_and_unsupported_plan_versions_are_rejected() {
        let mut original = plan();
        original.amount = u64::MAX;
        assert!(original.unsigned_transaction().is_err());
        original.amount = 1;
        original.version = PLAN_VERSION + 1;
        assert!(original.unsigned_transaction().is_err());
    }

    // ---- WP03 ordinary object batch journal ----

    fn object_batch(objects: Vec<ObjectRef>, gas: ObjectRef) -> ObjectBatchPlan {
        ObjectBatchPlan::new(
            CheckpointDigest::new([7; 32]),
            MgoAddress::from_bytes([11; 32]).unwrap(),
            MgoAddress::from_bytes([22; 32]).unwrap(),
            objects,
            gas,
            100,
            1,
        )
        .expect("canonical object batch plan")
    }

    fn one_object_batch() -> (ObjectBatchPlan, ObjectRef, ObjectRef) {
        let object = random_object_ref();
        let gas = random_object_ref();
        (object_batch(vec![object], gas), object, gas)
    }

    fn journal_directory() -> tempfile::TempDir {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().expect("journal temp directory");
        std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o700))
            .expect("private journal directory mode");
        directory
    }

    fn plan_path(directory: &tempfile::TempDir) -> PathBuf {
        directory.path().join("batch.json")
    }

    fn write_fixture(path: &Path, bytes: &[u8]) {
        use std::{io::Write, os::unix::fs::OpenOptionsExt};
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
            .expect("create journal fixture")
            .write_all(bytes)
            .expect("write journal fixture");
    }

    #[test]
    fn object_batch_approval_binds_every_canonical_field() -> Result<()> {
        let original = object_batch(vec![random_object_ref(), random_object_ref()], random_object_ref());
        assert_eq!(
            original.approval()?,
            ObjectBatchPlan::new(
                original.genesis,
                original.source,
                original.destination,
                original.objects.clone(),
                original.gas,
                original.gas_budget,
                original.gas_price,
            )?
            .approval()?
        );
        let mut edited = original.clone();
        let mut genesis = [7; 32];
        genesis[31] ^= 1;
        edited.genesis = CheckpointDigest::new(genesis);
        assert_ne!(original.approval()?, edited.approval()?);
        // The classical transaction digest cannot carry genesis, so only the
        // approval binds the full network identity.
        assert_eq!(original.digest()?, edited.digest()?);
        let mut edited = original.clone();
        edited.destination = MgoAddress::from_bytes([33; 32]).unwrap();
        assert!(matches!(
            (original.digest()?, edited.digest()?),
            (left, right) if left != right
        ));
        assert_ne!(original.approval()?, edited.approval()?);
        let mut edited = original.clone();
        edited.objects[0].1 = edited.objects[0].1.next();
        assert_ne!(original.approval()?, edited.approval()?);
        assert_ne!(original.digest()?, edited.digest()?);
        let mut edited = original.clone();
        edited.gas.2 = ObjectDigest::new([9; 32]);
        assert_ne!(original.approval()?, edited.approval()?);
        let mut edited = original.clone();
        edited.gas_price = 2;
        assert_ne!(original.approval()?, edited.approval()?);
        let mut edited = original.clone();
        edited.gas_budget = 101;
        assert_ne!(original.approval()?, edited.approval()?);
        let mut edited = original.clone();
        edited.source = MgoAddress::from_bytes([44; 32]).unwrap();
        assert_ne!(original.approval()?, edited.approval()?);
        Ok(())
    }

    #[test]
    fn object_batch_canonical_approval_is_unique_under_input_ordering() -> Result<()> {
        let first = random_object_ref();
        let second = random_object_ref();
        let gas = random_object_ref();
        let forward = object_batch(vec![first, second], gas);
        let reversed = object_batch(vec![second, first], gas);
        assert_eq!(forward.objects, reversed.objects);
        assert_eq!(forward.approval()?, reversed.approval()?);
        assert_eq!(forward.digest()?, reversed.digest()?);
        // A non-canonical on-disk order is refused instead of re-derived.
        let mut unsorted = forward.clone();
        unsorted.objects.reverse();
        assert!(unsorted.approval().is_err());
        Ok(())
    }

    #[test]
    fn duplicate_objects_and_dependent_gas_are_rejected() {
        let object = random_object_ref();
        assert!(
            ObjectBatchPlan::new(
                CheckpointDigest::new([7; 32]),
                MgoAddress::from_bytes([11; 32]).unwrap(),
                MgoAddress::from_bytes([22; 32]).unwrap(),
                vec![object, (object.0, object.1.next(), object.2)],
                random_object_ref(),
                100,
                1,
            )
            .is_err(),
            "duplicate object IDs must be rejected, not silently deduplicated"
        );
        assert!(
            ObjectBatchPlan::new(
                CheckpointDigest::new([7; 32]),
                MgoAddress::from_bytes([11; 32]).unwrap(),
                MgoAddress::from_bytes([22; 32]).unwrap(),
                vec![object],
                object,
                100,
                1,
            )
            .is_err(),
            "the gas reference must be independent of the migrated objects"
        );
        assert!(ObjectBatchPlan::new(
            CheckpointDigest::new([7; 32]),
            MgoAddress::from_bytes([11; 32]).unwrap(),
            MgoAddress::from_bytes([22; 32]).unwrap(),
            vec![],
            random_object_ref(),
            100,
            1,
        )
        .is_err());
    }

    #[test]
    fn journal_requires_an_owner_private_directory() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().expect("journal temp directory");
        std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o755))
            .expect("loose journal directory mode");
        let (batch, ..) = one_object_batch();
        let error = ObjectBatchJournal::open(&plan_path(&directory), &batch)
            .expect_err("a non-private journal directory must be refused");
        assert!(
            error.to_string().contains("0700"),
            "expected the mode-0700 requirement, got: {error}"
        );
    }

    #[test]
    fn journal_reservation_is_idempotent_and_blocks_competing_plans() -> Result<()> {
        let directory = journal_directory();
        let path = plan_path(&directory);
        let (batch, object, gas) = one_object_batch();
        let journal = ObjectBatchJournal::open(&path, &batch)?;
        let first = journal.reserve()?;
        assert_eq!(
            (first.newly_written, first.preexisting),
            (4, 0),
            "attempt record plus transaction, object and gas reservations"
        );
        let repeat = journal.reserve()?;
        assert_eq!((repeat.newly_written, repeat.preexisting), (0, 4));
        let state = journal.read_state()?;
        assert!(state.attempt.is_some());
        assert!(state.dispatch.is_none());
        assert!(state.receipt.is_none());
        assert_eq!(
            state.reservations_present, 3,
            "transaction, object and gas reservations beside the attempt record"
        );
        assert!(!state.dispatch_recorded());

        // A competing plan over one shared input must not claim it.
        let competing = ObjectBatchPlan::new(
            batch.genesis,
            batch.source,
            batch.destination,
            vec![object],
            random_object_ref(),
            100,
            2,
        )?;
        let competing_journal = ObjectBatchJournal::open(&path, &competing)?;
        let error = competing_journal
            .reserve()
            .expect_err("a competing plan must not reuse a reserved input");
        assert!(
            error.to_string().contains("reserved by a different migration plan"),
            "got: {error}"
        );
        // The unrelated gas of the second plan is still claimable in itself,
        // but the shared object reservation above already refused the plan.
        assert_ne!(competing.gas, gas);
        Ok(())
    }

    #[test]
    fn concurrent_dispatch_claims_have_exactly_one_winner() -> Result<()> {
        use std::sync::{Arc, Barrier};
        let directory = journal_directory();
        let path = plan_path(&directory);
        let (batch, ..) = one_object_batch();
        let journal = Arc::new(ObjectBatchJournal::open(&path, &batch)?);
        journal.reserve()?;
        let barrier = Arc::new(Barrier::new(8));
        let mut handles = Vec::new();
        for _ in 0..8 {
            let journal = journal.clone();
            let barrier = barrier.clone();
            handles.push(std::thread::spawn(move || {
                barrier.wait();
                journal.mark_dispatching().expect("dispatch claim")
            }));
        }
        let mut fresh = 0;
        let mut refused = 0;
        for handle in handles {
            match handle.join().expect("dispatch thread") {
                DispatchClaim::Fresh(ticket) => {
                    assert_eq!(ticket.digest(), batch.digest()?);
                    fresh += 1;
                }
                DispatchClaim::AlreadyDispatched(ticket) => {
                    assert_eq!(ticket.digest(), batch.digest()?);
                    refused += 1;
                }
            }
        }
        assert_eq!(fresh, 1, "exactly one process may ever dispatch");
        assert_eq!(refused, 7, "every losing claim must only query");
        // After all claimants exited, the persisted state stays valid and the
        // recorded dispatch keeps the classification at outcome unknown.
        let state = ObjectBatchJournal::open(&path, &batch)?.read_state()?;
        assert!(state.dispatch.is_some());
        assert!(state.dispatch_recorded());
        assert!(matches!(
            classify_object_batch(&state, &ObjectBatchObservation::NotObserved),
            ObjectBatchReconciliation::Unknown { .. }
        ));
        Ok(())
    }

    #[test]
    fn submission_is_impossible_without_a_persisted_dispatch_record() -> Result<()> {
        let directory = journal_directory();
        let path = plan_path(&directory);
        let (batch, ..) = one_object_batch();
        let journal = ObjectBatchJournal::open(&path, &batch)?;
        journal.reserve()?;
        // The ticket is the code-level proof that the journal persisted its
        // dispatch state first: without the record no submission can start.
        let error = journal
            .dispatch_ticket()
            .expect_err("submission requires the persisted dispatch record");
        assert!(error.to_string().contains("persist its dispatch state"));
        let ticket = match journal.mark_dispatching()? {
            DispatchClaim::Fresh(ticket) => ticket,
            DispatchClaim::AlreadyDispatched(_) => panic!("first dispatch claim must be fresh"),
        };
        assert_eq!(ticket.digest(), batch.digest()?);
        assert_eq!(journal.dispatch_ticket()?, ticket);
        Ok(())
    }

    #[test]
    fn crash_before_any_journal_write_proves_the_batch_was_not_dispatched() -> Result<()> {
        let directory = journal_directory();
        let path = plan_path(&directory);
        let (batch, ..) = one_object_batch();
        let journal = ObjectBatchJournal::open(&path, &batch)?;
        let state = journal.read_state()?;
        assert_eq!(state.reservations_present, 0);
        assert!(!state.dispatch_recorded());
        assert_eq!(
            classify_object_batch(&state, &ObjectBatchObservation::NotObserved),
            ObjectBatchReconciliation::ProvenNotDispatched
        );
        // The interrupted run left nothing behind, so the very same approval
        // continues with the very same transaction digest.
        let digest = batch.digest()?;
        journal.reserve()?;
        assert_eq!(journal.digest(), digest);
        Ok(())
    }

    #[test]
    fn crash_mid_reservation_resumes_the_same_approval_without_overwrite() -> Result<()> {
        let directory = journal_directory();
        let path = plan_path(&directory);
        let (batch, first, second) = object_batch_two();
        let journal = ObjectBatchJournal::open(&path, &batch)?;
        // Model a crash after the attempt record and the transaction and
        // first-object reservations were flushed.
        journal.write_attempt_record()?;
        journal.write_transaction_reservation()?;
        journal.write_object_reservation(0)?;
        let attempt_bytes = std::fs::read(journal_directory_sibling(&path, ".attempt"))?;
        let state = journal.read_state()?;
        assert!(state.attempt.is_some());
        assert_eq!(state.reservations_present, 2);
        assert!(!state.dispatch_recorded());
        assert_eq!(
            classify_object_batch(&state, &ObjectBatchObservation::NotObserved),
            ObjectBatchReconciliation::ProvenNotDispatched
        );
        // A restart completes the claim without rewriting what is already
        // durable and without changing the approved transaction.
        let digest = batch.digest()?;
        let resumed = journal.reserve()?;
        assert_eq!(
            (resumed.newly_written, resumed.preexisting),
            (2, 3),
            "the second object and gas reservations complete the five-file claim"
        );
        assert_eq!(
            std::fs::read(journal_directory_sibling(&path, ".attempt"))?,
            attempt_bytes,
            "existing journal records are never overwritten"
        );
        assert_eq!(journal.digest(), digest);
        assert_eq!(batch.objects, vec![first, second]);
        Ok(())
    }

    fn object_batch_two() -> (ObjectBatchPlan, ObjectRef, ObjectRef) {
        let mut objects = vec![random_object_ref(), random_object_ref()];
        objects.sort_by_key(|object| object.0);
        let gas = random_object_ref();
        (object_batch(objects.clone(), gas), objects[0], objects[1])
    }

    fn journal_directory_sibling(plan_path: &Path, suffix: &str) -> PathBuf {
        plan_path.with_file_name(format!(
            "{}{}",
            plan_path.file_name().unwrap().to_string_lossy(),
            suffix
        ))
    }

    #[test]
    fn crash_after_dispatch_before_send_stays_unknown_and_never_replaces() -> Result<()> {
        let directory = journal_directory();
        let path = plan_path(&directory);
        let (batch, ..) = one_object_batch();
        let journal = ObjectBatchJournal::open(&path, &batch)?;
        journal.reserve()?;
        let ticket = match journal.mark_dispatching()? {
            DispatchClaim::Fresh(ticket) => ticket,
            DispatchClaim::AlreadyDispatched(_) => panic!("first dispatch claim must be fresh"),
        };
        // The process died with the dispatch record durable but with no
        // confirmation. Absence of the digest is only an observation, so the
        // outcome stays unknown and the approval stays pending reconciliation.
        let state = journal.read_state()?;
        for observation in [
            ObjectBatchObservation::NotObserved,
            ObjectBatchObservation::Unavailable {
                reason: "connection refused".to_owned(),
            },
            ObjectBatchObservation::SeenNotCheckpointed {
                digest: batch.digest()?,
            },
        ] {
            assert!(matches!(
                classify_object_batch(&state, &observation),
                ObjectBatchReconciliation::Unknown { .. }
            ));
        }
        // A restart may not dispatch a second time; the only sanctioned
        // continuation re-dispatches the identical recorded digest.
        assert!(matches!(
            journal.mark_dispatching()?,
            DispatchClaim::AlreadyDispatched(existing) if existing == ticket
        ));
        assert_eq!(journal.dispatch_ticket()?.digest(), batch.digest()?);
        Ok(())
    }

    #[test]
    fn confirmed_batches_archive_per_item_receipts_idempotently() -> Result<()> {
        let directory = journal_directory();
        let path = plan_path(&directory);
        let (batch, object, gas) = one_object_batch();
        let journal = ObjectBatchJournal::open(&path, &batch)?;
        journal.reserve()?;
        let receipt = ObjectBatchReceipt {
            version: JOURNAL_RECORD_VERSION,
            approval: batch.approval()?,
            digest: batch.digest()?,
            genesis: batch.genesis,
            source: batch.source,
            destination: batch.destination,
            inputs: vec![object],
            gas,
            gas_budget: batch.gas_budget,
            gas_price: batch.gas_price,
            outcome: ObjectBatchReceiptOutcome::Confirmed,
            checkpoint: 42,
            checkpoint_digest: CheckpointDigest::new([5; 32]),
            outputs: vec![(object.0, object.1.next(), ObjectDigest::new([8; 32]))],
        };
        let state = ObjectBatchJournalState {
            dispatch: Some(ObjectBatchDispatch {
                version: JOURNAL_RECORD_VERSION,
                approval: batch.approval()?,
                digest: batch.digest()?,
            }),
            ..Default::default()
        };
        assert_eq!(
            classify_object_batch(&state, &ObjectBatchObservation::Confirmed(receipt.clone())),
            ObjectBatchReconciliation::Confirmed {
                receipt: receipt.clone()
            }
        );
        journal.archive_receipt(&receipt)?;
        // Re-archiving the same settled result is idempotent; a conflicting
        // archive for the same plan is refused.
        journal.archive_receipt(&receipt)?;
        let mut conflicting = receipt.clone();
        conflicting.checkpoint = 43;
        assert!(journal.archive_receipt(&conflicting).is_err());
        let state = journal.read_state()?;
        assert_eq!(state.receipt.as_ref(), Some(&receipt));
        // The archive records one receipt per object and stays the evidence
        // consulted after the objects are transferred onward.
        assert_eq!(receipt.outputs.len(), receipt.inputs.len());
        assert!(state.dispatch_recorded());
        Ok(())
    }

    #[test]
    fn partial_effects_never_confirm_and_failures_never_get_replaced() -> Result<()> {
        let first = random_object_ref();
        let second = random_object_ref();
        let gas = random_object_ref();
        let batch = object_batch(vec![first, second], gas);
        let destination = Owner::AddressOwner(batch.destination);
        // Effects carrying only part of the approved object set stay unknown.
        let partial = vec![(destination, (first.0, first.1.next(), ObjectDigest::new([1; 32])))];
        let error = bind_object_batch_outputs(&batch, &partial, None)
            .expect_err("partial effects must not bind the approved batch");
        assert!(error.to_string().contains("approved object set"));
        let state = ObjectBatchJournalState {
            dispatch: Some(ObjectBatchDispatch {
                version: JOURNAL_RECORD_VERSION,
                approval: batch.approval()?,
                digest: batch.digest()?,
            }),
            ..Default::default()
        };
        assert_eq!(
            classify_object_batch(
                &state,
                &ObjectBatchObservation::BindingMismatch {
                    reason: error.to_string()
                }
            ),
            ObjectBatchReconciliation::Unknown {
                reason: format!(
                    "the checkpointed result does not bind the approved object set: {error}"
                )
            }
        );
        // Effects owned by somebody else are refused as well.
        let wrong_owner: Vec<(Owner, ObjectRef)> = vec![
            (
                Owner::AddressOwner(batch.source),
                (first.0, first.1.next(), ObjectDigest::new([1; 32])),
            ),
            (
                Owner::AddressOwner(batch.source),
                (second.0, second.1.next(), ObjectDigest::new([2; 32])),
            ),
        ];
        assert!(bind_object_batch_outputs(&batch, &wrong_owner, None).is_err());
        // A checkpointed failure of the approved digest is a definitive
        // settlement of that approval and is never replaced.
        let failed = ObjectBatchReceipt {
            version: JOURNAL_RECORD_VERSION,
            approval: batch.approval()?,
            digest: batch.digest()?,
            genesis: batch.genesis,
            source: batch.source,
            destination: batch.destination,
            inputs: batch.objects.clone(),
            gas: batch.gas,
            gas_budget: batch.gas_budget,
            gas_price: batch.gas_price,
            outcome: ObjectBatchReceiptOutcome::Failed,
            checkpoint: 9,
            checkpoint_digest: CheckpointDigest::new([6; 32]),
            outputs: vec![],
        };
        assert_eq!(
            classify_object_batch(&state, &ObjectBatchObservation::SettledFailed(failed.clone())),
            ObjectBatchReconciliation::SettledFailed {
                receipt: failed.clone()
            }
        );
        // The stored inputs pin the exact transaction; no replacement digest
        // is derived from the failure.
        assert_eq!(failed.inputs, batch.objects);
        assert_eq!(failed.outputs.len(), 0);
        Ok(())
    }

    #[test]
    fn object_and_gas_changes_stop_execution_per_item() -> Result<()> {
        let (batch, object, gas) = one_object_batch();
        let observed = vec![(object.0, object, false)];
        reconcile_recorded_inputs(&batch, &observed, gas, 1)?;
        let bumped = (object.0, (object.0, object.1.next(), object.2), false);
        let error =
            reconcile_recorded_inputs(&batch, &[bumped.clone()], gas, 1).expect_err("stale object");
        assert!(
            error.to_string().contains("changed since preview"),
            "got: {error}"
        );
        let error = reconcile_recorded_inputs(&batch, &[bumped], gas, 2)
            .expect_err("stale object again");
        assert!(error.to_string().contains("changed since preview"));
        let error =
            reconcile_recorded_inputs(&batch, &observed, (gas.0, gas.1.next(), gas.2), 1)
                .expect_err("stale gas");
        assert!(
            error.to_string().contains("Gas reference changed since preview"),
            "got: {error}"
        );
        let error = reconcile_recorded_inputs(&batch, &observed, gas, 2)
            .expect_err("stale gas price");
        assert!(error.to_string().contains("gas price changed"));
        Ok(())
    }

    #[test]
    fn legacy_records_parse_compatibility_and_unknown_formats_need_migration() -> Result<()> {
        let directory = journal_directory();
        let path = plan_path(&directory);
        let (batch, object, _) = one_object_batch();
        // A pre-WP03 record written after the fact by the old example path is
        // parsed compatibly and read as dispatch evidence.
        let legacy = LegacyObjectBatchAttempt {
            genesis: batch.genesis,
            digest: batch.digest()?,
            owner: batch.destination,
            objects: vec![object.0],
        };
        write_fixture(
            &journal_directory_sibling(&path, ".attempt"),
            &serde_json::to_vec(&legacy)?,
        );
        let journal = ObjectBatchJournal::open(&path, &batch)?;
        let state = journal.read_state()?;
        assert_eq!(state.legacy.as_ref(), Some(&legacy));
        assert!(state.dispatch_recorded());
        assert!(matches!(
            classify_object_batch(&state, &ObjectBatchObservation::NotObserved),
            ObjectBatchReconciliation::Unknown { .. }
        ));
        // An unknown record format is never silently ignored: it demands
        // explicit migration or inspection.
        let foreign = journal.dispatch_record_path().to_path_buf();
        let unsupported = JournalRecord::ObjectBatchDispatch(ObjectBatchDispatch {
            version: JOURNAL_RECORD_VERSION + 1,
            approval: batch.approval()?,
            digest: batch.digest()?,
        });
        write_fixture(&foreign, &serde_json::to_vec(&unsupported)?);
        let error = ObjectBatchJournal::open(&path, &batch)
            .expect("opening is cheap")
            .read_state()
            .expect_err("an unknown journal format must be refused");
        let message = error.to_string();
        assert!(
            message.contains("explicit migration or inspection"),
            "got: {message}"
        );
        std::fs::remove_file(&foreign)?;
        Ok(())
    }

    fn plan_directory(directory: &tempfile::TempDir, name: &str) -> Result<PathBuf> {
        use std::os::unix::fs::PermissionsExt;
        let path = directory.path().join(name);
        std::fs::create_dir(&path)?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))?;
        Ok(path)
    }

    /// Two different plans contending for one object inside a SHARED
    /// reservation namespace refuse each other, across plan directories and
    /// processes.
    #[test]
    fn shared_reservation_root_blocks_cross_plan_claims() -> Result<()> {
        let directory = journal_directory();
        let root = plan_directory(&directory, "shared-root")?;
        let first_dir = plan_directory(&directory, "first")?;
        let second_dir = plan_directory(&directory, "second")?;
        let object = random_object_ref();
        let first = ObjectBatchPlan::new(
            CheckpointDigest::new([7; 32]),
            MgoAddress::from_bytes([11; 32]).unwrap(),
            MgoAddress::from_bytes([22; 32]).unwrap(),
            vec![object],
            random_object_ref(),
            100,
            1,
        )?;
        let second = ObjectBatchPlan::new(
            first.genesis,
            first.source,
            first.destination,
            vec![object],
            random_object_ref(),
            100,
            2,
        )?;
        let first_journal = ObjectBatchJournal::open_in(
            Some(&root),
            &first_dir.join("first.json"),
            &first,
        )?;
        let second_journal = ObjectBatchJournal::open_in(
            Some(&root),
            &second_dir.join("second.json"),
            &second,
        )?;
        first_journal.reserve()?;
        first_journal.mark_dispatching()?;
        let error = second_journal
            .reserve()
            .expect_err("the shared namespace must refuse a second plan over the same input");
        assert!(
            error.to_string().contains("reserved by a different migration plan"),
            "got: {error}"
        );
        // The refusal happens before any dispatch of the second plan.
        assert!(!second_journal.dispatch_record_path().exists());
        assert_eq!(
            second_journal.reservation_namespace(),
            std::fs::canonicalize(&root)?.as_path()
        );
        Ok(())
    }

    /// Without a shared namespace the claims are scoped to each plan's own
    /// directory: this is the documented limitation, kept visible in tests.
    #[test]
    fn default_namespaces_are_scoped_to_their_journal_directories() -> Result<()> {
        let directory = journal_directory();
        let first_dir = plan_directory(&directory, "first")?;
        let second_dir = plan_directory(&directory, "second")?;
        let object = random_object_ref();
        let first = ObjectBatchPlan::new(
            CheckpointDigest::new([7; 32]),
            MgoAddress::from_bytes([11; 32]).unwrap(),
            MgoAddress::from_bytes([22; 32]).unwrap(),
            vec![object],
            random_object_ref(),
            100,
            1,
        )?;
        let second = ObjectBatchPlan::new(
            first.genesis,
            first.source,
            first.destination,
            vec![object],
            random_object_ref(),
            100,
            2,
        )?;
        let first_journal =
            ObjectBatchJournal::open(&first_dir.join("first.json"), &first)?;
        let second_journal =
            ObjectBatchJournal::open(&second_dir.join("second.json"), &second)?;
        first_journal.reserve()?;
        // Different directories do not see each other; only a shared
        // reservation root widens the namespace.
        second_journal.reserve()?;
        Ok(())
    }

    /// Once bound to a shared root the plan records it, and later opens
    /// (including `status`) adopt the recorded namespace instead of looking
    /// in the plan directory.
    #[test]
    fn recorded_reservation_root_keeps_later_opens_consistent() -> Result<()> {
        let directory = journal_directory();
        let root = plan_directory(&directory, "shared-root")?;
        let plan_dir = plan_directory(&directory, "plans")?;
        let path = plan_dir.join("batch.json");
        let (batch, ..) = one_object_batch();
        let journal = ObjectBatchJournal::open_in(Some(&root), &path, &batch)?;
        journal.reserve()?;
        journal.mark_dispatching()?;
        // A later open without the explicit flag adopts the recorded root and
        // therefore sees the dispatch record instead of claiming "never sent".
        let adopted = ObjectBatchJournal::open(&path, &batch)?;
        assert_eq!(
            adopted.reservation_namespace(),
            std::fs::canonicalize(&root)?.as_path()
        );
        let state = adopted.read_state()?;
        assert!(state.dispatch_recorded());
        assert!(matches!(
            classify_object_batch(&state, &ObjectBatchObservation::NotObserved),
            ObjectBatchReconciliation::Unknown { .. }
        ));
        // A conflicting explicit root is refused.
        let other_root = plan_directory(&directory, "other-root")?;
        let error = ObjectBatchJournal::open_in(Some(&other_root), &path, &batch)
            .expect_err("the recorded root must win over a conflicting flag");
        assert!(error.to_string().contains("reservation root"), "got: {error}");
        Ok(())
    }

    /// The namespace cannot change after the first claim, so earlier claims
    /// can never be orphaned and double-dispatched around.
    #[test]
    fn reservation_namespace_cannot_change_after_first_claim() -> Result<()> {
        let directory = journal_directory();
        let root = plan_directory(&directory, "shared-root")?;
        let plan_dir = plan_directory(&directory, "plans")?;
        let path = plan_dir.join("batch.json");
        let (batch, ..) = one_object_batch();
        let journal = ObjectBatchJournal::open(&path, &batch)?;
        journal.reserve()?;
        let error = ObjectBatchJournal::open_in(Some(&root), &path, &batch)
            .expect_err("switching namespaces after a claim must be refused");
        assert!(
            error.to_string().contains("cannot change after the first claim"),
            "got: {error}"
        );
        Ok(())
    }

    /// One reservation root spelled in different ways resolves to a single
    /// canonical namespace, and the recorded root is persisted in that
    /// canonical absolute form rather than as the operator typed it.
    #[test]
    fn reservation_root_spellings_resolve_to_one_canonical_namespace() -> Result<()> {
        let directory = journal_directory();
        let root = plan_directory(&directory, "shared-root")?;
        let plan_dir = plan_directory(&directory, "plans")?;
        let path = plan_dir.join("batch.json");
        let (batch, ..) = one_object_batch();
        let canonical = std::fs::canonicalize(&root)?;
        // `.`, `..` and the plain spelling are one namespace.
        for spelling in [
            root.clone(),
            root.join("."),
            root.join("..").join("shared-root"),
        ] {
            let journal = ObjectBatchJournal::open_in(Some(&spelling), &path, &batch)?;
            assert_eq!(
                journal.reservation_namespace(),
                canonical.as_path(),
                "spelling {} resolved elsewhere",
                spelling.display()
            );
        }
        // The first claim records the canonical absolute path, never the
        // operator's spelling, so a later process cannot re-resolve it
        // against its own working directory.
        let journal = ObjectBatchJournal::open_in(Some(&root), &path, &batch)?;
        journal.reserve()?;
        journal.mark_dispatching()?;
        let record: ReservationRootRecord =
            serde_json::from_slice(&std::fs::read(journal_sibling(&path, "", ".root")?)?)?;
        assert!(record.root.is_absolute());
        assert_eq!(record.root, canonical);
        // After the binding a differently spelled flag still matches, and an
        // open without any flag adopts the same directory and sees the
        // dispatch record.
        let respelled = ObjectBatchJournal::open_in(Some(&root.join(".")), &path, &batch)?;
        assert_eq!(respelled.reservation_namespace(), canonical.as_path());
        let adopted = ObjectBatchJournal::open(&path, &batch)?;
        assert_eq!(adopted.reservation_namespace(), canonical.as_path());
        assert!(adopted.read_state()?.dispatch_recorded());
        Ok(())
    }

    /// A relative `--reservation-root` is resolved against the working
    /// directory exactly once, at open time, and persisted absolute: after
    /// the process moves elsewhere the plan still resolves to that one
    /// directory, and a relative flag from the new working directory is
    /// refused instead of silently reading a different namespace.
    #[test]
    fn a_relative_reservation_root_is_bound_once_and_survives_a_cwd_change() -> Result<()> {
        // The working directory is process-global: serialize this test with
        // any other test that touches it and always restore it on exit.
        static CWD_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _serial = CWD_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let sandbox = journal_directory();
        let root = plan_directory(&sandbox, "shared-root")?;
        let plan_dir = plan_directory(&sandbox, "plans")?;
        let path = plan_dir.join("batch.json");
        let (batch, ..) = one_object_batch();
        let canonical = std::fs::canonicalize(&root)?;
        struct RestoreCwd(PathBuf);
        impl Drop for RestoreCwd {
            fn drop(&mut self) {
                let _ = std::env::set_current_dir(&self.0);
            }
        }
        let previous_cwd = std::env::current_dir()?;
        std::env::set_current_dir(sandbox.path())?;
        let restore = RestoreCwd(previous_cwd);
        let journal = ObjectBatchJournal::open_in(Some(Path::new("shared-root")), &path, &batch)?;
        journal.reserve()?;
        journal.mark_dispatching()?;
        drop(restore);
        // Back in the original working directory the plan resolves to the one
        // directory it claimed in, and `status` still sees the dispatch.
        let adopted = ObjectBatchJournal::open(&path, &batch)?;
        assert_eq!(adopted.reservation_namespace(), canonical.as_path());
        assert!(adopted.read_state()?.dispatch_recorded());
        // A relative flag from the new working directory can no longer reach
        // that namespace: it either fails to resolve or is refused as a
        // different root, so `status` never reads the wrong directory.
        let error = ObjectBatchJournal::open_in(Some(Path::new("shared-root")), &path, &batch)
            .expect_err("a relative root from another cwd must not bind elsewhere");
        let message = error.to_string();
        assert!(
            message.contains("reservation root") || message.contains("Cannot resolve"),
            "got: {message}"
        );
        Ok(())
    }

    /// A leftover record that stores a relative root is refused instead of
    /// being re-resolved against the current working directory.
    #[test]
    fn a_recorded_relative_reservation_root_is_refused() -> Result<()> {
        let directory = journal_directory();
        let plan_dir = plan_directory(&directory, "plans")?;
        let path = plan_dir.join("batch.json");
        let (batch, ..) = one_object_batch();
        let record = ReservationRootRecord {
            version: JOURNAL_RECORD_VERSION,
            root: PathBuf::from("shared-root"),
        };
        write_fixture(
            &journal_sibling(&path, "", ".root")?,
            &serde_json::to_vec(&record)?,
        );
        let error = ObjectBatchJournal::open(&path, &batch)
            .expect_err("a relative recorded root must never be re-resolved");
        assert!(error.to_string().contains("relative path"), "got: {error}");
        Ok(())
    }

    /// Settled-result archive used by the binding tests below.
    fn receipt_for(plan: &ObjectBatchPlan) -> Result<ObjectBatchReceipt> {
        Ok(ObjectBatchReceipt {
            version: JOURNAL_RECORD_VERSION,
            approval: plan.approval()?,
            digest: plan.digest()?,
            genesis: plan.genesis,
            source: plan.source,
            destination: plan.destination,
            inputs: plan.objects.clone(),
            gas: plan.gas,
            gas_budget: plan.gas_budget,
            gas_price: plan.gas_price,
            outcome: ObjectBatchReceiptOutcome::Failed,
            checkpoint: 1,
            checkpoint_digest: CheckpointDigest::new([9; 32]),
            outputs: vec![],
        })
    }

    /// A dispatch written through a shared root binds the namespace first,
    /// so a later open (including `status`) adopts that root and can never
    /// hand out a second `Fresh` ticket for the same approval.
    #[test]
    fn dispatching_through_a_shared_root_binds_the_namespace() -> Result<()> {
        let directory = journal_directory();
        let root = plan_directory(&directory, "shared-root")?;
        let plan_dir = plan_directory(&directory, "plans")?;
        let path = plan_dir.join("batch.json");
        let (batch, ..) = one_object_batch();
        // A caller that dispatches without reserving first must still leave
        // the `<plan>.root` record behind.
        let direct = ObjectBatchJournal::open_in(Some(&root), &path, &batch)?;
        assert!(matches!(
            direct.mark_dispatching()?,
            DispatchClaim::Fresh(_)
        ));
        assert!(journal_sibling(&path, "", ".root")?.exists());
        // Because the namespace was bound, the second open looks at the very
        // record the first one wrote: no second `Fresh` claimant, ever.
        let adopted = ObjectBatchJournal::open(&path, &batch)?;
        assert_eq!(
            adopted.reservation_namespace(),
            std::fs::canonicalize(&root)?.as_path()
        );
        assert!(matches!(
            adopted.mark_dispatching()?,
            DispatchClaim::AlreadyDispatched(_)
        ));
        Ok(())
    }

    /// Archiving through a shared root binds the namespace the same way, so
    /// later opens resolve one namespace instead of falling back to the plan
    /// directory.
    #[test]
    fn archiving_through_a_shared_root_binds_the_namespace() -> Result<()> {
        let directory = journal_directory();
        let root = plan_directory(&directory, "shared-root")?;
        let plan_dir = plan_directory(&directory, "plans")?;
        let path = plan_dir.join("batch.json");
        let (batch, ..) = one_object_batch();
        let journal = ObjectBatchJournal::open_in(Some(&root), &path, &batch)?;
        journal.archive_receipt(&receipt_for(&batch)?)?;
        assert!(journal_sibling(&path, "", ".root")?.exists());
        let adopted = ObjectBatchJournal::open(&path, &batch)?;
        assert_eq!(
            adopted.reservation_namespace(),
            std::fs::canonicalize(&root)?.as_path()
        );
        assert!(adopted.read_state()?.receipt.is_some());
        Ok(())
    }

    /// The journal refuses to adopt records that belong to a different plan.
    /// This covers the plan-binding check inside `read_state`/`check_record`;
    /// it is NOT the wrong-ticket rejection of `submit_object_batch`, which is
    /// covered by the real-node flow test.
    #[test]
    fn journal_state_rejects_a_record_belonging_to_a_different_plan() -> Result<()> {
        let directory = journal_directory();
        let path = plan_path(&directory);
        let (batch, ..) = one_object_batch();
        let journal = ObjectBatchJournal::open(&path, &batch)?;
        journal.reserve()?;
        journal.mark_dispatching()?;
        let other = ObjectBatchPlan::new(
            batch.genesis,
            batch.source,
            batch.destination,
            batch.objects.clone(),
            batch.gas,
            batch.gas_budget,
            7,
        )?;
        let error = ObjectBatchJournal::open(&path, &other)
            .expect("opening is cheap")
            .read_state()
            .expect_err("a different plan must not adopt this journal");
        assert!(error.to_string().contains("different migration plan"));
        Ok(())
    }
}
