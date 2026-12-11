# RFC 002. ML-DSA-65 transaction authentication

**Status: draft for local review.** The executable specification includes a
fixture generator and an independent verifier. The opt-in
[standalone node rehearsal](WP10-local-node-rehearsal.md) exercises the same
signing profile with a separate local runtime discriminator. Formal wire and
protocol allocations require the deployed source and owner decisions in
[RFC 000](RFC-000-upgrade-scope.md).

## Initial scope

This profile covers one ML-DSA-65 key-derived account sending a user
programmable transaction and paying its own gas. The sender, gas owner and
derived address must be equal, with exactly one authenticator. A reader must
reject a different signer set, a sponsored transaction or a system transaction
as outside this profile. Existing sponsorship rules still apply to existing
schemes. A future PQ-sponsored profile must derive roles from the transaction,
bind each signer to the complete transaction and check the full set of
required addresses. List position alone cannot establish a role.

Wallet derivation and storage, multisig, zkLogin, hybrid policies, validator
keys and contract verification are separate decisions. The key-derived address
does not give authority over an older address. See [RFC 003](RFC-003-account-migration.md).

## Bytes and keys

Use [FIPS 204](https://csrc.nist.gov/pubs/fips/204/final) Pure ML-DSA-65,
including its signature encoding and verification rules. Public keys and
signatures are 1952 and 3309 bytes respectively. Use the raw FIPS 204 encodings
in Mango. Fixtures may use fixed public seeds and fixed signing randomness.
Operational signing uses reviewed key storage and approved fresh randomness.
The initial key API derives keys from 32-byte seeds in the signer. It does not
offer arbitrary expanded private-key import or silently treat a mnemonic as a seed.

All literals in quotation marks are ASCII without implicit terminators. The
address separator below is one explicit zero byte. Let `||` denote concatenation.

```text
address = Keccak256("Mango-Account-MLDSA65-Address-v1" || 0x00 || public_key)

intent  = BCS(IntentMessage(Intent::mgo_transaction(), TransactionData::V1))
message = 0x01 || genesis_digest[32] || 0x00 || u32_le(len(intent)) || intent
context = "Mango-Account-MLDSA65-Transaction-v1"
sig     = PureMLDSA65.Sign(private_key, message, context)
```

The 32-byte address is the Keccak-256 output in digest order. The address
domain is independent of the transport discriminator and genesis. The same
key has the same draft address on different chains. Signatures are chain
specific under the next section's identity assumptions. The tagged address
uses a new preimage namespace. It does not preserve the address from the
earlier local PoC, which hashed its scheme byte and raw key.

The only defined profile version is `0x01`. The role byte `0x00`
means that the same author is both sender and gas owner. It is implicit in the
profile and derived from the transaction during verification. `u32_le` is
an unsigned four-byte little-endian byte count. The intent itself starts with
the three Mango intent bytes `00 00 00` and continues with the complete,
canonical BCS `TransactionData`. V1 has BCS variant index 0. The message has
38 bytes of framing before the intent. The root transaction data binds the
commands, addresses, gas refs, price, budget and expiration. Verify canonical
decoding with full consumption. Reject an incorrect length or profile.

The signer passes the complete framed message to the Pure operation. There is
no application-level digest step in this draft. Compare different profiles
explicitly during cryptographic review. The existing local flag-7/v0 experiment
passes a Keccak digest to a Pure operation using a different context. Its
signatures must not be reinterpreted as this profile or retried when verification
fails. Do not select an algorithm from an address or from a failed verification.

## Trusted network and protocol inputs

`genesis_digest` is the complete raw 32-byte checkpoint-zero digest in digest
order. Nodes use the identity already derived from their validated genesis
configuration. SDKs and wallets select the expected full digest from trusted
configuration before signing. A checkpoint-zero lookup provides a consistency
check when compared to that expectation. A single unauthenticated reply cannot
establish a network's identity or attest its current state. Neither URL aliases,
the chain classification enum nor the four-byte `mgo_getChainIdentifier`
response select the signing domain. Identical-genesis clones share the domain.
Distinguishing them would require a separate consensus-anchored identity
decision. A new genesis changes the signing domain.

Submission uses the actual admission epoch's reviewed protocol policy and the
node's full genesis. Parsing does not grant permission to admit. Check policy
before entering any signature or certificate cache paths. If a cache can span
verification contexts, bind entries to the full genesis, profile, expected
author and authenticated envelope. Also bind any cached *authorization* to
its policy context. Verified checkpoint import retains its existing certified
trust boundary. When individually re-verifying historical signatures, select
the profile and policy from trusted historical chain and epoch/checkpoint
context. Missing context must fail verification. Current feature settings
cannot supply historical context.

## Authenticator container

```text
raw = discriminator[1] || 0x01 || signature[3309] || public_key[1952]
```

The discriminator selects the algorithm family. The version selects the exact
profile. Refuse unknown pairs. The illustrative fixture uses `0xff` only in the
test programs. It is not allocated by this RFC, and the Mango runtime rejects
the draft fixture bytes. The standalone rehearsal uses the separate local
discriminator `0xf1`. Review authoritative deployed
sources and all occupied tags before choosing an official discriminator or
protocol version. Assign exactly one canonical discriminator for this profile.
Do not accept aliases for the same profile, since the discriminator is outside
the signed message and aliases would change the signed-data bytes for the same
proof. Keep `0xff` confined to fixtures and keep the algorithm and address
contract stable when assigning the discriminator. Change the profile version and signing context if the signing
contract changes semantically. Revisit the address version separately if the
address contract changes.

| Layer | Exact representation with this draft |
| --- | --- |
| Raw authenticator | 5263 bytes beginning with the discriminator and `01` |
| BCS GenericSignature byte-vector representation | Canonical ULEB128 length `8f29` and all 5263 raw bytes, 5265 bytes total |
| JSON signature | One standard RFC 4648 Base64 string of the raw authenticator, 7020 characters with two terminal `=` characters |
| JSON-RPC transaction submission | Base64 of canonical BCS TransactionData in the transaction field, plus one raw-authenticator Base64 string in the existing signatures list |

Check the exact Base64 length before decoding for this profile. Require the
standard alphabet, canonical padding and pad bits, and no whitespace. Require
exact raw length with no trailing bytes. In BCS require the canonical length
and full consumption of the enclosing message. The BCS byte-vector prefix
never goes inside the RPC signature string. Retain existing classical parsing
rules, including their transport semantics. Distinguish malformed and
unsupported items in local diagnostics without logging key material.

Before dispatching cryptographic work, enforce bounded transport request size,
signature count and per-item size. Enforce the active protocol's complete
serialized signed transaction size independently, after canonical
deserialization. The fixed authenticator size alone cannot establish the gas,
CPU, or ingress budget. The current source provides a 128 KiB signed
transaction limit. Any change and the exact bounded ingress policy require
measurement and maintainer approval.

## Compatibility decision

The existing transaction digest stays
`Keccak256("TransactionData::" || BCS(TransactionData))`. The signed-data
digest continues to hash canonical signed data as defined by Mango. Neither
digest is the draft signature input. Clients must scope transaction IDs by
network. The existing classical flags and all historical encodings keep their
current semantics. The v0 local experiment is separate.

Older typed Rust SDKs and CLI clients can reject an entire read or write that
includes an unknown `GenericSignature`. Displaying opaque Base64 in a client
that supports opaque fields is acceptable. Silent omission and verification
fallback are not. Update checkpoint readers, archival/replay software,
indexers, GraphQL and SDK read paths before the first canonical checkpoint
contains a supported PQ transaction. An indexer writing opaque BCS successfully
does not establish that it can decode that same row on read. Rosetta payload
and combine support need their own validation. Gate signing behind a
recognized capability for the intended trusted chain, with no automatic
downgrade on unknown tags, metadata or policy.

## Reproduction

The [public fixture](wp02/transaction-v1.json) uses two synthetic identities
with identical four-byte prefixes, and a transfer fixture with no live objects
or spendable value. The Rust generator uses Mango's own transaction builder
and BCS codec. The [Python verifier](wp02/verify_vectors.py) encodes this specific
transaction independently and checks ML-DSA-65 and Keccak-256 using OpenSSL.
The [JavaScript verifier](wp02/verify_vectors_node.mjs) independently encodes the
fixture using Node buffers and delegates cryptographic verification to the same
OpenSSL CLI. These programs provide interoperability evidence for the review profile.
The algorithms and byte offsets remain pinned by the fixture. The Rust example
takes typed transaction data. Full ingress parsing, request limits, and active
protocol policy require separate integration validation.

```sh
cargo run --locked -p mgo-types --features mldsa65-poc \
  --example wp02_wire_vectors > /tmp/mango-wp02-transaction.json
cmp /tmp/mango-wp02-transaction.json docs/post-quantum/wp02/transaction-v1.json
python3 docs/post-quantum/wp02/verify_vectors.py docs/post-quantum/wp02/transaction-v1.json
node docs/post-quantum/wp02/verify_vectors_node.mjs
```

Both verifiers were tested with OpenSSL 4.1.0. They require ML-DSA-65
context-string parameters, KECCAK-256, and recognizable verification results.
Their SPKI wrapper uses the public-key OID and DER
encoding in [RFC 9881](https://www.rfc-editor.org/rfc/rfc9881.html). Only the
verification adapter uses DER. The Mango vector and wire use raw bytes. See
[OpenSSL ML-DSA documentation](https://docs.openssl.org/3.6/man7/EVP_SIGNATURE-ML-DSA/).

Before code promotion, require the approved profile and allocation, explicit
protocol gates, historical verification and mixed-version checkpoint tests,
real SDK/wallet signing, service read/write integration and transport/gas
limits validated under load. Obtain named owners for deployment provenance,
format and derivation, migration/recovery, and an independent cryptographic
review. The local profile by itself authorizes no network activation.

## Source anchors

- `shared-crypto/src/intent.rs` defines the three BCS transaction intent bytes.
- `mgo-types/src/{crypto,digests,signature,transaction}.rs` define Keccak,
  full and displayed chain identity, authenticators and transaction semantics.
- `mgo-core/src/signature_verifier.rs` owns authentication and cache paths.
- `mgo-json-rpc/src/{read_api,transaction_execution_api}.rs` define the
  short chain ID response and split RPC inputs.
- `mgo-json-rpc-types/src/mgo_transaction.rs`, GraphQL transaction block and
  indexer store types define typed reads that encounter unknown authenticators.
