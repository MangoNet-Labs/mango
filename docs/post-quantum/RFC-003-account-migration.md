# RFC-003: Existing-account migration and authentication policy

Status: **design draft; no registry implementation or network activation approved**.
Source basis: local PoC commit `0eaff256bcda74fc776925d664bdc13493019a15` and
`ROLLOUT_BACKLOG.json` WP03. The [migration test matrix](migration-test-matrix.json)
contains 42 planned cases for the full design. The
[local MGO migration preview](WP03-local-mgo-migration.md) provides a focused
integration test for a single native coin transfer, receipt reconciliation,
and spending from the restored destination.

## Decision and scope

Recommend **new-address asset migration first**. It uses the new-account
transaction path without introducing mutable L1 authorization state. It preserves
only assets and permissions that can actually be transferred or reassigned; it
does not preserve the old address or every application relationship.

If preserving the existing address is a product requirement, treat the
**stable-address L1 authentication registry** below as a separate protocol
project. An RPC alias, wallet lookup, public-key substitution, or change to an
address comparison cannot implement it safely. Maintainers must approve its
ordering, authorization, recovery, resource and historical-state rules before
implementation. The existing zkLogin JWK object is not this registry.

Both routes assume a maintained, reviewed signature implementation and formal
WP02 signing/format decisions. They do not upgrade consensus, TLS, bridge
attestations or contracts that verify classical signatures themselves.

The CLI/SDK work follows [RFC 002](RFC-002-transaction-authenticator.md) and
targets signing for a newly derived, self-funded PQ address. It supplies tools
for the recipient of an eventual migration. The [WP10 rehearsal](WP10-local-node-rehearsal.md)
exercised node and database compatibility and the ability to read historical
transactions after upgrade. Reopening a copy of a node database preserves
recorded address ownership. Account migration requires separate source
authorization and verification of resulting ownership or an approved on-chain
policy that changes authentication for the existing address.

WP00 reports a deployed development-network protocol version 6 while this public
source has formal `MAX = 3`. This unreconciled deployment/source lineage is an
external-owner blocker. Flags `0x07` and `0xf1` and protocol versions 4 and 5
were used in local experiments. Owners must reconcile the deployed code, full
genesis, protocol history and release authority before assigning a registry
format or activation version.

## Two independent identity questions

A mnemonic determines secret material only through a specified, versioned
entropy/KDF/derivation procedure. Reusing a mnemonic does not make the new
algorithm's public key hash equal the old address. Address preservation requires
an authorization indirection or a different explicitly approved account model.
It is independent of mnemonic compatibility. This RFC defines neither a new
mnemonic derivation standard nor a promise that an old mnemonic can be reused.

A valid classical signature cannot distinguish the original owner from an
attacker once that signing authority is compromised, including a future quantum
break. New-key possession proof shows control of the destination key, not
historical ownership. First enrollment or asset movement must occur before such
compromise, or use an independently authenticated authority established earlier.
Delay, public announcements, a second signature from an attacker-chosen PQ key,
and calling a compromised classical key a recovery key do not solve this problem.

## Option A: move to a new PQ address

### First release scope and workflow

Start on a disposable network using an existing classical single-key source,
a new single-key PQ destination, and self-funded transfers of a coin and an
ordinary address-owned object whose type permits direct transfer. Use the
source's existing transaction authorization and supported SDK/CLI entry points.
Leave sponsored/HSM/threshold flows, generic sweeping of application assets and
any change to account authentication policy outside this first release.

1. Create and back up a supported PQ account. Verify destination-key possession
   using a wallet challenge bound to the full network identity and destination.
   Restore a fresh client from the approved backup and require it to reproduce
   the same destination and prove possession before preparing source transfers.
   The challenge uses an approved wallet domain distinct from transaction
   signing. Existing on-chain transfer authorization stays with the source.
2. Inventory address-owned objects, coins, staking/locked positions, package and
   application capabilities, address-based roles, allowances and pending actions.
   Classify each as transferable, application-reassignable, or unsupported.
   Keep an explicit list of the items and roles that will still need the old
   authority. App-specific reassignment needs confirmed support from that app.
3. Preview exact object IDs/versions, destination, fees and residual permissions.
   Bind the preview to the full genesis. Obtain ordinary source-account
   authorization for each transaction and retain sufficient source gas until the
   plan is complete. Fund the destination for its independent PQ spend check.
   In a future sponsored flow, the sponsor may pay fees and the source must
   still authorize the exact transaction and destination.
4. Record transaction digests and confirm finalized effects and owners. If the
   outcome is unknown after a timeout, query the original digest and current
   object state before resuming. Keep unresolved items pending and never sign a
   replacement automatically. A competing spend, changed owner/version, fee or
   destination requires a refreshed preview and explicit source authorization.
   Transactions finalize individually. Keep a receipt per item so a partial
   sweep can resume without reprocessing completed items. Verify a spend from
   the restored destination.
5. Revoke or reassign application permissions where supported. Explain that
   remaining assets/roles at the old address remain exposed to its old authority.

No ownership rewrite, forced transfer, bypass of Move type restrictions, or
recovery of already stolen assets is implied. `ObjectOwner` is not an account
alias. Immutable/shared objects and non-transferable capabilities need their own
application-specific treatment. A new address changes `TxContext.sender` and
address-based lookups; contracts and counterpart services must explicitly accept
that change. Do not claim the old address is quantum-protected after a partial
asset sweep.

### New-address acceptance

Run MIG-001 through MIG-004 and review the ownership assumptions in MIG-007.
Record the exact client, node, rule set and full genesis. Use controlled
fixtures to check a successful coin/object transfer, unsupported items and
remaining roles, a conflicting source spend, interrupted/resumed partial
progress, destination substitution, and recovery from a supported backup.
Capture public source/destination addresses, transaction and checkpoint
digests, observed owners, and explicit completion or residual status per item.
Exclude key material, recovery material and passphrases from evidence.
Recovery of the PQ backup controls the destination. Lost, compromised or
unavailable source authorization remains subject to the source account's
existing recovery rules.

## Option B: stable-address L1 registry

### Account identity and authoritative state

The account remains the original `MgoAddress`. Successful registry authentication
must produce that original address as transaction sender or gas owner. Objects
remain `Owner::AddressOwner(original_address)`; no global object rewrite occurs.

A proposed canonical per-account record contains:

- Original account address, immutable registry identity, schema version and a
  permanently retained `legacy_disabled` tombstone/high-water mark.
- Monotonically increasing policy version, operation nonce and policy hash.
- State, active algorithm/public-key policy, pending operation commitment and
  epoch bounds, and an independently precommitted recovery policy if selected.

Use bounded per-account records or another reviewed sharding design; one mutable
global object for every transaction is not an assumed throughput solution. The
canonical lookup must prevent alternate/deleted records from making a registered
account appear unregistered. Missing, unavailable, corrupt, unsupported or stale
registry state must fail closed. An authenticated absence proof, where used, is
specific to the canonical state version; a cached miss is not permanent absence.

Initial enrollment is limited to explicitly supported classical single-key
accounts whose full existing authorization verifies and whose public key derives
the claimed original address. Reserved/system addresses, object IDs, MultiSig,
legacy MultiSig and zkLogin identities are excluded until separately specified.
A new PQ key proves possession of the exact proposed policy. Enrollment atomically
sets `legacy_disabled = true`; it never creates an additional classical OR path.

### Consensus ordering is a release blocker

Mutable authorization introduces a time-of-check/time-of-use problem. A validator
may verify or cache a transaction before rotation/revocation, yet the transaction
may be ordered after the policy change. Clearing caches at epoch boundaries does
not solve a same-epoch race, an already issued certificate, or a stale RPC read.

The recommended design requirement is a **consensus-ordered per-account policy
dependency**: every affected transaction commits to the account's policy
identity/version/hash, and authorization is checked against the policy version
assigned at its canonical ordered execution point. Policy updates are ordered
writes against that same dependency. A stale-policy transaction ordered after a
cutover rejects; a transaction validly ordered before it follows the previous
policy. Define this boundary for both sender and sponsor, certificates, fast
paths, checkpoint execution and recovery. Changing owned-object transactions to
participate in this ordering is a material scheduling/latency change that must be
specified and measured, not hidden in a signature-verifier helper.

The exact implicit-input/locking mechanism is **unresolved and blocks registry
implementation approval**. Admission can perform bounded syntax/crypto checks,
but cannot turn a mutable-state result into an indefinitely valid
`VerifiedTransaction`. Execution must enforce the ordered policy condition even
when cryptography or certificate verification hit a cache. An alternative
immutable epoch-snapshot design would require a separate proposal with explicit
revocation latency and in-flight-certificate rules; it is not silently equivalent
to this design.

### Proposed state machine

All transitions below are consensus-ordered compare-and-set operations. Every
committed control transition advances the policy version and consumes its
operation nonce; neither counter wraps or resets. Pending requests commit to the
complete payload and initiating authority. Anyone may relay an already authorized
finalization, but cannot alter its target or schedule.

| State / operation | Required authority | Result and cutover |
| --- | --- | --- |
| `Unregistered / Bind` | Existing supported classical account authority plus proposed PQ key PoP | Atomically enter `PQActive`, set the permanent legacy-disabled marker; no classical authorization after the ordered cutover. |
| `PQActive / BeginRotation` | Current active PQ policy plus replacement-key PoP | Enter `RotationPending`; current PQ policy remains active until a valid finalization; classical authority remains disabled. |
| `RotationPending / FinalizeRotation` | Stored authorized request, ready epoch and unexpired commitment | Install replacement PQ policy; invalidate the previous active policy at the ordered cutover. |
| `RotationPending / CancelRotation` | Current active PQ policy | Return to `PQActive` with a new version/nonce; never restore classical authority. |
| `PQActive or RotationPending / Freeze` | Current PQ policy or an explicitly precommitted recovery threshold | Enter `Frozen`; ordinary spending rejects. Cancellation/override of pending rotation is deterministic and versioned. |
| `PQActive, RotationPending or Frozen / BeginRecovery` | Precommitted independent recovery policy plus replacement-key PoP | Enter frozen `RecoveryPending`, supersede pending rotation, consume nonce, and start the minimum recovery delay. |
| `RecoveryPending / FinalizeRecovery` | Stored threshold authorization, ready epoch and unexpired commitment | Install replacement PQ policy and return to `PQActive`; legacy remains disabled. |
| `RecoveryPending / CancelRecovery` | The precommitted recovery threshold | Return to `Frozen`; the potentially compromised active or classical key cannot veto recovery through a hidden fallback. |
| `PQActive / RevokeLastActiveKey` | Current PQ policy or precommitted recovery threshold | Enter `Frozen`; recovery is possible only under the existing recovery policy. Without one, loss may be permanent. |
| Any registered state / delete, unbind, unsupported downgrade | No ordinary authority permits this | Reject; retain tombstone/history. No transition returns to `Unregistered`. |

Pending rotation expiry permits only an explicit ordered expiry/cancellation
transition that keeps the current PQ policy. Expired recovery remains frozen;
it does not unlock old keys. A fresh recovery request needs the precommitted
threshold and a fresh nonce. Changes to recovery membership/threshold require a
separately authorized, delayed control operation with new-member PoPs and no
ability to reduce the promised security level through classical-only recovery.
Those governance choices and delays need owner approval before implementation.

An active-key veto of recovery is not a default: it could let the compromised
key block recovery forever. If an owner chooses another cancellation policy,
its availability and takeover tradeoffs must be explicit. There is no implicit
administrator, identity-provider, mnemonic, old-key or sponsor override.

### Canonical operations and signatures

Define versioned bounded BCS messages; the following is a field checklist, not
allocated wire discriminants or executable Rust:

```
AuthOperationV1 {
  operation_domain, encoding_version,
  full_genesis_checkpoint_digest[32], registry_identity,
  original_account, expected_policy_version, expected_policy_hash,
  operation_nonce, not_before_epoch, expires_at_epoch_exclusive,
  operation_kind,
  complete_new_policy_or_pending_request_commitment
}
```

The policy payload includes algorithm IDs, complete key/threshold membership,
recovery policy and delay changes; an unsigned display label is not authorization.
All lengths/counts and arithmetic are bounded before expensive verification.
Unknown versions/algorithms, duplicate members, invalid thresholds, counter
overflow, invalid epoch ranges and excessive validity windows reject.

Use distinct approved intent/context roles for legacy enrollment authority,
current-policy control authority, new-key PoP, recovery authority and ordinary
spending. Each proof signs the complete canonical operation and its role; the
proof array itself is excluded from that canonical payload to avoid circular
signing. A key registration PoP must not be reusable for another account, key,
operation, recovery policy, registry or network. Approvals over JSON, a bare
public key, or an off-chain alias are insufficient.

Use the full 32-byte `ChainIdentifier::as_bytes()` / genesis checkpoint digest,
not `Chain::Unknown`, a network name, or the four-byte `Display` form returned in
short identifiers. A reset with a different genesis invalidates old operations.
Two deployments cloned from the same genesis share that domain unless a distinct
consensus-anchored deployment domain is formally added; a local environment
variable cannot create one. Hash/prehash strength and contexts remain WP02
review decisions, not inherited production approval from the PoC.

Authorization validity is determined using the canonical execution epoch:
`not_before_epoch <= execution_epoch < expires_at_epoch_exclusive`. Recovery
readiness is calculated from committed state and the approved minimum delay,
not a relayer's wall clock. Every controlled action binds the exact expected
version/hash and nonce. Two conflicting operations at the same predecessor have
at most one successful state transition. Copying an authorized request may relay
that exact request but cannot substitute a destination or take over the account.
A distinct transaction replaying a consumed control operation cannot apply it
again. Normal transaction digest/object-version replay rules remain necessary.

A proposed registry spending authenticator must also sign the complete transaction
intent, full network/registry domain, original account, policy reference and
expiry. This needs a formally allocated authenticator format distinct from a
client's claim that the existing self-derived PQ authenticator has another author.

### Cache, epoch, history and restore rules

Separate cacheable cryptographic truth from mutable authorization. A crypto cache
may key by algorithm, key, signature and complete signed-message digest; it must
not grant account authority. Policy-dependent authorization checks occur before
any signed-data/certificate success shortcut and again at the ordered cutover.
Policy caches include chain/registry identity, canonical state version, account,
policy version/hash and relevant epoch. Rotation, revocation, recovery, restart,
reconfiguration and registry-absence changes cannot retain old authorization.

Checkpoints/state sync, persisted certificates, snapshots, pruning and replay
must preserve the record/tombstone and the policy state applicable to the
historical ordered point. Historical transactions use that historical policy,
not today's key or a globally disabled runtime gate. Replaying the same history
must yield identical effects and state. Legacy authorization before initial
binding remains historically verifiable; it does not authorize new transactions
after binding. A current classic signature that was cached before binding cannot
spend afterward through a cache hit.

### Move, sponsorship and other authentication modes

For the registry route, `TxContext.sender`, address-owned object checks,
address-keyed application state and capabilities continue to use the original
account address. The derived address of the PQ key is not substituted into Move.
This preserves address identity, not every contract's authentication semantics:
contracts accepting their own classical permits/signatures, external bridges,
allowances and object-owned capabilities need separate audits and migration.

Sender and gas owner are independently authorized accounts. Each registered
required signer needs its own current policy reference and valid proof covering
the same complete transaction. A sponsor cannot bind, rotate or recover another
account. Missing/wrong/extra signatures, swapped policy references and an old
sponsor policy reject. A shared sender/gas-owner identity must not create a
second conflicting policy evaluation. Public relaying of a fully authorized
control operation grants no account rights.

MultiSig, legacy MultiSig, zkLogin and PQ threshold/hybrid policies are not
silently converted. Initial enrollment rejects these origins until their full
threshold, identity, expiration, recovery and quantum-security assumptions are
specified. Existing JWK state does not establish an address-to-key alias.

### Activation, suspension and repair

Distribute compatible decoders and historical readers before activation. Network
owners must approve formal allocations, capability advertisement, stakeholder
readiness and the epoch transition. A PR merge or node `MAX` change is not that
approval, particularly while deployed protocol lineage is unreconciled.
Registry activation requires a formally allocated new protocol version that old
binaries reject. Enabling it by an alias/runtime toggle within an unchanged
historical protocol version is not an approved compatibility strategy.

The first accepted registry binding creates a lasting historical compatibility
obligation. Suspension may restrict new enrollments or new ordinary submissions
under an explicitly specified policy. It must not skip existing registry lookups,
erase tombstones, revive classical authorization, or make historical sync/replay
use the suspended current policy. Unsupported old binaries must fail closed or
stop; installing them or reverting a database is not a general rollback.

Prepare a PQ-compatible forward repair and restore procedure. Any emergency
restriction that freezes existing users' spending needs an explicit governance,
communication and recovery plan. Re-enabling only classical authentication to
restore availability would defeat the migration and is prohibited by this design.

## Reviewable security invariants

- **I01 Ownership bootstrap:** enrollment requires valid prior account authority
  and exact new-policy PoP under the full domain; neither proves original
  ownership after the old authority is compromised.
- **I02 Permanent cutoff:** after binding, no classic fallback, deletion,
  unsupported-algorithm path, cache miss, outage, recovery or emergency disable
  returns the account to unregistered classical authorization.
- **I03 Linearized authorization:** state updates and spending share a canonical
  policy dependency; at most one conflicting transition applies, and old-policy
  authorization cannot cross a later ordered cutover.
- **I04 Complete commitment:** domain, original account, roles, transaction or
  operation, new/recovery policy, version, nonce and validity bounds are signed.
- **I05 Key possession:** each newly installed signing or recovery key proves
  possession in the exact intended policy/role; malformed and duplicate keys fail.
- **I06 Freshness:** versions/nonces advance monotonically, stale operations reject,
  counters do not wrap, and expiry/readiness use committed execution context.
- **I07 Recovery isolation:** only the precommitted recovery authority can execute
  recovery; a compromised legacy key, sponsor or hidden administrator cannot.
- **I08 Cache independence:** cached cryptography never substitutes for current
  ordered authorization; both sender and sponsor are checked on every path.
- **I09 Historical determinism:** replay/restore validates the historical policy
  and yields identical effects/state while retaining the permanent cutoff.
- **I10 Identity compatibility:** registry authentication preserves the original
  Move sender/address owner; object IDs and self-derived PQ addresses cannot be
  substituted for account identity.
- **I11 Explicit scope:** unsupported origins and direct contract-signature paths
  do not inherit PQ protection through an account-only migration claim.
- **I12 Bounded resources:** parse/proof/registry growth, control operations and
  state lookup have agreed resource/fee bounds; lookup failures never fail open.

## Blocking decisions and acceptance

The [RFC 000](RFC-000-upgrade-scope.md) D04 decision must select the supported
route and define the claims made to existing users. Local development of the
new-address workflow can proceed with disposable accounts. Before releasing it
on a shared network, protocol owners must resolve the deployed-source and
genesis lineage, approve the signing format, and allocate the authenticator
and protocol versions (D02, D03, MIG-040). Wallet and application owners must
approve the supported backup, transfer and permission inventory for that release
(D04, D06).

For stable-address support, protocol and security owners must first approve the
consensus policy dependency and fast-path effects, then define eligibility,
permanent classical cutoff, in-flight certificate ordering, authorized
recovery membership/delay/cancellation, resource/fee limits and retention and
restore obligations. A registry implementation decision needs a documented
model that passes MIG-042 and traces the planned cases for ordering, stale
policies and recovery (MIG-013–023 and MIG-026–030). The maintained signature
library provides a cryptographic foundation for this decision.

Before activation, require independent protocol and security review,
cross-client canonical vectors, model and real-node evidence across policy
changes and epochs, and explicit governance and operator readiness approval
(D05). Exercise warm caches and in-flight certificates, role separation,
application boundaries, resource limits, suspension and forward repair
(MIG-005–039 and MIG-041–042, using each case's specified level). The stable
address must behave consistently in Move, ownership, checkpoint replay and
restore, without reopening retired classical authorization. Local signing
tests and cold-database preservation exercise their own acceptance criteria.
Every WP03 matrix case remains **planned, not run**.

## Source hooks reviewed

Paths below refer to the source basis, not an implementation of this proposal:

- `crates/mgo-types/src/base_types.rs:689`: existing signature-to-address mapping.
- `crates/mgo-types/src/mldsa65_authenticator.rs:125`: PoC author must equal the
  self-derived PQ address; there is no registry indirection.
- `crates/mgo-types/src/transaction.rs:2311`: required signer mapping and claims.
- `crates/mgo-core/src/signature_verifier.rs:193,373`: certificate and signed-data
  caches; the existing epoch gate is not a mutable per-account policy lookup.
- `crates/mgo-core/src/authority/authority_per_epoch_store.rs:729`: epoch policy.
- `crates/mgo-types/src/digests.rs:158,201,232`: full genesis identifier versus
  short display; chain classification is not a unique signing domain.
- `crates/mgo-types/src/authenticator_state.rs:40`: zkLogin active JWK state.
- `crates/mgo-types/src/object.rs:529` and framework `tx_context.move:40`,
  `transfer.move:53`: owner identity, Move sender and transfer restrictions.
- `crates/mgo-network/src/state_sync/mod.rs` and `crates/mgo-replay/src/replay.rs`:
  historical transport and execution paths that require future coverage.
