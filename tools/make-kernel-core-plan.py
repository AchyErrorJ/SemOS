#!/usr/bin/env python3
import argparse
import io
import os
from pathlib import Path
import re
import shlex
import shutil
import subprocess
import tarfile

REPO = Path(__file__).resolve().parent.parent
KERNEL_CORE = REPO / "kernel-core"
KERNEL_X86 = REPO / "kernel-x86_64"
WORK = Path("/tmp/semos-kernel-serial-plan")
LOG = Path("/tmp/semos-kernel-serial-plan.log")
IMAGE_MODE = False
SYSROOT_CRATES = {"core", "alloc", "compiler_builtins"}


def build_plan_log(skip_cargo):
    if skip_cargo:
        return
    shutil.rmtree(WORK, ignore_errors=True)
    env = os.environ.copy()
    env["CARGO_TARGET_DIR"] = str(WORK)
    env["RUSTFLAGS"] = '--cfg curve25519_dalek_backend="serial" --cfg polyval_force_soft'
    with LOG.open("w") as output:
        subprocess.run(
            [
                "cargo",
                "-Zbuild-std=core,alloc,compiler_builtins",
                "build",
                "--release",
                "--target",
                "x86_64-unknown-none",
                "-vv",
                *(["--features", "autocompile"] if IMAGE_MODE else []),
            ],
            cwd=KERNEL_X86 if IMAGE_MODE else KERNEL_CORE,
            env=env,
            stdout=output,
            stderr=subprocess.STDOUT,
            check=True,
        )


def parse_invocations():
    text = LOG.read_text()
    invocations = []
    for line in text.splitlines():
        if "/bin/rustc " not in line or "--crate-name" not in line:
            continue
        args = shlex.split(line.split("/bin/rustc ", 1)[1].rstrip("`"))
        if "--target" not in args:
            continue
        if args[args.index("--target") + 1] != "x86_64-unknown-none":
            continue
        crate = args[args.index("--crate-name") + 1]
        if crate in SYSROOT_CRATES:
            continue
        env = {}
        for key in ENV_KEYS | {"CARGO_MANIFEST_DIR", "CARGO_MANIFEST_PATH"}:
            match = re.search(rf"\b{key}=([^\s]+)", line)
            if match:
                env[key] = match.group(1).strip("'\"")
        source = Path(next(arg for arg in args if arg.endswith(".rs")))
        if not source.is_absolute():
            source = (KERNEL_X86 if IMAGE_MODE else KERNEL_CORE) / source
        if "CARGO_MANIFEST_DIR" in env:
            package = Path(env["CARGO_MANIFEST_DIR"])
        else:
            package = next(
                parent for parent in source.parents if (parent / "Cargo.toml").is_file()
            )
        env.setdefault("CARGO_MANIFEST_DIR", str(package))
        invocations.append(
            {
                "crate": crate,
                "args": args,
                "env": env,
                "source": source,
                "package": package,
                "package_name": package.name,
            }
        )
    expected = "semantic_os_x86_64" if IMAGE_MODE else "kernel_core"
    if not invocations or invocations[-1]["crate"] != expected:
        raise RuntimeError(f"build plan does not end in {expected}")
    return invocations


def mapped_package(inv, root):
    if IMAGE_MODE:
        try:
            relative = inv["package"].relative_to(REPO)
        except ValueError:
            pass
        else:
            if relative.parts[0] in {"kernel-x86_64", "tools"}:
                return f"{root}/{relative}"
    return f"{root}/registry/{inv['package_name']}"


def mapped_out(inv, root):
    return f"{root}/out/{inv['package_name']}"


def mapped_source(inv, root):
    source = inv["source"]
    package = inv["package"]
    try:
        relative = source.relative_to(package)
    except ValueError:
        relative = source.relative_to(KERNEL_CORE)
        return f"{root}/kernel-core/{relative}"
    return f"{mapped_package(inv, root)}/{relative}"


def mapped_artifact(value, root):
    name = Path(value).name
    if name.endswith(".rlib"):
        name = name[:-5] + ".rmeta"
    if IMAGE_MODE and name.startswith("libkernel_core-"):
        name = "libkernel_core-selfdev.rmeta"
    if name.startswith("libcompiler_builtins-"):
        return f"/sysroot/{name}"
    return f"{root}/deps/{name}"


def rustc_command(inv, root):
    args = inv["args"]
    command = ["semos-rustc"]
    index = 0
    while index < len(args):
        arg = args[index]
        if arg.endswith(".rs"):
            command.append(mapped_source(inv, root))
            index += 1
        elif arg.startswith("--edition="):
            command.append(arg)
            index += 1
        elif arg.startswith("--emit="):
            command.append("--emit=metadata,link")
            index += 1
        elif arg.startswith("--error-format=") or arg.startswith("--json="):
            index += 1
        elif arg in {"--error-format", "--json"}:
            index += 2
        elif arg in {"--extern", "--crate-type", "-L", "--out-dir", "--emit", "--edition", "-C", "-Z"}:
            value = args[index + 1]
            index += 2
            if arg == "-Z":
                continue
            if arg == "--edition":
                command.extend([arg, value])
            elif arg == "--crate-type":
                if IMAGE_MODE and inv["crate"] == "semantic_os_x86_64":
                    value = "lib"
                command.extend([arg, value])
            elif arg == "--extern":
                if value.startswith("noprelude:"):
                    continue
                name, path = value.split("=", 1)
                if IMAGE_MODE and inv["crate"] == "x86_64" and name in {"dep_const_fn", "rustversion"}:
                    continue
                crate = name.rsplit("_core", 1)[0] if name == "ecdsa_core" else name
                if crate in SYSROOT_CRATES:
                    continue
                command.extend([arg, f"{name}={mapped_artifact(path, root)}"])
            elif arg == "-L":
                command.extend([arg, f"dependency={root}/deps"])
            elif arg == "--out-dir":
                command.extend([arg, f"{root}/deps"])
            elif arg == "--emit":
                command.extend([arg, "metadata,link"])
            elif (
                arg == "-C"
                and value.startswith("extra-filename=")
                and inv["crate"] in {"kernel_core", "semantic_os_x86_64"}
            ):
                # The final artifact is consumed by both acceptance harnesses.
                # Keep its path stable as kernel-core changes; dependency
                # filenames retain Cargo's hashes.
                command.extend([arg, "extra-filename=-selfdev"])
            elif IMAGE_MODE and arg == "-C" and value == "lto":
                continue
            elif IMAGE_MODE and inv["crate"] == "semantic_os_x86_64" and arg == "-C" and value.startswith("debuginfo="):
                command.extend([arg, "debuginfo=0"])
            elif arg == "-C" and (value.startswith("opt-level=") or value == "linker-plugin-lto"):
                if value.startswith("opt-level="):
                    command.extend([arg, "opt-level=0"])
            else:
                command.extend([arg, value])
        else:
            command.append(arg)
            index += 1
    if "polyval_force_soft" not in command:
        command.extend(["--cfg", "polyval_force_soft"])
    return shlex.join(command)


def artifact_stem(inv):
    extra = ""
    for index, arg in enumerate(inv["args"][:-1]):
        if arg == "-C" and inv["args"][index + 1].startswith("extra-filename="):
            extra = inv["args"][index + 1].split("=", 1)[1]
    if inv["crate"] in {"kernel_core", "semantic_os_x86_64"}:
        extra = "-selfdev"
    return f"lib{inv['crate']}{extra}"


ENV_KEYS = {
    "OUT_DIR",
    "CARGO_CRATE_NAME",
    "CARGO_MANIFEST_DIR",
    "CARGO_MANIFEST_PATH",
    "CARGO_PRIMARY_PACKAGE",
    "CARGO_PKG_NAME",
    "CARGO_PKG_VERSION",
    "CARGO_PKG_VERSION_MAJOR",
    "CARGO_PKG_VERSION_MINOR",
    "CARGO_PKG_VERSION_PATCH",
    "CARGO_PKG_VERSION_PRE",
}


def env_commands(inv, root):
    commands = []
    for key in sorted(ENV_KEYS):
        if key not in inv["env"]:
            continue
        value = inv["env"][key]
        if key == "OUT_DIR":
            value = mapped_out(inv, root)
        elif key == "CARGO_MANIFEST_DIR":
            value = mapped_package(inv, root)
        elif key == "CARGO_MANIFEST_PATH":
            value = f"{mapped_package(inv, root)}/Cargo.toml"
        commands.append(shlex.join(["env", f"{key}={value}"]))
    if IMAGE_MODE and inv["crate"] == "semantic_os_x86_64":
        for key in ("SEMOS_BUILD_TAG", "SEMOS_BUILD_DATE", "SEMOS_RUSTC_VERSION", "SEMOS_NETLOG_TARGET"):
            if key in os.environ:
                commands.append(shlex.join(["env", f"{key}={os.environ[key]}"]))
    return commands


def macro_prelude_source(path):
    text = path.read_text()
    pattern = re.compile(r"(?m)^([ \t]*)extern crate alloc;")
    match = pattern.search(text)
    if match:
        preceding = text[: match.start()].splitlines()[-4:]
        if not any("#[macro_use]" in line for line in preceding):
            text = pattern.sub(r"\1#[macro_use]\n\1extern crate alloc;", text, count=1)
    return text.encode()


def no_proc_macro_source(path):
    output = []
    make_const = False
    for line in path.read_text().splitlines():
        stripped = line.strip()
        if stripped in {'use dep_const_fn::const_fn;', '#[const_fn(cfg(not(feature = "memory_encryption")))]'}:
            continue
        if stripped.startswith('#[rustversion::attr('):
            make_const = True
            continue
        if make_const:
            line = line.replace(' fn ', ' const fn ', 1).replace('unsafe const fn', 'const unsafe fn')
            make_const = False
        output.append(line)
    return ('\n'.join(output) + '\n').encode()


def add_package_files(tar, inv):
    package = inv["package"]
    for path in sorted(package.rglob("*")):
        if not path.is_file():
            continue
        relative = path.relative_to(package)
        if relative.parts[0] in {"target", ".git"}:
            continue
        if IMAGE_MODE:
            arcname = f"{mapped_package(inv, '/src')}/".removeprefix("/src/") + str(relative)
        else:
            arcname = f"registry/{package.name}/{relative}"
        if IMAGE_MODE and package.name == "x86_64-0.15.4" and path.suffix == ".rs":
            contents = no_proc_macro_source(path)
        elif path == inv["source"]:
            contents = macro_prelude_source(path)
        else:
            tar.add(path, arcname=arcname, recursive=False, filter=tar_filter)
            continue
        info = tarfile.TarInfo(arcname)
        info.mode = 0o644
        info.size = len(contents)
        tar.addfile(tar_filter(info), fileobj=io.BytesIO(contents))
    if "OUT_DIR" in inv["env"]:
        out_dir = Path(inv["env"]["OUT_DIR"])
        if out_dir.is_dir():
            for path in sorted(out_dir.rglob("*")):
                if path.is_file():
                    relative = path.relative_to(out_dir)
                    tar.add(path, arcname=f"out/{package.name}/{relative}", recursive=False, filter=tar_filter)


def add_image_assets(tar):
    pattern = re.compile(r'include_(?:bytes|str)!\(\s*"([^"]+)"')
    seen = set()
    for source in sorted((KERNEL_X86 / "src").rglob("*.rs")):
        for match in pattern.finditer(source.read_text()):
            path = (source.parent / match.group(1)).resolve()
            if path in seen or not path.is_file():
                continue
            try:
                arcname = path.relative_to(REPO)
            except ValueError:
                continue
            tar.add(path, arcname=str(arcname), recursive=False, filter=tar_filter)
            seen.add(path)


def tar_filter(info):
    info.mtime = 0
    info.uid = 0
    info.gid = 0
    info.uname = ""
    info.gname = ""
    return info


def main():
    global IMAGE_MODE, WORK, LOG
    parser = argparse.ArgumentParser()
    parser.add_argument("--skip-cargo", action="store_true")
    parser.add_argument("--kernel-image", action="store_true")
    parser.add_argument("--root", default="/src")
    parser.add_argument("--archive")
    parser.add_argument("--plan")
    args = parser.parse_args()
    IMAGE_MODE = args.kernel_image
    if IMAGE_MODE:
        WORK = Path("/tmp/semos-kernel-image-serial-plan")
        LOG = Path("/tmp/semos-kernel-image-serial-plan.log")
    build_plan_log(args.skip_cargo)
    invocations = parse_invocations()
    root = args.root.rstrip("/")
    plan_name = "kernel-image" if IMAGE_MODE else "kernel-core"
    lines = []
    for index, inv in enumerate(invocations, 1):
        lines.append(f"echo [{plan_name}-plan] {index}/{len(invocations)} {inv['crate']}")
        lines.extend(env_commands(inv, root))
        lines.append(rustc_command(inv, root))
    lines.append(f"echo {plan_name.upper().replace('-', '_')}_BUILD_PASS")
    plan_path = Path(args.plan) if args.plan else REPO / "out" / f"{plan_name}.plan"
    plan_path.parent.mkdir(parents=True, exist_ok=True)
    plan_path.write_text("\n".join(lines) + "\n")

    export_lines = []
    for inv in invocations:
        extension = "rlib" if IMAGE_MODE else "rmeta"
        filename = f"{artifact_stem(inv)}.{extension}"
        export_lines.append(shlex.join(["cp", f"{root}/deps/{filename}", f"/tmp/{filename}"]))
    if not IMAGE_MODE:
        final_rlib = f"{artifact_stem(invocations[-1])}.rlib"
        export_lines.append(shlex.join(["cp", f"{root}/deps/{final_rlib}", f"/tmp/{final_rlib}"]))
    export_lines.append(f"echo ok > /tmp/{plan_name}-export.ok")
    export_path = plan_path.with_name(f"{plan_name}-export.plan")
    export_path.write_text("\n".join(export_lines) + "\n")

    archive_path = Path(args.archive) if args.archive else REPO / "out" / f"semos-{plan_name}-source.tar"
    archive_path.parent.mkdir(parents=True, exist_ok=True)
    with tarfile.open(archive_path, "w", format=tarfile.USTAR_FORMAT, dereference=True) as tar:
        seen = set()
        for inv in invocations:
            if inv["package"] not in seen:
                add_package_files(tar, inv)
                seen.add(inv["package"])
        if IMAGE_MODE:
            add_image_assets(tar)
        for directory in ["deps", "out"]:
            info = tarfile.TarInfo(directory)
            info.type = tarfile.DIRTYPE
            info.mode = 0o755
            tar.addfile(tar_filter(info))
        tar.add(plan_path, arcname=f"{plan_name}.plan", filter=tar_filter)
        tar.add(export_path, arcname=f"{plan_name}-export.plan", filter=tar_filter)
    print(f"planned {len(invocations)} crates")
    print(f"archive: {archive_path} ({archive_path.stat().st_size} bytes)")
    print(f"plan: {plan_path}")


if __name__ == "__main__":
    main()
