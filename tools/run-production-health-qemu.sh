#!/usr/bin/env bash
set -u
ROOT=/tmp/SemOS-main
OUTD="$ROOT/out"
DISK="$OUTD/production-health-disk.img"
IMGA="$OUTD/production-health-image-a.img"
KB="$OUTD/production-health-kernel-b.elf"
QEMUR="$HOME/qemu-root/usr"
QEMU="$QEMUR/bin/qemu-system-x86_64"
OVMF_CODE="$QEMUR/share/OVMF/OVMF_CODE_4M.fd"
OVMF_VARS=/tmp/OVMF_VARS_PRODUCTION_HEALTH.fd
CPU_ARGS=(-cpu max)
if [ -r /dev/kvm ] && [ -w /dev/kvm ]; then CPU_ARGS=(-enable-kvm -cpu host); fi

for f in "$IMGA" "$KB" "$OUTD/sysroot.img"; do
  [ -f "$f" ] || { echo "missing $f"; exit 1; }
done
rm -f "$DISK"
python3 "$ROOT/tools/make-rebuild-disk.py" "$DISK" "$KB" PRODUCTION-B || exit 1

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
    -serial pipe:/tmp/ph -display none -no-reboot \
    < /dev/null > /dev/null 2>&1 &
  local qpid=$! seen=1 gate_count=0
  for _ in $(seq 1 300); do
    local n
    n=$(grep -ac 'trial kernel' "$log" 2>/dev/null || true); n=${n:-0}
    if [ "$n" -gt "$gate_count" ]; then
      printf 'y' > /tmp/ph.in
      gate_count=$n
    fi
    if grep -aqE "$regex" "$log" 2>/dev/null; then seen=0; break; fi
    if ! kill -0 "$qpid" 2>/dev/null; then break; fi
    sleep 2
  done
  sleep 2
  kill "$qpid" "$catpid" 2>/dev/null
  wait "$qpid" 2>/dev/null
  return "$seen"
}

boot /tmp/ph-boot1.log 'boot-next armed' || {
  echo "boot1 FAIL"; grep -a 'chainstub\|rebuild' /tmp/ph-boot1.log | tail -30; exit 1;
}
grep -aq 'build PRODUCTION-A' /tmp/ph-boot1.log || { echo "not production A"; exit 1; }

boot /tmp/ph-boot2.log 'DEMO 94\] PASS' || {
  echo "boot2 FAIL"; grep -a 'chainstub\|rebuild\|health' /tmp/ph-boot2.log | tail -40; exit 1;
}
grep -aq 'build PRODUCTION-B' /tmp/ph-boot2.log || { echo "not production B"; exit 1; }
grep -aq 'production health gate' /tmp/ph-boot2.log || { echo "production task missing"; exit 1; }
grep -aq 'trial is HEALTHY' /tmp/ph-boot2.log || { echo "production HEALTHY missing"; exit 1; }
grep -aq 'production-health-test.*typed keep' /tmp/ph-boot2.log || { echo "feeder ordering missing"; exit 1; }

grep -ah 'chainstub\|production health gate\|trial is HEALTHY\|production-health-test\|DEMO 94\] PASS' /tmp/ph-boot*.log
echo "VERDICT: PASS"
