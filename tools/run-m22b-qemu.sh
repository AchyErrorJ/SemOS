#!/usr/bin/env bash
# DEMO 102: the harness never chooses the boot kernel. Every boot uses the
# same chainstub-equipped A image; B/SAB exist only as ELFs on the media disk.
set -u
ROOT=/tmp/SemOS-main
OUTD="$ROOT/out"
DISK="$OUTD/m22b-disk.img"
IMGA="${M22B_IMAGE:-$OUTD/m22b-image-a.img}"
KB="$OUTD/m22b-kernel-b.elf"
KSAB="$OUTD/m22b-kernel-sab.elf"
QEMUR="$HOME/qemu-root/usr"
export LD_LIBRARY_PATH="$QEMUR/lib/x86_64-linux-gnu:$HOME/qemu-root/lib/x86_64-linux-gnu"
QEMU="$QEMUR/bin/qemu-system-x86_64"
OVMF_CODE="$HOME/qemu-root/usr/share/OVMF/OVMF_CODE_4M.fd"
OVMF_VARS=/tmp/OVMF_VARS_M22B.fd
CPU_ARGS=(-cpu max)
if [ -r /dev/kvm ] && [ -w /dev/kvm ]; then
  CPU_ARGS=(-enable-kvm -cpu host)
fi

for f in "$IMGA" "$KB" "$KSAB" "$OUTD/sysroot.img"; do
  [ -f "$f" ] || { echo "missing $f — run tools/build-m22b-fixtures.sh"; exit 1; }
done
rm -f "$DISK"
python3 "$ROOT/tools/make-rebuild-disk.py" "$DISK" "$KB" REBUILD-B || exit 1

boot() { # $1=logfile $2=success-regex
  local log="$1" regex="$2"
  cp "$HOME/qemu-root/usr/share/OVMF/OVMF_VARS_4M.fd" "$OVMF_VARS"
  rm -f /tmp/m22b.in /tmp/m22b.out "$log"
  mkfifo /tmp/m22b.in /tmp/m22b.out
  cat /tmp/m22b.out > "$log" &
  local catpid=$!
  setsid nohup "$QEMU" "${CPU_ARGS[@]}" -m 2048 \
    -drive if=pflash,format=raw,readonly=on,file="$OVMF_CODE" \
    -drive if=pflash,format=raw,file="$OVMF_VARS" \
    -drive format=raw,file="$IMGA" \
    -drive id=sysdisk,file="$OUTD/sysroot.img",if=none,format=raw \
    -device ich9-ahci,id=ahci -device ide-hd,drive=sysdisk,bus=ahci.0 \
    -drive if=virtio,format=raw,file="$DISK" \
    -serial pipe:/tmp/m22b -display none -no-reboot \
    < /dev/null > /dev/null 2>&1 &
  local qpid=$!
  local seen=1 gate_count=0
  for _ in $(seq 1 600); do
    local n
    n=$(grep -ac "trial kernel" "$log" 2>/dev/null || true); n=${n:-0}
    if [ "$n" -gt "$gate_count" ]; then
      echo "  (gate seen — answering 'y' over serial)"
      printf 'y' > /tmp/m22b.in
      gate_count=$n
    fi
    if grep -aqE "$regex" "$log" 2>/dev/null; then seen=0; break; fi
    if ! kill -0 "$qpid" 2>/dev/null; then echo "qemu exited early"; break; fi
    sleep 2
  done
  sleep 3
  kill "$qpid" "$catpid" 2>/dev/null
  wait "$qpid" 2>/dev/null
  return "$seen"
}

fail() {
  echo "$1"
  grep -a 'chainstub\|rebuild\|DEMO\|PANIC\|panicked' "$2" | tail -40
  exit 1
}

echo "===== boot 1: no record -> ESP A; stage and arm B ====="
boot /tmp/m22b-boot1.log 'boot-next armed' || fail "boot1 FAIL" /tmp/m22b-boot1.log
grep -aq 'build REBUILD-A' /tmp/m22b-boot1.log || fail "boot1 did not boot ESP A" /tmp/m22b-boot1.log

echo "===== boot 2: chainstub stamps + boots trial B; keep ====="
boot /tmp/m22b-boot2.log 'DEMO 94\] PASS' || fail "boot2 FAIL" /tmp/m22b-boot2.log
grep -aq 'DEMO 102a\] PASS' /tmp/m22b-boot2.log || fail "DEMO 102a missing" /tmp/m22b-boot2.log
grep -aq 'build REBUILD-B' /tmp/m22b-boot2.log || fail "boot2 was not B" /tmp/m22b-boot2.log

echo "===== host: replace drop zone with sabotage ELF ====="
python3 "$ROOT/tools/make-rebuild-disk.py" "$DISK" "$KSAB" REBUILD-SAB || exit 1

echo "===== boot 3: promoted B stages sabotage A ====="
boot /tmp/m22b-boot3.log 'boot-next armed' || fail "boot3 FAIL" /tmp/m22b-boot3.log
grep -aq 'build REBUILD-B' /tmp/m22b-boot3.log || fail "boot3 was not promoted B" /tmp/m22b-boot3.log

echo "===== boot 4: chainstub boots sabotage A; health fails ====="
boot /tmp/m22b-boot4.log 'health gate FAILED' || fail "boot4 FAIL" /tmp/m22b-boot4.log
grep -aq 'build REBUILD-SAB' /tmp/m22b-boot4.log || fail "boot4 was not sabotage" /tmp/m22b-boot4.log

echo "===== boot 5: consumed trial -> REVERT -> LKG B (DEMO 102b) ====="
boot /tmp/m22b-boot5.log 'rebuild-test\] nothing to do' || fail "boot5 FAIL" /tmp/m22b-boot5.log
grep -aq 'record -> REVERTED' /tmp/m22b-boot5.log || fail "chainstub did not revert" /tmp/m22b-boot5.log
grep -aq 'build REBUILD-B' /tmp/m22b-boot5.log || fail "boot5 did not return to B" /tmp/m22b-boot5.log
echo "[DEMO 102b] PASS: physical auto-revert, no harness image selection"

echo "===== host: unknown record version on both copies ====="
python3 - "$DISK" <<'PY'
import pathlib, sys
p = pathlib.Path(sys.argv[1])
before = bytearray()
with p.open('r+b') as f:
    for lba in (8190, 8191):
        f.seek(lba * 512)
        sector = bytearray(f.read(512))
        sector[4:8] = (3).to_bytes(4, 'little')
        before.extend(sector)
        f.seek(lba * 512)
        f.write(sector)
pathlib.Path('/tmp/m22b-unknown-records.bin').write_bytes(before)
PY

echo "===== boot 6: unknown version -> ESP A, record untouched ====="
boot /tmp/m22b-boot6.log 'exiting boot services' || fail "boot6 FAIL" /tmp/m22b-boot6.log
grep -aq 'no unique SRBL media; ESP fallback' /tmp/m22b-boot6.log \
  || fail "boot6 did not choose ESP fallback" /tmp/m22b-boot6.log
python3 - "$DISK" <<'PY'
import pathlib, sys
p = pathlib.Path(sys.argv[1])
before = pathlib.Path('/tmp/m22b-unknown-records.bin').read_bytes()
with p.open('rb') as f:
    after = bytearray()
    for lba in (8190, 8191):
        f.seek(lba * 512)
        after.extend(f.read(512))
if after != before:
    raise SystemExit('unknown-version records were modified')
print('unknown-version records untouched')
PY
[ "$?" -eq 0 ] || { echo "boot6 record read-only check FAIL"; exit 1; }

echo
grep -ah 'chainstub\|DEMO 102\|DEMO 94\] PASS\|build REBUILD\|health gate FAILED\|record -> REVERTED' /tmp/m22b-boot*.log
echo "VERDICT: PASS"
