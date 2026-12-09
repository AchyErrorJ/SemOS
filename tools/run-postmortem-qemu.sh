#!/usr/bin/env bash
# Three-boot postmortem proof: A arms panic-only B; B crashes and snapshots;
# the chainstub automatically returns to A, which reads PANICLOG at tier 0.
set -uo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
OUTD="$ROOT/out"
DISK="$OUTD/postmortem-disk.img"
IMGA="$OUTD/postmortem-image-a.img"
KB="$OUTD/postmortem-kernel-b.elf"
QEMUR="$HOME/qemu-root/usr"
export LD_LIBRARY_PATH="$QEMUR/lib/x86_64-linux-gnu:$HOME/qemu-root/lib/x86_64-linux-gnu"
QEMU="$QEMUR/bin/qemu-system-x86_64"
OVMF_CODE="$QEMUR/share/OVMF/OVMF_CODE_4M.fd"
OVMF_VARS=/tmp/OVMF_VARS_POSTMORTEM.fd
NETLOG=/tmp/postmortem-netlog.bin
CPU_ARGS=(-cpu max)
if [ -r /dev/kvm ] && [ -w /dev/kvm ]; then CPU_ARGS=(-enable-kvm -cpu host); fi

for f in "$IMGA" "$KB" "$OUTD/sysroot.img" "$OVMF_CODE"; do
  [ -f "$f" ] || { echo "missing $f"; exit 1; }
done
rm -f "$DISK" "$NETLOG"
python3 "$ROOT/tools/make-rebuild-disk.py" "$DISK" "$KB" POSTMORTEM-B || exit 1

python3 - "$NETLOG" <<'PY' &
import socket, sys, time
s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
s.bind(("0.0.0.0", 9000))
s.settimeout(1)
end = time.time() + 900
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
  rm -f /tmp/pm.in /tmp/pm.out "$log"
  mkfifo /tmp/pm.in /tmp/pm.out
  cat /tmp/pm.out > "$log" &
  local catpid=$!
  setsid nohup "$QEMU" "${CPU_ARGS[@]}" -m 2048 \
    -drive if=pflash,format=raw,readonly=on,file="$OVMF_CODE" \
    -drive if=pflash,format=raw,file="$OVMF_VARS" \
    -drive format=raw,file="$IMGA" \
    -drive id=sysdisk,file="$OUTD/sysroot.img",if=none,format=raw \
    -device ich9-ahci,id=ahci -device ide-hd,drive=sysdisk,bus=ahci.0 \
    -drive if=virtio,format=raw,file="$DISK" \
    -netdev user,id=n0 -device e1000e,netdev=n0 \
    -serial pipe:/tmp/pm -display none -no-reboot \
    < /dev/null > /dev/null 2>&1 &
  local qpid=$! seen=1 gate_count=0
  for _ in $(seq 1 360); do
    local n
    n=$(grep -ac 'trial kernel' "$log" 2>/dev/null || true); n=${n:-0}
    if [ "$n" -gt "$gate_count" ]; then
      printf 'y' > /tmp/pm.in
      gate_count=$n
    fi
    if grep -aqE "$regex" "$log" 2>/dev/null; then seen=0; break; fi
    if ! kill -0 "$qpid" 2>/dev/null; then break; fi
    sleep 1
  done
  sleep 3
  kill "$qpid" "$catpid" 2>/dev/null
  wait "$qpid" 2>/dev/null
  return "$seen"
}

fail() {
  echo "$1"
  grep -a 'chainstub\|rebuild\|panic\|PANIC\|postmortem' "$2" | tail -60
  exit 1
}

echo "===== boot 1: A stages and arms panic-only B ====="
boot /tmp/pm-boot1.log 'boot-next armed' || fail "boot1 FAIL" /tmp/pm-boot1.log
grep -aq 'build POSTMORTEM-A' /tmp/pm-boot1.log || fail "boot1 was not A" /tmp/pm-boot1.log

echo "===== boot 2: B panics and commits PANICLOG ====="
boot /tmp/pm-boot2.log 'panic-dump.*sectors written' || fail "boot2 FAIL" /tmp/pm-boot2.log
grep -aq 'build POSTMORTEM-B' /tmp/pm-boot2.log || fail "boot2 was not B" /tmp/pm-boot2.log
grep -aq 'SEMOS_DELIBERATE_TRIAL_PANIC' /tmp/pm-boot2.log || fail "deliberate panic missing" /tmp/pm-boot2.log

echo "===== boot 3: automatic fallback A reads the panic ====="
boot /tmp/pm-boot3.log 'fallback issued tier-0 paniclog read' || fail "boot3 FAIL" /tmp/pm-boot3.log
grep -aq 'record -> REVERTED' /tmp/pm-boot3.log || fail "chainstub did not revert" /tmp/pm-boot3.log
grep -aq 'build POSTMORTEM-A' /tmp/pm-boot3.log || fail "boot3 was not A" /tmp/pm-boot3.log
grep -aq 'PANICLOG version=1' /tmp/pm-boot3.log || fail "paniclog header missing" /tmp/pm-boot3.log
grep -aq 'SEMOS_DELIBERATE_TRIAL_PANIC' /tmp/pm-boot3.log || fail "recovered panic reason missing" /tmp/pm-boot3.log

grep -aq 'continuous stream' "$NETLOG" || fail "continuous netlog startup missing" /tmp/pm-boot2.log
grep -aq 'deliberate trial panic follows' "$NETLOG" || fail "live trial output missing from UDP receiver" /tmp/pm-boot2.log
grep -aq 'SEMOS_DELIBERATE_TRIAL_PANIC' "$NETLOG" || fail "panic-time UDP flush missing" /tmp/pm-boot2.log

python3 - "$DISK" <<'PY'
import pathlib, sys
p = pathlib.Path(sys.argv[1])
with p.open("rb") as f:
    f.seek(-130 * 512, 2)
    header = f.read(512)
assert header[:8] == b"PANICLOG", header[:16]
assert b"SEMOS_DELIBERATE_TRIAL_PANIC" in header, header[28:412]
print("host PANICLOG header and reason verified")
PY

grep -ah 'boot-next armed\|TRIAL boot\|SEMOS_DELIBERATE\|panic-dump\|REVERTED\|PANICLOG version\|fallback issued' /tmp/pm-boot*.log | tail -30
echo "VERDICT: PASS"
