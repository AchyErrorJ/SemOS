#!/usr/bin/env python3
"""Small SemOS loose-object push receiver backed by a real bare Git repo."""

import argparse
import hashlib
import os
from pathlib import Path
import re
import subprocess
import tempfile
import zlib
from http.server import BaseHTTPRequestHandler, HTTPServer

HEX40 = re.compile(r"^[0-9a-f]{40}$")
MAX_BODY = 256 * 1024 * 1024


def atomic_write(path: Path, data: bytes, mode: int = 0o644) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    fd, temporary = tempfile.mkstemp(dir=path.parent)
    try:
        with os.fdopen(fd, "wb") as out:
            out.write(data)
            out.flush()
            os.fsync(out.fileno())
        os.chmod(temporary, mode)
        os.replace(temporary, path)
    finally:
        if os.path.exists(temporary):
            os.unlink(temporary)


def stored_zlib(raw: bytes) -> bytes:
    output = bytearray(b"\x78\x01")
    offset = 0
    while True:
        chunk = raw[offset:offset + 65535]
        final = offset + len(chunk) == len(raw)
        output.append(1 if final else 0)
        output.extend(len(chunk).to_bytes(2, "little"))
        output.extend((~len(chunk) & 0xFFFF).to_bytes(2, "little"))
        output.extend(chunk)
        if final:
            break
        offset += len(chunk)
    output.extend(zlib.adler32(raw).to_bytes(4, "big"))
    return bytes(output)


def split_object(raw: bytes) -> tuple[bytes, bytes]:
    header, payload = raw.split(b"\0", 1)
    kind, length = header.split(b" ", 1)
    if kind not in (b"blob", b"tree", b"commit") or int(length) != len(payload):
        raise ValueError("invalid Git object header")
    return kind, payload


class Mirror:
    def __init__(self, repo: Path):
        self.repo = repo
        if not (repo / "HEAD").exists():
            subprocess.run(["git", "init", "--bare", "--quiet", str(repo)], check=True)

    def object(self, oid: str, stream: bytes) -> None:
        raw = zlib.decompress(stream)
        kind, payload = split_object(raw)
        actual = hashlib.sha1(kind + b" " + str(len(payload)).encode() + b"\0" + payload).hexdigest()
        if actual != oid:
            raise ValueError(f"object hash mismatch: expected {oid}, got {actual}")
        atomic_write(self.repo / "objects" / oid[:2] / oid[2:], stream, 0o444)

    def push(self, bundle: bytes) -> int:
        if not bundle.startswith(b"SGITP01\0") or len(bundle) < 32:
            raise ValueError("invalid push bundle header")
        count = int.from_bytes(bundle[8:12], "little")
        pos = 12
        for _ in range(count):
            if pos + 24 > len(bundle):
                raise ValueError("truncated push object header")
            oid = bundle[pos:pos + 20].hex()
            length = int.from_bytes(bundle[pos + 20:pos + 24], "little")
            pos += 24
            if length == 0 or pos + length > len(bundle):
                raise ValueError("truncated push object body")
            self.object(oid, bundle[pos:pos + length])
            pos += length
        if pos + 20 != len(bundle):
            raise ValueError("push bundle has no unique tip")
        self.update_ref("refs/heads/master", bundle[pos:pos + 20].hex())
        return count

    def update_ref(self, name: str, oid: str) -> None:
        object_path = self.repo / "objects" / oid[:2] / oid[2:]
        kind, _ = split_object(zlib.decompress(object_path.read_bytes()))
        if kind != b"commit":
            raise ValueError("ref target is not a commit")
        subprocess.run(["git", "--git-dir", str(self.repo), "fsck", "--no-dangling"], check=True)
        ref_path = self.repo / name
        if ref_path.exists():
            previous = ref_path.read_text().strip()
            if HEX40.fullmatch(previous):
                subprocess.run(
                    ["git", "--git-dir", str(self.repo), "merge-base", "--is-ancestor", previous, oid],
                    check=True,
                )
        atomic_write(self.repo / name, (oid + "\n").encode())

    def size(self) -> int:
        return sum(p.stat().st_size for p in (self.repo / "objects").rglob("*") if p.is_file())


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--repo", type=Path, required=True)
    parser.add_argument("--bind", default="127.0.0.1")
    parser.add_argument("--port", type=int, default=9418)
    args = parser.parse_args()
    mirror = Mirror(args.repo)

    class Handler(BaseHTTPRequestHandler):
        def do_GET(self) -> None:
            try:
                if self.path == "/refs/heads/master":
                    body = (mirror.repo / "refs/heads/master").read_bytes()
                elif self.path.startswith("/objects/"):
                    oid = self.path.removeprefix("/objects/")
                    if not HEX40.fullmatch(oid):
                        raise ValueError("invalid object id")
                    compressed = (mirror.repo / "objects" / oid[:2] / oid[2:]).read_bytes()
                    body = stored_zlib(zlib.decompress(compressed))
                else:
                    raise FileNotFoundError(self.path)
                self.send_response(200)
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)
            except (OSError, ValueError, zlib.error) as error:
                body = str(error).encode()
                self.send_response(404)
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

        def do_POST(self) -> None:
            try:
                length = int(self.headers.get("Content-Length", "0"))
                if length <= 0 or length > MAX_BODY:
                    raise ValueError("invalid Content-Length")
                body = self.rfile.read(length)
                if len(body) != length:
                    raise ValueError("short request body")
                if self.path == "/push":
                    count = mirror.push(body)
                    detail = f"pushed_objects={count} repo_bytes={mirror.size()}"
                elif self.path.startswith("/objects/"):
                    oid = self.path.removeprefix("/objects/")
                    if not HEX40.fullmatch(oid):
                        raise ValueError("invalid object id")
                    mirror.object(oid, body)
                    detail = f"object {oid}"
                elif self.path == "/refs/heads/master":
                    oid = body.decode().strip()
                    if not HEX40.fullmatch(oid):
                        raise ValueError("invalid ref target")
                    mirror.update_ref("refs/heads/master", oid)
                    detail = f"master={oid} repo_bytes={mirror.size()}"
                else:
                    raise ValueError("unknown endpoint")
                print(detail, flush=True)
                self.send_response(200)
                self.send_header("Content-Length", "0")
                self.end_headers()
            except (ValueError, zlib.error, OSError, subprocess.CalledProcessError) as error:
                print(f"rejected {self.path}: {error}", flush=True)
                message = str(error).encode()
                self.send_response(400)
                self.send_header("Content-Length", str(len(message)))
                self.end_headers()
                self.wfile.write(message)

        def log_message(self, fmt: str, *values: object) -> None:
            return

    server = HTTPServer((args.bind, args.port), Handler)
    print(f"SemOS Git mirror {args.repo} on {args.bind}:{args.port}", flush=True)
    server.serve_forever()


if __name__ == "__main__":
    main()
