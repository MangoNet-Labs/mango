# Recovery phase check

Use this read-only check to choose the protocol range a recovery executable
must support. Operators assemble the input from two independent verified
views of one chain and from the tested release record. Use it in the
isolated rehearsal and review the evidence with the network owner before
using it to make a rollout decision.

```sh
python3 -B docs/post-quantum/wp14/recovery_phase.py /path/to/verified-recovery-record.json
```

The input document contains these fields.

| Field | Evidence to record |
| --- | --- |
| `genesis`, `activation_protocol` | Full genesis checkpoint digest and the protocol version allocated to this activation. Version 5 is the standalone rehearsal allocation. |
| `previous_artifact`, `recovery_artifact` | Each artifact's `sha256` and inclusive tested `min_protocol` and `max_protocol`. Check the release signatures and hash the actual files separately. |
| `observations` | At least two views with distinct, trimmed `source` labels. Each reports `genesis`, the `sequence` and `digest` of the same trusted `common_checkpoint`, `active_protocol`, `executed_checkpoint` and `activation_boundary`. Record comparable active-protocol observations, each with its executed tip. |
| `activation_boundary` when certified | Set `state` to `certified` and record the boundary's `sequence`, `digest` and `selected_protocol`. Verify the checkpoint certificate and ancestry in each view. Record the boundary that selects activation even if both nodes still report the previous active protocol. |
| `activation_boundary` before certification | Set `state` to `absent_after_verification` and record `verified_through`. Check the certified history through at least that view's executed tip. A missing field or an unavailable RPC leaves the phase unresolved. |

Use base58 checkpoint digests and lowercase hexadecimal SHA-256 digests.
When the records agree before activation, the check selects the previous
artifact and requires support for the highest known applicable protocol.
When a certified boundary selects the activation protocol, it selects the
recovery artifact and checks that its tested range covers the active
protocol through the greater of the active and selected protocol versions. This protects the transition
window between certification and execution.

A successful classification exits with code 0 and reports the phase, pinned
checkpoint, required protocol and expected artifact hash. Check that the
artifact also supports the database format and retained history before
starting any node. If observations differ, their evidence is incomplete, or
the chosen artifact cannot support the required protocol, the check exits
with code 1 and reports `hold`. Keep the rollout paused until the relevant
operators reconcile that evidence.

The script checks the supplied record for consistency. Certificate and
ancestry verification, the health and voting weight of validators, backup
integrity, storage downgrade tests, and readiness of wallet, RPC and indexer
reads and writes are separate operator checks. Keep the affected database
and signed history intact during recovery. Use the applicable network
approval process before replacing a node or resuming writes.

## Verify GraphQL and Rosetta after service restart

Run the read-only probe inside the isolated namespace alongside the
fullnode, GraphQL server and Rosetta servers. Use a record created from
known finalized transactions and an independently recorded genesis and
checkpoint. Use self-funded transactions with one signer. Test with a
classical transaction from before activation and with fresh classical
and ML-DSA-65 transactions after recovery.

The JSON record includes the fullnode `rpc` origin, the full `genesis`
digest, a fixed `target` with the `index` and `hash` of a finalized
checkpoint, and a `witnesses` map. Each witness names a `transaction`
digest, its `checkpoint` sequence, the `coin` created by the transaction,
and the expected `owner` address. Use IPv4 loopback origins with explicit
ports for all endpoints.

```sh
python3 docs/post-quantum/wp14/verify_recovery_services.py graphql \
  http://127.0.0.1:18417 < recovery-record.json
python3 docs/post-quantum/wp14/verify_recovery_services.py rosetta \
  http://127.0.0.1:18427 http://127.0.0.1:18428 < recovery-record.json
```

GraphQL must agree with the native RPC on checkpoint digests, transaction
status, signed bytes, signatures and object ownership. The Rosetta online
probe checks network status, block inclusion and transaction operations.
The offline probe hashes and parses the same signed bytes and checks the
transaction identifier and signer.

Retain a result before stopping each service. Record the stop, verify that
the endpoint refused connections, and pin a newer checkpoint that the
fullnode executed during the outage. Restart the service against the same
chain. Use the recovered indexer database for GraphQL. Run the probes with
the newer checkpoint and the same transaction witnesses. Compare the
returned witness fields before and after restart and record the time to
verified reads for each service.

## Read an isolated guest from the lab host

`guest_read_rpc.py` carries individual JSON-RPC reads through a private
directory shared with the fullnode guest. Use a fresh mode-0700 queue with
a mode-0700 `requests` directory. Use the same expected full genesis on
both sides and pass an isolated guest loopback origin to `guest`. The
guest checks checkpoint zero and the active protocol version before
publishing readiness. The host `serve` process checks that receipt and
listens on host loopback for the specified duration. A port of zero selects
an unused port and reports its number on stdout.

Only the read methods required for this rehearsal reach the fullnode.
Each request has a separate directory. A timeout closes that directory so
a late reply cannot become part of a later request. Use the bridge to
verify reads against the rehearsed chain. Send test writes through the
native signer and the separate guest-local RPC path. Manage the indexer
writer and archive data in their own isolated services.

For an indexer rehearsal, bind the fullnode's checkpoint export directory
read-only in the sidecar namespace and pass its absolute path as `serve
PORT --archive PATH`. The sidecar listens on loopback in that namespace.
It relays the guest's latest checkpoint summary and serves the individual
full checkpoint exports as raw BCS. An invalid or unavailable export fails
the request. The archive mode enables only those two REST routes. Compare
the indexer's persisted checkpoint digests with the guest's final chain
before accepting a restored watermark.

An older rehearsal node can verify V1 signatures while omitting the flag
in its RPC projection. With that pinned artifact, the dedicated indexer
test accepts `MGO_PQ_DEDICATED_LEGACY_PROJECTION=1` for protocol 5 with
an absent flag. The test checks the finalized classical and V1 transaction
bytes before starting the writer and records the advertised value in its
acceptance receipt.
