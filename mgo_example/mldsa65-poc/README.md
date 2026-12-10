# Local ML-DSA-65 transaction proof of concept

This experiment adds an opt-in ML-DSA-65 transaction authenticator, offline CLI commands, and a temporary local-cluster transfer example. It is intended for source review and reproducible local testing with disposable keys and test coins. It is not a mainnet or public-testnet upgrade. Read [SECURITY.md](SECURITY.md) before running it.

The Cargo feature `mldsa65-poc` is disabled by default. The normal maximum protocol version and `SupportedProtocolVersions::SYSTEM_DEFAULT` remain at version 3. A non-simulator experimental build can construct version 4, but enables ML-DSA-65 authentication only for `Chain::Unknown`. The local example explicitly opts its temporary nodes into versions 1 through 4; building with the feature alone does not change the default supported range. Mainnet, testnet, and historical versions do not enable this authenticator. Simulator version 4 retains its existing upgrade-test role.

## Signing and wire format

The algorithm is final FIPS 204 **Pure ML-DSA-65**, implemented by the pinned `fips204 = "=0.5.0"` dependency. This foundation candidate uses Rust 1.100.1 and does not retain Rust 1.75 build support. The transaction signing input is:

```text
intent_message = IntentMessage(Intent::mgo_transaction(), TransactionData)
message = Keccak256(BCS(intent_message))
context = ASCII("Mango-MLDSA65-Transaction-v0")
signature = PureMLDSA65.Sign(private_key, message, context)
authenticator = 0x07 || signature || public_key
address = Keccak256(0x07 || public_key)
```

The 32-byte intent digest is the message passed to Pure ML-DSA. This is not the FIPS HashML-DSA interface or a separately standardized Keccak prehash variant. The fixed context and Mango transaction intent are both verified.

| Item | Size |
| --- | ---: |
| Private seed file | 32 raw bytes |
| Public key | 1952 bytes |
| Signature | 3309 bytes |
| Authenticator, including experimental flag `0x07` | 5262 bytes |

Flag 7 and protocol version 4 are local experimental choices, not an upstream allocation or a stable interoperability contract. The authenticator size excludes its enclosing transaction and encoding overhead. The larger payload and verification work require separate resource and gas analysis before any network proposal.

ML-DSA keys derive new addresses. This experiment does not migrate existing accounts, preserve their classical addresses, add mnemonic derivation, or extend the standard wallet keystore. The offline CLI requires the transaction sender and gas owner to match the ML-DSA key's address. Sponsored transactions, hybrid signatures, classical multisig integration, and wallet/SDK support are outside this example's supported scope.

## Offline CLI

Run these commands from the repository root with the repository toolchain and prerequisites. Command names and options match the source; execution results must be recorded against the particular candidate revision being reviewed.

```sh
cargo build --locked -p mgo --features mldsa65-poc --bin mgo
./target/debug/mgo mldsa65-poc --help
./target/debug/mgo mldsa65-poc keygen --out ./mldsa65-poc.seed
```

If `CARGO_TARGET_DIR` is set, use its binary path. Key generation obtains OS randomness and creates a new, unencrypted 32-byte seed file with Unix mode `0600`; it does not overwrite an existing file. Its JSON output contains only `address` and Base64 `public_key`. Use a trusted local directory and a disposable seed. Never put the seed in a command-line argument or commit it.

Prepare `TX_BYTES` as Base64-encoded BCS **TransactionData** whose sender and gas owner equal the generated address. TransactionKind bytes, JSON, and an already signed transaction are different input formats. The local-cluster example below constructs a transaction and obtains local gas without manual encoding.

```sh
./target/debug/mgo mldsa65-poc sign \
  --key-file ./mldsa65-poc.seed \
  --tx-bytes "$TX_BYTES"

./target/debug/mgo mldsa65-poc verify \
  --tx-bytes "$TX_BYTES" \
  --signature "$SIGNATURE" \
  --author "$AUTHOR"
```

Set `SIGNATURE` and `AUTHOR` from the sign command's JSON output. `SIGNATURE` is the Base64 authenticator, including the flag and public key. Successful verification emits `valid: true` and `validation: "offline-mldsa65-poc"`. Offline success checks the signature and author; it does not check live objects, balances, gas availability, or network acceptance. These commands do not submit transactions.

Normal signing uses fresh OS randomness. Fixed signing randomness is used only in separate standard-vector tests. Seed input is exactly 32 bytes; expanded 4032-byte private-key input is not supported.

## Temporary local cluster

```sh
cargo run --locked -p mgo --features mldsa65-poc \
  --example mldsa65-local-transfer
```

The example creates a temporary four-validator cluster at experimental version 4, generates an ephemeral ML-DSA key, funds its new address using local classical test coins, and submits an ML-DSA-signed transfer. It checks loopback RPC, metrics, P2P, and authority addresses; it also checks RPC rejection of a wrong sender and a tampered signature. After a successful transfer it checks the gas coin and recipient coin owners and prints a JSON result containing the protocol version, digests, owners, serialized size, and rejection evidence. The run has a 180-second timeout. No existing wallet or public-chain endpoint is supplied to this example.

This describes the example's required checks, not a claim that every candidate build has completed them. Keep the actual command, candidate commit, exit status, and output from each validation run.

## Review and verification

The following commands are the candidate verification checklist, in addition to the CLI and local-cluster commands above. Run them with and without the experimental feature where shown. Compare environmental or baseline failures against the same commands on the recorded upstream base before attributing them to this candidate.

```sh
cargo test --locked -p mgo-protocol-config mldsa65
cargo test --locked -p mgo-protocol-config --features mldsa65-poc mldsa65
cargo test --locked -p mgo-types --features mldsa65-poc mldsa65
cargo test --locked -p mgo --lib --features mldsa65-poc mldsa65_poc
```

Review exact-length parsing, Base64/BCS round trips, wrong author, changed transaction/intent/context, invalid signatures, disabled protocol policy, and rejection by classical multisig conversion. CLI checks also cover private file permissions, no overwrite, wrong-sized seeds, and input size bounds. Verify a feature-disabled build does not expose the `mldsa65-poc` command or accept flag 7. Successful tests of an authenticator do not replace the local execution and ownership checks.

The repository includes 25 NIST ML-DSA-65 key-generation vectors, 30 external Pure signing vectors with exact expected signature bytes, and 15 external Pure verification vectors (3 valid and 12 invalid), with source hashes and a reproducible converter. Classical ED25519, Secp256k1 and Secp256r1 fixtures were generated by the untouched official authentication implementation on Rust 1.75; they check account addresses, key encodings, transaction bytes, digests and signature verification under the new dependency/toolchain combination. Their public fixed test seeds are not operational keys.

The CI entry points below reject an empty test filter. The default path checks that experimental authentication remains unavailable. The feature path also checks protocol policy, node verification policy and CLI key-file/input boundaries. U256 integration fixtures compare directly with Python integer arithmetic as well as the Move wrapper, because the compiler upgrade requires an ethnum update.

```sh
bash ci/check.sh pq-regressions
bash ci/check.sh pq-default
```

An independent offline dependency probe on Rust 1.100.1 and fips204 0.5.0 passed those 25/30/15 standard cases, RNG/context/tampering checks, malformed expanded-key rejection, and bidirectional interoperability with PQClean's clean implementation. A separate upstream ML-DSA-44 malformed-key input exercised the shared signing-attempt error bound; ML-DSA-44 and PQClean are not Mango production dependencies. The extended probe also passed with `--release`. The reference disables AVX2 and NEON; `pqcrypto-mldsa 0.1.2` is unmaintained and has an advisory for its AVX2 verifier, so this limited reference check is not a production-library recommendation.

Independent probe results do not establish that a particular full Mango build or CI mode passed. Record the actual candidate commands and results separately. These checks are not FIPS module certification or an audit of the Mango integration. See the [upgrade scope](../../docs/post-quantum/RFC-000-upgrade-scope.md) and [account migration design](../../docs/post-quantum/RFC-003-account-migration.md) for the remaining source-provenance, allocation, ecosystem and migration decisions.

### Pinned NIST sources

The public test-vector files are reproducible from the following NIST ACVP-Server commits. Select only ML-DSA-65 groups; signing and verification groups must have `signatureInterface: external` and `preHash: pure`.

| Vector file | Fixed commit | SHA-256 |
| --- | --- | --- |
| [keyGen](https://github.com/usnistgov/ACVP-Server/blob/65370b861b96efd30dfe0daae607bde26a78a5c8/gen-val/json-files/ML-DSA-keyGen-FIPS204/internalProjection.json) | `65370b861b96efd30dfe0daae607bde26a78a5c8` | `2313cda283d8e7ebd196c04a211c30fd9c471f99ae7e1af844e75683071a4043` |
| [external Pure sigGen](https://github.com/usnistgov/ACVP-Server/blob/c719d09ba78c58c8a2083f0967c23fafb2e088bc/gen-val/json-files/ML-DSA-sigGen-FIPS204/internalProjection.json) | `c719d09ba78c58c8a2083f0967c23fafb2e088bc` | `ba88872cab864233a00a440bd8702fc6592ab28c46f556d608c82e36a6b0d3b6` |
| [external Pure sigVer](https://github.com/usnistgov/ACVP-Server/blob/c719d09ba78c58c8a2083f0967c23fafb2e088bc/gen-val/json-files/ML-DSA-sigVer-FIPS204/internalProjection.json) | `c719d09ba78c58c8a2083f0967c23fafb2e088bc` | `4854f7925098fab1a5d934ad9d18c7173588257fded326749977630d5fe9173a` |

The dependency probe imports expanded private keys only from these trusted public NIST signing fixtures. The application wrapper exposes no expanded private-key import route.
