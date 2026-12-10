#!/usr/bin/env python3
"""Generate public U256 expectations with Python arbitrary-precision integers."""
import hashlib
import json
import pathlib
import sys

MAX = (1 << 256) - 1
LABEL = "Mango U256 compatibility reference v1"
WIDTHS = (8, 16, 32, 64, 128)
BOUNDARIES = [
    ("zero", 0), ("one", 1), ("two", 2),
    ("u8_max", (1 << 8) - 1), ("u8_above", 1 << 8),
    ("u16_max", (1 << 16) - 1), ("u16_above", 1 << 16),
    ("u32_max", (1 << 32) - 1), ("u32_above", 1 << 32),
    ("u64_max", (1 << 64) - 1), ("u64_above", 1 << 64),
    ("u64_above_plus_one", (1 << 64) + 1),
    ("i128_max", (1 << 127) - 1), ("i128_above", 1 << 127),
    ("u128_max", (1 << 128) - 1), ("u128_above", 1 << 128),
    ("u128_above_plus_one", (1 << 128) + 1),
    ("u255_below", (1 << 255) - 1), ("u255", 1 << 255),
    ("u256_max_below", MAX - 1), ("u256_max", MAX),
]

def checked(value):
    return str(value) if 0 <= value <= MAX else None


def generate():
    inputs = list(BOUNDARIES)
    for i in range(24):
        number = int.from_bytes(hashlib.sha256((LABEL + "/" + str(i)).encode("ascii")).digest(), "big")
        if i >= 16:
            number &= (1 << (8 * (i - 15))) - 1
        inputs.append(("sample_" + str(i), number))
    assert len({n for _, n in inputs}) == len(inputs)
    values = []
    for name, value in inputs:
        casts = {"u" + str(bits): str(value) if value < (1 << bits) else None for bits in WIDTHS}
        casts["i128"] = str(value) if value < (1 << 127) else None
        values.append(dict(id=name, decimal=str(value), hex=format(value, "x"),
                           le_hex=value.to_bytes(32, "little").hex(),
                           be_hex=value.to_bytes(32, "big").hex(),
                           leading_zeros=256 - value.bit_length(), casts=casts,
                           lossy={"u" + str(bits): str(value & ((1 << bits) - 1)) for bits in WIDTHS}))
    selected = [0, 1, 2, (1 << 8) - 1, 1 << 8, (1 << 64) - 1, 1 << 64,
                (1 << 128) - 1, 1 << 128, (1 << 255) - 1, 1 << 255, MAX - 1, MAX]
    pairs = [(a, b) for a in selected for b in selected]
    for i, (_, value) in enumerate(inputs):
        pairs.extend([(value, 0), (value, 1), (value, MAX),
                      (value, inputs[(i + 1) % len(inputs)][1])])
    pairs = list(dict.fromkeys(pairs))
    binary = []
    for a, b in pairs:
        binary.append(dict(a=str(a), b=str(b), add=checked(a + b), sub=checked(a - b),
                           mul=checked(a * b), div=str(a // b) if b else None,
                           rem=str(a % b) if b else None,
                           wrapping_add=str((a + b) & MAX), wrapping_sub=str((a - b) & MAX),
                           wrapping_mul=str((a * b) & MAX),
                           bit_and=str(a & b), bit_or=str(a | b), bit_xor=str(a ^ b)))
    shifts = []
    for _, value in inputs:
        for amount in (0, 1, 7, 8, 31, 32, 63, 64, 127, 128, 191, 192, 254, 255, 256):
            shifts.append(dict(value=str(value), amount=amount,
                               left=str((value << amount) & MAX) if amount < 256 else None,
                               right=str(value >> amount) if amount < 256 else None))
    invalid_parses = [dict(text="-1", radix=10, ethnum_error="InvalidDigit"),
                      dict(text="1x", radix=10, ethnum_error="InvalidDigit"),
                      dict(text="gg", radix=16, ethnum_error="InvalidDigit"),
                      dict(text=str(1 << 256), radix=10, ethnum_error="PosOverflow"),
                      dict(text="1" + "0" * 64, radix=16, ethnum_error="PosOverflow")]
    return dict(schema_version=1, generator="generate-u256-compatibility.py",
                sample_label=LABEL, reference="Python integers; modulus 2**256; no Rust/ethnum output",
                values=values, binary=binary, shifts=shifts, invalid_parses=invalid_parses)


def encoded(data):
    # One generated case per line keeps a substantial independent corpus compact.
    lines = ["{"]
    for key in ("schema_version", "generator", "sample_label", "reference"):
        lines.append("  " + json.dumps(key) + ": " + json.dumps(data[key]) + ",")
    for index, key in enumerate(("values", "binary", "shifts", "invalid_parses")):
        lines.append("  " + json.dumps(key) + ": [")
        lines.extend("    " + json.dumps(row, separators=(",", ":")) + ("," if i + 1 < len(data[key]) else "") for i, row in enumerate(data[key]))
        lines.append("  ]" + ("," if index < 3 else ""))
    return ("\n".join(lines) + "\n}\n").encode("utf-8")


def main():
    path = pathlib.Path(__file__).with_name("u256-compatibility.json")
    data = generate()
    expected = encoded(data)
    if sys.argv[1:] == ["--check"]:
        if path.read_bytes() != expected:
            raise SystemExit("U256 fixture differs from the independent Python reference")
    elif sys.argv[1:]:
        raise SystemExit("Usage: generate-u256-compatibility.py [--check]")
    else:
        path.write_bytes(expected)
    print(json.dumps(dict(sha256=hashlib.sha256(expected).hexdigest(),
                          values=len(data["values"]), binary=len(data["binary"]),
                          shifts=len(data["shifts"]), invalid_parses=len(data["invalid_parses"]))))


if __name__ == "__main__":
    main()
