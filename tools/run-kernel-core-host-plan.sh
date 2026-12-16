#!/usr/bin/env bash
# Validate every generated kernel-core invocation with rustc-host before
# running the much slower SemOS guest harness.
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"
python3 tools/make-kernel-core-plan.py --skip-cargo
rm -rf /tmp/semos-kernel-host-plan
mkdir -p /tmp/semos-kernel-host-plan/src
tar -xf out/semos-kernel-core-source.tar -C /tmp/semos-kernel-host-plan/src
python3 - <<'PY' > /tmp/semos-host-kernel-plan.log 2>&1
import os, shlex, subprocess
from pathlib import Path
root = Path('/tmp/semos-kernel-host-plan/src')
sysroot = Path('user-programs/rustc-host/sysroot-test/target/x86_64-unknown-none/release/deps')
def mapped(value):
    if value.startswith('/src/'):
        return str(root) + value[4:]
    if value.startswith('/sysroot/'):
        return str(sysroot) + value[8:]
    return value.replace('=/src/', f'={root}/').replace('=/sysroot/', f'={sysroot}/')
compiler = 'user-programs/rustc-host/target/x86_64-unknown-linux-gnu/release/rustc-host'
extra = [
    '--extern', f'core={sysroot}/libcore-53344cc650ffcdf9.rmeta',
    '--extern', f'compiler_builtins={sysroot}/libcompiler_builtins-fb74582bf62b1baa.rmeta',
    '--extern', f'alloc={sysroot}/liballoc-custom.rmeta',
    '-L', f'dependency={sysroot}',
]
env = os.environ.copy()
env['RUSTC_BOOTSTRAP'] = '1'
for raw in Path('out/kernel-core.plan').read_text().splitlines():
    args = shlex.split(raw)
    if args[0] == 'echo':
        print(raw, flush=True)
        continue
    if args[0] == 'env':
        key, value = args[1].split('=', 1)
        env[key] = mapped(value)
        continue
    if args[0] != 'semos-rustc':
        raise RuntimeError(raw)
    args = [mapped(arg) for arg in args[1:]]
    subprocess.run([compiler, *extra, *args], env=env, check=True)
print('HOST KERNEL CORE PLAN PASS')
PY

RLIB=/tmp/semos-kernel-host-plan/src/deps/libkernel_core-57376f4dd00e82bd.rlib
SYSROOT="$ROOT/user-programs/rustc-host/sysroot-test/target/x86_64-unknown-none/release/deps"
test -f "$RLIB"
ar t "$RLIB"
sha256sum out/semos-kernel-core-source.tar "$RLIB"
RUSTC_BOOTSTRAP=1 user-programs/rustc-host/target/x86_64-unknown-linux-gnu/release/rustc-host \
  --crate-name kernel_core_smoke --crate-type lib --edition=2021 --emit=metadata \
  -o /tmp/kernel-core-smoke-host.rmeta \
  user-programs/semos-rustc/test-sources/kernel-core-smoke.rs \
  --extern "core=$SYSROOT/libcore-53344cc650ffcdf9.rmeta" \
  --extern "compiler_builtins=$SYSROOT/libcompiler_builtins-fb74582bf62b1baa.rmeta" \
  --extern "alloc=$SYSROOT/liballoc-custom.rmeta" \
  --extern "kernel_core=$RLIB" \
  -L "dependency=$SYSROOT" -L dependency=/tmp/semos-kernel-host-plan/src/deps \
  --target x86_64-unknown-none
ls -lh "$RLIB" /tmp/kernel-core-smoke-host.rmeta
echo 'VERDICT: PASS'
