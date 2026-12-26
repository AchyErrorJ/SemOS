#!/usr/bin/env bash
set -u
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
IMG="$ROOT/kernel-x86_64/target/x86_64-unknown-none/release/semantic-os-x86_64.img"
SYSIMG="$ROOT/out/sysroot.img"
QEMU=qemu-system-x86_64
OVMF_CODE=/usr/share/OVMF/OVMF_CODE_4M.fd
OVMF_VARS=/tmp/OVMF_VARS_AGENTFETCH.fd
LOG=/tmp/agentfetch.log
TASKDIR=/tmp/semos-agentfetch-task
HTTP_PID=
SEMOS_BUILD="$ROOT/tools/semos-build/semos-build"

cleanup() {
  [ -n "${QPID:-}" ] && kill "$QPID" 2>/dev/null
  [ -n "${CATPID:-}" ] && kill "$CATPID" 2>/dev/null
  [ -n "$HTTP_PID" ] && kill "$HTTP_PID" 2>/dev/null
}
trap cleanup EXIT

[ -f "$IMG" ] || { echo "missing $IMG — build with agent-fetch-test and wrap first"; exit 1; }
[ -f "$SYSIMG" ] || { echo "missing $SYSIMG"; exit 1; }
mkdir -p "$TASKDIR"
printf 'smoke\n' > "$TASKDIR/task.txt"
rustc --edition=2021 -o "$SEMOS_BUILD" "$ROOT/tools/semos-build/src/main.rs"
"$SEMOS_BUILD" raw http-serve 8000 "$TASKDIR" task.txt >/tmp/agentfetch-http.log 2>&1 &
HTTP_PID=$!
sleep 1

cp /usr/share/OVMF/OVMF_VARS_4M.fd "$OVMF_VARS"
rm -f /tmp/agentfetch.in /tmp/agentfetch.out "$LOG"
mkfifo /tmp/agentfetch.in /tmp/agentfetch.out
cat /tmp/agentfetch.out > "$LOG" &
CATPID=$!
setsid nohup "$QEMU" -cpu max -m 2048 \
  -drive if=pflash,format=raw,readonly=on,file="$OVMF_CODE" \
  -drive if=pflash,format=raw,file="$OVMF_VARS" \
  -drive format=raw,file="$IMG" \
  -drive id=sysdisk,file="$SYSIMG",if=none,format=raw \
  -device ich9-ahci,id=ahci -device ide-hd,drive=sysdisk,bus=ahci.0 \
  -netdev user,id=n0 -device virtio-net-pci,netdev=n0 \
  -serial pipe:/tmp/agentfetch -display none -no-reboot \
  < /dev/null > /dev/null 2>&1 &
QPID=$!

seen=1
for _ in $(seq 1 120); do
  if grep -aq 'AGENT_FETCH_OK' "$LOG" 2>/dev/null; then seen=0; break; fi
  if ! kill -0 "$QPID" 2>/dev/null; then break; fi
  sleep 1
done
sleep 1

grep -a 'agent-fetch-test\|sem-sh: fetch\|agent: fetched task\|agent: run this task\|agent\] goal\|AGENT_FETCH_OK' "$LOG" || tail -40 "$LOG"
if [ "$seen" -eq 0 ] && grep -aq 'agent: fetched task (5 bytes):' "$LOG" && grep -aq '\[agent\] goal: smoke' "$LOG"; then
  echo "VERDICT: PASS"
  exit 0
fi
echo "VERDICT: FAIL/INCOMPLETE"
exit 1
