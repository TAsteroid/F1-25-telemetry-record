#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT_DIR"

ADDON_ID="tasteroid.ai-engineer-telemetry"
DIST_DIR="$ROOT_DIR/dist"
STAGE_DIR="$DIST_DIR/stage"
OUT_ARCHIVE="$DIST_DIR/${ADDON_ID}.swoftyaddon"

echo "==> Building Linux release binary (x86_64-unknown-linux-gnu)"
cargo build --release

WIN_TARGET="x86_64-pc-windows-gnu"
echo "==> Building Windows release binary ($WIN_TARGET)"
RUSTFLAGS="-C target-feature=+crt-static" cargo build --release --target "$WIN_TARGET"

echo "==> Building Windows Native Swofty Radio DLL (native/ai_engineer_radio.dll)"
mkdir -p "$ROOT_DIR/target/native"
x86_64-w64-mingw32-g++-posix -std=c++23 -O2 -Wall -Wextra -Wno-cast-function-type \
  -Inative/include -shared -static -static-libgcc -static-libstdc++ \
  -o "$ROOT_DIR/target/native/ai_engineer_radio.dll" \
  "$ROOT_DIR/native/src/ai_engineer_radio.cpp" -lwinhttp

rm -rf "$STAGE_DIR"
mkdir -p "$STAGE_DIR/bin" "$STAGE_DIR/native"

cp "$ROOT_DIR/swofty.json" "$STAGE_DIR/swofty.json"
cp "$ROOT_DIR/README.md" "$STAGE_DIR/README.md"
cp "$ROOT_DIR/LICENSE" "$STAGE_DIR/LICENSE"
cp "$ROOT_DIR/target/release/f1-ai-engineer-helper" "$STAGE_DIR/bin/f1-ai-engineer-helper"
cp "$ROOT_DIR/target/$WIN_TARGET/release/f1-ai-engineer-helper.exe" "$STAGE_DIR/bin/f1-ai-engineer-helper.exe"
cp "$ROOT_DIR/target/native/ai_engineer_radio.dll" "$STAGE_DIR/native/ai_engineer_radio.dll"
chmod +x "$STAGE_DIR/bin/f1-ai-engineer-helper"

rm -f "$OUT_ARCHIVE"
python3 - "$STAGE_DIR" "$OUT_ARCHIVE" <<'PY'
import os, sys, zipfile

stage_dir, out_archive = sys.argv[1], sys.argv[2]
with zipfile.ZipFile(out_archive, "w", compression=zipfile.ZIP_DEFLATED, compresslevel=9) as zf:
    for root, _, files in os.walk(stage_dir):
        for fname in sorted(files):
            full = os.path.join(root, fname)
            rel = os.path.relpath(full, stage_dir).replace(os.sep, "/")
            zf.write(full, rel)
print(f"Created {out_archive}")
PY

echo "==> Archive contents:"
python3 -m zipfile -l "$OUT_ARCHIVE"
