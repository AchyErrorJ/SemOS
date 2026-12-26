#!/usr/bin/env bash
# SemOS-native Git: deferred push, catch-up, SemFS reboot persistence, and
# compatibility with real git fsck/log on the host's bare mirror.
set -uo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
SEMOS_BUILD="$ROOT/tools/semos-build/semos-build"
mkdir -p "$(dirname "$SEMOS_BUILD")"
rustc --edition=2021 -o "$SEMOS_BUILD" "$ROOT/tools/semos-build/src/main.rs" || exit 1
IMG="$ROOT/kernel-x86_64/target/x86_64-unknown-none/release/semantic-os-x86_64.img"
DISK="$ROOT/out/git-test-disk.img"
REPO=/tmp/sem-git-qemu-mirror.git
QEMUR="$HOME/qemu-root/usr"
QEMU="$QEMUR/bin/qemu-system-x86_64"
OVMF_CODE="$QEMUR/share/OVMF/OVMF_CODE_4M.fd"
OVMF_VARS=/tmp/OVMF_VARS_GIT.fd
CPU_ARGS=(-cpu max)
if [ -r /dev/kvm ] && [ -w /dev/kvm ]; then CPU_ARGS=(-enable-kvm -cpu host); fi

for f in "$IMG" "$ROOT/out/sysroot.img" "$OVMF_CODE"; do
  [ -f "$f" ] || { echo "missing $f"; exit 1; }
done
rm -f "$DISK"
rm -rf "$REPO" /tmp/sem-git-qemu-server.log
"$SEMOS_BUILD" make-rebuild-disk "$DISK" || exit 1

boot() {
  local log="$1"
  cp "$QEMUR/share/OVMF/OVMF_VARS_4M.fd" "$OVMF_VARS"
  rm -f /tmp/sg.in /tmp/sg.out "$log"
  mkfifo /tmp/sg.in /tmp/sg.out
  cat /tmp/sg.out > "$log" &
  CATPID=$!
  setsid nohup "$QEMU" "${CPU_ARGS[@]}" -m 2048 \
    -drive if=pflash,format=raw,readonly=on,file="$OVMF_CODE" \
    -drive if=pflash,format=raw,file="$OVMF_VARS" \
    -drive format=raw,file="$IMG" \
    -drive id=sysdisk,file="$ROOT/out/sysroot.img",if=none,format=raw \
    -device ich9-ahci,id=ahci -device ide-hd,drive=sysdisk,bus=ahci.0 \
    -drive if=virtio,format=raw,file="$DISK" \
    -netdev user,id=n0 -device e1000e,netdev=n0 \
    -serial pipe:/tmp/sg -display none -no-reboot \
    < /dev/null > /dev/null 2>&1 &
  QPID=$!
  for _ in $(seq 1 120); do
    grep -aq 'sem-sh\$' "$log" 2>/dev/null && return 0
    kill -0 "$QPID" 2>/dev/null || return 1
    sleep 1
  done
  return 1
}

stop_boot() {
  kill "$QPID" "$CATPID" 2>/dev/null
  wait "$QPID" 2>/dev/null
}

send() {
  printf '%s\n' "$1" > /tmp/sg.in
  sleep 2
}

wait_for() {
  local log="$1" pattern="$2"
  for _ in $(seq 1 120); do
    grep -aq "$pattern" "$log" 2>/dev/null && return 0
    sleep 1
  done
  echo "missing $pattern in $log"
  return 1
}

fail() {
  echo "$1"
  tail -80 "$2"
  stop_boot
  exit 1
}

echo '===== boot 1: offline commit queues; second commit catches up ====='
boot /tmp/sg-boot1.log || fail "boot1 did not reach shell" /tmp/sg-boot1.log
wait_for /tmp/sg-boot1.log 'outgoing 1' || fail "outgoing queue missing" /tmp/sg-boot1.log

"$SEMOS_BUILD" git-mirror-server --repo "$REPO" --bind 127.0.0.1 --port 9419 \
  > /tmp/sem-git-qemu-server.log 2>&1 &
SERVER=$!
trap 'kill "$SERVER" 2>/dev/null || true' EXIT
sleep 1
wait_for /tmp/sg-boot1.log 'pushed ' || fail "catch-up push failed" /tmp/sg-boot1.log
wait_for /tmp/sg-boot1.log 'second SemOS commit' || fail "on-box log missing" /tmp/sg-boot1.log
wait_for /tmp/sg-boot1.log 'script complete' || fail "boot1 feeder incomplete" /tmp/sg-boot1.log
stop_boot

echo '===== boot 2: SemFS preserves repository and cleared queue ====='
boot /tmp/sg-boot2.log || fail "boot2 did not reach shell" /tmp/sg-boot2.log
wait_for /tmp/sg-boot2.log 'first SemOS commit' || fail "history did not persist" /tmp/sg-boot2.log
wait_for /tmp/sg-boot2.log 'outgoing 0' || fail "queue did not stay cleared" /tmp/sg-boot2.log
wait_for /tmp/sg-boot2.log 'script complete' || fail "boot2 feeder incomplete" /tmp/sg-boot2.log
stop_boot

git --git-dir="$REPO" fsck --no-dangling || exit 1
git --git-dir="$REPO" log --oneline --all || exit 1
git --git-dir="$REPO" cat-file -p master:hello.txt || exit 1
"$SEMOS_BUILD" raw git-mirror-size "$REPO"
grep -a 'pushed \|outgoing ' /tmp/sg-boot*.log
echo 'VERDICT: PASS'
