#!/usr/bin/env python3
import argparse
import io
from pathlib import Path
import shlex
import subprocess
import tarfile


def artifact_name(command):
    args = shlex.split(command)
    if not args or args[0] != "semos-rustc":
        return None
    crate = args[args.index("--crate-name") + 1]
    extra = ""
    for index, arg in enumerate(args[:-1]):
        if arg == "-C" and args[index + 1].startswith("extra-filename="):
            extra = args[index + 1].split("=", 1)[1]
    return f"lib{crate}{extra}"


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--plan", type=Path, required=True)
    parser.add_argument("--mirror", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()

    artifacts = {}
    if args.mirror.is_dir() and subprocess.run(
        ["git", f"--git-dir={args.mirror}", "cat-file", "-e", "master"],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    ).returncode == 0:
        archive = subprocess.check_output(
            ["git", f"--git-dir={args.mirror}", "archive", "--format=tar", "master"]
        )
        with tarfile.open(fileobj=io.BytesIO(archive), mode="r:") as tar:
            for member in tar.getmembers():
                if not member.isfile():
                    continue
                name = Path(member.name).name
                if not name.endswith((".rlib", ".rmeta")):
                    continue
                data = tar.extractfile(member).read()
                artifacts[name] = data

    commands = []
    for raw in args.plan.read_text().splitlines():
        fields = shlex.split(raw)
        if fields and fields[0] == "semos-rustc":
            stem = artifact_name(raw)
            if f"{stem}.rlib" in artifacts:
                continue
        commands.append(raw)

    plan = [
        "sem-git init /checkpoint",
        "sem-git remote /checkpoint 10.0.2.2:9419",
    ]
    remaining = 0
    committed = 0
    for raw in commands:
        plan.append(raw)
        fields = shlex.split(raw)
        if not fields or fields[0] != "semos-rustc":
            continue
        remaining += 1
        stem = artifact_name(raw)
        plan.append(f"cp /src/deps/{stem}.rlib /checkpoint/{stem}.rlib")
        plan.append(f"cp /src/deps/{stem}.rmeta /checkpoint/{stem}.rmeta")
        if remaining % 5 == 0:
            committed += 1
            plan.append(f"sem-git commit /checkpoint checkpoint {committed}")
    if remaining % 5 != 0:
        plan.append("sem-git commit /checkpoint checkpoint final")

    args.output.parent.mkdir(parents=True, exist_ok=True)
    with tarfile.open(args.output, "w", format=tarfile.USTAR_FORMAT) as tar:
        entries = [("kernel-image-resume.plan", "\n".join(plan).encode() + b"\n")]
        entries.extend((f"deps/{name}", data) for name, data in sorted(artifacts.items()))
        for name, data in entries:
            info = tarfile.TarInfo(name)
            info.mode = 0o644
            info.size = len(data)
            info.mtime = 0
            tar.addfile(info, io.BytesIO(data))

    print(f"checkpoint artifacts: {len(artifacts)}")
    print(f"remaining crate invocations: {remaining}")
    print(f"resume archive: {args.output} ({args.output.stat().st_size} bytes)")


if __name__ == "__main__":
    main()
