# RFC-000: Post-quantum account authentication scope and ecosystem baseline

Status: **Draft for maintainer review. No production allocation, deployment, publication, or governance approval is made by this document.**

Prepared: 2026-12-04. Source basis: public-source baseline `257fb4a17e152cc9b13093f1f2c02770793516f4` and local single-signature PoC `0eaff256bcda74fc776925d664bdc13493019a15`. This basis is not asserted to be the source deployed on any live network.

The machine-readable inventory and release gates are in [ecosystem-compatibility.json](ecosystem-compatibility.json). WP00 prepares evidence and decisions; its maintainer-approval acceptance remains pending. WP01 can investigate maintained cryptography and a reproducible toolchain without activating a network. WP03 can develop migration policy in parallel without choosing an identity model on behalf of maintainers.

## 1. Scope requiring a decision

The account/ecosystem scope covers user transaction authentication, key management, existing-account migration, supported SDKs and wallets, RPC and data services, and operational rollout. Maintainers must confirm this scope and the supported network/client matrix.

Account ML-DSA does not replace validator BLS signatures, network Ed25519 identities, bridge committee attestations, randomness or proof systems. If a whole-chain objective is required, those are separate, explicitly assigned work packages with independent security and interoperability acceptance. No whole-chain post-quantum claim follows from the current local account PoC.

## 2. Public network observations

The following results were obtained through anonymous, read-only JSON-RPC between **2026-12-04 05:57:08 and 05:57:11 UTC**. The requested methods were `mgo_getChainIdentifier`, `mgox_getLatestMgoSystemState`, `mgo_getProtocolConfig`, `mgo_getCheckpoint` for checkpoint zero, and `rpc.discover`. No account-specific queries, signatures, keys, transaction submission, or state-changing methods were used.

| Published endpoint label | Endpoint | Chain ID | Epoch | Active protocol | Endpoint-reported supported range | Active validators | RPC API version |
| --- | --- | --- | ---: | ---: | --- | ---: | --- |
| Devnet | `https://fullnode.devnet.mangonetwork.io` | `696bf7ba` | 655 | **6** | 1..6 | 5 | 1.0.4 |
| Testnet, published SDK alias | `https://fullnode.testnet2.mangonetwork.io` | `88b02231` | 547 | 3 | 1..3 | 5 | 1.0.4 |
| Mainnet, published SDK alias | `https://mainnet.mangonet.io` | `e5e04c91` | 534 | 3 | 1..3 | 21 | 1.0.4 |
| Legacy repository testnet / published SDK `mirrortestnet` | `https://fullnode.testnet.mangonetwork.io` | unknown | unknown | unknown | unknown | unknown | unknown |

The legacy endpoint failed its first TLS request with `SSL: UNEXPECTED_EOF_WHILE_READING`; remaining methods were skipped rather than repeating the same transport failure. This observation does not establish that the network is retired. Exact deployed binary versions, build commits and per-validator versions are **unknown** for every network. `rpc.discover` reports an API version, not a binary provenance claim.

The observed genesis checkpoint digests are:

| Endpoint label | Genesis checkpoint digest |
| --- | --- |
| Devnet | `86XJ8qxQpM8oSSXiRs8uLgxeHE43CbKwVyZjY2hJdqCc` |
| Testnet | `ACaDn8ue58z3q7ujnBsDo8SPQTe1SooUH3nsNQXniW1M` |
| Mainnet | `GULjaLVeBQ9dtAj5gVe4hH2qWxamzGBuT72vsDtge6ad` |

Offline consistency checks confirm that each successful chain ID matches the first four decoded bytes of its reported genesis digest, each protocol-config response agrees with its system-state protocol version, and each active validator set's reported voting power sums to 10,000. Full parsed responses, validator voting-power/stake observations, timestamps, failures and raw-body hashes are retained in the external WP00 evidence bundle. The response files are parsed JSON representations; original HTTP bytes were not separately persisted. These checks do not independently authenticate every validator or prove its installed code.

All three successful endpoints reported `max_tx_size_bytes = 131072` and `consensus_max_transaction_size_bytes = 262144`, with base transaction cost 1000 and per-byte base cost 0. These are observed configuration values, not an approved price or resource model for ML-DSA. CPU, malformed-input limits, signed-envelope overhead, cache misses, ingress protection, storage growth and operational SLOs require separate measurement and review.

### Source/deployment mismatch is a release blocker

The public baseline's normal protocol maximum is 3; the separate [local PoC source](../../crates/mgo-protocol-config/src/lib.rs) uses local version 4. The local PoC commit has not been published; public-source links below pin the official baseline, and the matrix explicitly identifies local-only findings. **The observed devnet already runs protocol 6.** Obtain the authoritative source, system-package revisions and binary provenance for deployed versions 4 through 6 before integrating a public-network proposal. Do not deploy the old baseline to that network, downgrade its state, reuse experimental version 4, or assume an unobserved next number is available. Formal scheme flags and protocol allocations remain maintainer decisions for each affected network.

### Endpoint declarations disagree

The frozen [Rust SDK constants](https://github.com/MangoNet-Labs/mango/blob/257fb4a17e152cc9b13093f1f2c02770793516f4/crates/mgo-sdk/src/lib.rs) and [repository SDK documentation](https://github.com/MangoNet-Labs/mango/blob/257fb4a17e152cc9b13093f1f2c02770793516f4/mgo-ecology/docs/docs/references/sdk/rust-sdk.mdx) identify the legacy `fullnode.testnet` endpoint as testnet. The integrity-checked published `@mgonetwork/mango.js` **2.1.0** archive instead maps `testnet` to `fullnode.testnet2`, the old endpoint to `mirrortestnet`, and `mainnet` to `mainnet.mangonet.io`. The artifact was inspected as data; no package installation or external scripts were executed. Network aliases must be reconciled against genesis IDs, not silently substituted.

GET requests to `docs.mangonetwork.io` and `mangonetwork.io` also failed TLS in this observation window. The repository documentation remains an inspectable declaration; the failed site reads are not live documentation or availability confirmations.

## 3. Compatibility ownership and concrete delivery boundaries

The matrix contains component IDs C01-C22, source locations, work classification, deliverables and interoperability checks. No component is marked production-compatible merely because source or package metadata was found.

| Component group | Present boundary | Required delivery and acceptance |
| --- | --- | --- |
| Core authenticator, protocol, validators | Core Rust repository | Approved format/policy and per-epoch activation; historical replay, cache/policy, mixed-node and package-voting tests. |
| Rust SDK, CLI and keystore | Core Rust repository | Supported signer and protected key/backup/derivation interfaces; legacy restore and cross-language signing vectors. Disposable PoC seed files are not a production keystore. |
| JSON-RPC/OpenRPC and GraphQL | Core Rust repository | Compatible independent service builds, capability/error contracts and bounded input; identical digest/effects through both transports. A raw Base64 field does not itself establish support. |
| Indexer, analytics, ingestion, REST and archive | Core Rust repository | Compatible readers deployed before activation; checkpoint ingestion, backfill, restore and raw-byte round trips across the upgrade. Add SQL migrations only where the approved data model requires them. |
| Rosetta | Core Rust repository plus custody consumers | Extend its currently classical construction flow only with an agreed algorithm representation; validate derive, payloads, combine, parse, hash and submit with the actual custody signer. |
| Faucet | Core Rust repository | Verify funding and spending from new addresses and retry/WAL behavior. Replacing its classical operator signer is a separate requirement, not necessary merely to fund a PQ recipient. |
| Move framework, natives and application contracts | Core Rust repository | Verify new or preserved identities, ownership, capabilities and staking. Add an ML-DSA Move native and cost schedule only if contract-level verification is approved; ordinary address-based contracts do not all require rewrites. |
| Rust bridge / Axelar prototype / counterpart contracts | Mixed Rust/prototype code, ABI artifacts and external operators | Obtain authoritative contracts and deployed addresses; distinguish transaction authentication from committee attestation. Test both-chain deposits, withdrawals, event binding, replay prevention and recovery. |
| CI, releases and operator deployment | Repository CI plus external release/operations authority | Reproducible feature/platform/service/upgrade matrices, provenance and named approvals. Existing quick/RPC CI and local PoC checks are not a public-network deployment pipeline. |
| TS SDK and wallet packages | Separate npm artifacts; authoritative source repositories unknown | Locate version-controlled source, publishing owners and supported browser/Node/WASM APIs; share canonical vectors and validate real wallet/dapp transactions. |
| Official browser/mobile wallets | Source and named release owners unknown | Obtain actual wallet sources and distribution authority; implement and review create/restore/confirm/sign/submit and migration UX. Missing `apps/wallet` links do not locate an implementation. |
| Explorer | Repository links the external `mgoscan.com` service; source/operator unknown | Obtain source and operator/release ownership; verify indexing, identity, raw signatures, history and transaction/account displays. The website frontend is not explorer source. |
| Ledger/hardware, HSM/KMS and exchange custody | External vendor/operator systems | Establish actual device/firmware/signer support, source and release approval. Validate signing on the actual device/backend and exchange deposit/withdrawal/recovery workflows. |
| Go, Java and Dart SDKs | Separate official-organization repositories | Assign maintainers and release authority; implement and validate the approved signer/BCS/RPC contract against Rust vectors and each supported runtime. |
| cross/swap/example consumers and documentation | Core repository applications consuming external packages | Upgrade to approved SDK/wallet releases, resolve missing workspace-package references, reconcile endpoint aliases, and test the complete user flow. Consumers are not SDK or wallet implementations. |

The frozen bridge test helper references missing `examples/move/bridge` source. Locate the authoritative compatible contract/fixture before claiming a complete bridge suite; do not replace it with an unrelated prototype, add an ignore, or use mock success as chain interoperability evidence.

### Observed package and repository provenance

Read-only npm metadata observed on 2026-12-04 identifies `@mgonetwork/mango.js` 2.1.0, `wallet-standard` 2.0.0, `dapp-kit` 2.0.2, `wallet-kit` 2.0.3, and `ledgerjs-hw-app-mgo` 1.0.0. All report public maintainer handle `mgonetwork`; none of these metadata records established an authoritative source repository or named release approver. A package's presence, public maintainer handle or Ledger API description is not evidence of ML-DSA compatibility, firmware support, permission to publish, or maintainer approval.

The [Go SDK](https://github.com/MangoNet-Labs/mgo-go-sdk), [Java SDK](https://github.com/MangoNet-Labs/mgo-java-sdk), and [Dart SDK](https://github.com/MangoNet-Labs/mgo-dart-sdk) have separate public repositories under MangoNet-Labs. Java and Dart READMEs state organizational maintenance; named signoff owners and release permissions remain unknown. The documented Java Maven coordinates and Dart package version were not independently verified against their package registries. Current deployments of SDKs, wallets, explorers, custody systems and relayers were not measured.

## 4. Decisions maintainers must make

| Decision | Required resolution | Present status |
| --- | --- | --- |
| D01: Security scope | Confirm account/ecosystem and separately assign any whole-chain work. | Pending |
| D02: Formal wire format and flag | Allocate the algorithm discriminator and approve canonical bytes, intent/context, address and chain/genesis domain rules. Local `0x07` is experimental. | Pending |
| D03: Network protocol and source mapping | Reconcile live devnet 6 with authoritative source; allocate per-network versions and system-package sets. Local 4 is not an allocation. | Pending |
| D04: Existing-account migration/recovery | Choose asset migration or reviewed address-preserving policy; define possession, rotation, revocation, recovery, nonce/domain and historical lookup. WP03 is design, not a selected model. | Pending |
| D05: Governance and release owners | Name protocol/operator/package approvers and agree stake, package, activation and recovery requirements. | Pending |
| D06: Supported clients and service objectives | Approve network/client/platform combinations, measured resource/gas policy, SLOs, compatibility windows and classical retirement rules. | Pending |

Existing zkLogin JWK state is not assumed to be a general-purpose authentication alias registry. A new algorithm or reused mnemonic does not automatically preserve an existing address, non-transferable permission or capability. Recovery cannot rely solely on a classical key after that key is considered compromised. Migration after compromise, sponsored transactions, multisig and hybrid AND/OR policies require explicit, separately tested semantics.

The frozen source's upgrade-selection code uses stake-weighted capabilities, matching nonempty system-package sets, a quorum threshold and a safety buffer. It does not establish the current operator/governance authorization process. A node-count majority, this RFC, public repository access, or npm metadata cannot substitute for the actual approval and release authorities.

## 5. Staged work and release gates

1. **Foundation:** reconcile deployed-source provenance; complete WP01 cryptography/toolchain investigation and review; specify formal bytes and decisions; continue WP03 policy design in isolated local worktrees. No public activation is implied.
2. **Reproducible local integration:** validate maintained dependencies, canonical cross-language vectors, historical formats, invalid-input costs, complete service readers/writers, production key interfaces and a multi-process network. The earlier loopback TestCluster PoC is useful evidence for its exact revision, not this entire gate.
3. **Operator-owned development network:** only after its source/version mapping, formal allocations, operator approvals and minimal compatible CLI/SDK/faucet/service set are established. Use disposable identities according to the approved migration policy and measure resource/SLO behavior.
4. **Public testnet:** exercise real supported wallets, SDKs, explorer, custody and both-chain bridge flows, policy transitions, recovery and mixed-version scenarios; publish a versioned compatibility matrix through the responsible maintainers.
5. **Mainnet proposal and execution:** require independent security review, measured capacity/gas policy, approved migration/recovery, sufficient compatible stake/system packages, named ecosystem signoffs and release/operations authorization. Activation timing is not assigned here.

For each gate, retain the exact source/lock/toolchain/artifact hashes, commands, outcomes, baseline comparisons, observed network IDs and named signoff. Recovery must preserve the approved authentication semantics and historical replay; a simplistic binary downgrade after activation is not assumed safe.

## 6. Evidence and unresolved inputs

WP00 retains the original observation files and failures outside the repository. It performed no builds, dependency or lockfile changes, account-specific RPC queries, key handling, transactions, deployments, pushes, PRs, issues or outbound maintainer messages. No Perplexity retry was made.

Outstanding inputs are exact live binary/source manifests (especially devnet 4..6), per-validator versions/capabilities, named governance and release owners, actual installed ecosystem versions, authoritative TS/wallet/explorer/hardware/custody sources, counterpart-chain contract/operator manifests, production SLOs and an approved migration/recovery model. These remain **unknown** or **pending** in the matrix. Completing the local inventory does not close these external approval gates.

Primary sources: [frozen protocol configuration](https://github.com/MangoNet-Labs/mango/blob/257fb4a17e152cc9b13093f1f2c02770793516f4/crates/mgo-protocol-config/src/lib.rs), [upgrade-selection source](https://github.com/MangoNet-Labs/mango/blob/257fb4a17e152cc9b13093f1f2c02770793516f4/crates/mgo-core/src/authority.rs), [npm SDK metadata](https://registry.npmjs.org/@mgonetwork%2Fmango.js/latest), [published SDK artifact](https://registry.npmjs.org/@mgonetwork/mango.js/-/mango.js-2.1.0.tgz), [official public repositories](https://github.com/orgs/MangoNet-Labs/repositories), and the dated JSON-RPC records identified in the matrix. Registry `latest` tags and default branches are mutable; the external evidence bundle pins observed versions, content hashes and README blob IDs.
