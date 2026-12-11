#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."

run_filtered_tests() {
  local listed
  listed=$(cargo test --locked --jobs 1 "$@" -- --list)
  printf '%s\n' "$listed"
  if ! grep -Eq ': test$' <<< "$listed"; then
    printf 'No tests matched the requested filter.\n' >&2
    exit 1
  fi
  cargo test --locked --jobs 1 "$@" -- --nocapture
}

# The experimental suites must not even exist in a normal build, so a
# feature-gate regression cannot pass as "0 tests matched". Cargo's own
# status is checked first: a failing listing run must fail this guard
# instead of being read as an empty listing.
expect_absent_tests() {
  local listed
  if ! listed=$(cargo test --locked --jobs 1 "$@" -- --list); then
    printf 'cargo failed while listing tests for: %s\n' "$*" >&2
    exit 1
  fi
  if grep -Eq ': test$' <<< "$listed"; then
    printf 'These tests must stay behind the mldsa65-poc feature: %s\n' "$*" >&2
    exit 1
  fi
}

case "${1:-}" in
  quick)
    bash -n ci/check.sh
    git diff --check
    git diff --cached --check
    if [[ -n "${2:-}" ]]; then
      base=$(git rev-parse --verify "${2}^{commit}")
      git diff --check "$base" HEAD
    fi
    test -f rust-toolchain.toml
    test -f Cargo.lock
    test -s SECURITY.md
    ;;
  rpc-regressions)
    cargo test --locked --jobs 1 -p mgo-graphql-rpc --lib types::cursor::tests:: -- --nocapture
    cargo test --locked --jobs 1 -p mgo-graphql-rpc --lib functional_group::tests::test_groups_match_schema -- --exact
    cargo test --locked --jobs 1 -p mgo-indexer --lib metrics_label_tests::
    cargo test --locked --jobs 1 -p mgo-indexer --bin mgo-indexer tests::test_indexer_config_debug_does_not_expose_connection_values -- --exact
    ;;
  rpc-config)
    cargo test --locked --jobs 1 -p mgo-graphql-rpc --lib config::tests:: -- --nocapture
    cargo test --locked --jobs 1 -p mgo-graphql-rpc --test config_cli
    ;;
  pq-standard-vectors)
    run_filtered_tests -p mgo-types --lib --features mldsa65-poc mldsa65
    ;;
  pq-regressions)
    bash ci/check.sh pq-standard-vectors
    run_filtered_tests -p mgo-sdk --lib --features mldsa65-poc pq_migration::tests::
    # N-4: the experimental signer tests carry only a negative guard below, so
    # without this positive run they could be deleted silently and pq-default
    # would still pass. Pair every guarded target with a positive run.
    run_filtered_tests -p mgo-sdk --lib --features mldsa65-poc mldsa65::tests::
    run_filtered_tests -p mgo-types --lib --features mldsa65-poc classical_compatibility
    run_filtered_tests -p mgo-types --test u256_compatibility --features mldsa65-poc
    run_filtered_tests -p mgo-protocol-config --features mldsa65-poc mldsa65
    run_filtered_tests -p mgo-core --lib --features mldsa65-poc mldsa65_policy_tests::
    run_filtered_tests -p mgo --lib --features mldsa65-poc mldsa65_poc::tests::
    # Load-bearing payload evidence: the real-node journal flow (P1-P6) and
    # the key container suite. Both live behind mldsa65-poc, so the positive
    # list guard inside run_filtered_tests turns a missing feature (or a
    # deleted test) into a hard failure instead of "0 tests" + exit 0.
    run_filtered_tests -p mgo --features mldsa65-poc --test pq_mgo_migration_flow
    run_filtered_tests -p mgo --features mldsa65-poc --lib pq_keytool
    ;;
  pq-default)
    run_filtered_tests -p mgo-types --lib mldsa65_flag_is_unavailable_in_normal_builds
    run_filtered_tests -p mgo-types --lib mldsa65_v1_flag_is_unavailable_in_normal_builds
    run_filtered_tests -p mgo-types --lib classical_compatibility
    run_filtered_tests -p mgo-types --test u256_compatibility
    run_filtered_tests -p mgo-protocol-config mldsa65
    run_filtered_tests -p mgo-sdk --lib pq_migration_is_unavailable_in_normal_builds
    # The experimental journal, key container and real-node suites must not
    # even exist in a normal build, so a feature-gate regression cannot pass
    # as "0 tests matched".
    expect_absent_tests -p mgo-sdk --lib pq_migration::tests
    expect_absent_tests -p mgo-sdk --lib mldsa65::tests
    expect_absent_tests -p mgo --lib pq_keytool
    expect_absent_tests -p mgo --lib mldsa65_poc::tests
    expect_absent_tests -p mgo --test pq_mgo_migration_flow
    ;;
  *)
    printf 'Usage: %s {quick [base-sha]|rpc-regressions|rpc-config|pq-standard-vectors|pq-regressions|pq-default}\n' "$0" >&2
    exit 2
    ;;
esac
