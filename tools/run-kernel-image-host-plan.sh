#!/usr/bin/env bash
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"
GIT_HASH="$(git rev-parse --short HEAD)"
GIT_DIRTY="$(git status --porcelain | wc -l)"
if [ "$GIT_DIRTY" -ne 0 ]; then GIT_DIRTY="-dirty"; else GIT_DIRTY=""; fi
export SEMOS_BUILD_TAG="${SEMOS_BUILD_TAG:-host-${GIT_HASH}${GIT_DIRTY}}"
export SEMOS_BUILD_DATE="${SEMOS_BUILD_DATE:-$(date -u +%Y-%m-%dT%H:%M:%SZ)}"
echo "Kernel image build tag: ${SEMOS_BUILD_TAG}"
echo "Kernel image build date: ${SEMOS_BUILD_DATE}"
WORK=/tmp/semos-kernel-image-host-plan
SYSROOT="$ROOT/user-programs/rustc-host/sysroot-test/target/x86_64-unknown-none/release/deps"
OUT=/tmp/semos-kernel-image-host

python3 tools/make-kernel-core-plan.py --skip-cargo --kernel-image
rm -rf "$WORK"
mkdir -p "$WORK/src"
tar -xf out/semos-kernel-image-source.tar -C "$WORK/src"
python3 - <<'PY' > /tmp/semos-host-kernel-image-plan.log 2>&1
import os, shlex, subprocess
from pathlib import Path
root = Path('/tmp/semos-kernel-image-host-plan/src')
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
for raw in Path('out/kernel-image.plan').read_text().splitlines():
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
print('HOST KERNEL IMAGE PLAN PASS')
PY

(cd tools/semos-kernel-link && cargo build --release)
ROOT_RLIB="$WORK/src/deps/libsemantic_os_x86_64-selfdev.rlib"
mapfile -t RLIBS < <(find "$WORK/src/deps" -maxdepth 1 -name '*.rlib' ! -name 'libsemantic_os_x86_64-selfdev.rlib' | sort)
RLIBS+=(
  "$SYSROOT/libcore-53344cc650ffcdf9.rlib"
  "$SYSROOT/libcompiler_builtins-fb74582bf62b1baa.rlib"
  "$SYSROOT/liballoc-custom.rlib"
)
RUNTIME_CANDIDATES=("$HOME/.rustup/toolchains/stable-x86_64-unknown-linux-gnu/lib/rustlib/x86_64-unknown-none/lib"/libcompiler_builtins-*.rlib)
RLIBS+=("${RUNTIME_CANDIDATES[0]}")
tools/semos-kernel-link/target/release/semos-kernel-link "$OUT" "$ROOT_RLIB" "${RLIBS[@]}"
python3 tools/make-kernel-image-runtime.py \
  --deps "$WORK/src/deps" \
  --output "$ROOT/out/semos-kernel-image-runtime.tar"
(cd x86_64-runner && cargo run --release -- "$OUT")
readelf -h "$OUT"
sha256sum "$OUT" "$OUT.img"
echo 'VERDICT: PASS'
