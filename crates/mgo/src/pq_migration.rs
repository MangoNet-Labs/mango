// Copyright (c) MangoNet Labs Ltd.
// SPDX-License-Identifier: Apache-2.0

use crate::pq_keytool::{authenticate_v1_address, read_private, write_private_atomic};
use anyhow::{ensure, Context, Result};
use clap::Subcommand;
use fastcrypto::{
    encoding::{Encoding, Hex},
    hash::{HashFunction, Sha256},
};
use mgo_keys::keystore::AccountKeystore;
use mgo_sdk::{
    pq_migration::{
        classify_object_batch, migration_status, object_batch_item_reports, observe_object_batch,
        preview_mgo_migration, preview_object_batch_migration, reconciliation_label,
        revalidate_mgo_migration, revalidate_object_batch_migration, submit_mgo_migration,
        submit_object_batch, verify_archived_receipt, DispatchClaim, MgoMigrationPlan,
        ObjectBatchJournal, ObjectBatchObservation, ObjectBatchPlan, ObjectBatchReceipt,
        ObjectBatchReceiptOutcome, ObjectBatchReconciliation,
    },
    wallet_context::WalletContext,
};
use mgo_types::{
    base_types::{MgoAddress, ObjectID},
    digests::{CheckpointDigest, TransactionDigest},
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use shared_crypto::intent::Intent;
use std::{
    io::ErrorKind,
    path::{Path, PathBuf},
};

const MAX_PLAN_BYTES: usize = 16 * 1024;
const MAX_ATTEMPT_BYTES: usize = 1024;
const INPUT_ATTEMPT_DOMAIN: &[u8] = b"Mango-PQ-MGO-Migration-Input-Attempt-v1\0";

#[derive(Subcommand)]
pub enum PqMigrateMgoCommand {
    #[clap(
        about = "Authenticate the restored destination and save a new private canonical migration plan"
    )]
    Preview {
        #[clap(long)]
        genesis: CheckpointDigest,
        #[clap(long)]
        source: MgoAddress,
        #[clap(long)]
        destination: MgoAddress,
        #[clap(long)]
        coin: ObjectID,
        #[clap(long)]
        amount: u64,
        #[clap(long)]
        gas_budget: u64,
        #[clap(long)]
        restored_key_file: PathBuf,
        #[clap(long)]
        password_file: PathBuf,
        #[clap(
            long,
            help = "New plan filename in an owner-private directory; existing paths are never overwritten"
        )]
        plan: PathBuf,
    },
    #[clap(
        about = "Approve the complete plan hash and reserve one submission attempt; existing attempts are only queried"
    )]
    Execute {
        #[clap(long)]
        plan: PathBuf,
        #[clap(
            long,
            help = "Independently reviewed SHA256 approval of the complete canonical plan"
        )]
        approve: String,
    },
    #[clap(
        about = "Query pending or finalized migration state without signing, submitting, or changing journals"
    )]
    Status {
        #[clap(long)]
        plan: PathBuf,
    },
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Attempt {
    version: u8,
    approval: String,
    digest: TransactionDigest,
}

impl PqMigrateMgoCommand {
    pub async fn execute(self, context: &WalletContext) -> Result<Value> {
        match self {
            Self::Preview {
                genesis,
                source,
                destination,
                coin,
                amount,
                gas_budget,
                restored_key_file,
                password_file,
                plan,
            } => {
                authenticate_v1_address(&restored_key_file, &password_file, destination).context(
                    "The restored V1 key must authenticate the exact migration destination",
                )?;
                let client = context.get_client().await?;
                let migration = preview_mgo_migration(
                    &client,
                    genesis,
                    source,
                    destination,
                    coin,
                    amount,
                    gas_budget,
                )
                .await?;
                let approval = migration.approval()?;
                let digest = migration.digest()?;
                let bytes = serde_json::to_vec(&migration)?;
                ensure!(
                    bytes.len() <= MAX_PLAN_BYTES,
                    "Migration plan exceeds its size bound"
                );
                write_private_atomic(&plan, &bytes)?;
                Ok(
                    json!({"mode": "preview", "approval": approval, "digest": digest, "plan": migration}),
                )
            }
            Self::Execute { plan, approve } => execute_plan(context, &plan, &approve).await,
            Self::Status { plan } => {
                let migration = read_plan(&plan)?;
                let receipt = expected_attempt(&migration)?;
                let plan_attempt = companion_path(&plan)?;
                let input_attempt = input_attempt_path(&plan, &migration)?;
                let existing = already_attempted(&plan_attempt, &input_attempt, &receipt)?;
                status_output(context, &migration, "status", existing, &receipt).await
            }
        }
    }
}

fn read_plan(path: &Path) -> Result<MgoMigrationPlan> {
    let bytes = read_private(path, MAX_PLAN_BYTES)?;
    let plan: MgoMigrationPlan =
        serde_json::from_slice(&bytes).context("Invalid migration plan")?;
    ensure!(
        serde_json::to_vec(&plan)? == *bytes,
        "Migration plan must use its exact canonical JSON encoding"
    );
    plan.approval()?;
    plan.digest()?;
    Ok(plan)
}

fn expected_attempt(plan: &MgoMigrationPlan) -> Result<Attempt> {
    Ok(Attempt {
        version: 1,
        approval: plan.approval()?,
        digest: plan.digest()?,
    })
}

fn companion_path(plan_path: &Path) -> Result<PathBuf> {
    let mut filename = plan_path
        .file_name()
        .context("A plan filename is required")?
        .to_os_string();
    filename.push(".attempt");
    Ok(plan_path.with_file_name(filename))
}

fn input_attempt_path(plan_path: &Path, plan: &MgoMigrationPlan) -> Result<PathBuf> {
    let mut message = INPUT_ATTEMPT_DOMAIN.to_vec();
    message.extend_from_slice(&bcs::to_bytes(&(plan.genesis, plan.coin))?);
    let hash = Sha256::digest(&message);
    Ok(plan_path.with_file_name(format!(
        ".pq-mgo-input-{}.attempt",
        Hex::encode(hash.as_ref())
    )))
}

fn read_attempt(path: &Path) -> Result<Option<Attempt>> {
    match path.symlink_metadata() {
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).context("Cannot inspect the private migration attempt"),
        Ok(_) => {}
    }
    let bytes = read_private(path, MAX_ATTEMPT_BYTES)?;
    let attempt: Attempt =
        serde_json::from_slice(&bytes).context("Invalid migration attempt journal")?;
    ensure!(
        attempt.version == 1 && serde_json::to_vec(&attempt)? == *bytes,
        "Unsupported or non-canonical migration attempt journal"
    );
    Ok(Some(attempt))
}

fn already_attempted(
    plan_attempt: &Path,
    input_attempt: &Path,
    expected: &Attempt,
) -> Result<bool> {
    let input = read_attempt(input_attempt)?;
    if let Some(receipt) = &input {
        ensure!(
            receipt == expected,
            "This MGO input is already reserved by a different migration plan"
        );
    }
    let companion = read_attempt(plan_attempt)?;
    if let Some(receipt) = &companion {
        ensure!(
            receipt == expected,
            "The attempt journal belongs to a different migration plan"
        );
    }
    Ok(input.is_some() || companion.is_some())
}

async fn execute_plan(context: &WalletContext, path: &Path, approve: &str) -> Result<Value> {
    let plan = read_plan(path)?;
    let expected = expected_attempt(&plan)?;
    ensure!(
        approve == expected.approval,
        "The supplied approval does not match the complete canonical migration plan"
    );
    let companion = companion_path(path)?;
    let input_attempt = input_attempt_path(path, &plan)?;
    if already_attempted(&companion, &input_attempt, &expected)? {
        return status_output(context, &plan, "existing-attempt", true, &expected).await;
    }
    let client = context.get_client().await?;
    let data = revalidate_mgo_migration(&client, &plan).await?;
    context.config.keystore.get_key(&plan.source).map_err(|_| {
        anyhow::anyhow!("The selected keystore does not contain the classical migration source")
    })?;
    let bytes = serde_json::to_vec(&expected)?;
    for marker in [&input_attempt, &companion] {
        if let Err(error) = write_private_atomic(marker, &bytes) {
            if already_attempted(&companion, &input_attempt, &expected)? {
                return status_output(context, &plan, "existing-attempt", true, &expected).await;
            }
            return Err(error);
        }
    }
    let signature = context
        .config
        .keystore
        .sign_secure(&plan.source, &data, Intent::mgo_transaction())
        .map_err(|_| {
            anyhow::anyhow!("Cannot sign the approved migration with the selected classical source")
        })?;
    submit_mgo_migration(&client, &plan, signature).await.map_err(|_| anyhow::anyhow!(
        "Migration submission did not complete; the attempt is retained. Use pq-migrate-mgo status; execution will not retry"))?;
    status_output(context, &plan, "submitted", true, &expected).await
}

async fn status_output(
    context: &WalletContext,
    plan: &MgoMigrationPlan,
    mode: &str,
    attempted: bool,
    receipt: &Attempt,
) -> Result<Value> {
    let client = context.get_client().await?;
    let status = migration_status(&client, plan).await?;
    Ok(
        json!({"mode": mode, "approval": receipt.approval, "digest": receipt.digest,
        "attempt_present": attempted, "status": status}),
    )
}

/// Minimal opt-in path for ordinary Move object batches: the same
/// Preview / Execute / Status structure as the MGO amount migration, backed
/// by the persist-before-send journal state machine.
#[derive(Subcommand)]
pub enum PqMigrateObjectsCommand {
    #[clap(
        about = "Authenticate the restored destination and save one canonical ordinary object batch plan"
    )]
    Preview {
        #[clap(long)]
        genesis: CheckpointDigest,
        #[clap(long)]
        source: MgoAddress,
        #[clap(long)]
        destination: MgoAddress,
        #[clap(
            long,
            value_delimiter = ',',
            num_args(1..),
            help = "Comma-separated ordinary Move object IDs in any order; duplicates are rejected"
        )]
        objects: Vec<ObjectID>,
        #[clap(long, help = "Independent gas coin ID owned by the source")]
        gas: ObjectID,
        #[clap(long)]
        gas_budget: u64,
        #[clap(long)]
        restored_key_file: PathBuf,
        #[clap(long)]
        password_file: PathBuf,
        #[clap(
            long,
            help = "New plan filename in an owner-private directory; existing paths are never overwritten"
        )]
        plan: PathBuf,
    },
    #[clap(
        about = "Approve the complete plan hash; the journal persists before any submission and never sends a replacement"
    )]
    Execute {
        #[clap(long)]
        plan: PathBuf,
        #[clap(
            long,
            help = "Independently reviewed SHA256 approval of the complete canonical plan"
        )]
        approve: String,
        #[clap(
            long,
            help = "Operator-reviewed continuation of the ORIGINAL approved digest after an unknown outcome"
        )]
        continue_original_after_review: bool,
        #[clap(
            long,
            help = "Optional shared owner-private (0700) reservation namespace; defaults to the plan directory and cannot change after the first claim"
        )]
        reservation_root: Option<PathBuf>,
    },
    #[clap(
        about = "Reconcile pending or finalized object batch state without signing, submitting, or changing journals"
    )]
    Status {
        #[clap(long)]
        plan: PathBuf,
        #[clap(
            long,
            help = "Optional shared reservation namespace; the recorded reservation root is adopted automatically"
        )]
        reservation_root: Option<PathBuf>,
    },
}

impl PqMigrateObjectsCommand {
    pub async fn execute(self, context: &WalletContext) -> Result<Value> {
        match self {
            Self::Preview {
                genesis,
                source,
                destination,
                objects,
                gas,
                gas_budget,
                restored_key_file,
                password_file,
                plan,
            } => {
                authenticate_v1_address(&restored_key_file, &password_file, destination).context(
                    "The restored V1 key must authenticate the exact migration destination",
                )?;
                let client = context.get_client().await?;
                let batch = preview_object_batch_migration(
                    &client,
                    genesis,
                    source,
                    destination,
                    &objects,
                    gas,
                    gas_budget,
                )
                .await?;
                let approval = batch.approval()?;
                let digest = batch.digest()?;
                let bytes = serde_json::to_vec(&batch)?;
                ensure!(
                    bytes.len() <= MAX_PLAN_BYTES,
                    "Object batch plan exceeds its size bound"
                );
                write_private_atomic(&plan, &bytes)?;
                Ok(
                    json!({"mode": "preview", "approval": approval, "digest": digest, "plan": batch}),
                )
            }
            Self::Execute {
                plan,
                approve,
                continue_original_after_review,
                reservation_root,
            } => {
                execute_object_plan(
                    context,
                    &plan,
                    &approve,
                    continue_original_after_review,
                    reservation_root.as_deref(),
                )
                .await
            }
            Self::Status {
                plan,
                reservation_root,
            } => {
                let batch = read_object_plan(&plan)?;
                let journal =
                    ObjectBatchJournal::open_in(reservation_root.as_deref(), &plan, &batch)?;
                let digest = batch.digest()?;
                let state = journal.read_state()?;
                let reconciled = reconcile_object_journal(context, &batch, &journal).await?;
                Ok(object_output(
                    "status",
                    &batch,
                    digest,
                    state.attempt.is_some() || state.legacy.is_some() || state.reservations_present > 0,
                    state.dispatch_recorded(),
                    &reconciled,
                ))
            }
        }
    }
}

fn read_object_plan(path: &Path) -> Result<ObjectBatchPlan> {
    let bytes = read_private(path, MAX_PLAN_BYTES)?;
    let plan: ObjectBatchPlan =
        serde_json::from_slice(&bytes).context("Invalid object batch plan")?;
    ensure!(
        serde_json::to_vec(&plan)? == *bytes,
        "Object batch plan must use its exact canonical JSON encoding"
    );
    plan.approval()?;
    plan.digest()?;
    Ok(plan)
}

/// Read-only reconciliation of one journal against the chain at the
/// original digest. It never signs, submits or writes journal records.
async fn reconcile_object_journal(
    context: &WalletContext,
    plan: &ObjectBatchPlan,
    journal: &ObjectBatchJournal,
) -> Result<ObjectReconciled> {
    let state = journal.read_state()?;
    let client = context.get_client().await?;
    if let Some(receipt) = &state.receipt {
        // Archived receipts are re-verified from history and stay valid after
        // the objects are transferred onward.
        verify_archived_receipt(&client, receipt).await?;
        let items = object_batch_item_reports(&client, plan, Some(receipt)).await?;
        return Ok(ObjectReconciled {
            classification: receipt_label(receipt).to_owned(),
            status: receipt_status_json(receipt),
            receipt: Some(receipt.clone()),
            reason: None,
            items,
        });
    }
    let observation = observe_object_batch(&client, plan).await?;
    let verdict = classify_object_batch(&state, &observation);
    let receipt = match &verdict {
        ObjectBatchReconciliation::Confirmed { receipt }
        | ObjectBatchReconciliation::SettledFailed { receipt } => Some(receipt.clone()),
        _ => None,
    };
    let reason = match &verdict {
        ObjectBatchReconciliation::Unknown { reason } => Some(reason.clone()),
        _ => None,
    };
    let items = object_batch_item_reports(&client, plan, receipt.as_ref()).await?;
    Ok(ObjectReconciled {
        classification: reconciliation_label(&verdict).to_owned(),
        status: observation_status_json(&observation, plan.digest()?),
        receipt,
        reason,
        items,
    })
}

struct ObjectReconciled {
    classification: String,
    status: Value,
    receipt: Option<ObjectBatchReceipt>,
    reason: Option<String>,
    items: Vec<mgo_sdk::pq_migration::ObjectBatchItemReport>,
}

fn object_output(
    mode: &str,
    plan: &ObjectBatchPlan,
    digest: TransactionDigest,
    attempt_present: bool,
    dispatch_recorded: bool,
    reconciled: &ObjectReconciled,
) -> Value {
    json!({"mode": mode, "approval": plan.approval().unwrap_or_default(), "digest": digest,
        "attempt_present": attempt_present,
        "dispatch_recorded": dispatch_recorded,
        "classification": reconciled.classification,
        "resubmitted": mode == "resubmitted-original",
        "next": if reconciled.classification == "unknown" {
            "operator-reconcile"
        } else {
            "none"
        },
        "status": reconciled.status,
        "receipt": reconciled.receipt,
        "reason": reconciled.reason,
        "items": reconciled.items})
}

fn receipt_label(receipt: &ObjectBatchReceipt) -> &'static str {
    match receipt.outcome {
        ObjectBatchReceiptOutcome::Confirmed => "confirmed",
        ObjectBatchReceiptOutcome::Failed => "settled_failed",
    }
}

fn receipt_status_json(receipt: &ObjectBatchReceipt) -> Value {
    json!({
        "state": match receipt.outcome {
            ObjectBatchReceiptOutcome::Confirmed => "finalized",
            ObjectBatchReceiptOutcome::Failed => "failed",
        },
        "digest": receipt.digest,
        "checkpoint": receipt.checkpoint,
        "checkpoint_digest": receipt.checkpoint_digest,
        "source": receipt.source,
        "destination": receipt.destination,
        "outputs": receipt.outputs,
    })
}

fn observation_status_json(observation: &ObjectBatchObservation, digest: TransactionDigest) -> Value {
    match observation {
        ObjectBatchObservation::Confirmed(receipt)
        | ObjectBatchObservation::SettledFailed(receipt) => receipt_status_json(receipt),
        ObjectBatchObservation::SeenNotCheckpointed { digest } => {
            json!({"state": "pending", "digest": digest})
        }
        ObjectBatchObservation::BindingMismatch { reason } => {
            json!({"state": "binding_mismatch", "digest": digest, "reason": reason})
        }
        // Absence of the digest is only an observation.
        ObjectBatchObservation::NotObserved => {
            json!({"state": "pending", "digest": digest, "observed": "not_found"})
        }
        ObjectBatchObservation::Unavailable { reason } => {
            json!({"state": "unavailable", "digest": digest, "reason": reason})
        }
    }
}

async fn execute_object_plan(
    context: &WalletContext,
    path: &Path,
    approve: &str,
    continue_original_after_review: bool,
    reservation_root: Option<&Path>,
) -> Result<Value> {
    let plan = read_object_plan(path)?;
    ensure!(
        approve == plan.approval()?,
        "The supplied approval does not match the complete canonical object batch plan"
    );
    let journal = ObjectBatchJournal::open_in(reservation_root, path, &plan)?;
    let digest = plan.digest()?;
    let state = journal.read_state()?;

    // A journal that already records a dispatch is only reconciled. The
    // original digest is queried; a lost response never produces another
    // transaction and never produces a separate refund.
    if state.dispatch_recorded() {
        let reconciled = reconcile_object_journal(context, &plan, &journal).await?;
        if let Some(receipt) = &reconciled.receipt {
            journal.archive_receipt(receipt)?;
            return Ok(object_output(
                "existing-attempt",
                &plan,
                digest,
                true,
                true,
                &reconciled,
            ));
        }
        if reconciled.classification == "unknown" && continue_original_after_review {
            // Operator-reviewed continuation: re-verify every recorded input
            // and re-dispatch exactly the recorded approval and digest.
            let client = context.get_client().await?;
            let data = revalidate_object_batch_migration(&client, &plan).await?;
            let ticket = journal.dispatch_ticket()?;
            let signature = sign_object_batch(context, &plan, &data)?;
            let observation = submit_object_batch(&client, &plan, &ticket, signature)
                .await
                .map_err(|error| {
                    anyhow::anyhow!(
                        "Object batch submission did not complete ({error:#}); the attempt is \
                         retained. Use pq-migrate-objects status; execution will not retry"
                    )
                })?;
            return finish_object_observation(
                context,
                &plan,
                &journal,
                &observation,
                "resubmitted-original",
            )
            .await;
        }
        return Ok(object_output(
            "outcome-unknown",
            &plan,
            digest,
            true,
            true,
            &reconciled,
        ));
    }

    // No dispatch record exists: the approved transaction is provably
    // unsent, so the original approval may continue after revalidation.
    let resumed =
        state.attempt.is_some() || state.reservations_present > 0 || state.legacy.is_some();
    let client = context.get_client().await?;
    // Re-verify the approval, chain identity, object and gas references
    // before the journal reserves or dispatches anything.
    let data = revalidate_object_batch_migration(&client, &plan).await?;
    context.config.keystore.get_key(&plan.source).map_err(|_| {
        anyhow::anyhow!("The selected keystore does not contain the classical migration source")
    })?;
    journal.reserve()?;
    let ticket = match journal.mark_dispatching()? {
        DispatchClaim::Fresh(ticket) => ticket,
        DispatchClaim::AlreadyDispatched(_) => {
            // Another process holds the exclusive dispatch claim: the claim
            // cannot be taken twice, so this process only queries.
            let reconciled = reconcile_object_journal(context, &plan, &journal).await?;
            return Ok(object_output(
                "existing-attempt",
                &plan,
                digest,
                true,
                true,
                &reconciled,
            ));
        }
    };
    let signature = sign_object_batch(context, &plan, &data)?;
    let observation = submit_object_batch(&client, &plan, &ticket, signature)
        .await
        .map_err(|error| {
            anyhow::anyhow!(
                "Object batch submission did not complete ({error:#}); the attempt is \
                 retained. Use pq-migrate-objects status; execution will not retry"
            )
        })?;
    finish_object_observation(
        context,
        &plan,
        &journal,
        &observation,
        if resumed { "resumed" } else { "submitted" },
    )
    .await
}

fn sign_object_batch(
    context: &WalletContext,
    plan: &ObjectBatchPlan,
    data: &mgo_types::transaction::TransactionData,
) -> Result<mgo_types::crypto::Signature> {
    context
        .config
        .keystore
        .sign_secure(&plan.source, data, Intent::mgo_transaction())
        .map_err(|_| {
            anyhow::anyhow!(
                "Cannot sign the approved object batch with the selected classical source"
            )
        })
}

async fn finish_object_observation(
    context: &WalletContext,
    plan: &ObjectBatchPlan,
    journal: &ObjectBatchJournal,
    observation: &ObjectBatchObservation,
    mode: &str,
) -> Result<Value> {
    let digest = plan.digest()?;
    let state = journal.read_state()?;
    let verdict = classify_object_batch(&state, observation);
    let reconciled = match &verdict {
        ObjectBatchReconciliation::Confirmed { receipt }
        | ObjectBatchReconciliation::SettledFailed { receipt } => {
            // Archive the settled per-item result once, then keep it as the
            // historical evidence for this approval.
            journal.archive_receipt(receipt)?;
            let client = context.get_client().await?;
            let items = object_batch_item_reports(&client, plan, Some(receipt)).await?;
            ObjectReconciled {
                classification: reconciliation_label(&verdict).to_owned(),
                status: receipt_status_json(receipt),
                receipt: Some(receipt.clone()),
                reason: None,
                items,
            }
        }
        _ => reconcile_object_journal(context, plan, journal).await?,
    };
    Ok(object_output(mode, plan, digest, true, true, &reconciled))
}
