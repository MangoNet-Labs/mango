// Copyright (c) MangoNet Labs Ltd.
// SPDX-License-Identifier: Apache-2.0

#![cfg(feature = "mldsa65-poc")]

use anyhow::{ensure, Context, Result};
use mgo_archival::{
    reader::{ArchiveReader, ArchiveReaderMetrics},
    writer::ArchiveWriter,
};
use mgo_config::{
    node::ArchiveReaderConfig,
    object_storage_config::{ObjectStoreConfig, ObjectStoreType},
};
use mgo_storage::{
    blob::{Blob, BlobEncoding},
    FileCompression, StorageFormat,
};
use mgo_types::{
    base_types::ExecutionData,
    full_checkpoint_content::CheckpointData,
    messages_checkpoint::{FullCheckpointContents, VerifiedCheckpoint, VerifiedCheckpointContents},
    mgo_system_state::{get_mgo_system_state, MgoSystemStateTrait},
    storage::{ReadStore, SharedInMemoryStore, WriteStore},
};
use prometheus::Registry;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    num::NonZeroUsize,
    path::PathBuf,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::{
    sync::broadcast,
    time::{sleep, timeout},
};

const RECORDED_PQ_SEQUENCE: u64 = 93;

#[tokio::test]
async fn local_archive_preserves_captured_post_quantum_checkpoint_bytes() -> Result<()> {
    let fixture_dir = PathBuf::from(std::env::var_os("MGO_PQ_ARCHIVE_FIXTURES").context(
        "Set MGO_PQ_ARCHIVE_FIXTURES to the captured isolated chain checkpoint directory",
    )?);
    let pq_sequence = match std::env::var("MGO_PQ_ARCHIVE_SEQUENCE") {
        Ok(sequence) => sequence
            .parse::<u64>()
            .context("Invalid V1 checkpoint number")?,
        Err(std::env::VarError::NotPresent) => RECORDED_PQ_SEQUENCE,
        Err(error) => return Err(error.into()),
    };
    let pq_digest = match std::env::var("MGO_PQ_ARCHIVE_TRANSACTION_DIGEST") {
        Ok(digest) => Some(digest),
        Err(std::env::VarError::NotPresent) => None,
        Err(error) => return Err(error.into()),
    };
    let signer_scan_through = match std::env::var("MGO_PQ_ARCHIVE_SIGNERS_THROUGH") {
        Ok(sequence) => sequence.parse::<u64>().context("Invalid signer scan limit")?,
        Err(std::env::VarError::NotPresent) => 0,
        Err(error) => return Err(error.into()),
    };
    ensure!(signer_scan_through <= pq_sequence, "Signer scan exceeds the verified range");
    let last_fixture = pq_sequence
        .checked_add(2)
        .context("Invalid capture extent")?;
    let source = SharedInMemoryStore::default();
    let mut saw_pq = false;
    for sequence in 0..=last_fixture {
        let input = fs::read(fixture_dir.join(format!("{sequence}.chk")))?;
        let data: CheckpointData = Blob::from_bytes(&input)?;
        assert_eq!(data.checkpoint_summary.sequence_number, sequence);
        if sequence == pq_sequence {
            saw_pq = data.transactions.iter().any(|tx| {
                pq_digest
                    .as_ref()
                    .is_none_or(|digest| tx.transaction.digest().to_string() == *digest)
                    && tx
                        .transaction
                        .data()
                        .tx_signatures()
                        .iter()
                        .any(|sig| sig.is_mldsa65_v1())
            });
        }
        let full = FullCheckpointContents::from_contents_and_execution_data(
            data.checkpoint_contents,
            data.transactions
                .into_iter()
                .map(|tx| ExecutionData::new(tx.transaction, tx.effects)),
        );
        full.verify_digests(data.checkpoint_summary.content_digest)?;
        let summary = VerifiedCheckpoint::new_unchecked(data.checkpoint_summary);
        source.insert_checkpoint(&summary)?;
        source.insert_checkpoint_contents(
            &summary,
            VerifiedCheckpointContents::new_unchecked(full),
        )?;
    }
    ensure!(
        saw_pq,
        "Captured checkpoint must contain a V1 authenticator"
    );

    let fixtures = tempfile::tempdir()?;
    let staging = file_store(fixtures.path().join("staging"));
    let archive = file_store(fixtures.path().join("archive"));
    let writer = ArchiveWriter::new(
        staging,
        archive.clone(),
        FileCompression::Zstd,
        StorageFormat::Blob,
        Duration::from_secs(1),
        1,
        &Registry::new(),
    )
    .await?;
    let _stop = StopWriter(writer.start(source.clone()).await?);
    let reader = ArchiveReader::new(
        ArchiveReaderConfig {
            remote_store_config: archive,
            download_concurrency: NonZeroUsize::new(2).unwrap(),
            use_for_pruning_watermark: false,
        },
        &ArchiveReaderMetrics::new(&Registry::new()),
    )?;
    let manifest = timeout(Duration::from_secs(40), async {
        loop {
            if reader.sync_manifest_once().await.is_ok() {
                let manifest = reader.get_manifest().await?;
                if manifest.next_checkpoint_seq_num() > pq_sequence {
                    return Ok::<_, anyhow::Error>(manifest);
                }
            }
            sleep(Duration::from_millis(250)).await;
        }
    })
    .await
    .context("Archive writer did not reach the PQ checkpoint")??;
    let next = pq_sequence + 1;
    reader
        .verify_file_consistency(reader.verify_manifest(manifest).await?)
        .await?;
    let restored = SharedInMemoryStore::default();
    let trusted_genesis = std::env::var("MGO_PQ_ARCHIVE_GENESIS")
        .context("Supply the genesis digest recorded by the original isolated producer")?;
    seed_trusted_genesis(
        &restored,
        &source,
        &fixture_dir,
        &trusted_genesis,
        signer_scan_through > 0,
    )?;
    let checkpoints = Arc::new(AtomicU64::new(0));
    reader
        .read(
            restored.clone(),
            0..next,
            Arc::new(AtomicU64::new(0)),
            checkpoints.clone(),
            true,
        )
        .await?;
    assert_eq!(checkpoints.load(Ordering::Relaxed), next);

    for sequence in 0..next {
        let original = source
            .get_full_checkpoint_contents_by_sequence_number(sequence)?
            .context("Missing original checkpoint contents")?;
        let output = restored
            .get_full_checkpoint_contents_by_sequence_number(sequence)?
            .context("Missing restored checkpoint contents")?;
        ensure!(
            Blob::encode(&original, BlobEncoding::Bcs)?.to_bytes()
                == Blob::encode(&output, BlobEncoding::Bcs)?.to_bytes(),
            "Archive changed authenticated transaction or effects bytes at checkpoint {sequence}"
        );
        let before = source
            .get_checkpoint_by_sequence_number(sequence)?
            .context("Missing original summary")?;
        let after = restored
            .get_checkpoint_by_sequence_number(sequence)?
            .context("Missing restored summary")?;
        ensure!(
            Blob::encode(before.inner(), BlobEncoding::Bcs)?.to_bytes()
                == Blob::encode(after.inner(), BlobEncoding::Bcs)?.to_bytes(),
            "Archive changed certified summary bytes at checkpoint {sequence}"
        );
        if sequence > 0 && sequence <= signer_scan_through && after.end_of_epoch_data.is_none() {
            let signers = after
                .inner()
                .auth_sig()
                .signers_map
                .iter()
                .map(|index| index.to_string())
                .collect::<Vec<_>>()
                .join(",");
            println!(
                "PQ_ARCHIVE_SIGNERS sequence={sequence} epoch={} digest={} indices={signers}",
                after.epoch, after.digest()
            );
        }
    }
    println!("PQ_ARCHIVE_ROUNDTRIP genesis={trusted_genesis} checkpoints={next} pq_checkpoint={pq_sequence} equal_summary_and_full_content_bytes=true verified_certificates_after_genesis=true");
    Ok(())
}

fn seed_trusted_genesis(
    restored: &SharedInMemoryStore,
    source: &SharedInMemoryStore,
    fixture_dir: &std::path::Path,
    trusted_digest: &str,
    report_committee: bool,
) -> Result<()> {
    let checkpoint = source
        .get_checkpoint_by_sequence_number(0)?
        .context("Missing genesis checkpoint summary")?;
    ensure!(
        checkpoint.digest().to_string() == trusted_digest,
        "Captured genesis summary differs from the producer's recorded digest"
    );
    let full = source
        .get_full_checkpoint_contents_by_sequence_number(0)?
        .context("Missing genesis checkpoint contents")?;
    let genesis: CheckpointData = Blob::from_bytes(&fs::read(fixture_dir.join("0.chk"))?)?;
    let mut objects = BTreeMap::new();
    for txn in genesis.transactions {
        let changed: BTreeSet<_> = txn
            .effects
            .all_changed_objects()
            .into_iter()
            .map(|(reference, _, _)| reference)
            .collect();
        for object in txn.output_objects {
            ensure!(
                changed.contains(&object.compute_object_reference()),
                "A genesis output did not match its committed transaction effect"
            );
            objects.insert(object.id(), object);
        }
    }
    let committee = get_mgo_system_state(&objects)?
        .get_current_epoch_committee()
        .committee;
    assert_eq!(committee.epoch(), 0);
    if report_committee {
        for (index, (key, weight)) in committee.voting_rights.iter().enumerate() {
            println!("PQ_ARCHIVE_GENESIS_COMMITTEE index={index} key={key} weight={weight}");
        }
    }
    restored.inner_mut().insert_genesis_state(
        checkpoint,
        VerifiedCheckpointContents::new_unchecked(full),
        committee,
    );
    Ok(())
}

fn file_store(directory: PathBuf) -> ObjectStoreConfig {
    ObjectStoreConfig {
        object_store: Some(ObjectStoreType::File),
        directory: Some(directory),
        ..Default::default()
    }
}

struct StopWriter(broadcast::Sender<()>);

impl Drop for StopWriter {
    fn drop(&mut self) {
        let _ = self.0.send(());
    }
}
