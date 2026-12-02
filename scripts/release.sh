#!/usr/bin/env bash
#
# gDrive-Backup — helper build & packaging untuk GitHub Releases.
#
# Membuat:
#   gdrive-backup-<os>-<arch>.<ext>   (isi: binary gdrive-backup)
#   checksums.txt                     (SHA256  <nama-file>)
#
# Pemakaian:
#   scripts/release.sh                 # build + paket ke dist/
#   scripts/release.sh --skip-build   # paket saja (binary sudah ada)
#
# Catatan: helper auto-update (auto-update.sh / .ps1) mengunduh asset dengan
# nama persis seperti di bawah dan memverifikasi SHA-256 dari checksums.txt.
#
set -euo pipefail

REPO="sufehmi/gdrive-backup"
SKIP_BUILD=0
VERSION="${GDB_RELEASE_VERSION:-}"

while [ $# -gt 0 ]; do
  case "$1" in
    --skip-build) SKIP_BUILD=1 ;;
    --version)    VERSION="${2:-}"; shift ;;
    -h|--help)    sed -n '2,18p' "$0"; exit 0 ;;
    *) echo "argumen tidak dikenal: $1" >&2; exit 1 ;;
  esac
  shift
done

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

if [ -z "$VERSION" ]; then
  VERSION="$(grep -m1 '^version[[:space:]]*=' Cargo.toml 2>/dev/null | sed -E 's/.*=[[:space:]]*"([^"]+)".*/\1/')"
fi
[ -n "$VERSION" ] || { echo "versi tidak ditemukan (--version atau Cargo.toml)" >&2; exit 1; }

OS="$(uname -s | tr '[:upper:]' '[:lower:]')"
ARCH="$(uname -m)"
case "$ARCH" in
  x86_64|amd64) ARCH="x86_64" ;;
  aarch64|arm64) ARCH="aarch64" ;;
  armv7l|armv8l) ARCH="armv7" ;;
esac

case "$OS" in
  linux)  PKG="gdrive-backup-linux-$ARCH.tar.gz" ;;
  darwin) PKG="gdrive-backup-macos-$ARCH.tar.gz" ;;
  *)      echo "OS tidak didukung untuk paket: $OS" >&2; exit 1 ;;
esac

DIST="$ROOT/dist"
rm -rf "$DIST"
mkdir -p "$DIST"

if [ "$SKIP_BUILD" -eq 0 ]; then
  echo "==> cargo build --release"
  cargo build --release
  BIN="$ROOT/target/release/gdrive-backup"
else
  BIN="$ROOT/target/release/gdrive-backup"
fi
[ -x "$BIN" ] || { echo "binary tidak ditemukan: $BIN" >&2; exit 1; }

echo "==> paket $PKG (v$VERSION)"
STAGE="$DIST/.stage"
mkdir -p "$STAGE"
cp "$BIN" "$STAGE/gdrive-backup"
chmod 0755 "$STAGE/gdrive-backup"
tar -czf "$DIST/$PKG" -C "$STAGE" gdrive-backup
rm -rf "$STAGE"

echo "==> checksums.txt"
( cd "$DIST" && sha256sum ./*.tar.gz > checksums.txt )
cat "$DIST/checksums.txt"

echo
echo "Siap di-upload ke release GitHub $REPO (tag v$VERSION):"
ls -la "$DIST"
echo
echo "Jangan lupa perbarui auto-update.txt:"
echo "  version=$VERSION"
