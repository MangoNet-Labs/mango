# ML-DSA-65 account CLI and Rust SDK preview

The `mldsa65-poc` feature enables new self-funded ML-DSA-65 V1 accounts in
`mgo keytool`, `mgo client`, and the Rust SDK. This preview uses the trial
format from [RFC 002](RFC-002-transaction-authenticator.md). The existing
account migration policies are tracked in [RFC 003](RFC-003-account-migration.md).

## Create, back up and restore

Use a private local directory on a supported Unix filesystem. Put strong,
independent passwords in two owner-private files and keep the backup password
with a separate recovery method. These files contain the password bytes. The
CLI removes one trailing LF or CRLF. Password inputs and key containers must
be regular, owned by the caller, and mode `0400` or `0600`.

```sh
mgo keytool --json pq generate --out "$KEY_FILE" --password-file "$KEY_PASSWORD_FILE"
mgo keytool --json pq backup --key-file "$KEY_FILE" --password-file "$KEY_PASSWORD_FILE" \
  --expected-address "$PQ_ADDRESS" --out "$BACKUP_FILE" --backup-password-file "$BACKUP_PASSWORD_FILE"
mgo keytool --json pq restore --backup-file "$BACKUP_FILE" --backup-password-file "$BACKUP_PASSWORD_FILE" \
  --expected-address "$PQ_ADDRESS" --out "$RESTORED_FILE" --password-file "$KEY_PASSWORD_FILE"
mgo keytool --json pq inspect --key-file "$RESTORED_FILE" --password-file "$KEY_PASSWORD_FILE"
```

Keep the address from `generate` independently and compare it with `inspect`
after a recovery. The authenticated container uses a fixed scrypt profile,
AES-256-GCM, and fresh salt and nonce for each copy. The commands publish
new files without replacing existing paths. Account creation, inspection,
backup, and restore report the address, public key, and format identifiers.
The preview is a local encrypted-file flow. Production wallet custody,
hardware signing, mnemonic interoperability, and native Windows storage
remain separate release work.

## Sign and submit

Fund the new account on the selected isolated network. Obtain the full
Base58 digest of genesis checkpoint `0` from the trusted network operator
or its local genesis record. Build a self-funded programmable transaction
with the new account as sender and gas owner. `TX_BYTES` contains the
Base64-encoded BCS `TransactionData`.

```sh
mgo keytool --json pq sign --key-file "$RESTORED_FILE" --password-file "$KEY_PASSWORD_FILE" \
  --expected-address "$PQ_ADDRESS" --genesis "$GENESIS" --tx-bytes "$TX_BYTES"
mgo client --client.config "$CLIENT_CONFIG" --json pq-submit \
  --genesis "$GENESIS" --tx-bytes "$TX_BYTES" --signature "$V1_SIGNATURE"
```

Use the `signature` from the offline signing response as `V1_SIGNATURE`.
The active client environment must serve checkpoint `0` with the configured
full digest and advertise `mldsa65_v1_auth` in its current protocol
configuration. Submit uses the existing quorum driver. Check the returned
transaction digest with the ordinary read API to track checkpoint inclusion.

## Rust SDK

Enable `mgo-sdk/mldsa65-poc`. `mgo_sdk::mldsa65` provides the V1 key type,
bounded transaction decoding, offline signing, detached-signature assembly,
and submission with capability and full-genesis checks. Choose a trusted
key source or generate seed bytes using secure operating-system randomness.
The SDK accepts the existing `TransactionData` and `MgoClient` types.

```rust
let signed = mgo_sdk::mldsa65::sign_transaction(&key, genesis_checkpoint, data)?;
let receipt = mgo_sdk::mldsa65::submit_transaction(&client, genesis_checkpoint, signed).await?;
```

## Local verification

The focused account flow test supplies temporary passwords and accounts,
backs up and restores via the CLI, assembles the restored key's detached
signature through the SDK, submits via the active CLI environment, and
reads back the successful transfer and output owner at a checkpoint.
Run it against disposable loopback nodes only.

```sh
cargo test --locked --offline -p mgo --features mldsa65-poc --test mldsa65_account_flow -- --nocapture
```

### Independent encrypted-container interoperability

Build the opt-in CLI and run the [Node verifier](wp04/verify_key_container_node.mjs)
with a Unix Node runtime that provides scrypt and AES-256-GCM.

```sh
cargo build --locked --offline -p mgo --features mldsa65-poc --bin mgo
node docs/post-quantum/wp04/verify_key_container_node.mjs "$PWD/target/debug/mgo"
```

The verifier creates disposable credentials in an owner-private temporary
folder. Node opens the Rust-generated key and backup, then Rust inspects and
restores a container written independently by Node. Both paths verify the
same account. The test also checks the authentication failure for damaged files
and the absence of an output when the restore password is wrong. Its output
contains only results and runtime versions. Native Windows storage, wallet
custody and guarantees about crash dumps require their own acceptance.

### Browser read verification

The [browser witness module](wp06/verify_rpc_witness.mjs) reads a previously
recorded self-funded V1 transaction through an application-supplied read
callback. Supply the trusted genesis digest, certified checkpoint digest,
transaction digest, sender, output owner, and SHA-256 of the signed BCS
from the network and application records being compared. The callback serves
`genesis`, `witness-checkpoint`, and `witness-transaction` using the regular
fullnode read API. The transaction response includes raw input, parsed
input, effects and object changes.

The browser verifies the pinned history and checks that the RPC signature
matches the trailing signature vector of this single-signature witness. The
local runtime uses discriminator `0xf1` and version `0x01`. The frozen draft
fixture's discriminator `0xff` is a rejection control for the live reader.
The module also reads ED25519, K1 and R1 fixture authenticators. Network
signature verification, wallet-standard signing and production identifier
allocation have their own acceptance requirements.

### Browser verification of a recorded V1 transaction

Build the isolated verifier with the repository's Rust version and the
`wasm32-unknown-unknown` target.

```sh
cargo build --locked --offline --release --target wasm32-unknown-unknown \
  --manifest-path docs/post-quantum/wp06/witness-wasm/Cargo.toml
```

Load the verified `mango_v1_witness.wasm` build as bytes with
`createV1WitnessSignatureVerifier` from the
[WebAssembly adapter](wp06/verify_v1_wasm.mjs). Pass the returned function
to `verifyRpcWitnessSignature(read, expected, verifier)` from the
[RPC witness module](wp06/verify_rpc_witness.mjs). Supply the recorded
genesis, checkpoint, transaction digest, sender, owner and signed bytes
hash from the trusted rehearsal evidence. The verifier checks the
single-signature transcript, its ML-DSA-65 signature, sender address,
transaction digest and full genesis binding.

The existing `verifyRpcWitness(read, expected)` entry point still checks
the recorded RPC fields and byte layout. Use the signature entry point
when the caller requires a cryptographic result. It requires a verifier
and a positive result. The WebAssembly module takes only public inputs.
General transaction decoding, signing and wallet integration have
separate acceptance and release requirements.

### Disposable browser signing on the isolated node rehearsal

The separate signing build is opt-in and uses a one-use browser account.
Build it with `--features disposable-signer` in the WebAssembly command
above. Keep the artifact separate from the default verification build.

1. Create the account with `createDisposableBrowserSigner` from the
   [browser rehearsal adapter](wp06/disposable_browser_signer.mjs). Its
   creation and confirmation calls obtain entropy from Web Crypto. The
   browser passes only the public address to the fixture.
2. Run the loopback-only [standalone node rehearsal](WP10-local-node-rehearsal.md)
   with `--browser-account` set to that address and
   `--hold-open-seconds 180`. After activating V1, the runner funds the
   disposable address and writes `browser-transfer.json` and `ready.json`
   in the new evidence directory.
3. Pass the resulting transfer plan and trusted genesis to
   `prepareLocalTransfer`. The adapter matches its self-funded MGO transfer
   bytes against the native Rust transaction. Display the validated sender,
   recipient, amount, gas coin, gas budget, gas price and full genesis before
   confirmation.
4. Call `confirmLocalTransfer` in the confirmation handler, then submit its
   transaction data and detached authenticator to the pinned private node.
   Verify successful effects, membership at a finalized checkpoint and the
   recipient's ownership of the created coin. The signing session consumes
   the key on the signing attempt. Call `discard` on cancellation.

The default WebAssembly build exposes witness verification. The signing
fixture covers one native transfer and one explicit confirmation. Durable
wallet custody, external wallet permissions and production wire allocation
have separate acceptance requirements.

### Encrypted backup and recovery in the browser rehearsal

Add `--features encrypted-backup` to the WebAssembly build command to
enable this rehearsal. This feature includes the disposable signer. The
default and signer-only builds omit the backup and restore exports.

1. Create a disposable signing session and separately record its public
   address. Call `exportEncryptedBackup(passwordBytes)` once before
   preparing a transaction. Save the returned 128-byte encrypted V1 file
   and discard the session. The browser uses Web Crypto for the salt and
   nonce. Keep the password in an application-owned byte array and clear
   it when the application finishes using it.
2. Open a fresh signing session with
   `restoreDisposableBrowserSigner(wasmBytes, container, recordedAddress, passwordBytes)`.
   The adapter checks the independently recorded address and authenticates
   the container before making the signer available. The password must
   contain 12 to 1024 bytes. The WebAssembly adapter clears its request
   buffer after each backup or restore attempt.
3. Prepare and confirm the isolated transfer as above. The restored
   session can sign once. The backup uses the same V1 format as the
   preview Unix CLI, so the CLI can rotate the password before the
   browser restores the account.

Use these steps with disposable rehearsal credentials. Production wallet
integration and platform-specific key storage require separate review.
