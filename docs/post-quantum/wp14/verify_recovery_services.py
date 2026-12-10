# Copyright (c) MangoNet Labs Ltd.
# SPDX-License-Identifier: Apache-2.0

"""Verify isolated GraphQL and Rosetta recovery against a live fullnode."""

import argparse
import base64
import hashlib
import json
import sys
import time
from urllib.error import HTTPError
from urllib.parse import urlsplit
from urllib.request import HTTPRedirectHandler, ProxyHandler, Request, build_opener


GRAPH = """query Recovery($tx: String!, $coin: MgoAddress!) {
  transactionBlock(digest: $tx) {
    digest bcs signatures effects { status checkpoint { sequenceNumber digest } }
  }
  object(address: $coin) { address owner { ... on AddressOwner { owner { address } } } }
}"""


class NoRedirect(HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        return None


OPENER = build_opener(ProxyHandler({}), NoRedirect())


def require(condition, message):
    if not condition:
        raise ValueError(message)


def loopback(url):
    target = urlsplit(url)
    require(
        target.scheme == "http" and target.hostname == "127.0.0.1"
        and target.port and target.netloc == f"127.0.0.1:{target.port}"
        and not (target.path or target.query or target.fragment),
        "Use an explicit IPv4 loopback HTTP origin",
    )
    return url


def post(url, value):
    request = Request(url, data=json.dumps(value).encode(), headers={"Content-Type": "application/json"})
    try:
        with OPENER.open(request, timeout=12) as response:
            return json.load(response)
    except HTTPError as error:
        raise ValueError(f"{url} returned HTTP {error.code}: {error.read(1024).decode(errors='replace')}") from error


def until_ready(read, reason):
    deadline = time.monotonic() + 75
    last = None
    while time.monotonic() < deadline:
        try:
            value = read()
            if value is not None:
                return value
        except OSError as error:
            last = error
        time.sleep(0.4)
    raise TimeoutError(f"{reason}: {last}")


def rpc(origin, method, params):
    reply = post(origin, {"jsonrpc": "2.0", "id": 1, "method": method, "params": params})
    require("error" not in reply, f"{method} failed: {reply.get('error')}")
    return reply["result"]


def collect_native(stage, origin):
    def checkpoint(height):
        observation = rpc(origin, "mgo_getCheckpoint", [str(height)])
        require(int(observation["sequenceNumber"]) == height, "Native checkpoint position differs")
        return observation

    require(checkpoint(0)["digest"] == stage["genesis"], "Full genesis differs")
    protocol = rpc(origin, "mgo_getProtocolConfig", [])["protocolVersion"]
    require(int(protocol) == 5, "Expected the activated version")
    target = stage["target"]
    require(checkpoint(target["index"])["digest"] == target["hash"], "Recovery checkpoint digest differs")
    witnesses = {}
    for label, record in stage["witnesses"].items():
        transaction = rpc(origin, "mgo_getTransactionBlock", [record["transaction"], {
            "showInput": True, "showRawInput": True, "showEffects": True, "showObjectChanges": True,
        }])
        require(
            transaction["digest"] == record["transaction"] and int(transaction["checkpoint"]) == record["checkpoint"]
            and transaction["effects"]["status"]["status"] == "success"
            and any(change["type"] == "created" and change["objectId"] == record["coin"]
                    and change["owner"] == {"AddressOwner": record["owner"]}
                    for change in transaction["objectChanges"]),
            f"Native receipt differs for {label}",
        )
        verified = checkpoint(record["checkpoint"])
        require(record["transaction"] in verified["transactions"], f"Finalized contents omit {label}")
        raw = base64.b64decode(transaction["rawTransaction"], validate=True)
        require(raw, f"Missing signed bytes for {label}")
        witnesses[label] = {
            **record, "checkpoint_digest": verified["digest"], "signed": raw,
            "signatures": transaction["transaction"]["txSignatures"],
            "sender": transaction["transaction"]["data"]["sender"],
        }
    return witnesses


def graph_read(origin, query, variables=None):
    response = post(origin + "/graphql", {"query": query, "variables": variables or {}})
    require(not response.get("errors"), f"GraphQL refused the query: {response.get('errors')}")
    return response["data"]


def graphql(origin, stage, witnesses):
    target = stage["target"]

    def readable():
        data = graph_read(origin, """query Watermark($target: Int!) {
          genesis: checkpoint(id: {sequenceNumber: 0}) { sequenceNumber digest }
          fixed: checkpoint(id: {sequenceNumber: $target}) { sequenceNumber digest }
          latest: checkpoint { sequenceNumber digest }
        }""", {"target": target["index"]})
        if data["fixed"] and int(data["latest"]["sequenceNumber"]) >= target["index"]:
            return data
        return None

    status = until_ready(readable, "GraphQL did not serve the fixed checkpoint")
    require(
        status["genesis"]["digest"] == stage["genesis"] and int(status["genesis"]["sequenceNumber"]) == 0
        and status["fixed"]["digest"] == target["hash"] and int(status["fixed"]["sequenceNumber"]) == target["index"],
        "GraphQL returned a different genesis or recovery checkpoint",
    )
    proof = {}
    for label, witness in witnesses.items():
        data = graph_read(origin, GRAPH, {"tx": witness["transaction"], "coin": witness["coin"]})
        tx, obj = data["transactionBlock"], data["object"]
        require(tx and obj, f"GraphQL lost the transaction or output for {label}")
        checkpoint = tx["effects"]["checkpoint"]
        require(
            tx["digest"] == witness["transaction"] and tx["signatures"] == witness["signatures"]
            and base64.b64decode(tx["bcs"], validate=True) == witness["signed"]
            and tx["effects"]["status"] == "SUCCESS"
            and int(checkpoint["sequenceNumber"]) == witness["checkpoint"]
            and checkpoint["digest"] == witness["checkpoint_digest"]
            and obj["address"] == witness["coin"] and obj["owner"]["owner"]["address"] == witness["owner"],
            f"GraphQL and native witnesses differ for {label}",
        )
        proof[label] = public_witness(witness)
    return {"target": target, "latest": status["latest"], "witnesses": proof}


def public_witness(witness):
    return {
        key: witness[key] for key in ("transaction", "checkpoint", "checkpoint_digest", "coin", "owner", "sender")
    } | {"signed_bcs_sha256": hashlib.sha256(witness["signed"]).hexdigest()}


def rosetta(online, offline, native, stage, witnesses):
    network = {"blockchain": "mgo", "network": "localnet"}
    for origin in (online, offline):
        advertised = until_ready(
            lambda: post(origin + "/network/list", {}), "Rosetta did not expose its network list",
        )
        require(advertised["network_identifiers"] == [network], "Rosetta network differs")
    scope = {"network_identifier": network}
    status = until_ready(lambda: post(online + "/network/status", scope), "Rosetta network status did not answer")
    tip = status["current_block_identifier"]
    require(status["genesis_block_identifier"] == {"index": 0, "hash": stage["genesis"]},
            "Rosetta genesis differs")
    require(tip["index"] >= stage["target"]["index"], "Rosetta has not reached the fixed target")
    actual_tip = rpc(native, "mgo_getCheckpoint", [str(tip["index"])])
    require(actual_tip["digest"] == tip["hash"], "Rosetta and the fullnode disagree on the tip")

    def block(identifier):
        response = post(online + "/block", {**scope, "block_identifier": {"index": identifier["index"]}})["block"]
        require(response["block_identifier"] == identifier, "Rosetta returned a different checkpoint")
        return response

    block(stage["target"])
    proof = {}
    for label, witness in witnesses.items():
        identifier = {"index": witness["checkpoint"], "hash": witness["checkpoint_digest"]}
        tx_id = {"hash": witness["transaction"]}
        matches = [entry for entry in block(identifier)["transactions"] if entry["transaction_identifier"] == tx_id]
        detail = post(online + "/block/transaction", {
            **scope, "block_identifier": identifier, "transaction_identifier": tx_id,
        })["transaction"]
        require(
            len(matches) == 1 and detail == matches[0] and bool(detail["operations"]),
            f"Rosetta block and transaction detail differ for {label}",
        )
        raw = witness["signed"].hex()
        hashed = post(offline + "/construction/hash", {**scope, "signed_transaction": raw})
        parsed = post(offline + "/construction/parse", {**scope, "signed": True, "transaction": raw})
        require(
            hashed["transaction_identifier"] == tx_id and bool(parsed["operations"])
            and [item["address"] for item in parsed["account_identifier_signers"]] == [witness["sender"]],
            f"Rosetta offline hash or signer differs for {label}",
        )
        proof[label] = public_witness(witness) | {
            "online_operations": detail["operations"],
            "offline_operations": parsed["operations"],
        }
    return {"target": stage["target"], "latest": tip, "witnesses": proof}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_subparsers(dest="service", required=True)
    graph = mode.add_parser("graphql")
    graph.add_argument("origin")
    rosetta_cli = mode.add_parser("rosetta")
    rosetta_cli.add_argument("online")
    rosetta_cli.add_argument("offline")
    args = parser.parse_args()
    stage = json.load(sys.stdin)
    native = loopback(stage["rpc"])
    witnesses = collect_native(stage, native)
    if args.service == "graphql":
        result = graphql(loopback(args.origin), stage, witnesses)
    else:
        result = rosetta(loopback(args.online), loopback(args.offline), native, stage, witnesses)
    print(json.dumps({"status": "passed", "genesis": stage["genesis"], **result}))


if __name__ == "__main__":
    main()
