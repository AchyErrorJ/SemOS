#!/usr/bin/env bash
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
OUT="${1:-$ROOT/out/semos-kernel-source.tar}"
cd "$ROOT"
mkdir -p "$(dirname "$OUT")"
git ls-files -z kernel-core kernel-x86_64 tools/semos-srbl | \
  tar --null -T - -cf "$OUT" \
    --format=gnu --sort=name --mtime=@0 --owner=0 --group=0 --numeric-owner
sha256sum "$OUT"
ls -lh "$OUT"
