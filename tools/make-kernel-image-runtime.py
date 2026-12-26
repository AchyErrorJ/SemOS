#!/usr/bin/env python3
import argparse
import io
from pathlib import Path
import shlex
import subprocess
import tarfile


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--deps", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()

    root = args.deps / "libsemantic_os_x86_64-selfdev.rlib"
    if not root.is_file():
        raise SystemExit(f"missing {root}")

    asm_files = []
    for rlib in sorted(args.deps.glob("*.rlib")):
        members = subprocess.check_output(["ar", "t", str(rlib)], text=True).splitlines()
        for member in members:
            if not member.endswith(".asm.o"):
                continue
            data = subprocess.check_output(["ar", "p", str(rlib), member])
            name = f"runtime-import/asm/{len(asm_files):03}-{rlib.stem}.o"
            asm_files.append((name, data))

    command = [
        "semos-kernel-link",
        "/tmp/semantic-os-x86_64-onbox",
        "/src/deps/libsemantic_os_x86_64-selfdev.rlib",
    ]
    command.extend(
        f"/src/deps/{path.name}"
        for path in sorted(args.deps.glob("*.rlib"))
        if path != root
    )
    command.extend(f"/src/{name}" for name, _ in asm_files)
    plan = (shlex.join(command) + "\n").encode()

    args.output.parent.mkdir(parents=True, exist_ok=True)
    with tarfile.open(args.output, "w", format=tarfile.USTAR_FORMAT) as tar:
        for name, data in [("runtime-import/kernel-image-link.plan", plan), *asm_files]:
            info = tarfile.TarInfo(name)
            info.mode = 0o644
            info.size = len(data)
            info.mtime = 0
            tar.addfile(info, io.BytesIO(data))

    print(f"assembly objects: {len(asm_files)}")
    print(f"link plan arguments: {len(command)}")
    print(f"runtime archive: {args.output} ({args.output.stat().st_size} bytes)")


if __name__ == "__main__":
    main()
