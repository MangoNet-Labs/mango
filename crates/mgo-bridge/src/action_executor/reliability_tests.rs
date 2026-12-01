use super::*;
use crate::{
    crypto::BridgeAuthorityKeyPair,
    mgo_mock_client::MgoMockClient,
    server::mock_handler::BridgeRequestMockHandler,
    test_utils::{
        get_test_authorities_and_run_mock_bridge_server, get_test_authority_and_key,
        get_test_mgo_to_eth_bridge_action, sign_action_with_key,
    },
    types::{BridgeCommittee, BridgeCommitteeValiditySignInfo, CertifiedBridgeAction},
};
use fastcrypto::traits::KeyPair;
use mgo_json_rpc_types::MgoTransactionBlockResponse;
use mgo_types::{base_types::random_object_ref, crypto::get_key_pair};
use std::{
    collections::BTreeMap,
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};
use tokio::sync::{broadcast, mpsc::error::TryRecvError};

struct ExecutionFixture {
    client: Arc<MgoClient<MgoMockClient>>,
    mock: MgoMockClient,
    store: Arc<BridgeOrchestratorTables>,
    execution_tx: mango_metrics::metered_channel::Sender<CertifiedBridgeActionExecutionWrapper>,
    requested: broadcast::Receiver<TransactionDigest>,
    task: Option<tokio::task::JoinHandle<()>>,
    _directory: tempfile::TempDir,
}

fn channel<T>(
    name: &str,
) -> (
    mango_metrics::metered_channel::Sender<T>,
    mango_metrics::metered_channel::Receiver<T>,
) {
    mango_metrics::metered_channel::channel(
        CHANNEL_SIZE,
        &mango_metrics::get_metrics()
            .unwrap()
            .channels
            .with_label_values(&[name]),
    )
}

impl ExecutionFixture {
    fn new() -> Self {
        mango_metrics::init_metrics(&prometheus::Registry::new());
        std::env::set_var("ROOT_BRIDGE_OBJECT_ID", "0x09");
        std::env::set_var("ROOT_BRIDGE_OBJECT_INITIAL_SHARED_VERSION", "1");
        let directory = tempfile::tempdir().unwrap();
        let store = BridgeOrchestratorTables::new(directory.path());
        let mock = MgoMockClient::default();
        let requested = mock.subscribe_to_requested_transactions();
        let client = Arc::new(MgoClient::new_for_testing(mock.clone()));
        let (address, key): (_, fastcrypto::secp256k1::Secp256k1KeyPair) = get_key_pair();
        let gas = random_object_ref();
        mock.add_gas_object_info(
            GasCoin::new_for_testing(1_000_000_000_000),
            gas,
            Owner::AddressOwner(address),
        );
        let (execution_tx, execution_rx) = channel("reliability_execution_queue");
        let task = tokio::spawn(BridgeActionExecutor::run_onchain_execution_loop(
            client.clone(),
            MgoKeyPair::from(key),
            address,
            gas.0,
            store.clone(),
            execution_tx.clone(),
            execution_rx,
        ));
        Self {
            client,
            mock,
            store,
            execution_tx,
            requested,
            task: Some(task),
            _directory: directory,
        }
    }

    async fn enqueue(&self, certificate: VerifiedCertifiedBridgeAction, attempt: u64) {
        self.store
            .insert_pending_actions(&[certificate.data().clone()])
            .unwrap();
        self.execution_tx
            .send(CertifiedBridgeActionExecutionWrapper(certificate, attempt))
            .await
            .unwrap();
    }

    fn respond(&self, status: MgoExecutionStatus) {
        let mut response = MgoTransactionBlockResponse::new(TransactionDigest::random());
        response.effects = Some(MgoTransactionBlockEffects::new_for_testing(
            response.digest,
            status,
        ));
        self.mock.set_wildcard_transaction_response(Ok(response));
    }

    fn fail_submission(&self) {
        self.mock
            .set_wildcard_transaction_response(Err(BridgeError::Generic(
                "temporary submission failure".into(),
            )));
    }

    fn pending(&self, action: &BridgeAction) -> bool {
        self.store
            .get_all_pending_actions()
            .unwrap()
            .contains_key(&action.digest())
    }

    async fn wait_for_removal(&self, action: &BridgeAction) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while self.pending(action) {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("action was not removed from the pending log");
    }

    async fn next_submission(&mut self) -> TransactionDigest {
        tokio::time::timeout(Duration::from_secs(1800), self.requested.recv())
            .await
            .expect("timed out waiting for a transaction submission")
            .expect("transaction observer closed")
    }

    async fn shutdown(&mut self) {
        let task = self.task.take().unwrap();
        task.abort();
        let _ = task.await;
    }
}

impl Drop for ExecutionFixture {
    fn drop(&mut self) {
        if let Some(task) = &self.task {
            task.abort();
        }
    }
}

fn certificate() -> VerifiedCertifiedBridgeAction {
    static NEXT_NONCE: AtomicU64 = AtomicU64::new(0);
    let action = get_test_mgo_to_eth_bridge_action(
        None,
        None,
        Some(NEXT_NONCE.fetch_add(1, Ordering::Relaxed)),
        None,
    );
    let (_, key): (_, BridgeAuthorityKeyPair) = get_key_pair();
    let signed = sign_action_with_key(&action, &key);
    let signatures = BTreeMap::from([(key.public().into(), signed.into_sig().signature)]);
    VerifiedCertifiedBridgeAction::new_from_verified(CertifiedBridgeAction::new_from_data_and_sig(
        action,
        BridgeCommitteeValiditySignInfo { signatures },
    ))
}

fn blocklisted_aggregator() -> Arc<BridgeAuthorityAggregator> {
    let mut authority = get_test_authority_and_key(10000, 1).0;
    authority.is_blocklisted = true;
    Arc::new(BridgeAuthorityAggregator::new(Arc::new(
        BridgeCommittee::new(vec![authority]).unwrap(),
    )))
}

async fn assert_continues_after_processed(status: BridgeActionStatus) {
    let mut fixture = ExecutionFixture::new();
    let processed = certificate();
    let processed_action = processed.data().clone();
    fixture
        .mock
        .set_action_onchain_status(&processed_action, status);
    fixture.enqueue(processed, 0).await;
    fixture.wait_for_removal(&processed_action).await;
    assert_eq!(
        fixture.requested.try_recv().unwrap_err(),
        broadcast::error::TryRecvError::Empty
    );

    let next = certificate();
    let next_action = next.data().clone();
    fixture.respond(MgoExecutionStatus::Success);
    fixture.enqueue(next, 0).await;
    tokio::time::timeout(Duration::from_secs(5), fixture.requested.recv())
        .await
        .unwrap()
        .unwrap();
    fixture.wait_for_removal(&next_action).await;
    assert!(!fixture.task.as_ref().unwrap().is_finished());
    assert_eq!(
        fixture.requested.try_recv().unwrap_err(),
        broadcast::error::TryRecvError::Empty
    );
    fixture.shutdown().await;
}

#[tokio::test]
async fn test_execution_continues_after_approved_action() {
    assert_continues_after_processed(BridgeActionStatus::Approved).await;
}

#[tokio::test]
async fn test_execution_continues_after_claimed_action() {
    assert_continues_after_processed(BridgeActionStatus::Claimed).await;
}

#[tokio::test(start_paused = true)]
async fn test_retry_delay_schedule_and_large_counter() {
    for attempt in 0..15 {
        let start = tokio::time::Instant::now();
        delay(attempt).await;
        assert_eq!(
            start.elapsed(),
            Duration::from_millis(100 * (1_u64 << attempt))
        );
    }
    let start = tokio::time::Instant::now();
    delay(u64::MAX).await;
    assert_eq!(start.elapsed(), Duration::from_millis(1_638_400));
}

#[tokio::test(start_paused = true)]
async fn test_execution_stops_after_sixteen_attempts_and_keeps_pending() {
    let mut fixture = ExecutionFixture::new();
    let certificate = certificate();
    let action = certificate.data().clone();
    fixture.fail_submission();
    fixture.enqueue(certificate, 0).await;
    for _ in 0..16 {
        fixture.next_submission().await;
    }
    tokio::time::sleep(Duration::from_secs(3600)).await;
    assert_eq!(
        fixture.requested.try_recv().unwrap_err(),
        broadcast::error::TryRecvError::Empty
    );
    assert!(fixture.pending(&action));
    assert!(!fixture.task.as_ref().unwrap().is_finished());

    let next = self::certificate();
    let next_action = next.data().clone();
    fixture.respond(MgoExecutionStatus::Success);
    fixture.enqueue(next, 0).await;
    fixture.next_submission().await;
    fixture.wait_for_removal(&next_action).await;
    assert!(fixture.pending(&action));
    fixture.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn test_execution_can_succeed_on_sixteenth_attempt() {
    let mut fixture = ExecutionFixture::new();
    let certificate = certificate();
    let action = certificate.data().clone();
    fixture.fail_submission();
    fixture.enqueue(certificate, 0).await;
    for _ in 0..15 {
        fixture.next_submission().await;
    }
    fixture.respond(MgoExecutionStatus::Success);
    fixture.next_submission().await;
    fixture.wait_for_removal(&action).await;
    tokio::time::sleep(Duration::from_secs(3600)).await;
    assert_eq!(
        fixture.requested.try_recv().unwrap_err(),
        broadcast::error::TryRecvError::Empty
    );
    fixture.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn test_failed_batch_exhausts_independently_and_allows_new_work() {
    let mut fixture = ExecutionFixture::new();
    fixture.fail_submission();
    let mut actions = Vec::new();
    for _ in 0..64 {
        let certificate = certificate();
        actions.push(certificate.data().clone());
        fixture.enqueue(certificate, 0).await;
    }
    let mut attempts = BTreeMap::new();
    for _ in 0..(64 * 16) {
        *attempts.entry(fixture.next_submission().await).or_insert(0) += 1;
    }
    assert_eq!(attempts.len(), 64);
    assert!(attempts.values().all(|count| *count == 16));
    tokio::time::sleep(Duration::from_secs(3600)).await;
    assert_eq!(
        fixture.requested.try_recv().unwrap_err(),
        broadcast::error::TryRecvError::Empty
    );
    assert!(actions.iter().all(|action| fixture.pending(action)));

    let next = certificate();
    let next_action = next.data().clone();
    fixture.respond(MgoExecutionStatus::Success);
    fixture.enqueue(next, 0).await;
    fixture.next_submission().await;
    fixture.wait_for_removal(&next_action).await;
    assert!(actions.iter().all(|action| fixture.pending(action)));
    fixture.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn test_execution_large_counter_does_not_retry() {
    let mut fixture = ExecutionFixture::new();
    let certificate = certificate();
    let action = certificate.data().clone();
    fixture.fail_submission();
    fixture.enqueue(certificate, u64::MAX).await;
    fixture.next_submission().await;
    tokio::time::sleep(Duration::from_secs(3600)).await;
    assert_eq!(
        fixture.requested.try_recv().unwrap_err(),
        broadcast::error::TryRecvError::Empty
    );
    assert!(fixture.pending(&action));
    fixture.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn test_onchain_failure_keeps_pending_without_resubmission() {
    let mut fixture = ExecutionFixture::new();
    let certificate = certificate();
    let action = certificate.data().clone();
    fixture.respond(MgoExecutionStatus::Failure {
        error: "execution failed".into(),
    });
    fixture.enqueue(certificate, 0).await;
    fixture.next_submission().await;
    tokio::time::sleep(Duration::from_secs(3600)).await;
    assert_eq!(
        fixture.requested.try_recv().unwrap_err(),
        broadcast::error::TryRecvError::Empty
    );
    assert!(fixture.pending(&action));
    fixture.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn test_signing_stops_after_sixteen_attempts_and_keeps_pending() {
    let mut fixture = ExecutionFixture::new();
    let action = certificate().data().clone();
    fixture
        .store
        .insert_pending_actions(&[action.clone()])
        .unwrap();
    let aggregator = blocklisted_aggregator();
    let (signing_tx, mut signing_rx) = channel("reliability_signing_queue");
    let (execution_tx, mut execution_rx) = channel("reliability_certificates");
    let mut wrapper = BridgeActionExecutionWrapper(action.clone(), 0);
    for attempt in 0..16 {
        assert_eq!(wrapper.1, attempt);
        BridgeActionExecutor::request_signature(
            fixture.client.clone(),
            aggregator.clone(),
            wrapper,
            fixture.store.clone(),
            signing_tx.clone(),
            execution_tx.clone(),
        )
        .await;
        if attempt < 15 {
            wrapper = tokio::time::timeout(Duration::from_secs(5), signing_rx.recv())
                .await
                .unwrap()
                .unwrap();
        } else {
            break;
        }
    }
    assert_eq!(signing_rx.try_recv().unwrap_err(), TryRecvError::Empty);
    assert_eq!(execution_rx.try_recv().unwrap_err(), TryRecvError::Empty);
    assert!(fixture.pending(&action));
    fixture.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn test_signing_large_counter_does_not_retry() {
    let mut fixture = ExecutionFixture::new();
    let action = certificate().data().clone();
    fixture
        .store
        .insert_pending_actions(&[action.clone()])
        .unwrap();
    let aggregator = blocklisted_aggregator();
    let (signing_tx, mut signing_rx) = channel("reliability_signing_queue");
    let (execution_tx, _execution_rx) = channel("reliability_certificates");
    BridgeActionExecutor::request_signature(
        fixture.client.clone(),
        aggregator,
        BridgeActionExecutionWrapper(action.clone(), u64::MAX),
        fixture.store.clone(),
        signing_tx,
        execution_tx,
    )
    .await;
    assert!(matches!(
        signing_rx.try_recv(),
        Err(TryRecvError::Empty | TryRecvError::Disconnected)
    ));
    assert!(fixture.pending(&action));
    fixture.shutdown().await;
}

#[tokio::test]
async fn test_signing_can_succeed_on_sixteenth_attempt() {
    let mut fixture = ExecutionFixture::new();
    let handler = BridgeRequestMockHandler::new();
    let (handles, authorities, keys) =
        get_test_authorities_and_run_mock_bridge_server(vec![10000], vec![handler.clone()]);
    let action = get_test_mgo_to_eth_bridge_action(None, Some(0), None, None);
    let BridgeAction::MgoToEthBridgeAction(ref data) = action else {
        unreachable!()
    };
    handler.add_mgo_event_response(
        data.mgo_tx_digest,
        data.mgo_tx_event_index,
        Ok(sign_action_with_key(&action, &keys[0])),
    );
    fixture
        .store
        .insert_pending_actions(&[action.clone()])
        .unwrap();
    let (signing_tx, mut signing_rx) = channel("reliability_signing_queue");
    let (execution_tx, mut execution_rx) = channel("reliability_certificates");
    BridgeActionExecutor::request_signature(
        fixture.client.clone(),
        Arc::new(BridgeAuthorityAggregator::new(Arc::new(
            BridgeCommittee::new(authorities).unwrap(),
        ))),
        BridgeActionExecutionWrapper(action.clone(), 15),
        fixture.store.clone(),
        signing_tx.clone(),
        execution_tx,
    )
    .await;
    let certificate = tokio::time::timeout(Duration::from_secs(5), execution_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(certificate.0.data().digest(), action.digest());
    assert_eq!(certificate.1, 0);
    assert_eq!(signing_rx.try_recv().unwrap_err(), TryRecvError::Empty);
    assert!(fixture.pending(&action));
    for handle in handles {
        handle.abort();
    }
    fixture.shutdown().await;
}
