#!/usr/bin/env bash
#
# gDrive-Backup — auto-update helper (Linux / macOS)
#
# Dipanggil oleh aplikasi (Rust/Tauri) melalui command:
#     auto-update.sh --check
#     auto-update.sh --apply --current-version 1.0.0 --install-dir /path/to/bin \
#                    --asset-url <url> --wait-pid 1234 --restart /path/to/bin/gdrive-backup
#
# TUJUAN
#   1. Membaca versi terbaru dari manifest:
#        https://github.com/sufehmi/gdrive-backup/blob/master/auto-update.txt
#      (raw URL dicoba branch master lalu main)
#   2. Membandingkan dengan versi lokal.
#   3. Mengunduh asset rilis, memverifikasi SHA-256 dari checksums.txt,
#      lalu memasang binary baru secara atomik.
#
# KONTRAK OUTPUT (stdout, satu KEY=VALUE per baris).
# WAJIB identik dengan scripts/auto-update.ps1 agar sisi Rust mem-parsing
# keduanya dengan parser yang sama:
#
#   status=ok|up_to_date|update_available|updated|error
#   latest_version=<semver>
#   current_version=<semver>
#   update_available=<true|false>
#   asset_url=<url>
#   sha256=<hex>
#   message=<text>
#
# EXIT CODE
#   0   sukses (tidak ada update, atau update sudah terpasang)
#   10  update tersedia (hanya bermakna pada mode --check)
#   1   error
#
# Environment override (dipakai sisi Rust / CI):
#   GDB_UPDATE_REPO, GDB_UPDATE_MANIFEST_URL, GDB_UPDATE_ASSET_URL,
#   GDB_UPDATE_CHECKSUMS_URL, GDB_UPDATE_TAG, GDB_CURRENT_VERSION,
#   GDB_INSTALL_DIR, GDB_RESTART_PATH, GDB_WAIT_PID
#
set -euo pipefail

REPO="${GDB_UPDATE_REPO:-sufehmi/gdrive-backup}"
MANIFEST_URL="${GDB_UPDATE_MANIFEST_URL:-}"
ASSET_URL="${GDB_UPDATE_ASSET_URL:-}"
CHECKSUMS_URL="${GDB_UPDATE_CHECKSUMS_URL:-}"
CURRENT_VERSION="${GDB_CURRENT_VERSION:-}"
RELEASE_TAG="${GDB_UPDATE_TAG:-}"
INSTALL_DIR="${GDB_INSTALL_DIR:-}"
RESTART_PATH="${GDB_RESTART_PATH:-}"
WAIT_PID="${GDB_WAIT_PID:-}"

CHECK_ONLY=0
DRY_RUN=0
ASSET_NAME=""
MESSAGE=""

log()  { printf '[auto-update] %s\n' "$*" >&2; }
out()  { printf '%s\n' "$*"; }

die() {
  MESSAGE="$1"
  out "status=error"
  out "latest_version=${LATEST_VERSION:-}"
  out "current_version=${CURRENT_VERSION:-}"
  out "update_available=false"
  out "asset_url="
  out "sha256="
  out "message=$MESSAGE"
  log "ERROR: $MESSAGE"
  exit 1
}

usage() {
  cat >&2 <<'EOF'
gDrive-Backup auto-update helper

Usage:
  auto-update.sh --check [options]
  auto-update.sh --apply [options]

Options:
  --check                     Hanya mengecek versi; tidak mengunduh apa pun.
  --apply                     Unduh + verifikasi + pasang versi baru.
  --current-version <ver>     Versi aplikasi yang sedang berjalan.
  --repo <owner/name>         Default: sufehmi/gdrive-backup
  --manifest-url <url>        URL manifest auto-update.txt.
  --asset-url <url>           URL asset rilis (default: dari GitHub Releases).
  --asset-name <name>         Nama file asset bila --asset-url tidak dipakai.
  --checksums-url <url>       URL checksums.txt (default: dari GitHub Releases).
  --tag <tag>                 Tag rilis (default: v<versi-manifest>).
  --install-dir <dir>         Direktori tujuan binary (default: dir binary saat ini).
  --wait-pid <pid>            Tunggu proses ini keluar sebelum mengganti binary.
  --restart <path>            Jalankan ulang binary ini setelah update.
  --dry-run                   Tampilkan rencana tanpa mengubah apa pun.
  -h, --help                  Bantuan ini.

Exit code: 0 sukses, 10 update tersedia (mode --check), 1 error.
EOF
}

# ---------------------------------------------------------------- arg parsing
while [ $# -gt 0 ]; do
  case "$1" in
    --check)            CHECK_ONLY=1 ;;
    --apply)            CHECK_ONLY=0 ;;
    --current-version)  CURRENT_VERSION="${2:-}"; shift ;;
    --repo)             REPO="${2:-}"; shift ;;
    --manifest-url)     MANIFEST_URL="${2:-}"; shift ;;
    --asset-url)        ASSET_URL="${2:-}"; shift ;;
    --asset-name)       ASSET_NAME="${2:-}"; shift ;;
    --checksums-url)    CHECKSUMS_URL="${2:-}"; shift ;;
    --tag)              RELEASE_TAG="${2:-}"; shift ;;
    --install-dir)      INSTALL_DIR="${2:-}"; shift ;;
    --wait-pid)         WAIT_PID="${2:-}"; shift ;;
    --restart)          RESTART_PATH="${2:-}"; shift ;;
    --dry-run)          DRY_RUN=1 ;;
    -h|--help)          usage; exit 0 ;;
    *) usage; die "argumen tidak dikenal: $1" ;;
  esac
  shift
done

# ------------------------------------------------------------------ utilitas
LATEST_VERSION=""

detect_platform() {
  local os arch
  os="$(uname -s 2>/dev/null | tr '[:upper:]' '[:lower:]')"
  arch="$(uname -m 2>/dev/null)"
  case "$arch" in
    x86_64|amd64) arch="x86_64" ;;
    aarch64|arm64) arch="aarch64" ;;
    armv7l|armv8l) arch="armv7" ;;
  esac
  printf '%s %s' "$os" "$arch"
}

default_asset_name() {
  local os arch
  read -r os arch <<<"$(detect_platform)"
  case "$os" in
    linux)              printf 'gdrive-backup-linux-%s.tar.gz'  "$arch" ;;
    darwin)             printf 'gdrive-backup-macos-%s.tar.gz'  "$arch" ;;
    mingw*|msys*|cygwin*) printf 'gdrive-backup-windows-%s.zip' "$arch" ;;
    *)                  printf 'gdrive-backup-%s-%s.tar.gz'      "$os" "$arch" ;;
  esac
}

binary_name_in_archive() {
  local os arch
  read -r os arch <<<"$(detect_platform)"
  case "$os" in
    mingw*|msys*|cygwin*) printf 'gdrive-backup.exe' ;;
    *) printf 'gdrive-backup' ;;
  esac
}

sha256_of() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$1" | awk '{print $1}'
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "$1" | awk '{print $1}'
  else
    die "sha256sum/shasum tidak tersedia di sistem"
  fi
}

# Bandingkan semver: keluarkan -1 (a<b), 0 (a==b), 1 (a>b)
version_cmp() {
  awk -v a="${1:-0}" -v b="${2:-0}" 'BEGIN{
    na=split(a,as,"."); nb=split(b,bs,".");
    m=(na>nb?na:nb);
    for(i=1;i<=m;i++){
      x=(i<=na?as[i]+0:0); y=(i<=nb?bs[i]+0:0);
      if(x>y){print 1; exit}
      if(x<y){print -1; exit}
    }
    print 0
  }'
}

http_get() {
  # http_get <url> <dest>
  local url="$1" dest="$2"
  if command -v curl >/dev/null 2>&1; then
    curl -fsSL --retry 3 --retry-delay 2 -o "$dest" "$url"
  elif command -v wget >/dev/null 2>&1; then
    wget -q -O "$dest" "$url"
  else
    die "curl atau wget tidak tersedia"
  fi
}

http_get_text() {
  # http_get_text <url> -> stdout
  local url="$1"
  if command -v curl >/dev/null 2>&1; then
    curl -fsSL --retry 3 --retry-delay 2 "$url"
  elif command -v wget >/dev/null 2>&1; then
    wget -q -O - "$url"
  else
    die "curl atau wget tidak tersedia"
  fi
}

# ------------------------------------------------------------- manifest logic
resolve_manifest_url() {
  if [ -n "$MANIFEST_URL" ]; then
    printf '%s' "$MANIFEST_URL"; return 0
  fi
  printf 'https://raw.githubusercontent.com/%s/master/auto-update.txt' "$REPO"
}

# Mengisi variabel global LATEST_VERSION. Sengaja BUKAN echoing ke stdout:
# bila proses ini dipanggil lewat command substitution, stdout-nya tertelan
# dan pesan error ikut hilang. Semua kegagalan ditangani di shell utama.
fetch_latest_version() {
  local primary secondary text
  primary="$(resolve_manifest_url)"
  if ! text="$(http_get_text "$primary" 2>/dev/null)"; then
    secondary="https://raw.githubusercontent.com/${REPO}/main/auto-update.txt"
    if [ "$secondary" != "$primary" ]; then
      if ! text="$(http_get_text "$secondary" 2>/dev/null)"; then
        die "manifest versi terbaru tidak dapat diakses ($primary / $secondary)"
      fi
    else
      die "manifest versi terbaru tidak dapat diakses ($primary)"
    fi
  fi
  # baris pertama yang bukan komentar/kosong, ambil semver-nya
  LATEST_VERSION="$(printf '%s\n' "$text" \
    | grep -vE '^[[:space:]]*(#|$)' \
    | grep -Eo '[0-9]+\.[0-9]+\.[0-9]+([-+][0-9A-Za-z.]+)?' \
    | head -1 || true)"
}

resolve_install_dir() {
  if [ -n "$INSTALL_DIR" ]; then
    printf '%s' "$INSTALL_DIR"; return 0
  fi
  local self
  self="$(cd "$(dirname "$0")" && pwd)"
  printf '%s' "$self"
}

# ------------------------------------------------------------------ main flow
fetch_latest_version
[ -n "$LATEST_VERSION" ] || die "versi terbaru tidak ditemukan di manifest"

if [ -z "$CURRENT_VERSION" ]; then
  # coba deteksi dari binary di sebelah script ini
  guess="${0%/*}/gdrive-backup"
  if [ -x "$guess" ]; then
    CURRENT_VERSION="$("$guess" --version 2>/dev/null | head -1 | grep -Eo '[0-9]+\.[0-9]+\.[0-9]+' | head -1 || true)"
  fi
fi
[ -n "$CURRENT_VERSION" ] || CURRENT_VERSION="0.0.0"

CMP="$(version_cmp "$LATEST_VERSION" "$CURRENT_VERSION")"

if [ "$CMP" -le 0 ]; then
  out "status=up_to_date"
  out "latest_version=$LATEST_VERSION"
  out "current_version=$CURRENT_VERSION"
  out "update_available=false"
  out "asset_url="
  out "sha256="
  out "message=aplikasi sudah versi terbaru"
  exit 0
fi

# tentukan asset
if [ -z "$ASSET_URL" ]; then
  [ -n "$ASSET_NAME" ] || ASSET_NAME="$(default_asset_name)"
  [ -n "$RELEASE_TAG" ] || RELEASE_TAG="v${LATEST_VERSION}"
  ASSET_URL="https://github.com/${REPO}/releases/download/${RELEASE_TAG}/${ASSET_NAME}"
fi
[ -n "$RELEASE_TAG" ] || RELEASE_TAG="v${LATEST_VERSION}"
[ -n "$CHECKSUMS_URL" ] || CHECKSUMS_URL="https://github.com/${REPO}/releases/download/${RELEASE_TAG}/checksums.txt"

if [ "$CHECK_ONLY" -eq 1 ]; then
  out "status=update_available"
  out "latest_version=$LATEST_VERSION"
  out "current_version=$CURRENT_VERSION"
  out "update_available=true"
  out "asset_url=$ASSET_URL"
  out "sha256="
  out "message=versi ${LATEST_VERSION} tersedia"
  exit 10
fi

log "mengunduh ${ASSET_URL}"
TMPDIR_="$(mktemp -d)"
# shellcheck disable=SC2317,SC2329  # invoked indirectly through the EXIT trap
cleanup() { rm -rf "$TMPDIR_"; }
trap cleanup EXIT

ARCHIVE="$TMPDIR_/asset.bin"
http_get "$ASSET_URL" "$ARCHIVE" || die "gagal mengunduh asset: $ASSET_URL"

ACTUAL_SHA="$(sha256_of "$ARCHIVE")"

# verifikasi checksum dari checksums.txt
CHECKSUM_FILE="$TMPDIR_/checksums.txt"
if http_get "$CHECKSUMS_URL" "$CHECKSUM_FILE" 2>/dev/null; then
  BASE_NAME="${ASSET_NAME:-$(basename "$ASSET_URL")}"
  EXPECTED_SHA="$(grep -F "$BASE_NAME" "$CHECKSUM_FILE" | head -1 | awk '{print $1}' || true)"
  if [ -z "$EXPECTED_SHA" ]; then
    die "checksums.txt tidak memuat entri untuk ${BASE_NAME}"
  fi
  if [ "$EXPECTED_SHA" != "$ACTUAL_SHA" ]; then
    die "checksum tidak cocok (harapan ${EXPECTED_SHA}, aktual ${ACTUAL_SHA})"
  fi
  log "checksum terverifikasi: ${ACTUAL_SHA}"
else
  die "checksums.txt tidak dapat diunduh (${CHECKSUMS_URL})"
fi

# ekstrak
BIN_IN_ARCHIVE="$(binary_name_in_archive)"
EXTRACT_DIR="$TMPDIR_/x"
mkdir -p "$EXTRACT_DIR"
case "$ASSET_URL" in
  *.zip)
    command -v unzip >/dev/null 2>&1 || die "unzip tidak tersedia"
    unzip -oq "$ARCHIVE" -d "$EXTRACT_DIR" || die "gagal ekstrak zip"
    ;;
  *)
    tar -xzf "$ARCHIVE" -C "$EXTRACT_DIR" || die "gagal ekstrak arsip"
    ;;
esac

NEW_BIN="$(find "$EXTRACT_DIR" -type f -name "$BIN_IN_ARCHIVE" | head -1)"
[ -n "$NEW_BIN" ] || die "binary '${BIN_IN_ARCHIVE}' tidak ditemukan di dalam arsip"

# tunggu proses aplikasi keluar (penting di Windows, aman di Unix)
if [ -n "$WAIT_PID" ]; then
  log "menunggu proses ${WAIT_PID} keluar..."
  for _ in $(seq 1 120); do
    kill -0 "$WAIT_PID" 2>/dev/null || break
    sleep 0.5
  done
  if kill -0 "$WAIT_PID" 2>/dev/null; then
    die "proses ${WAIT_PID} tidak keluar dalam 60 detik"
  fi
fi

DEST_DIR="$(resolve_install_dir)"
DEST_BIN="${DEST_DIR}/${BIN_IN_ARCHIVE}"

if [ "$DRY_RUN" -eq 1 ]; then
  out "status=ok"
  out "latest_version=$LATEST_VERSION"
  out "current_version=$CURRENT_VERSION"
  out "update_available=true"
  out "asset_url=$ASSET_URL"
  out "sha256=$ACTUAL_SHA"
  out "message=dry-run: akan memasang ke ${DEST_BIN}"
  exit 0
fi

mkdir -p "$DEST_DIR"
if [ -f "$DEST_BIN" ]; then
  cp -p "$DEST_BIN" "${DEST_BIN}.bak" || true
fi

# pasang secara atomik: tulis di direktori yang sama lalu rename
STAGE="${DEST_BIN}.new.$$"
cp "$NEW_BIN" "$STAGE"
chmod 0755 "$STAGE"
mv -f "$STAGE" "$DEST_BIN"
log "terpasang: ${DEST_BIN} (v${LATEST_VERSION})"

# jalankan ulang aplikasi bila diminta
if [ -n "$RESTART_PATH" ] && [ -x "$RESTART_PATH" ]; then
  log "menjalankan ulang ${RESTART_PATH}"
  ( setsid "$RESTART_PATH" >/dev/null 2>&1 & ) || true
fi

out "status=updated"
out "latest_version=$LATEST_VERSION"
out "current_version=$CURRENT_VERSION"
out "update_available=false"
out "asset_url=$ASSET_URL"
out "sha256=$ACTUAL_SHA"
out "message=update selesai ke versi ${LATEST_VERSION}"
exit 0
