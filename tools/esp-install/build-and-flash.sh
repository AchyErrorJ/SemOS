#!/usr/bin/env bash
set -euo pipefail

# One-shot: build user programs + kernel, wrap the UEFI/BIOS images, and update
# the SemOS kernel on the ESP (with a timestamped backup).
#
# Default is a *kernel-only* ESP update: the EFI loader rarely changes, so we
# replace only /boot/efi/kernel-x86_64. Use --full to (re)install the loader and
# create the firmware boot entry via install-semos-esp.sh (first-time setup).
#
# Usage (from anywhere):
#   bash tools/esp-install/build-and-flash.sh              # build + kernel-only flash
#   bash tools/esp-install/build-and-flash.sh --no-build   # flash the current image
#   bash tools/esp-install/build-and-flash.sh --build-only # build + wrap, no ESP writes
#   bash tools/esp-install/build-and-flash.sh --full       # build + full install (loader + efibootmgr)
#   bash tools/esp-install/build-and-flash.sh --dry-run    # show planned ESP actions only
#   bash tools/esp-install/build-and-flash.sh --yes        # skip the confirmation prompt
#
# Env:
#   ESP=/boot/efi            ESP mount point (default /boot/efi)
#   USER_PROGRAMS="a b c"    override the rebuilt user-program set
#   FEATURES="autocompile"   optional kernel --features (e.g. autocompile for
#                            selfdev demos / semos install, ~88 MB bigger)
#   SEMOS_NETLOG_TARGET=ip[:port]  continuous UDP kernel log from boot
#   SEMOS_BUILD_TAG=...      candidate tag (default: git hash + dirty state)
#   SEMOS_BUILD_DATE=...     banner override (default: reproducible)
#   KIMI_API_KEY=sk-...      optional, baked in so `ask`/`agent` reach the LLM
#   KIMI_BASE_URL=...        optional, default https://api.kimi.com/coding
#   KIMI_MODEL=...           optional, default k3.1-pro-highspeed
#     (ANTHROPIC_KEY / ANTHROPIC_BASE_URL / ANTHROPIC_MODEL still honored as
#      fallbacks for older build invocations)

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
cd "$REPO_ROOT"

ESP="${ESP:-/boot/efi}"
SEMOS_BUILD="$REPO_ROOT/tools/semos-build/semos-build"
INSTALL="$REPO_ROOT/tools/esp-install/install-semos-esp.sh"
IMG="$REPO_ROOT/kernel-x86_64/target/x86_64-unknown-none/release/semantic-os-x86_64.img"
KERNEL_ELF="$REPO_ROOT/kernel-x86_64/target/x86_64-unknown-none/release/semantic-os-x86_64"

rustc --edition=2021 -o "$SEMOS_BUILD" "$REPO_ROOT/tools/semos-build/src/main.rs"

# User programs embedded into the kernel via include_bytes! that build with the
# plain kernel toolchain. The special trees (compiler/, cg-clif-hello, semos-cc,
# semos-rustc) are NOT rebuilt here — they are expensive / prebuilt, and the
# kernel link will fail loudly if their artifacts are missing.
DEFAULT_PROGRAMS="hello hello-std sem-demo sem-sh sem-git net-demo std-demo thread-demo vec-demo spawn-demo exfil-demo sync-demo ptr-guard-test fb-demo snake flipdemo"
PROGRAMS="${USER_PROGRAMS:-$DEFAULT_PROGRAMS}"

DO_BUILD=1
DO_FLASH=1
FULL_INSTALL=0
DRY_RUN=0
ASSUME_YES=0

for arg in "$@"; do
  case "$arg" in
    --no-build)    DO_BUILD=0 ;;
    --build-only)  DO_FLASH=0 ;;
    --full)        FULL_INSTALL=1 ;;
    --dry-run)     DRY_RUN=1 ;;
    --yes|-y)      ASSUME_YES=1 ;;
    -h|--help)
      sed -n '3,28p' "$0"
      exit 0 ;;
    *)
      echo "unknown option: $arg" >&2
      echo "run with --help for usage" >&2
      exit 2 ;;
  esac
done

log() { printf '\n=== %s ===\n' "$*"; }

# Bake the LLM key into the kernel automatically. If KIMI_API_KEY is already
# set in the environment it wins; otherwise fall back to a gitignored key file
# so a fresh shell / rebuild never silently bakes an empty key (which surfaces
# on-device as "no ANTHROPIC_KEY configured in this build").
if [[ -z "${KIMI_API_KEY:-}" && -z "${ANTHROPIC_KEY:-}" ]]; then
  for keyfile in "$REPO_ROOT/.kimi-key" "$REPO_ROOT/.anthropic-key"; do
    if [[ -f "$keyfile" ]]; then
      export KIMI_API_KEY="$(cat "$keyfile")"
      break
    fi
  done
fi
if [[ "$DO_BUILD" == "1" ]]; then
  _k="${KIMI_API_KEY:-}"; _a="${ANTHROPIC_KEY:-}"
  if [[ -n "$_k$_a" ]]; then
    log "LLM key present — baking into kernel (kimi len ${#_k} / anthropic len ${#_a})"
  else
    log "WARNING: no LLM key (KIMI_API_KEY / .kimi-key) — 'ask' will be disabled"
  fi
  unset _k _a
fi

if [[ "$DO_BUILD" == "1" ]]; then
  log "Building user programs (release)"
  for p in $PROGRAMS; do
    if [[ -d "user-programs/$p" ]]; then
      echo "  - $p"
      ( cd "user-programs/$p" && cargo build --release )
    else
      echo "  ! skipping missing user program: $p" >&2
    fi
  done

  log "Building kernel (release${FEATURES:+ features=$FEATURES})"
  ( cd kernel-x86_64 && cargo build --release ${FEATURES:+--features "$FEATURES"} )

  log "Wrapping bootable UEFI + BIOS images"
  ( cd x86_64-runner && cargo run --release )

  if [[ "$FULL_INSTALL" == "1" ]]; then
    log "Building M22b chainstub and chainloader-enabled UEFI image"
    ( cd tools/chainstub && cargo build --release )
    "$SEMOS_BUILD" make-m22b-image \
      "$IMG" \
      "$REPO_ROOT/tools/chainstub/target/x86_64-unknown-uefi/release/semos-chainstub.efi" \
      "$REPO_ROOT/out/semos-m22b.img"
  fi
fi

if [[ ! -f "$IMG" ]]; then
  echo "missing wrapped image: $IMG" >&2
  echo "run without --no-build, or build manually first." >&2
  exit 1
fi

printf '\nArtifacts:\n'
stat -c '  %n  (%s bytes, %y)' "$KERNEL_ELF" "$IMG" 2>/dev/null || true

if [[ "$DO_FLASH" == "0" ]]; then
  log "Build complete (--build-only); no ESP changes made"
  exit 0
fi

# Full install path: hand off to the loader+efibootmgr installer.
if [[ "$FULL_INSTALL" == "1" ]]; then
  CHAINSTUB_IMG="$REPO_ROOT/out/semos-m22b.img"
  if [[ ! -f "$CHAINSTUB_IMG" ]]; then
    echo "missing chainstub image: $CHAINSTUB_IMG" >&2
    echo "run --full without --no-build first." >&2
    exit 1
  fi
  log "Full install (M22b chainstub + firmware boot entry) via install-semos-esp.sh"
  IMG="$CHAINSTUB_IMG" exec bash "$INSTALL"
fi

# Kernel-only ESP update.
if [[ ! -d "$ESP" ]]; then
  echo "ESP mount not found: $ESP (set ESP=/path)" >&2
  exit 1
fi
# The ESP is mounted root-only (fmask/dmask 0077) on Pop!_OS, so an
# unprivileged `-e` test can't see the file at all — check via sudo instead,
# or we'd spuriously demand a --full install on every run.
if ! sudo test -e "$ESP/kernel-x86_64"; then
  echo "No existing $ESP/kernel-x86_64 — run a --full install first." >&2
  exit 1
fi

TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT
"$SEMOS_BUILD" extract-semos-uefi "$IMG" "$TMP"

TS="$(date +%Y%m%d-%H%M%S)"
printf '\nPlanned kernel-only ESP update:\n'
printf '  ESP:            %s\n' "$ESP"
printf '  new kernel:     %s (%s bytes)\n' "$TMP/kernel-x86_64" "$(stat -c '%s' "$TMP/kernel-x86_64")"
printf '  target:         %s/kernel-x86_64\n' "$ESP"
printf '  backup:         %s/kernel-x86_64.bak-%s\n' "$ESP" "$TS"
printf '  (EFI loader unchanged; use --full to also update it)\n'

if [[ "$DRY_RUN" == "1" ]]; then
  log "Dry run — no files written"
  exit 0
fi

if [[ "$ASSUME_YES" != "1" ]]; then
  read -r -p "Proceed with copying the new kernel to the ESP? Type YES: " ans
  [[ "$ans" == "YES" ]] || { echo "aborted"; exit 1; }
fi

# Prune BEFORE writing, not after: a full ESP makes the backup cp fail, and
# (under set -e) the script then dies before an old post-write prune ever
# runs — so each flash near the limit added one more orphaned backup until
# the partition hit 100% (observed 2026-09-11: 14 backups ≈ 634 MB, ESP full,
# newest backup truncated at 6.2 MB). Cap retention at the 5 most recent
# backups: the current kernel plus 5 rollback points is plenty, and keeps a
# multi-flash week from eating the 1 GiB ESP (/boot/efi is shared with
# Pop!_OS, which already holds its own initrd/vmlinuz images).
# Retain the BAK_RETAIN most recent backups, drop the rest. NOTE: the ESP
# is mounted root-only (fmask/dmask 0077) on Pop!_OS, so an unprivileged
# shell can neither list /boot/efi nor expand the glob — a naive
# `ls ... | sudo xargs rm` outside sudo would silently enumerate nothing and
# deletes zero files. The entire listen-and-delete must run INSIDE one
# privileged shell so it can see the directory.
# Default retention is 2, not 5: the kernel is ~104 MB (semos-rustc baked
# in), so current + N backups cost (N+1) x 104 MB, and the 1 GiB ESP is
# shared with Pop!_OS (~300-400 MB of its own images). 5 backups + current
# + Pop!_OS > 1 GiB — observed 2026-10-18: ESP at 100% again.
BAK_RETAIN="${BAK_RETAIN:-2}"
sudo sh -c 'ls -1dt "$1"/kernel-x86_64.bak-* 2>/dev/null | tail -n +"$(( $2 + 1 ))" | xargs -r rm -rf' _ "$ESP" "$BAK_RETAIN"

sudo cp -a "$ESP/kernel-x86_64" "$ESP/kernel-x86_64.bak-$TS"
sudo cp -f "$TMP/kernel-x86_64" "$ESP/kernel-x86_64"
sync

log "Done"
printf 'Reboot, press F12, choose SemOS. At the shell run: netinfo\n'
