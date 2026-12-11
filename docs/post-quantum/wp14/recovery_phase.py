# Copyright (c) MangoNet Labs Ltd.
# SPDX-License-Identifier: Apache-2.0

"""Read-only protocol compatibility classification for verified operator records."""

import argparse
import json
import re
from pathlib import Path


BASE58 = "123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz"


def require(condition, message):
    if not condition:
        raise ValueError(message)


def checkpoint_digest(value):
    require(isinstance(value, str) and 32 <= len(value) <= 44, "Invalid checkpoint digest")
    total = 0
    for character in value:
        require(character in BASE58, "Invalid checkpoint digest")
        total = total * 58 + BASE58.index(character)
    leading_zeros = len(value) - len(value.lstrip("1"))
    require((total.bit_length() + 7) // 8 + leading_zeros == 32,
            "Invalid checkpoint digest width")
    return value


def integer(value, minimum=0):
    require(type(value) is int and value >= minimum, "Invalid checkpoint or protocol value")
    return value


def artifact(record):
    minimum = integer(record["min_protocol"], 1)
    maximum = integer(record["max_protocol"], minimum)
    sha = record["sha256"]
    require(isinstance(sha, str) and re.fullmatch(r"[0-9a-f]{64}", sha), "Invalid artifact SHA-256")
    return minimum, maximum, sha


def observation(view, genesis):
    require(checkpoint_digest(view["genesis"]) == genesis, "Observers serve different genesis")
    sequence = integer(view["common_checkpoint"]["sequence"])
    digest = checkpoint_digest(view["common_checkpoint"]["digest"])
    current = integer(view["active_protocol"], 1)
    executed = integer(view["executed_checkpoint"], sequence)
    record = view["activation_boundary"]
    if record["state"] == "absent_after_verification":
        integer(record["verified_through"], executed)
        boundary = None
    else:
        require(record["state"] == "certified", "Activation boundary was not established")
        selected = integer(record["selected_protocol"], 1)
        boundary_sequence = integer(record["sequence"])
        boundary_digest = checkpoint_digest(record["digest"])
        require(boundary_sequence <= executed, "Certified boundary is beyond an observer's executed tip")
        if boundary_sequence == sequence:
            require(boundary_digest == digest, "Boundary digest conflicts with the common checkpoint")
        boundary = (boundary_sequence, boundary_digest, selected)
    return (sequence, digest, current, boundary)


def classify(document):
    """Classify a supplied record. Certificate verification and approval happen before use."""
    try:
        genesis = checkpoint_digest(document["genesis"])
        activation = integer(document["activation_protocol"], 2)
        previous = artifact(document["previous_artifact"])
        recovery = artifact(document["recovery_artifact"])
        records = document["observations"]
        require(isinstance(records, list) and len(records) >= 2, "Supply two independently verified observations")
        sources = [record["source"] for record in records]
        require(all(isinstance(source, str) and source and source == source.strip()
                    for source in sources), "Observer identities must be nonempty and trimmed")
        require(len(sources) == len(set(sources)), "Observer identities must be distinct")
        views = [observation(record, genesis) for record in records]
        require(all(view == views[0] for view in views),
                "Checkpoint, protocol or activation observations disagree")
        sequence, digest, active, boundary = views[0]
        if active >= activation:
            require(boundary is not None and boundary[2] >= activation,
                    "Active protocol lacks a verified activation boundary in this record")
        if boundary and boundary[2] >= activation:
            phase = "boundary_certified"
            required = max(active, boundary[2])
            selected = recovery
        else:
            phase = "before_activation"
            required = max(active, boundary[2]) if boundary else active
            selected = previous
        require(selected[0] <= active <= required <= selected[1],
                "The selected artifact does not cover the active and required protocols")
        return {
            "status": "classified",
            "phase": phase,
            "genesis": genesis,
            "checkpoint_sequence": sequence,
            "checkpoint_digest": digest,
            "active_protocol": active,
            "required_protocol": required,
            "artifact_sha256": selected[2],
            "previous_artifact_protocol_compatible": previous[0] <= active <= required <= previous[1],
        }
    except (KeyError, TypeError, ValueError) as error:
        return {"status": "hold", "reason": str(error)}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("record", type=Path)
    args = parser.parse_args()
    try:
        document = json.loads(args.record.read_bytes())
        result = classify(document)
    except (OSError, ValueError) as error:
        result = {"status": "hold", "reason": str(error)}
    print(json.dumps(result, sort_keys=True))
    return 0 if result["status"] == "classified" else 1


if __name__ == "__main__":
    raise SystemExit(main())
