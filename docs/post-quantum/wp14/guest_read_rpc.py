# Copyright (c) MangoNet Labs Ltd.
# SPDX-License-Identifier: Apache-2.0

"""Expose read-only JSON-RPC from a private fullnode guest to its local lab."""

import argparse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import re
import secrets
import shutil
import stat
from threading import BoundedSemaphore
import time
from urllib.parse import urlsplit
from urllib.request import Request

from verify_recovery_services import OPENER


REQUEST_BYTES = 64 * 1024
REPLY_BYTES = 8 * 1024 * 1024
CHECKPOINT_BYTES = 32 * 1024 * 1024
DEADLINE = 15
METHODS = frozenset({
    "rpc.discover",
    "mgo_getChainIdentifier",
    "mgo_getCheckpoint",
    "mgo_getCheckpoints",
    "mgo_getLatestCheckpointSequenceNumber",
    "mgo_getObject",
    "mgo_getProtocolConfig",
    "mgo_getTransactionBlock",
    "mgo_multiGetObjects",
    "mgo_multiGetTransactionBlocks",
    "mgox_getCoinMetadata",
    "mgox_getCommitteeInfo",
    "mgox_getLatestMgoSystemState",
    "mgox_getReferenceGasPrice",
})
EXCHANGE_NAME = re.compile(r"[0-9a-f]{32}")
CHECKPOINT_PATH = re.compile(r"/rest/checkpoints/(0|[1-9][0-9]{0,19})/full")
CHECKPOINT_HEAD = {"checkpoint_head": True}
HEAD_ID = "checkpoint-head"


def require(condition, message):
    if not condition:
        raise ValueError(message)


def checked_origin(origin):
    target = urlsplit(origin)
    require(
        target.scheme == "http" and target.hostname == "127.0.0.1" and target.port
        and target.netloc == f"127.0.0.1:{target.port}"
        and not (target.path or target.fragment or target.query),
        "Use an IPv4 loopback RPC origin with an explicit port",
    )
    return origin


def checked_request(data):
    fields = {"jsonrpc", "id", "method"}
    require(
        isinstance(data, dict) and fields <= data.keys() <= fields | {"params"}
        and data["jsonrpc"] == "2.0" and type(data["id"]) in (int, str)
        and isinstance(data["method"], str) and data["method"] in METHODS
        and isinstance(data.get("params", []), (list, dict)),
        "Expected an allowed read-only JSON-RPC request",
    )
    return data


def send_rpc(origin, data):
    request = Request(origin, data=json.dumps(data).encode(), headers={"Content-Type": "application/json"})
    with OPENER.open(request, timeout=10) as stream:
        raw = stream.read(REPLY_BYTES + 1)
    require(len(raw) <= REPLY_BYTES, "The fullnode response exceeds the fixture limit")
    return checked_reply(json.loads(raw), data["id"])


def get_checkpoint_head(origin):
    request = Request(origin + "/rest/checkpoints", headers={"Accept": "application/json"})
    with OPENER.open(request, timeout=10) as stream:
        require(stream.headers.get_content_type() == "application/json", "Expected a checkpoint summary")
        raw = stream.read(REPLY_BYTES + 1)
    require(len(raw) <= REPLY_BYTES, "Checkpoint summary exceeds the fixture limit")
    summary = json.loads(raw)
    require(isinstance(summary, dict), "Expected a checkpoint summary")
    return {"jsonrpc": "2.0", "id": HEAD_ID, "result": summary}


def checked_reply(response, identifier):
    require(
        isinstance(response, dict) and response.get("jsonrpc") == "2.0"
        and type(response.get("id")) is type(identifier) and response["id"] == identifier
        and (("error" in response) != ("result" in response)),
        "Expected a matching JSON-RPC response",
    )
    if "error" in response:
        error = response["error"]
        require(isinstance(error, dict) and type(error.get("code")) is int
                and isinstance(error.get("message"), str), "Invalid JSON-RPC error")
    return response


def error_reply(identifier, code, message):
    return {"jsonrpc": "2.0", "id": identifier, "error": {"code": code, "message": message}}


def private_queue(path):
    require(path.is_absolute() and path.resolve(strict=True) == path, "Use the real absolute lab directory")
    for subdir in (path, path / "requests"):
        info = subdir.lstat()
        require(stat.S_ISDIR(info.st_mode) and stat.S_IMODE(info.st_mode) == 0o700,
                "Lab queue directories must be private")
    return path


def write_json(path, data):
    temporary = path.with_name("." + secrets.token_hex(16))
    try:
        with temporary.open("x", encoding="utf-8") as stream:
            json.dump(data, stream, separators=(",", ":"))
        temporary.replace(path)
    finally:
        temporary.unlink(missing_ok=True)


def read_file(path, limit):
    descriptor = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    with os.fdopen(descriptor, "rb") as stream:
        info = os.fstat(stream.fileno())
        require(stat.S_ISREG(info.st_mode) and info.st_nlink == 1 and info.st_size <= limit,
                "Invalid lab file")
        data = stream.read(limit + 1)
        end = os.fstat(stream.fileno())
        require(info.st_size == len(data) == end.st_size and info.st_mtime_ns == end.st_mtime_ns,
                "The lab file changed while reading")
    return data


def read_json(path, limit):
    return json.loads(read_file(path, limit))


def guest(queue, origin, genesis, active_until):
    def query(method, params):
        return send_rpc(origin, {"jsonrpc": "2.0", "id": 1, "method": method, "params": params})["result"]

    checkpoint = query("mgo_getCheckpoint", ["0"])
    protocol = query("mgo_getProtocolConfig", [])
    require(int(checkpoint["sequenceNumber"]) == 0 and checkpoint["digest"] == genesis
            and int(protocol["protocolVersion"]) == 5, "Guest chain identity or activation differs")
    require(not (queue / "ready.json").exists(), "Use a fresh guest RPC queue")
    write_json(queue / "ready.json", {"genesis": genesis, "protocol": 5})
    while time.monotonic() < active_until:
        for exchange in sorted((queue / "requests").iterdir()):
            if not EXCHANGE_NAME.fullmatch(exchange.name) or exchange.is_symlink():
                continue
            if time.monotonic() >= active_until:
                return
            claimed = exchange / "working.json"
            try:
                (exchange / "request.json").rename(claimed)
            except FileNotFoundError:
                continue
            identifier = None
            try:
                request = read_json(claimed, REQUEST_BYTES)
                if (isinstance(request, dict) and request.keys() == CHECKPOINT_HEAD.keys()
                        and request["checkpoint_head"] is True):
                    identifier = HEAD_ID
                    response = get_checkpoint_head(origin)
                else:
                    request = checked_request(request)
                    identifier = request["id"]
                    response = send_rpc(origin, request)
            except (OSError, ValueError) as error:
                response = error_reply(identifier, -32000, str(error))
            try:
                write_json(exchange / "reply.json", response)
            except FileNotFoundError:
                # The host stopped waiting and removed the whole exchange.
                pass
        time.sleep(0.03)


def serve(queue, port, genesis, active_until, archive=None):
    ready = read_json(queue / "ready.json", REQUEST_BYTES)
    require(ready == {"genesis": genesis, "protocol": 5}, "The verified guest identity differs")
    capacity = BoundedSemaphore(12)
    archive_capacity = BoundedSemaphore(8)

    class Handler(BaseHTTPRequestHandler):
        timeout = DEADLINE

        def log_message(self, *_args):
            pass

        def respond(self, content_type, raw):
            self.send_response(200)
            self.send_header("Content-Type", content_type)
            self.send_header("Content-Length", str(len(raw)))
            self.end_headers()
            self.wfile.write(raw)

        def do_GET(self):
            if archive is None:
                self.send_error(404)
                return
            if self.path == "/rest/checkpoints":
                try:
                    with capacity:
                        summary = self.relay(CHECKPOINT_HEAD, HEAD_ID)["result"]
                except (KeyError, OSError, ValueError):
                    self.send_error(503, "The guest checkpoint summary is unavailable")
                    return
                self.respond("application/json", json.dumps(summary).encode())
                return
            path = CHECKPOINT_PATH.fullmatch(self.path)
            if path is None or self.headers.get("Accept") != "application/bcs":
                self.send_error(404)
                return
            try:
                with archive_capacity:
                    data = read_file(archive / f"{path[1]}.chk", CHECKPOINT_BYTES)
                    require(len(data) > 1 and data[0] == 1, "Expected a BCS-encoded checkpoint export")
                    self.respond("application/bcs", data[1:])
            except FileNotFoundError:
                self.send_error(404)
            except (OSError, ValueError):
                self.send_error(503, "The checkpoint export is unavailable")

        def do_POST(self):
            if self.path != "/" or not capacity.acquire(blocking=False):
                self.send_error(400)
                return
            identifier = None
            try:
                count = int(self.headers["Content-Length"])
                require(0 < count <= REQUEST_BYTES, "Invalid JSON-RPC input size")
                data = json.loads(self.rfile.read(count))
                if isinstance(data, dict) and type(data.get("id")) in (int, str):
                    identifier = data["id"]
                checked_request(data)
                response = self.relay(data, identifier)
            except (KeyError, OSError, TypeError, ValueError) as error:
                response = error_reply(identifier, -32600, str(error))
            finally:
                capacity.release()
            self.respond("application/json", json.dumps(response, separators=(",", ":")).encode())

        def relay(self, data, identifier):
            exchange = queue / "requests" / secrets.token_hex(16)
            exchange.mkdir(mode=0o700)
            deadline = min(time.monotonic() + DEADLINE, active_until)
            try:
                write_json(exchange / "request.json", data)
                while time.monotonic() < deadline:
                    try:
                        response = read_json(exchange / "reply.json", REPLY_BYTES)
                    except FileNotFoundError:
                        time.sleep(0.03)
                    else:
                        return checked_reply(response, identifier)
                return error_reply(identifier, -32000, "The guest RPC deadline expired")
            finally:
                closed = exchange.with_name("." + exchange.name)
                exchange.rename(closed)
                shutil.rmtree(closed)

    class LocalHTTPServer(ThreadingHTTPServer):
        request_queue_size = 128

    with LocalHTTPServer(("127.0.0.1", port), Handler) as server:
        server.timeout = 0.25
        print(json.dumps({"genesis": genesis, "port": server.server_port}), flush=True)
        while time.monotonic() < active_until:
            server.handle_request()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--queue", type=Path, required=True)
    parser.add_argument("--genesis", required=True)
    parser.add_argument("--duration", type=int, required=True)
    mode = parser.add_subparsers(dest="mode", required=True)
    mode.add_parser("guest").add_argument("origin")
    server = mode.add_parser("serve")
    server.add_argument("port", type=int)
    server.add_argument("--archive", type=Path)
    args = parser.parse_args()
    require(1 <= args.duration <= 900, "Specify a bounded lab session")
    os.umask(0o077)
    queue = private_queue(args.queue)
    deadline = time.monotonic() + args.duration
    if args.mode == "guest":
        guest(queue, checked_origin(args.origin), args.genesis, deadline)
    else:
        require(0 <= args.port <= 65535, "Invalid loopback port")
        archive = args.archive
        if archive is not None:
            require(archive.is_absolute() and archive.resolve(strict=True) == archive and archive.is_dir(),
                    "Use an absolute path to the isolated checkpoint export directory")
        serve(queue, args.port, args.genesis, deadline, archive)


if __name__ == "__main__":
    main()
