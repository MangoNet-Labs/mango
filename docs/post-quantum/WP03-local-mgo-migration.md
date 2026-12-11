# Local MGO migration to a new PQ address

This opt-in preview moves an explicit amount of native MGO from an existing
classical single-key address to a newly derived ML-DSA-65 V1 address on a
disposable network. The same owned `Coin<MGO>` funds the transfer and its gas.
The source must fund the approved amount plus the gas budget. Any residual
balance remains at the source. The recipient can use the received coin as gas
for its first PQ transaction.

Build the node and CLI with `mldsa65-poc` and configure the local v5 network
to advertise `mldsa65_v1_auth`. Pin the full Base58 digest of genesis checkpoint
`0` from the trusted network record. Configure the CLI with the source key in
its keystore and the same network as its active environment. Generate a new PQ
account, back up its encrypted key, and restore it to a fresh file before
preparing the transfer. See the [PQ account preview](WP04-WP06-account-preview.md).
Keep the expected destination address from generation and verify it
independently during restore and plan review.

## Preview, approve and reconcile

Use an owner-private working directory (mode `0700`) and keep each plan and its
journals in that directory. Use the same directory for every plan involving the
same source coin. Use an absolute plan path and decimal amounts in the network's
smallest MGO units.

```sh
mgo client --client.config "$CLIENT_CONFIG" --json pq-migrate-mgo preview \
  --genesis "$GENESIS" --source "$CLASSICAL_ADDRESS" --destination "$PQ_ADDRESS" \
  --coin "$COIN_ID" --amount "$AMOUNT" --gas-budget "$GAS_BUDGET" \
  --restored-key-file "$RESTORED_FILE" --password-file "$KEY_PASSWORD_FILE" --plan "$PLAN"
```

Review the full genesis, source, restored destination, coin ID, coin version
and digest, amount, gas budget, and gas price. The preview authenticates the
restored key file locally and dry-runs the transfer. Store the reviewed
`approval` and original transaction `digest` independently of the plan.
The approval hashes the complete plan. The ordinary classical on-chain
signature follows the existing transaction format, which does not itself
include genesis. Use a trusted RPC for the full-genesis check and
reconciliation. The local key check confirms destination control and the
transfer still requires the existing classical source authorization.

```sh
mgo client --client.config "$CLIENT_CONFIG" --json pq-migrate-mgo execute \
  --plan "$PLAN" --approve "$REVIEWED_APPROVAL"
mgo client --client.config "$CLIENT_CONFIG" --json pq-migrate-mgo status --plan "$PLAN"
```

Execution rechecks the network, coin, gas price and dry-run before reserving the
attempt. Keep the private `*.attempt` files (including the hidden input
reservation) with the plan. Repeating execution for an existing attempt only
queries its original digest. A different plan using the same input in the
same directory is blocked. The local journal protects that directory. Separate
directories, copies of the journal and other clients do not share a reservation.

A `pending` receipt means the original digest is not yet confirmed at a
checkpoint. After interruption or an RPC error, keep the journals and query
`status` with the original plan. Even a crash before submission can leave a
reservation. Resolve an unclear outcome by inspecting the original digest
and the current source-coin state before considering another transfer. Never
delete the journals or sign a replacement automatically. A `failed` receipt
records a checkpointed failure. A `finalized` receipt records the exact
approved credit and created coin at the checkpoint, and remains historical
evidence after the destination spends that coin.

Verify the live received coin and demonstrate control with a separately
authorized PQ spend from the restored key.

## Repeat the test

```sh
cargo test --locked --offline -p mgo-sdk --features mldsa65-poc --lib pq_migration::tests
cargo test --locked --offline -p mgo --features mldsa65-poc --test pq_mgo_migration_flow -- --nocapture
```

The local scenario uses synthetic accounts and loopback nodes. Its scope is one
native MGO transfer to a new address. Generic object transfers, inventory and
application-role reassignment, cross-client wallet challenge and recovery,
multi-item migration and stable-address authentication remain in
[RFC-003](RFC-003-account-migration.md).
