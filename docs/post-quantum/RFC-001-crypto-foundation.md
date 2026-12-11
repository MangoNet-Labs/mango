# RFC-001: Local cryptography and toolchain foundation

Status: **local foundation candidate; no network activation or production approval**.
This work implements WP01 investigation and regression coverage. The [scope and
ecosystem inventory](RFC-000-upgrade-scope.md) and [migration design](RFC-003-account-migration.md)
retain separate maintainer decisions. Actual command outcomes belong to the
candidate's acceptance record; a checklist is not a passing test result.

## Dependency and compiler decision

The original local PoC used fips204 0.4.6 on Rust 1.75. This candidate pins
fips204 **0.5.0**, disables default features, and enables only `ml-dsa-65` and
`default-rng`. It retains Pure ML-DSA-65, the seed-only application interface,
the transaction intent/context and the experimental wire format. It adds no
expanded-private-key import, mnemonic derivation, hybrid policy or new algorithm
to the normal account/keystore APIs.

The dependency's [0.5.0 changelog](https://github.com/integritychain/fips204/blob/v0.5.0/CHANGELOG.md)
records a shared 814-attempt signing bound, checks of expanded-key s1/s2 ranges,
and additional best-effort cleanup. The dependency declares Rust 1.85 as its
minimum; this repository instead selects the exact **Rust 1.100.1** release for
the toolchain and CI. No claim of testing Rust 1.85 is made. Rust 1.75 compiler
support is deliberately not retained. Compatibility of existing accounts and
serialized transactions is a separate property that must be tested.

Compiling the unmodified public baseline on the selected compiler exposed
legacy dependency incompatibilities. The matched compatibility baseline applies
the same shared dependency updates without adding PQ authentication:

| Dependency change | Reason and verification boundary |
| --- | --- |
| zeroize 1.9.2 / derive 1.5.0 | Resolve the maintained fips204 dependency contract, with one shared workspace selection rather than the CLI's old exact pin. |
| sha3 0.10.9 / keccak 0.1.6 | Resolve the library's zeroization-enabled hash dependency and leave the affected keccak advisory range. The optional keccak assembly backend remains disabled. |
| time 0.3.47 and its resolved dependencies | The original 0.3.31 fails compiler inference. Use the patched range for [RUSTSEC-2026-0009](https://rustsec.org/advisories/RUSTSEC-2026-0009.html), rather than only an earlier compiler workaround. |
| ethnum 1.5.3 | The old 1.3.2 transmute-based integer-error construction fails on the new compiler. Compare direct ethnum arithmetic and the Move U256 bridge against an independent Python reference and the old toolchain. |
| wasm-bindgen family 0.2.89 | The compiler rejects 0.2.87. Version 0.2.89 retains the existing generated workspace-hack `spans` feature; 0.2.100 does not. Native Linux compilation does not establish browser/WASM SDK release compatibility. |

The existing RPC CI also exposed ambiguous `max` imports in Diesel 2.1 on the
new compiler, reproduced with the official runtime source and matched shared
dependencies. The two indexer stores now call the same public
`diesel::dsl::max` function directly at their seven existing query sites. This
avoids the import's type/module ambiguity without changing SQL, columns,
dependency versions or lint policy. Existing RPC/GraphQL configuration and
logging regressions must run as part of this global toolchain change.

Cargo.lock is the complete resolved dependency contract, including serde,
proc-macro and time-related transitive changes. Do not attribute all of these to
the cryptographic algorithm alone. Every subsequent dependency correction must
be compared with the matched baseline and audited against the final lock.

## Reproducible execution boundaries

`rust-toolchain.toml` pins the compiler and rustfmt. `ci/Dockerfile` pins the
official Rust Bookworm base by OCI index digest. Both ARM64 and AMD64 manifests
were present when verified; actual local execution is Linux ARM64 only. System
packages come from the configured Debian repositories, so the Dockerfile is not
a fully hermetic historical package snapshot. Retain the built image identity
and actual tool/package versions with the command logs.

Run the CI modes with the checked-in lock:

```sh
docker build --tag mango-ci-toolchain ci
bash ci/check.sh pq-regressions
bash ci/check.sh pq-default
```

The last two commands require the pinned toolchain and native prerequisites;
the workflow runs them inside the built image with one Cargo job and bounded
memory. Heavy PQ CI is manual or explicitly enabled by `MANGO_PQ_NIGHTLY`; the
quick check remains the ordinary push/PR path. The filtered-test helper fails if
no tests match. Online dependency fetching and offline test execution must be
recorded separately in local acceptance evidence.

Keep three distinct baselines: the untouched official source and lock; the
official source with explicitly recorded compiler/shared-dependency changes;
and the candidate. A failure in the untouched source must not be renamed a
candidate regression, and a patched compatibility baseline must not be called
untouched upstream. Preserve failed commands before diagnosis and correction.

## Regression coverage

- The checked-in NIST corpus contains 25 keyGen, 30 external Pure sigGen and 15
  external Pure sigVer cases, pinned source hashes and a reproducible converter.
- Classical ED25519, Secp256k1 and Secp256r1 fixtures were produced by the
  original official implementation on Rust 1.75. New-toolchain tests check old
  public keys, addresses, key encodings, signatures, intent/transaction bytes and
  digests, then verify newly produced signatures. Fixed seeds are public tests.
- U256 fixtures use Python arbitrary-precision integers for 45 values, 300
  binary operations, 675 shifts and five parse-error cases. Tests call ethnum
  directly as well as Move conversion/serialization; unchanged Move arithmetic
  alone would not cover the updated ethnum package.
- Feature-on checks include exact parser boundaries, policy/cache rejection,
  classical multisig exclusion, sponsor-author separation and CLI file/input
  restrictions. Feature-off checks reject experimental flag 7 and preserve the
  normal maximum/default protocol range.
- An isolated dependency probe additionally checks malformed expanded keys,
  failing RNGs, context boundaries, independent clean-reference interoperability
  and the shared signing-attempt bound, including an optimized build. Its
  ML-DSA-44 bound fixture and PQClean reference are test-only and are not Mango
  production dependencies. Probe success does not establish integration success.

The public Move U256 `TryFrom` wrapper has a separately reproduced pre-existing
high-bit truncation issue. Its mathematical reproducer must retain the original
nonzero result; the compatibility suite does not claim that wrapper is fully
correct. VM integer casts have full-width checks in source. This finding alone
is not evidence of a chain-executable bypass. This foundation changes neither
the wrapper's production semantics nor VM arithmetic rules.

## Security and activation limits

Library cleanup remains best effort, including an optimized-frame limitation
in hash-stack scrubbing. Functional or release tests do not prove complete
erasure, constant-time behavior, side-channel resistance or FIPS certification.
The CLI's raw disposable seed is not production key storage.

Whole-lock advisory results must retain existing findings and actual nonzero
exit codes. Absence of an advisory delta is not a clean security audit or proof
that all transitive findings are unreachable. The optional unmaintained PQClean
test oracle disables AVX2/NEON; its limited clean-path result is not a production
library recommendation.

Normal protocol maximum/default support remains 3. Only explicit non-simulator
local version 4 on `Chain::Unknown` enables this feature; neither version 4 nor
flag 7 is a formal allocation. WP00 observed deployed devnet version 6, whose
source/release provenance must be reconciled before a public-network proposal.
Existing addresses, validator signatures and ecosystem clients are not upgraded
by this candidate. WP03 remains a design with planned tests, not a registry
implementation or a completed migration.
