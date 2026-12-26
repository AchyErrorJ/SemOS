#!/bin/bash
# std-net harness: boot the netlisten-test kernel (feeder spawns the guest
# at tier 1) with slirp hostfwd, then drive both protocols from the host.
#   TCP  127.0.0.1:9000 → guest :9000 (listener.accept → pong)
#   UDP  127.0.0.1:9001 → guest :9001 (echo)
set -u
ROOT=/tmp/SemOS-main
SEMOS_BUILD="$ROOT/tools/semos-build/semos-build"
mkdir -p "$(dirname "$SEMOS_BUILD")"
rustc --edition=2021 -o "$SEMOS_BUILD" "$ROOT/tools/semos-build/src/main.rs" || exit 1
IMG="$ROOT/kernel-x86_64/target/x86_64-unknown-none/release/semantic-os-x86_64.img"
SYSIMG="$ROOT/out/sysroot.img"
QEMUR="$HOME/qemu-root/usr"
export LD_LIBRARY_PATH="$QEMUR/lib/x86_64-linux-gnu:$HOME/qemu-root/lib/x86_64-linux-gnu"
QEMU="$QEMUR/bin/qemu-system-x86_64"
OVMF_CODE="$HOME/qemu-root/usr/share/OVMF/OVMF_CODE_4M.fd"
OVMF_VARS=/tmp/OVMF_VARS_NETLISTEN.fd

[ -f "$IMG" ] || { echo "missing $IMG"; exit 1; }
[ -f "$SYSIMG" ] || { echo "missing $SYSIMG"; exit 1; }

cp "$HOME/qemu-root/usr/share/OVMF/OVMF_VARS_4M.fd" "$OVMF_VARS"
rm -f /tmp/netlisten.ser /tmp/netlisten-host.log

setsid nohup "$QEMU" -cpu max -m 2048 \
  -drive if=pflash,format=raw,readonly=on,file="$OVMF_CODE" \
  -drive if=pflash,format=raw,file="$OVMF_VARS" \
  -drive format=raw,file="$IMG" \
  -drive id=sysdisk,file="$SYSIMG",if=none,format=raw \
  -device ich9-ahci,id=ahci -device ide-hd,drive=sysdisk,bus=ahci.0 \
  -netdev user,id=n0,hostfwd=tcp:127.0.0.1:9000-:9000,hostfwd=udp:127.0.0.1:9001-:9001 \
  -device virtio-net-pci,netdev=n0 \
  -serial file:/tmp/netlisten.ser -display none -no-reboot \
  < /dev/null > /dev/null 2>&1 &
QPID=$!

# Let the guest come up (feeder spawns at ~8s), then drive the host tests.
sleep 25
setsid nohup "$SEMOS_BUILD" netlisten-host > /tmp/netlisten-host.log 2>&1 &
HPID=$!

for i in $(seq 1 90); do
  grep -aq "HOST-RESULT" /tmp/netlisten-host.log 2>/dev/null && break
  grep -aq "net-listen-test: PASS\|FAIL" /tmp/netlisten.ser 2>/dev/null && sleep 2 && break
  sleep 2
done
sleep 3
kill $QPID $HPID 2>/dev/null
wait $QPID 2>/dev/null

echo "--- guest ---"
grep -a "net-listen-test\|netlisten-test\|net\]" /tmp/netlisten.ser | tail -12
echo "--- host ---"
cat /tmp/netlisten-host.log
echo
grep -aq "net-listen-test: PASS" /tmp/netlisten.ser \
  && grep -aq "HOST-RESULT: PASS" /tmp/netlisten-host.log \
  && echo "VERDICT: PASS" || echo "VERDICT: FAIL/INCOMPLETE"
