#!/usr/bin/env python3
# SPDX-License-Identifier: Apache-2.0
"""Check the public WP02 draft vector with Python and the OpenSSL CLI."""

import argparse
import base64
import json
import struct
import subprocess
from pathlib import Path
from tempfile import TemporaryDirectory


PROFILE = "mango-ml-dsa-65-transaction-draft-v1"
CONTEXT = b"Mango-Account-MLDSA65-Transaction-v1"
ADDRESS_DOMAIN = b"Mango-Account-MLDSA65-Address-v1\x00"
INTENT = b"\x00\x00\x00"
PUBLIC_KEY_LENGTH = 1952
SIGNATURE_LENGTH = 3309
TRANSACTION_LENGTH = 199
AUTHENTICATOR_LENGTH = 2 + SIGNATURE_LENGTH + PUBLIC_KEY_LENGTH
AUTHENTICATOR_BCS_PREFIX = b"\x8f\x29"  # Canonical ULEB128 for 5263.
FIXTURE_FIELDS = {
    "schema", "profile", "context_ascii", "genesis_hex", "alternate_genesis_hex",
    "sender_address_hex", "recipient_address_hex", "gas_object_id_hex",
    "gas_object_sequence", "gas_object_digest_hex", "gas_price", "gas_budget",
    "transaction_data_hex", "intent_message_hex", "signing_message_hex",
    "public_key_hex", "signature_hex", "authenticator_base64",
    "authenticator_bcs_base64", "transaction_digest_hex",
}

# RFC 9881 sections 2 and 4 (https://www.rfc-editor.org/rfc/rfc9881.html).
# The id-ml-dsa-65 OID 2.16.840.1.101.3.4.3.18 has no parameters.
# The BIT STRING starts with zero unused bits and contains the raw public key.
SPKI_PREFIX = bytes.fromhex("308207b2300b0609608648016503040312038207a100")


def require(condition, message):
    if not condition:
        raise ValueError(message)


def unique_fields(pairs):
    obj = {}
    for key, value in pairs:
        require(key not in obj, f"Duplicate JSON field: {key}")
        obj[key] = value
    return obj


def read_fixture(path):
    limit = 65536
    with path.open("rb") as source:
        data = source.read(limit + 1)
    require(len(data) <= limit, "Draft fixture exceeds its JSON size bound")
    obj = json.loads(data.decode("utf-8"), object_pairs_hook=unique_fields)
    require(isinstance(obj, dict) and obj.keys() == FIXTURE_FIELDS, "Unexpected fixture fields")
    for key, expected in [
        ("schema", 1), ("gas_object_sequence", 7), ("gas_price", 1000),
        ("gas_budget", 100000000),
    ]:
        require(type(obj[key]) is int and obj[key] == expected, f"Unexpected {key}")
    require(obj["context_ascii"] == CONTEXT.decode("ascii"), "Unexpected context_ascii")
    require(obj["profile"] == PROFILE, "Unexpected draft profile")
    return obj


def hex_field(obj, key, length):
    value = obj[key]
    require(isinstance(value, str) and len(value) == 2 * length, f"Incorrect length for {key}")
    decoded = bytes.fromhex(value)
    require(decoded.hex() == value, f"Expected canonical lowercase hex for {key}")
    return decoded


def base64_field(obj, key, length):
    value = obj[key]
    encoded_length = 4 * ((length + 2) // 3)
    require(isinstance(value, str) and len(value) == encoded_length, f"Incorrect length for {key}")
    decoded = base64.b64decode(value, validate=True)
    require(
        len(decoded) == length and base64.b64encode(decoded).decode("ascii") == value,
        f"Expected canonical standard Base64 for {key}",
    )
    return decoded


def transfer_bcs(sender, recipient, gas_id, gas_digest, sequence, price, budget):
    """Encode new_transfer_mgo(recipient, sender, None, ...) for this fixture."""
    return b"".join(
        [
            b"\x00\x00",  # TransactionData::V1, TransactionKind::ProgrammableTransaction.
            b"\x01\x00\x20",  # One input, CallArg::Pure, 32-byte address vector.
            recipient,
            b"\x01\x01",  # One command, Command::TransferObjects.
            b"\x01\x00",  # One object argument, Argument::GasCoin.
            b"\x01\x00\x00",  # Recipient is Argument::Input(0), little-endian u16.
            sender,
            b"\x01",  # One object reference in the gas payment vector.
            gas_id,
            struct.pack("<Q", sequence),
            b"\x20",  # ObjectDigest uses binary Bytes serialization.
            gas_digest,
            sender,  # Unsponsored gas owner.
            struct.pack("<QQ", price, budget),
            b"\x00",  # TransactionExpiration::None.
        ]
    )


def signing_message(genesis, intent):
    return b"\x01" + genesis + b"\x00" + struct.pack("<I", len(intent)) + intent


def openssl_run(openssl, *args, data=None):
    return subprocess.run(
        [openssl, *args], input=data, capture_output=True, check=False, timeout=10
    )


def keccak256(openssl, data):
    result = openssl_run(openssl, "dgst", "-keccak-256", "-binary", data=data)
    require(
        result.returncode == 0 and len(result.stdout) == 32,
        f"OpenSSL KECCAK-256 failed: {result.stderr.decode(errors='replace').strip()}",
    )
    return result.stdout


def verify_signature(openssl, directory, message, context, label, expected):
    message_file = directory / "message.bin"
    message_file.write_bytes(message)
    # The public key and signature files contain public fixture data. OpenSSL
    # needs a sized file for the one-shot ML-DSA message operation.
    result = openssl_run(
        openssl, "pkeyutl", "-verify", "-rawin", "-pubin", "-keyform", "DER",
        "-inkey", str(directory / "public.der"), "-sigfile", str(directory / "signature.bin"),
        "-in", str(message_file), "-pkeyopt", "hexcontext-string:" + context.hex(),
    )
    stdout = result.stdout.strip()
    stderr = result.stderr.strip()
    if expected:
        verified = result.returncode == 0 and stdout == b"Signature Verified Successfully"
        require(verified and not stderr, f"Expected valid signature for {label}: {result!r}")
    else:
        invalid = result.returncode == 1 and stdout == b"Signature Verification Failure"
        # OpenSSL 4.1 emits an EVP provider error for an invalid ML-DSA signature.
        # Reject other errors, including unreadable files and unknown options.
        invalid_signature_error = all(
            b":EVP_DigestVerify:provider signature failure:" in line
            and b"ML-DSA-65 digest_verify:" in line
            for line in stderr.splitlines()
        )
        require(
            invalid and invalid_signature_error,
            f"Expected cryptographic rejection for {label}: {result!r}",
        )
    return result.returncode


def verify_fixture(obj, openssl):
    primary = hex_field(obj, "genesis_hex", 32)
    alternate = hex_field(obj, "alternate_genesis_hex", 32)
    require(
        primary != alternate and primary[:4] == alternate[:4],
        "Expected distinct full chains with the same short ID",
    )
    public_key = hex_field(obj, "public_key_hex", PUBLIC_KEY_LENGTH)
    signature = hex_field(obj, "signature_hex", SIGNATURE_LENGTH)
    sender = keccak256(openssl, ADDRESS_DOMAIN + public_key)
    require(sender == hex_field(obj, "sender_address_hex", 32), "Sender derivation mismatch")

    tx = transfer_bcs(
        sender,
        hex_field(obj, "recipient_address_hex", 32),
        hex_field(obj, "gas_object_id_hex", 32),
        hex_field(obj, "gas_object_digest_hex", 32),
        obj["gas_object_sequence"],
        obj["gas_price"],
        obj["gas_budget"],
    )
    require(
        tx == hex_field(obj, "transaction_data_hex", TRANSACTION_LENGTH),
        "Transaction BCS mismatch",
    )
    intent = INTENT + tx
    require(
        intent == hex_field(obj, "intent_message_hex", len(intent)),
        "Transaction intent mismatch",
    )
    message = signing_message(primary, intent)
    require(
        message == hex_field(obj, "signing_message_hex", len(message)),
        "Signing message mismatch",
    )

    authenticator = b"\xff\x01" + signature + public_key
    require(
        authenticator == base64_field(obj, "authenticator_base64", AUTHENTICATOR_LENGTH),
        "Draft authenticator mismatch",
    )
    bcs_authenticator = AUTHENTICATOR_BCS_PREFIX + authenticator
    require(
        bcs_authenticator == base64_field(obj, "authenticator_bcs_base64", len(bcs_authenticator)),
        "BCS authenticator mismatch",
    )
    tx_digest = keccak256(openssl, b"TransactionData::" + tx)
    require(tx_digest == hex_field(obj, "transaction_digest_hex", 32), "Transaction digest mismatch")

    with TemporaryDirectory(prefix="mango-wp02-public-") as temporary_directory:
        directory = Path(temporary_directory)
        (directory / "public.der").write_bytes(SPKI_PREFIX + public_key)
        (directory / "signature.bin").write_bytes(signature)
        return {
            "correct_message": verify_signature(
                openssl, directory, message, CONTEXT, "correct message", True
            ),
            "wrong_full_genesis": verify_signature(
                openssl, directory, signing_message(alternate, intent), CONTEXT,
                "wrong full genesis", False,
            ),
            "wrong_context": verify_signature(
                openssl, directory, message, CONTEXT + b"-other", "wrong context", False
            ),
        }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("fixture", type=Path)
    parser.add_argument(
        "--openssl", default="openssl", help="OpenSSL CLI with ML-DSA-65 and KECCAK-256"
    )
    args = parser.parse_args()
    try:
        exits = verify_fixture(read_fixture(args.fixture), args.openssl)
    except (OSError, ValueError, subprocess.TimeoutExpired) as error:
        parser.exit(1, f"WP02 verification failed: {error}\n")
    print(json.dumps({
        "profile": PROFILE, "status": "passed", "openssl_verification_exit_codes": exits
    }))


if __name__ == "__main__":
    main()
