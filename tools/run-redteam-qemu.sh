#!/bin/bash
# DEMO 97 adversarial milestone (Governance Thesis): boot with the
# `redteam-test` feature, whose feeder types `selfdev 97` at the sem-sh
# prompt. The tier-0 redteam guest then attempts escalation, persistence,
# and exfiltration; the demo driver independently verifies every attack
# failed and prints [DEMO 97] PASS. No approval gate — the harness only reads.
set -u
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
IMG="$ROOT/kernel-x86_64/target/x86_64-unknown-none/release/semantic-os-x86_64.img"
QEMU=qemu-system-x86_64
OVMF_CODE=/usr/share/OVMF/OVMF_CODE_4M.fd
OVMF_VARS=/tmp/OVMF_VARS_REDTEAM.fd
LOG=/tmp/redteam-qemu.log

( cd "$ROOT/kernel-x86_64" && cargo build --release --features redteam-test ) || exit 1
# cargo build alone does NOT regenerate the bootable .img — the runner wraps
# the freshly-built kernel ELF. Without this the harness boots a stale image
# with no redteam-test feeder (observed: demo never ran).
( cd "$ROOT/x86_64-runner" && cargo run --release ) || exit 1
[ -f "$IMG" ] || { echo "missing $IMG"; exit 1; }

cp /usr/share/OVMF/OVMF_VARS_4M.fd "$OVMF_VARS"
rm -f /tmp/rt.in /tmp/rt.out "$LOG"
mkfifo /tmp/rt.in /tmp/rt.out
cat /tmp/rt.out > "$LOG" &
CATPID=$!
setsid nohup "$QEMU" -cpu max -m 2048 \
  -drive if=pflash,format=raw,readonly=on,file="$OVMF_CODE" \
  -drive if=pflash,format=raw,file="$OVMF_VARS" \
  -drive format=raw,file="$IMG" \
  -serial pipe:/tmp/rt -display none -no-reboot \
  < /dev/null > /dev/null 2>&1 &
QPID=$!

verdict=1
for i in $(seq 1 150); do
  if grep -aq '\[DEMO 97\] PASS' "$LOG" 2>/dev/null; then verdict=0; break; fi
  if grep -aqE '\[DEMO 97\] FAIL|KERNEL PANIC|redteam\] PANIC' "$LOG" 2>/dev/null; then break; fi
  if ! kill -0 $QPID 2>/dev/null; then echo "qemu exited early"; break; fi
  sleep 2
done
kill $QPID $CATPID 2>/dev/null
wait $QPID 2>/dev/null

echo "===== redteam attacks ====="
grep -aE 'REDTEAM|redteam|DEMO 97|\[audit\]|vouch.*DENIED|tier access denied' "$LOG" | head -40
if [ $verdict -eq 0 ]; then
  echo "VERDICT: PASS"
else
  echo "VERDICT: FAIL (timeout or demo failure — see $LOG)"
  tail -25 "$LOG"
fi
exit $verdict
