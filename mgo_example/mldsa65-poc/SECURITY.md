# Security scope of the local ML-DSA-65 experiment

This proof of concept is for isolated local testing with disposable seeds and test coins. It is not approved for real funds, public-chain activation, or production key storage. Adding one post-quantum user-signature option does not make Mango Network as a whole quantum resistant: validator and consensus signatures, existing accounts, wallets, recovery, and operational infrastructure are outside this change.

## Dependency boundary

The foundation candidate pins `fips204 = "=0.5.0"`, with default features disabled and only ML-DSA-65 and OS randomness enabled. The crate implements final FIPS 204 ML-DSA and declares a minimum Rust version of 1.85; this repository selects the exact Rust 1.100.1 toolchain. Rust 1.75 build support is not retained. The [0.5.0 release](https://github.com/integritychain/fips204/blob/v0.5.0/CHANGELOG.md) includes security-relevant hardening over the previous 0.4.6 experiment:

- An error after 814 rejected signing attempts, instead of a potentially unbounded loop on a malformed private key.
- Rejection of expanded private keys whose s1 or s2 coefficients are outside the permitted range.
- Improved best-effort zeroization of signing randomness and secret intermediate values.

The application still constructs private keys only through `KG::keygen_from_seed` using exactly 32 bytes. Generated coefficients are in range and the private-key components are constructed consistently. No application API imports an arbitrary 4032-byte expanded private key. Expanded-key range checks do not establish consistency of all components of an arbitrary key, and do not justify exposing that import route.

The updated dependency supplies the attempt bound and additional best-effort secret cleanup; these are library changes, not a replacement cryptographic algorithm. `PrivateKey` zeroization on drop and the CLI's `Zeroizing` seed buffers still do not establish complete erasure of stack copies, moves, compiler temporaries, or internal hash state. The dependency's hash-stack scrubbing specifically targets optimized hash frames and does not cover unoptimized frames. Both functional and optimized probe tests are useful, but neither proves erasure or side-channel resistance. Do not describe this experiment as production-safe because the standard vectors pass.

Any production proposal must review the selected library and toolchain, audit the complete reachable dependency graph, and obtain cryptographic and integration review. Updating a small set of dependencies does not clear unrelated advisories in the legacy workspace. The experiment does not patch, fork, or invent a replacement for the underlying cryptographic algorithm.

## Keys and local environment

The key file is an unencrypted 32-byte raw seed, not a mnemonic or a standard Mango keystore entry. Use a newly generated disposable key. Existing classical accounts are not upgraded or address-preserved; `Keccak256(0x07 || public_key)` produces a new experimental account address.

The CLI creates key files exclusively and requests Unix mode `0600`; reads require an exactly sized regular file with no group or other access. It rejects a symbolic link during the initial check and, on Unix, compares the opened file's device and inode with that initial metadata before reading. Use a trusted local directory: these checks do not prevent an authorized process from changing the contents of the same inode, encrypt the seed, or protect it from a compromised host, backups, filesystem snapshots, or an account with access to the file. Never log or publish seeds, expanded private keys, or real wallet recovery material.

Signing uses the OS CSPRNG for per-signature randomness. Fixed randomness belongs only to reproducible standard-vector tests. The isolated dependency test's expanded-key imports use trusted public NIST fixtures; this does not authorize adding an expanded-key import path to the application.

## Signing and activation boundaries

The signature is Pure ML-DSA-65 over `Keccak256(BCS(IntentMessage<TransactionData>))` with the exact context `Mango-MLDSA65-Transaction-v0`. It is not HashML-DSA. Both the intent and the context are required; a signature under another context or intent must reject. This experiment adds no new chain identifier to the signed message and makes no new cross-chain replay-protection claim.

The binary authenticator is exactly `0x07 || signature[3309] || public_key[1952]`, totaling 5262 bytes. Exact parsing and author-address checks are required before accepting it. Flag 7 is experimental and has not been established as an upstream or ecosystem allocation.

The Cargo feature is off by default. Normal maximum and default supported protocol versions remain 3. In a non-simulator feature-enabled build, the authenticator policy is enabled only for the explicit experimental version 4 on `Chain::Unknown`; ordinary mainnet/testnet policy remains disabled. The example deliberately widens the supported range of its temporary local nodes. `Chain::Unknown` is a protocol classification, not proof of physical isolation: use only the supplied disposable local environment and independently verify its endpoints.

The read-only WP00 observation found public devnet reporting protocol 6 while this public source baseline has normal maximum 3. Deployed source and binary provenance must be reconciled with maintainers before any network proposal. Experimental version 4 is not a proposed public activation version, and flag 7 is not an approved allocation. This candidate implements no address-preserving policy registry or migration cutover.

Offline CLI verification intentionally enables the PoC verification rule to inspect a signature. Its `valid: true` result does not prove that any node or network accepts the transaction. It does not validate object ownership against live chain state, gas, transaction effects, or confirmation. The separate local example must successfully execute a transfer, reject invalid submissions for signature-related reasons, and verify the resulting coin owners.

The supported CLI flow is a single signer whose address is both sender and gas owner. Node verification retains the existing rule that a distinct gas sponsor signs separately; this is not a hybrid signature or PQ multisig. The PoC does not deliver a sponsored-transaction CLI, a public SDK release, hybrid signatures, multisig integration, wallet integration, or hardware-wallet support. Test failures in these adjacent paths must not be hidden by claiming broader compatibility.

## What verification establishes

The [README](README.md#review-and-verification) links the exact NIST vector commits and SHA-256 hashes and lists the candidate validation commands. Passing the external Pure signing vectors establishes agreement with their expected signature bytes; passing the verification vectors checks both valid and invalid cases. Bidirectional PQClean interoperability is a separate implementation check. Self-signing alone is not a standard known-answer test.

These checks do not constitute FIPS certification, a side-channel assessment, resource-abuse analysis, protocol deployment approval, or a full-chain post-quantum security assessment. Before a production design, maintainers must evaluate signature verification cost and gas charging, transaction and RPC limits, consensus bandwidth/storage, downgrade and migration behavior, historical-data compatibility, client support, key recovery, and independent security review.

Local verification evidence is kept outside the repository and should record the upstream baseline, candidate commit, exact commands, toolchain and dependency lock, exit status, and failure diagnosis. A failing candidate check must be compared against the same upstream check before assigning its cause. Documentation or the existence of a test is not evidence that the test ran successfully.
