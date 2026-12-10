# U256 compatibility reference provenance

These are public generated mathematical fixtures, not private keys or production
transaction material. The independent reference is Python arbitrary-precision
integer arithmetic; no expected value is obtained from Rust, Move, primitive-types
or ethnum. The corpus contains 45 values, 300 binary cases, 675 shifts and five
unambiguous invalid/overflow parse cases.

The explicit boundaries cover zero/one, unsigned 8/16/32/64/128-bit limits,
2**127, 2**255 and 2**256-1, including selected adjacent values. Twenty-four public
samples are SHA-256 of the ASCII label `Mango U256 compatibility reference v1/`
followed by the decimal counter 0 through 23. Counters 16 through 23 are masked to
8, 16, ..., 64 bits to cover smaller arithmetic/conversion ranges. This is a
reproducible test-input selection, not a cryptographic randomness claim.

Python defines checked arithmetic by the interval [0, 2**256-1], division/remainder
by nonnegative integer arithmetic with zero divisors producing null, wrapping and
left shifts modulo 2**256, bitwise operations on nonnegative 256-bit values, and
checked shifts rejecting counts >=256. Decimal and hexadecimal strings, 32-byte
LE/BE encodings, leading-zero counts, checked ethnum conversions and explicit Move
lossy conversions have independent expectations. BCS checks assert the existing
Move U256 fixed 32-byte little-endian serialization.

Regenerate or verify without Cargo/network access:

```sh
python3 crates/mgo-types/tests/data/generate-u256-compatibility.py
python3 crates/mgo-types/tests/data/generate-u256-compatibility.py --check
```

Fixture SHA-256: `b363794d48bdeef8fa4fc820b7b5587a92e24b3f50fce1c884a1410aac2d08d5`.
Generator SHA-256: `3d6627d785753612f95158339f23235cf8ebbda5179c4a2fbc0ce1a31edd2794`.

The integration target `u256_compatibility` calls both the public Move wrapper and
ethnum directly, including `From<&MoveU256> for ethnum::U256`. Move's ordinary
arithmetic uses primitive-types internally; testing only that wrapper would not
adequately exercise the changed ethnum dependency. The candidate uses a test-only
exact ethnum 1.5.3 edge; the old producer must use a test-only exact 1.3.2 edge and
record that Cargo/lock overlay without copying any production implementation.
Run identical test/fixture bytes under original upstream Rust 1.75 + ethnum 1.3.2
and candidate Rust 1.100.1 + ethnum 1.5.3, preserving source/lock/toolchain/image
identity, commands, test counts, errors and logs. A Python reference check or Rust
format/syntax check is not a successful Rust compatibility execution.

## Separate pre-existing wrapper limitation

The public Move `TryFrom<U256>` implementations for u8/u16/u32 inspect only
`low_u64`, and the u64 conversion inspects only `low_u128`. Some high-bit inputs
can therefore truncate instead of reporting mathematical overflow. This is an
existing wrapper issue independent of the ethnum update. This suite does not claim
that every Move checked downcast is mathematically correct and does not change
expected values or production code to hide the issue.

A strict mathematical reproducer is retained outside candidate source under the
run directory `wp01-u256/u256_downcast_reproducer.rs`. Copy it unchanged to the old
producer's temporary `crates/mgo-types/tests/u256_downcast_reproducer.rs` (alongside
the same data fixture) and run it separately from the green compatibility suite.
The candidate-side isolated reproduction must do the same. Preserve both raw
nonzero results/differences; do not mark this reproducer PASS unless the actual
implementation meets the mathematical expectation.

This limitation alone does not establish a chain-executable VM vulnerability:
`IntegerValue::cast_u8/u16/u32/u64` in
`external-crates/move/crates/move-vm-types/src/values/values_impl.rs` checks the
complete U256 upper bound before calling explicit `unchecked_as_*`. The guarded
u8 branch is at the source basis around line 1795. This work does not alter the
wrapper or VM rules.

At fixture creation no Rust compatibility or strict-reproducer execution has been
performed by the fixture author. Actual old/new results belong in run evidence.
