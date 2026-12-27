"""Bounded stdio helpers for isolated tests with synthetic profiles only."""
import contextlib
import hashlib
import json
import os
import select
import socket
import subprocess
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
BIN = ROOT / "target/release"
INIT = {"protocolVersion": "2025-03-26", "capabilities": {}, "clientInfo": {"name": "isolated-test", "version": "0.1.0"}}


def require(condition, error):
    if not condition:
        raise RuntimeError(error)


def panel(cfg, op="snapshot", route=None, **fields):
    digest = hashlib.sha384(os.fsencode(cfg.resolve())).hexdigest()[:32]
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as peer:
        peer.settimeout(10)
        peer.connect(f"\0io.local.phonemcp.panel.v1.{os.geteuid()}.{digest}")
        payload = {"op": op, **fields}
        if route:
            payload["route"] = route
        peer.sendall(json.dumps(payload).encode() + b"\n")
        with peer.makefile("rb") as response:
            return json.loads(response.readline(1024 * 1024))


@contextlib.contextmanager
def process(*args):
    child = subprocess.Popen(args, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                             stderr=subprocess.DEVNULL, bufsize=0, start_new_session=True)
    try:
        yield child
    finally:
        if child.poll() is None:
            child.terminate()
            try:
                child.wait(timeout=3)
            except subprocess.TimeoutExpired:
                child.kill()
                child.wait()


def call(proxy, method, params, request_id=None, *, timeout=15, elicitation=None):
    rpc = {"jsonrpc": "2.0", "method": method, "params": params}
    if request_id is not None:
        rpc["id"] = request_id
    proxy.stdin.write(json.dumps(rpc).encode() + b"\n")
    if request_id is None:
        return
    limit = time.monotonic() + timeout
    while time.monotonic() < limit:
        buf = getattr(proxy, "mcp_buffer", b"")
        while b"\n" not in buf:
            ready, _, _ = select.select([proxy.stdout], [], [], max(0, limit - time.monotonic()))
            require(ready, f"{method} timed out")
            data = os.read(proxy.stdout.fileno(), 65536)
            require(data, "stdio proxy exited")
            buf += data
            require(len(buf) <= 16 * 1024 * 1024, "oversized test response")
        line, proxy.mcp_buffer = buf.split(b"\n", 1)
        reply = json.loads(line)
        if elicitation is not None and reply.get("method") == "elicitation/create" and "id" in reply:
            decision = elicitation(reply["params"])
            proxy.stdin.write(json.dumps({"jsonrpc": "2.0", "id": reply["id"], "result": decision}).encode() + b"\n")
            continue
        if reply.get("id") == request_id:
            return reply
    raise RuntimeError("missing RPC response")
