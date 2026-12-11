// Copyright (c) MangoNet Labs Ltd.
// SPDX-License-Identifier: Apache-2.0

use super::{AuthorityStorePruner, AuthorityStorePruningMetrics};
use crate::{
    authority::authority_store_tables::AuthorityPerpetualTables, checkpoints::CheckpointStore,
};
use anyhow::{ensure, Context, Result};
use mgo_archival::{
    reader::{ArchiveReader, ArchiveReaderBalancer, ArchiveReaderMetrics},
    writer::ArchiveWriter,
};
use mgo_config::{
    node::{ArchiveReaderConfig, AuthorityStorePruningConfig},
    object_storage_config::{ObjectStoreConfig, ObjectStoreType},
};
use mgo_storage::{
    blob::{Blob, BlobEncoding},
    mutex_table::RwLockTable,
    FileCompression, StorageFormat,
};
use mgo_types::{
    base_types::ExecutionData,
    committee::Committee,
    effects::TransactionEffectsAPI,
    full_checkpoint_content::CheckpointData,
    message_envelope::Message,
    messages_checkpoint::{FullCheckpointContents, VerifiedCheckpoint, VerifiedCheckpointContents},
    mgo_system_state::{get_mgo_system_state, MgoSystemStateTrait},
    storage::{ReadStore, SharedInMemoryStore, WriteStore},
    transaction::VerifiedTransaction,
};
use prometheus::Registry;
use std::{
    collections::{BTreeMap, BTreeSet},
    env, fs,
    num::NonZeroUsize,
    path::{Path, PathBuf},
    sync::{atomic::AtomicU64, Arc},
    time::Duration,
};
use tokio::{
    sync::broadcast,
    time::{sleep, timeout},
};
use typed_store::Map;

const KEEP_EPOCHS: u64 = 2;

struct StopWriter(broadcast::Sender<()>);

impl Drop for StopWriter {
    fn drop(&mut self) {
        let _ = self.0.send(());
    }
}

#[tokio::test]
#[ignore = "requires captured checkpoints from the isolated V1 genesis"]
async fn pruned_v1_history_can_be_recovered_from_a_verified_archive() -> Result<()> {
    let fixture = PathBuf::from(env::var("MGO_PRUNE_FIXTURES")?);
    let genesis_digest = env::var("MGO_PRUNE_GENESIS")?;
    let witness_digest = env::var("MGO_PRUNE_WITNESS")?;
    let witness: u64 = env::var("MGO_PRUNE_WITNESS_SEQUENCE")?.parse()?;
    let archive_limit: u64 = env::var("MGO_PRUNE_ARCHIVE_LIMIT")?.parse()?;
    let executed_tip: u64 = env::var("MGO_PRUNE_EXECUTED_TIP")?.parse()?;
    ensure!(0 < witness && witness + 1 < archive_limit && archive_limit < executed_tip);

    let temporary = tempfile::tempdir()?;
    let rocks = Arc::new(AuthorityPerpetualTables::open(temporary.path(), None));
    let checkpoints = CheckpointStore::new(&temporary.path().join("checkpoints"));
    let captured = SharedInMemoryStore::default();
    let genesis = load_checkpoint(&fixture, 0)?;
    assert_eq!(
        genesis.checkpoint_summary.digest().to_string(),
        genesis_digest
    );
    let genesis_authority = genesis_committee(&genesis)?;
    let mut committee = genesis_authority.clone();
    let mut previous = None;
    let mut witness_tx = None;
    for sequence in 0..=executed_tip {
        let data = load_checkpoint(&fixture, sequence)?;
        assert_eq!(data.checkpoint_summary.previous_digest, previous);
        if sequence != 0 {
            data.checkpoint_summary
                .verify_with_contents(&committee, Some(&data.checkpoint_contents))?;
        }

        let summary = VerifiedCheckpoint::new_unchecked(data.checkpoint_summary);
        previous = Some(*summary.digest());
        if let Some(next) = summary.next_epoch_committee() {
            committee = Committee::new(summary.epoch() + 1, next.iter().copied().collect());
        }
        checkpoints.insert_verified_checkpoint(&summary)?;
        checkpoints.insert_checkpoint_contents(data.checkpoint_contents.clone())?;
        checkpoints.update_highest_executed_checkpoint(&summary)?;
        let mut transactions = Vec::with_capacity(data.transactions.len());
        for tx in data.transactions {
            if sequence == witness && tx.transaction.digest().to_string() == witness_digest {
                ensure!(tx
                    .transaction
                    .data()
                    .tx_signatures()
                    .iter()
                    .any(|sig| sig.is_mldsa65_v1()));
                witness_tx = Some((*tx.transaction.digest(), tx.effects.digest()));
            }
            let verified = VerifiedTransaction::new_unchecked(tx.transaction);
            rocks
                .transactions
                .insert(verified.digest(), verified.serializable_ref())?;
            rocks.effects.insert(&tx.effects.digest(), &tx.effects)?;
            transactions.push(ExecutionData::new(verified.into_inner(), tx.effects));
        }

        let contents = FullCheckpointContents::from_contents_and_execution_data(
            data.checkpoint_contents,
            transactions.into_iter(),
        );
        contents.verify_digests(summary.content_digest)?;
        if sequence <= archive_limit {
            captured.insert_checkpoint(&summary)?;
            captured.insert_checkpoint_contents(
                &summary,
                VerifiedCheckpointContents::new_unchecked(contents),
            )?;
        }
    }
    let (transaction, effects) =
        witness_tx.context("The fixture did not contain the expected V1 transaction")?;
    let original_summary = captured
        .get_checkpoint_by_sequence_number(witness)?
        .context("Missing original V1 checkpoint summary")?;
    let original_contents = captured
        .get_full_checkpoint_contents_by_sequence_number(witness)?
        .context("Missing original V1 full checkpoint contents")?;
    assert!(rocks.transactions.get(&transaction)?.is_some());
    assert!(rocks.effects.get(&effects)?.is_some());
    assert!(checkpoints
        .get_checkpoint_contents(&original_summary.content_digest)?
        .is_some());
    assert!(checkpoints
        .get_checkpoint_by_digest(original_summary.digest())?
        .is_some());

    let registry = Registry::new();
    let archive = file_store(temporary.path().join("archive"));
    let writer = ArchiveWriter::new(
        file_store(temporary.path().join("staging")),
        archive.clone(),
        FileCompression::Zstd,
        StorageFormat::Blob,
        Duration::from_secs(1),
        1,
        &registry,
    )
    .await?;
    let writer_guard = StopWriter(writer.start(captured.clone()).await?);
    let reader_config = ArchiveReaderConfig {
        remote_store_config: archive,
        download_concurrency: NonZeroUsize::new(2).unwrap(),
        use_for_pruning_watermark: true,
    };
    let reader = ArchiveReader::new(reader_config.clone(), &ArchiveReaderMetrics::new(&registry))?;
    let manifest = timeout(Duration::from_secs(40), async {
        loop {
            if reader.sync_manifest_once().await.is_ok() {
                let manifest = reader.get_manifest().await?;
                if manifest.next_checkpoint_seq_num() > witness + 1 {
                    break Ok::<_, anyhow::Error>(manifest);
                }
            }
            sleep(Duration::from_millis(250)).await;
        }
    })
    .await
    .context("The local archive did not reach the V1 checkpoint")??;
    drop(writer_guard);
    reader
        .verify_file_consistency(reader.verify_manifest(manifest).await?)
        .await?;
    let balancer = ArchiveReaderBalancer::new(vec![reader_config], &Registry::new())?;
    let watermark = timeout(Duration::from_secs(20), async {
        loop {
            if let Ok(Some(archived)) = balancer.get_archive_watermark().await {
                break archived;
            }
            sleep(Duration::from_millis(250)).await;
        }
    })
    .await
    .context("The pruner did not see the local archive watermark")?;
    assert!(witness < watermark && watermark <= archive_limit);
    let retained_summary = checkpoints
        .get_checkpoint_by_sequence_number(archive_limit + 1)?
        .context("Missing the beyond-archive retention control")?;
    assert!(
        checkpoints
            .get_highest_executed_checkpoint()?
            .unwrap()
            .epoch()
            >= retained_summary.epoch() + KEEP_EPOCHS
    );

    AuthorityStorePruner::prune_checkpoints_for_eligible_epochs(
        &rocks,
        &checkpoints,
        &Arc::new(RwLockTable::new(1)),
        AuthorityStorePruningConfig {
            num_epochs_to_retain: u64::MAX,
            num_epochs_to_retain_for_checkpoints: Some(KEEP_EPOCHS),
            ..Default::default()
        },
        AuthorityStorePruningMetrics::new(&Registry::new()),
        0,
        balancer,
    )
    .await?;
    let pruned = checkpoints.get_highest_pruned_checkpoint_seq_number()?;
    assert!((witness..archive_limit).contains(&pruned));
    assert!(rocks.transactions.get(&transaction)?.is_none());
    assert!(rocks.effects.get(&effects)?.is_none());
    assert!(checkpoints
        .get_checkpoint_contents(&original_summary.content_digest)?
        .is_none());
    assert!(checkpoints
        .get_checkpoint_by_digest(original_summary.digest())?
        .is_none());
    assert!(checkpoints
        .get_checkpoint_by_digest(retained_summary.digest())?
        .is_some());
    assert!(checkpoints
        .get_checkpoint_contents(&retained_summary.content_digest)?
        .is_some());

    let restored = SharedInMemoryStore::default();
    restored.inner_mut().insert_genesis_state(
        captured
            .get_checkpoint_by_sequence_number(0)?
            .context("Missing trusted genesis")?,
        VerifiedCheckpointContents::new_unchecked(
            captured
                .get_full_checkpoint_contents_by_sequence_number(0)?
                .context("Missing genesis contents")?,
        ),
        genesis_authority,
    );
    reader
        .read(
            restored.clone(),
            0..witness + 1,
            Arc::new(AtomicU64::new(0)),
            Arc::new(AtomicU64::new(0)),
            true,
        )
        .await?;
    let recovered_summary = restored
        .get_checkpoint_by_sequence_number(witness)?
        .context("Archive reader did not recover the V1 checkpoint summary")?;
    let recovered_contents = restored
        .get_full_checkpoint_contents_by_sequence_number(witness)?
        .context("Archive reader did not recover the V1 checkpoint contents")?;
    assert_eq!(
        bcs::to_bytes(original_summary.inner())?,
        bcs::to_bytes(recovered_summary.inner())?
    );
    assert_eq!(
        Blob::encode(&original_contents, BlobEncoding::Bcs)?.to_bytes(),
        Blob::encode(&recovered_contents, BlobEncoding::Bcs)?.to_bytes(),
    );
    assert!(rocks.effects.get(&effects)?.is_none());
    println!(
        "PQ_PRUNED_ARCHIVE genesis={genesis_digest} witness={witness_digest} checkpoint={witness} \
         archive_watermark={watermark} pruned_through={pruned} retained={} recovered_exact_bytes=true",
        *retained_summary.sequence_number(),
    );
    Ok(())
}

fn load_checkpoint(fixture: &Path, sequence: u64) -> Result<CheckpointData> {
    let path = fixture.join(format!("{sequence}.chk"));
    let data: CheckpointData = Blob::from_bytes(
        &fs::read(&path).with_context(|| format!("Missing checkpoint {sequence}"))?,
    )?;
    ensure!(data.checkpoint_summary.sequence_number == sequence);
    Ok(data)
}

fn genesis_committee(genesis: &CheckpointData) -> Result<Committee> {
    let mut objects = BTreeMap::new();
    for tx in &genesis.transactions {
        let changed: BTreeSet<_> = tx
            .effects
            .all_changed_objects()
            .into_iter()
            .map(|(reference, _, _)| reference)
            .collect();
        for object in &tx.output_objects {
            ensure!(changed.contains(&object.compute_object_reference()));
            objects.insert(object.id(), object.clone());
        }
    }
    let committee = get_mgo_system_state(&objects)?
        .get_current_epoch_committee()
        .committee;
    assert_eq!(committee.epoch(), 0);
    Ok(committee)
}

fn file_store(directory: PathBuf) -> ObjectStoreConfig {
    ObjectStoreConfig {
        object_store: Some(ObjectStoreType::File),
        directory: Some(directory),
        ..Default::default()
    }
}
