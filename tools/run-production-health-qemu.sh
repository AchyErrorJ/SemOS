#!/usr/bin/env bash
# Two-boot production trial proof, including disk R/W, process/syscall checks,
# continuous UDP logging, and the persistent trial-health snapshot.
set -uo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
OUTD="$ROOT/out"
DISK="$OUTD/production-health-disk.img"
IMGA="$OUTD/production-health-image-a.img"
KB="$OUTD/production-health-kernel-b.elf"
QEMUR="$HOME/qemu-root/usr"
export LD_LIBRARY_PATH="$QEMUR/lib/x86_64-linux-gnu:$HOME/qemu-root/lib/x86_64-linux-gnu"
QEMU="$QEMUR/bin/qemu-system-x86_64"
OVMF_CODE="$QEMUR/share/OVMF/OVMF_CODE_4M.fd"
OVMF_VARS=/tmp/OVMF_VARS_PRODUCTION_HEALTH.fd
NETLOG=/tmp/production-health-netlog.bin
CPU_ARGS=(-cpu max)
if [ -r /dev/kvm ] && [ -w /dev/kvm ]; then CPU_ARGS=(-enable-kvm -cpu host); fi

for f in "$IMGA" "$KB" "$OUTD/sysroot.img" "$OVMF_CODE"; do
  [ -f "$f" ] || { echo "missing $f"; exit 1; }
done
rm -f "$DISK" "$NETLOG"
python3 "$ROOT/tools/make-rebuild-disk.py" "$DISK" "$KB" PRODUCTION-B || exit 1

python3 - "$NETLOG" <<'PY' &
import socket, sys, time
s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
s.bind(("0.0.0.0", 9000))
s.settimeout(1)
end = time.time() + 600
with open(sys.argv[1], "wb", buffering=0) as out:
    while time.time() < end:
        try:
            data, _ = s.recvfrom(65535)
        except TimeoutError:
            continue
        out.write(data)
PY
receiver=$!
cleanup() {
  kill "$receiver" 2>/dev/null || true
  wait "$receiver" 2>/dev/null || true
}
trap cleanup EXIT

boot() {
  local log="$1" regex="$2"
  cp "$QEMUR/share/OVMF/OVMF_VARS_4M.fd" "$OVMF_VARS"
  rm -f /tmp/ph.in /tmp/ph.out "$log"
  mkfifo /tmp/ph.in /tmp/ph.out
  cat /tmp/ph.out > "$log" &
  local catpid=$!
  setsid nohup "$QEMU" "${CPU_ARGS[@]}" -m 2048 \
    -drive if=pflash,format=raw,readonly=on,file="$OVMF_CODE" \
    -drive if=pflash,format=raw,file="$OVMF_VARS" \
    -drive format=raw,file="$IMGA" \
    -drive id=sysdisk,file="$OUTD/sysroot.img",if=none,format=raw \
    -device ich9-ahci,id=ahci -device ide-hd,drive=sysdisk,bus=ahci.0 \
    -drive if=virtio,format=raw,file="$DISK" \
    -netdev user,id=n0 -device e1000e,netdev=n0 \
    -serial pipe:/tmp/ph -display none -no-reboot \
    < /dev/null > /dev/null 2>&1 &
  local qpid=$! seen=1 gate_count=0
  for _ in $(seq 1 360); do
    local n
    n=$(grep -ac 'trial kernel' "$log" 2>/dev/null || true); n=${n:-0}
    if [ "$n" -gt "$gate_count" ]; then
      printf 'y' > /tmp/ph.in
      gate_count=$n
    fi
    if grep -aqE "$regex" "$log" 2>/dev/null; then seen=0; break; fi
    if ! kill -0 "$qpid" 2>/dev/null; then break; fi
    sleep 1
  done
  sleep 2
  kill "$qpid" "$catpid" 2>/dev/null
  wait "$qpid" 2>/dev/null
  return "$seen"
}

fail() {
  echo "$1"
  grep -a 'chainstub\|rebuild\|health\|panic\|PANIC' "$2" | tail -60
  exit 1
}

boot /tmp/ph-boot1.log 'boot-next armed' || fail "boot1 FAIL" /tmp/ph-boot1.log
grep -aq 'build PRODUCTION-A' /tmp/ph-boot1.log || fail "not production A" /tmp/ph-boot1.log

boot /tmp/ph-boot2.log 'DEMO 94\] PASS' || fail "boot2 FAIL" /tmp/ph-boot2.log
grep -aq 'build PRODUCTION-B' /tmp/ph-boot2.log || fail "not production B" /tmp/ph-boot2.log
grep -aq 'production health gate' /tmp/ph-boot2.log || fail "production task missing" /tmp/ph-boot2.log
grep -aq 'trial is HEALTHY' /tmp/ph-boot2.log || fail "production HEALTHY missing" /tmp/ph-boot2.log
grep -aq 'health postmortem_snapshot=true overall=true' /tmp/ph-boot2.log || fail "persistent health snapshot missing" /tmp/ph-boot2.log
grep -aq 'disk_rw=true.*syscalls=true.*netlog=true' /tmp/ph-boot2.log || fail "expanded health checks did not pass" /tmp/ph-boot2.log
grep -aq 'production-health-test.*typed keep' /tmp/ph-boot2.log || fail "feeder ordering missing" /tmp/ph-boot2.log
grep -aq 'health netlog marker tag=PRODUCTION-B' "$NETLOG" || fail "live UDP health marker missing" /tmp/ph-boot2.log

grep -ah 'chainstub\|production health gate\|health checks\|health postmortem\|trial is HEALTHY\|production-health-test\|DEMO 94\] PASS' /tmp/ph-boot*.log
echo "VERDICT: PASS"
