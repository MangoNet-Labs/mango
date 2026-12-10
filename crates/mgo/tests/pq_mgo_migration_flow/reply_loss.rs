// Copyright (c) MangoNet Labs Ltd.
// SPDX-License-Identifier: Apache-2.0

//! Loopback RPC relay used to control what a submitting CLI observes.
//!
//! Every policy forwards to the real fullnode or holds the request; the relay
//! never rewrites a transaction, so any submission that reaches the network
//! is exactly the approved original transaction.

use anyhow::{ensure, Result};
use axum::{
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::post,
    Json, Router, Server,
};
use mgo_types::digests::TransactionDigest;
use serde_json::Value;
use std::{
    net::{Ipv4Addr, TcpListener},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Mutex, OnceLock,
    },
    time::Duration,
};
use tokio::{sync::Notify, task::JoinHandle};

#[derive(Clone)]
pub(super) enum Policy {
    /// Forward the first submission, verify its digest and success, then fail
    /// the reply toward the caller. Any later submission is refused.
    DropSubmitReply { expected: TransactionDigest },
    /// Hold every request without forwarding anything upstream: the caller
    /// stalls before the transaction can reach the network.
    HoldAll,
    /// Hold the first submission without forwarding it; forward everything
    /// else. Release turns holding off for the rest of the run.
    HoldFirstSubmit,
    /// Forward everything and only count submissions.
    ForwardAll,
}

struct Relay {
    upstream: reqwest::Url,
    client: reqwest::Client,
    policy: Policy,
    submissions: AtomicUsize,
    forwards: AtomicUsize,
    requests: AtomicUsize,
    held: AtomicUsize,
    released: AtomicBool,
    accepted: OnceLock<TransactionDigest>,
    forwarded: Mutex<Vec<TransactionDigest>>,
    release: Notify,
}

pub(super) struct LostReply {
    pub url: String,
    relay: Arc<Relay>,
    task: JoinHandle<()>,
}

impl LostReply {
    pub(super) fn start(upstream: &str, expected: TransactionDigest) -> Result<Self> {
        Self::start_with_policy(upstream, Policy::DropSubmitReply { expected })
    }

    pub(super) fn start_with_policy(upstream: &str, policy: Policy) -> Result<Self> {
        let upstream = reqwest::Url::parse(upstream)?;
        ensure!(
            upstream.scheme() == "http" && upstream.host_str() == Some("127.0.0.1"),
            "Expected an isolated loopback RPC upstream"
        );
        let relay = Arc::new(Relay {
            upstream,
            client: reqwest::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(20))
                .build()?,
            policy,
            submissions: AtomicUsize::new(0),
            forwards: AtomicUsize::new(0),
            requests: AtomicUsize::new(0),
            held: AtomicUsize::new(0),
            released: AtomicBool::new(false),
            accepted: OnceLock::new(),
            forwarded: Mutex::new(Vec::new()),
            release: Notify::new(),
        });
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        listener.set_nonblocking(true)?;
        let url = format!("http://{}", listener.local_addr()?);
        let app = Router::new()
            .route("/", post(forward))
            .with_state(relay.clone());
        let server = Server::from_tcp(listener)?.serve(app.into_make_service());
        let task = tokio::spawn(async move { server.await.expect("Local RPC relay failed") });
        Ok(Self { url, relay, task })
    }

    /// Submission requests received from the CLI.
    pub(super) fn submissions(&self) -> usize {
        self.relay.submissions.load(Ordering::SeqCst)
    }

    /// Submissions actually forwarded to the real fullnode.
    pub(super) fn forwards(&self) -> usize {
        self.relay.forwards.load(Ordering::SeqCst)
    }

    /// All RPC requests received from the CLI.
    pub(super) fn requests(&self) -> usize {
        self.relay.requests.load(Ordering::SeqCst)
    }

    /// Requests held back without reaching the network.
    pub(super) fn held(&self) -> usize {
        self.relay.held.load(Ordering::SeqCst)
    }

    pub(super) fn accepted(&self) -> Option<TransactionDigest> {
        self.relay.accepted.get().copied()
    }

    /// Every digest forwarded upstream, in order.
    pub(super) fn forwarded(&self) -> Vec<TransactionDigest> {
        self.relay.forwarded.lock().expect("forwarded digests").clone()
    }

    /// Stop holding requests and let any held request reach the network.
    pub(super) fn release_holds(&self) {
        self.relay.released.store(true, Ordering::SeqCst);
        self.relay.release.notify_waiters();
    }
}

impl Drop for LostReply {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn forward(
    State(relay): State<Arc<Relay>>,
    Json(request): Json<Value>,
) -> Result<Response, StatusCode> {
    relay.requests.fetch_add(1, Ordering::SeqCst);
    let submit = request["method"] == "mgo_executeTransactionBlock";
    let position = if submit {
        Some(relay.submissions.fetch_add(1, Ordering::SeqCst) + 1)
    } else {
        None
    };
    let hold = match relay.policy {
        Policy::HoldAll => !relay.released.load(Ordering::SeqCst),
        Policy::HoldFirstSubmit => {
            position == Some(1) && !relay.released.load(Ordering::SeqCst)
        }
        _ => false,
    };
    if hold {
        relay.held.fetch_add(1, Ordering::SeqCst);
        loop {
            if relay.released.load(Ordering::SeqCst) {
                break;
            }
            relay.release.notified().await;
        }
    }
    if let (Policy::DropSubmitReply { .. }, Some(position)) = (&relay.policy, position) {
        if position != 1 {
            // Later submissions of a plan that already went out are refused.
            return Err(StatusCode::SERVICE_UNAVAILABLE);
        }
    }
    let response = relay
        .client
        .post(relay.upstream.clone())
        .json(&request)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(|_| StatusCode::BAD_GATEWAY)?;
    let body: Value = response.json().await.map_err(|_| StatusCode::BAD_GATEWAY)?;
    if !submit {
        return Ok(Json(body).into_response());
    }
    // JSON-RPC level rejections pass through unchanged, so the submitting
    // process sees the real reason instead of a transport failure.
    let Ok(digest) = serde_json::from_value::<TransactionDigest>(body["result"]["digest"].clone())
    else {
        return Ok(Json(body).into_response());
    };
    relay.forwards.fetch_add(1, Ordering::SeqCst);
    let digest: TransactionDigest = serde_json::from_value(body["result"]["digest"].clone())
        .map_err(|_| StatusCode::BAD_GATEWAY)?;
    relay
        .forwarded
        .lock()
        .expect("forwarded digests")
        .push(digest);
    if let Policy::DropSubmitReply { expected } = relay.policy {
        if digest != expected || body["result"]["effects"]["status"]["status"] != "success" {
            return Err(StatusCode::BAD_GATEWAY);
        }
        relay.accepted.set(digest).ok();
        // Replace the successful upstream response with a transport failure
        // for the CLI: the network really confirmed, the caller lost the reply.
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    }
    relay.accepted.set(digest).ok();
    Ok(Json(body).into_response())
}
