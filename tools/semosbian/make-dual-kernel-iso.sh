#!/usr/bin/env bash
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
SEMOS_BUILD="$ROOT/tools/semos-build/semos-build"
ISO=${ISO:-/home/jeremieroy/Downloads/debian-13.8.0-amd64-netinst.iso}
WORK=${WORK:-/tmp/semos-debian-iso}
OUTPUT=${OUTPUT:-$ROOT/out/semos-debian-13.8.0-dual-kernel.iso}
SEMOS_IMAGE=${SEMOS_IMAGE:-$ROOT/kernel-x86_64/target/x86_64-unknown-none/release/semantic-os-x86_64.img}
rustc --edition=2021 -o "$SEMOS_BUILD" "$ROOT/tools/semos-build/src/main.rs"

if [[ -z "${MBR_TEMPLATE:-}" ]]; then
  for candidate in \
    /usr/lib/ISOLINUX/isohdpfx.bin \
    /usr/lib/syslinux/isohdpfx.bin \
    /usr/share/syslinux/isohdpfx.bin
  do
    if [[ -f "$candidate" ]]; then
      MBR_TEMPLATE=$candidate
      break
    fi
  done
fi

if [[ -z "${MBR_TEMPLATE:-}" ]]; then
  echo "missing ISOLINUX isohdpfx.bin; install isolinux or set MBR_TEMPLATE" >&2
  exit 1
fi

for required in "$ISO" "$SEMOS_IMAGE" "$MBR_TEMPLATE" xorriso; do
  if [[ ! -e "$required" && ! $(command -v "$required") ]]; then
    echo "missing required input: $required" >&2
    exit 1
  fi
done

printf 'Debian ISO: %s\n' "$ISO"
printf 'SemOS image: %s\n' "$SEMOS_IMAGE"
printf 'Output: %s\n' "$OUTPUT"

mkdir -p "$WORK" "$ROOT/out"
if [[ ! -d "$WORK/custom" ]]; then
  mkdir -p "$WORK/custom"
  xorriso -osirrox on -indev "$ISO" -extract / "$WORK/custom"
fi
chmod -R u+w "$WORK/custom"

"$SEMOS_BUILD" extract-semos-uefi \
  "$SEMOS_IMAGE" "$WORK/custom/semos"

if ! grep -q "menuentry 'SemOS core'" "$WORK/custom/boot/grub/grub.cfg"; then
  cat >> "$WORK/custom/boot/grub/grub.cfg" <<'EOF'

menuentry 'SemOS core' {
    insmod part_gpt
    insmod part_msdos
    insmod fat
    search --no-floppy --file /semos/BOOTX64.EFI --set=root
    chainloader /semos/BOOTX64.EFI
}

menuentry 'Debian installer (SemOS preseed)' {
    set background_color=black
    linux /install.amd/vmlinuz file=/cdrom/preseed/semos.cfg priority=critical auto=true vga=788 --- quiet
    initrd /install.amd/initrd.gz
}
EOF
fi

mkdir -p "$WORK/custom/preseed"
cat > "$WORK/custom/preseed/semos.cfg" <<'EOF'
d-i preseed/late_command string \
  mkdir -p /target/boot/efi/EFI/SemOS; \
  cp /cdrom/semos/BOOTX64.EFI /target/boot/efi/EFI/SemOS/BOOTX64.EFI; \
  cp /cdrom/semos/kernel-x86_64 /target/boot/efi/kernel-x86_64; \
  printf '%s\n' \
    '#!/bin/sh' \
    'exec tail -n +3 $0' \
    'menuentry "SemOS core" {' \
    '  insmod part_gpt' \
    '  insmod part_msdos' \
    '  insmod fat' \
    '  search --no-floppy --file /EFI/SemOS/BOOTX64.EFI --set=root' \
    '  chainloader /EFI/SemOS/BOOTX64.EFI' \
    '}' \
    > /target/etc/grub.d/40_custom; \
  chmod 755 /target/etc/grub.d/40_custom; \
  in-target update-grub
EOF

rm -f "$OUTPUT"
xorriso -as mkisofs \
  -r -J -joliet-long \
  -V "SEMOS_DEBIAN" \
  -o "$OUTPUT" \
  -isohybrid-mbr "$MBR_TEMPLATE" \
  -b isolinux/isolinux.bin \
  -c isolinux/boot.cat \
  -no-emul-boot -boot-load-size 4 -boot-info-table \
  -eltorito-alt-boot \
  -e boot/grub/efi.img \
  -no-emul-boot \
  "$WORK/custom"

printf 'built: %s\n' "$OUTPUT"
sha256sum "$OUTPUT"
