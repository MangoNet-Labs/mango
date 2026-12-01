# Bridge executor checks

The executor collects committee signatures and submits certified actions to
Mango. An action already marked `Approved` or `Claimed` is removed from the
pending-action log and skipped. The same execution consumer continues with the
next action; the skipped action is not submitted again.

## Retry behavior

Signature collection and transaction submission each allow at most **16 total
attempts**, including the initial attempt. Both stages start with attempt index
zero; successful signature collection starts a separate submission budget.
After the final failed attempt, the action remains in the pending-action log for
operator investigation. Other queued actions can still be processed.

The 15 waits between attempts are `100ms * 2^n`, for `n = 0..14`. The first
wait is 100ms and the last is 1,638,400ms. The delay calculation caps the exponent
at 14, including for an unexpectedly large attempt index. This replaces the old
XOR expression, which could yield a zero wait and exhaust retries much sooner.

The waits total **54 minutes 36.7 seconds per stage**. This is only the sum of
backoff sleeps, not an end-to-end timeout: signature requests, submissions and
chain-status queries take additional time. In particular, chain-status lookup
currently retries until it succeeds and is outside these attempt budgets.

Longer waits also keep failed actions in memory for longer. The existing
executor creates tasks per action, and its 1,000-entry queues do not bound the
number of sleeping retry tasks. Under sustained arrivals during an outage,
monitor process memory and pending-action growth and validate the expected
workload before rollout. This change does not add admission control or establish
a production capacity limit.

A transaction accepted on chain with failure effects remains in the pending
log and is not automatically resubmitted. This change does not add startup
replay of pending actions. Do not assume that restarting the process requeues
them; inspect chain state and follow the deployment's recovery procedure before
considering manual resubmission.

## Reproduce the checks

From the repository root, use Rust 1.75.0 and the checked-in lockfile:

```bash
bash ci/check.sh quick
bash ci/check.sh bridge-regressions
```

For only the executor reliability regressions:

```bash
cargo test --locked --jobs 1 -p mgo-bridge --lib \
  action_executor::reliability_tests:: -- --test-threads=1
```

## Known upstream integration-test limitations

At upstream commit `257fb4a17e152cc9b13093f1f2c02770793516f4`, the full
package check has four existing failures, also reproduced with this change:

- `crypto::tests::test_bridge_sig_verification_regression_test` and the two
  `types::tests::test_bridge_message_encoding_regression_*` tests retain fixed
  SUI-domain samples, while the current Rust encoder uses `MGO_BRIDGE_MESSAGE`.
- `mgo_client::tests::test_get_action_onchain_status_for_mgo_to_eth_transfer`
  depends on `examples/move/bridge`, which is absent from that checkout.

The full check continues to report these failures. This executor change does
not replace the samples, change the signing domain, skip the tests or supply an
unverified contract. Passing the executor regressions does not establish
compatibility with deployed bridge contracts. Maintainers must provide the
canonical Move fixture and confirm the intended contract signing domain before
claiming end-to-end bridge validation.

These tests use temporary RocksDB stores, a mock Mango client, a loopback
signature server and Tokio's virtual clock. They do not require public RPC
endpoints, wallets or live funds. Tests that exhaust retry budgets advance
virtual time instead of waiting nearly an hour. Serial execution also keeps the
existing environment-based bridge fixtures deterministic.

The repository's `ci/Dockerfile` supplies the Linux ARM64 build dependencies.
Use a writable isolated checkout and keep Cargo to one build job. The existing
GitHub quick job checks repository changes; the bridge suite above must be run
explicitly and is not added to the hosted RPC job by this change.
