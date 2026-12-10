# Standalone ML-DSA-65 node rehearsal

This rehearsal runs four independent validator processes and one independent
fullnode in the same Linux network namespace. Use a disposable namespace
with loopback only, such as a Docker container started with `--network none`.
Each node uses its own database. The built-in runner creates fresh temporary
genesis, keys and configuration. Its evidence directory contains process and
RPC observations plus per-process logs. An invocation needs a new directory.
The daemon binds fresh rehearsal databases to the full genesis digest and
checks that binding on restart. It refuses unmarked nonempty directories.

## Protocol policy

Mango's formal maximum and ordinary default support range stay at version 3.
The feature-enabled daemon exposes explicit local startup flags. It validates
the supplied full genesis identity and loopback isolation before starting the
runtimes. The default rehearsal starts at version 4. The fullnode
failback rehearsal starts at version 3. Validators in both rehearsals
can advertise support through version 5. Version 5 enables
the RFC 002 V1 profile only in the experimental Unknown chain class. The
node takes the full genesis identity from its initialized epoch store.

The runtime uses a local `0xf1` discriminator and version byte `0x01`.
The reproducible fixture still uses `0xff`, which runtime parsers reject.
The V0 experiment at version 4 retains its original context and signing
bytes. Version 5 rejects new V0 submissions. The V1 admission path checks
the configured maximum full signed size and requires one authenticator for
a self-funded programmable transaction. The verifier binds its caches to the
epoch's trusted full chain identity and checks policy before consulting them.
Protocol versions 4 and 5 and flag `0xf1` here are local rehearsal choices.
Resolve actual deployed source, protocol and wire allocations with maintainers
before integrating with an existing network.

## Compile and run inside the isolated environment

The source needs the repository's pinned Rust toolchain, native dependencies
and prepared Cargo cache. Use independent copies of the node executables.

```sh
mkdir -p /tmp/mango-wp10-binaries
cargo build --locked --offline -p mgo-node --bin mgo-node
cp "${CARGO_TARGET_DIR:-target}/debug/mgo-node" /tmp/mango-wp10-binaries/default-node
cargo build --locked --offline -p mgo-node --features mldsa65-poc --bin mgo-node
cargo build --locked --offline -p mgo --features mldsa65-poc --example mldsa65-standalone-lab
"${CARGO_TARGET_DIR:-target}/debug/examples/mldsa65-standalone-lab" \
  --node "${CARGO_TARGET_DIR:-target}/debug/mgo-node" \
  --default-node /tmp/mango-wp10-binaries/default-node \
  --logs /tmp/mango-wp10-evidence
```

The runner observes an end-of-epoch checkpoint with insufficient support and
requires it to retain the old protocol. It restarts lower-capability validators
against their own existing databases and observes a subsequent certified
checkpoint activating version 5. The fullnode must execute that protocol
change. The client funds a new V1 account using a classic signature and
checks that the same valid V1 transaction is denied before activation and
executes afterwards. It also requires signature-specific RPC failure for a
different full genesis with an equal short ID and for an altered signature.
The client verifies the resulting owners, recorded transaction checkpoint,
repeat submission and readback after restarting the fullnode.

The default executable's argument parser must refuse the local opt-in.
The rehearsal's mixed capability phase uses the same feature-enabled daemon
with different advertised maximum versions. This covers protocol voting
behavior, while readers built before the new authenticator still require
separate upgrade and checkpoint interoperability testing. Resource, gas and
public release acceptance remain separate from the isolated functional run.

## Recovery phase

Use the [recovery phase check](wp14/README.md) with independently verified
checkpoint records to determine which protocol the pinned recovery artifact
must support. A certified activation boundary controls the decision even
while a node still reports the earlier active protocol.

### Fullnode failback before activation

Add `--rollback-node /path/to/previous-mgo-node` to the local controller
command. Supply a pinned previous binary that can run the isolated v3
genesis. The controller starts four previous-release validators and the
previous fullnode. It finalizes a classical transfer, stops the previous
fullnode and lets the candidate follow v3 from its own database. It checks
that the stopped database stayed byte-for-byte identical before restarting
the previous fullnode. The restarted fullnode must match the candidate's
checkpoint and finalize a new classical transfer.

The controller then resumes the candidate, waits for its stored checkpoint
history to catch up, and upgrades the four existing validators one at a
time. After activating v5 on that genesis, the fullnode rechecks both v3
transactions, output ownership and the checkpoint observed before
failback. The standalone failback proof is stored in
`rollback-result.json`. The final `result.json` carries that receipt and
the observations made after activation.

Combine this mode with `--recovery-writes --export-checkpoints` to test
snapshot recovery and new writes after activation on the same chain.
The controller creates and binds all validator databases in a new
temporary directory before either binary starts. The mode exercises
fullnode failback while the validators remain on v3. Keep the
cross-host rollout evidence and target-network approvals in the release
record.

## Native snapshot and write recovery

Run the build commands above, then start the controller in a fresh
loopback-only namespace with the two separately built node binaries.

```sh
"${CARGO_TARGET_DIR:-target}/debug/examples/mldsa65-standalone-lab" \
  --node "${CARGO_TARGET_DIR:-target}/debug/mgo-node" \
  --default-node /tmp/mango-wp10-binaries/default-node \
  --logs /tmp/mango-wp14-evidence \
  --recovery-writes --export-checkpoints
```

The controller captures a native fullnode snapshot on its disposable
activated chain. It reads the original V1 transaction and its output from
a restored copy before reconnecting the peer. It then fixes a live target
checkpoint and compares its digest between the restored and source
endpoints. The classical and ML-DSA-65 signers stay in the local
controller. Each submits a new transaction through the restored fullnode.
Both endpoints must agree on the later checkpoint, signed bytes, effects
and output owner for each write.

Read `snapshot-write-recovery/snapshot-result.json` for the readback,
rejoin and write timings. The adjacent `recovery-writes.ndjson` records
submission and verification by transaction digest. The
`--snapshot-source` path exercises recovery from an existing local chain
or retained snapshot separately. Indexer backfill and release approvals
have their own acceptance steps.

### Recover inside the private fullnode guest

The five-guest rollout can exercise the same snapshot path with
`--guest-rollout --recovery-writes --guest-recovery-node /mnt/mangolab/guest-node`.
Use the existing guest controller and supervisors to roll the active nodes.
Stage the pinned standalone node executable in the fullnode guest for the
donor and restored processes. Their JSON-RPC listeners are on guest
loopback. The rejoined process uses the fullnode guest address and the four
declared validator peers on the rehearsal switch. The controller records
the guest address, backup anchor, peerless readback, fixed rejoin checkpoint,
and both finalized post-restore writes in the snapshot receipt.

For follow-on guest reads, use `--hold-open-seconds` with a value from 15 to
600. The window begins after both recovery writes are verified. The public
readiness file contains the guest-local fullnode origin and full genesis.
Use the private [guest read bridge](wp14/README.md#read-an-isolated-guest-from-the-lab-host)
to reach that origin from the same rehearsal host.

Record each guest's physical host and the validator roles present there.
When claiming a cross-host pass, retain the authenticated transport record
and verify a certified checkpoint whose signer bitmap includes the remote
validator. Verify the restore and service records against that same full
genesis. Guests on one host exercise the guest runtime and recovery path.

## Indexer stop and backfill

Use the fresh classical and V1 transaction digests from the native
recovery receipt as inputs to the dedicated indexer test. Keep the
fullnode running and use a disposable PostgreSQL database in the same
private namespace. The test uses its fixed loopback database URL and
resets the fixture only when starting the first writer. Confirm the
database is disposable before setting `MGO_PQ_DISPOSABLE_POSTGRES=1`.

Pass the loopback JSON-RPC URL and full genesis digest in
`MGO_PQ_DEDICATED_RPC` and `MGO_PQ_DEDICATED_GENESIS`. Pass both transaction
digests in `MGO_PQ_DEDICATED_CLASSIC_TX` and `MGO_PQ_DEDICATED_PQ_TX`. The
default smoke test waits for one new source checkpoint. To measure a
longer local outage, choose the minimum stop duration and source progress.

```sh
MGO_PQ_DEDICATED_OFFLINE_SECONDS=30 MGO_PQ_DEDICATED_MISSED_CHECKPOINTS=12 \
cargo test --locked --offline -p mgo-indexer \
  --features pg_integration,mldsa65-poc --test pq_writer_restart -- \
  --ignored --exact dedicated_chain_indexer_resumes_after_live_checkpoint_progress \
  --nocapture
```

The test checks that the database watermark stays fixed during the stop.
It pins a source checkpoint before restarting the writer, matches every
missing checkpoint digest through that target, and requires the two
original transaction rows to stay identical. The receipt reports actual
stop time and restart-to-verification time separately. This method leaves
the choice of production outage windows and recovery objectives to the
responsible network operators.
