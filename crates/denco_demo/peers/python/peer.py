#!/usr/bin/env python3
"""denco demo Python peer（stdlib json + msgpack）。

本文件是**入库的显式对端**，实现 `crates/denco_demo/docs/PEER_PROTOCOL.md` 的统一 CLI：

    python3 peer.py --role client --transport uds --path <sock> \\
        --case json-null|mp-mapname|mp-array|mp-enum-h --evidence <dir>

它不使用 `crates/denco_demo/scripts/gen-peers.sh`，也不依赖 `.tmp/interop-lab`。
"""

from __future__ import annotations

import argparse
import json
import socket
import sys
from pathlib import Path

import msgpack

# canonical 语义值（必须与 crates/denco_demo/src/model.rs / fixtures/canonical.json 一致）。
RECORD = {
    "id": 42,
    "name": "denco 互操作",
    "active": True,
    "score": 3.5,
    "tags": ["rust", "json", "msgpack"],
    "meta": {"lang": "zh", "weight": 7},
    "note": None,
}

# MP Array 布局：字段顺序与 denco Array 布局一致；嵌套 Meta 也是数组。
RECORD_ARRAY = [
    42,
    "denco 互操作",
    True,
    3.5,
    ["rust", "json", "msgpack"],
    ["zh", 7],
    None,
]

# MP enum H：unit 裸名；payload 单 entry map；Named payload 是 struct map。
BATCH = {
    "id": 42,
    "kinds": [
        "Unit",
        {"Num": 7},
        {"Pair": [1, True]},
        {"Named": {"id": 7, "tags": [1, 2]}},
    ],
}

CASES = ("json-null", "mp-mapname", "mp-array", "mp-enum-h")


def encode_request(case: str) -> bytes:
    """按 case 写 Python 侧默认编码。"""
    if case == "json-null":
        return json.dumps(RECORD, ensure_ascii=False, separators=(",", ":")).encode("utf-8")
    if case == "mp-mapname":
        return msgpack.packb(RECORD, use_bin_type=True)
    if case == "mp-array":
        return msgpack.packb(RECORD_ARRAY, use_bin_type=True)
    if case == "mp-enum-h":
        return msgpack.packb(BATCH, use_bin_type=True)
    raise ValueError(f"unknown case: {case}")


def expected_response(case: str):
    """返回 response 解码后的期望语义值。"""
    if case == "json-null":
        return RECORD
    if case == "mp-mapname":
        return RECORD
    if case == "mp-array":
        return RECORD_ARRAY
    if case == "mp-enum-h":
        return BATCH
    raise ValueError(f"unknown case: {case}")


def decode_response(case: str, raw: bytes):
    """按 case 解码 denco 响应（JSON 用 json，MP 用 msgpack）。"""
    if case == "json-null":
        return json.loads(raw.decode("utf-8"))
    return msgpack.unpackb(raw, raw=False, strict_map_key=False)


def exchange(path: Path, request: bytes) -> bytes:
    """UDS：连接 → 写请求 → 关闭写半部 → 读到 EOF。"""
    sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    sock.settimeout(5.0)
    try:
        sock.connect(str(path))
        sock.sendall(request)
        sock.shutdown(socket.SHUT_WR)
        chunks: list[bytes] = []
        while True:
            chunk = sock.recv(65536)
            if not chunk:
                break
            chunks.append(chunk)
        return b"".join(chunks)
    finally:
        sock.close()


def parse_args(argv: list[str]) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description="denco demo Python peer")
    parser.add_argument("--role", required=True, choices=("client",))
    parser.add_argument("--transport", required=True, choices=("uds",))
    parser.add_argument("--path", required=True, help="UDS path")
    parser.add_argument("--case", required=True, choices=CASES)
    parser.add_argument("--evidence", default=None, help="evidence directory")
    return parser.parse_args(argv)


def main(argv: list[str]) -> int:
    args = parse_args(argv)
    path = Path(args.path)
    request = encode_request(args.case)
    response = exchange(path, request)

    got = decode_response(args.case, response)
    expected = expected_response(args.case)
    if got != expected:
        raise ValueError(f"{args.case} 语义不符：期望 {expected!r}，实际 {got!r}")

    if args.evidence:
        evidence = Path(args.evidence)
        evidence.mkdir(parents=True, exist_ok=True)
        (evidence / "python-request.bin").write_bytes(request)
        (evidence / "python-response.bin").write_bytes(response)

    print(
        f"OK peer=python case={args.case} transport=uds "
        f"request_bytes={len(request)} response_bytes={len(response)} "
        "semantic=ok expected_byte_equal=false",
        flush=True,
    )
    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(main(sys.argv[1:]))
    except (OSError, ValueError, msgpack.exceptions.UnpackException) as error:
        print(f"FAIL peer=python: {error}", file=sys.stderr, flush=True)
        raise SystemExit(1)
