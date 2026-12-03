#!/usr/bin/env sh
#
# gDrive-Backup — auto-update helper (Linux / macOS)
#
# shellcheck disable=SC3043  # `local` — supported by dash, bash, ksh and zsh
# shellcheck disable=SC3040  # `set -o pipefail` — enabled only when available
# shellcheck disable=SC2317  # cleanup/restart_app — invoked via trap
# shellcheck disable=SC2329
#
# This file must stay POSIX-sh compatible: on Debian/Ubuntu `/bin/sh` is dash,
# which rejects bash-isms such as here-strings (`<<<`) and `set -o pipefail`.
# The application invokes this script through `sh`, so relying on bash-only
# features breaks the whole update check on those systems. CI runs `sh -n`
# against this file to keep it that way.
#
# Dipanggil oleh aplikasi (Rust/Tauri) melalui command:
#     auto-update.sh --check
#     auto-update.sh --apply --current-version 1.0.0 --install-dir /path/to/bin \
#                    --asset-url <url> --wait-pid 1234 --restart /path/to/bin/gdrive-backup
#
# The argument contract is IDENTICAL to scripts/auto-update.ps1, so the
# application passes the very same argument list on Linux, macOS and Windows.
#
# TUJUAN
#   1. Membaca versi terbaru dari manifest:
#        https://github.com/sufehmi/gdrive-backup/blob/master/auto-update.txt
#      (raw URL dicoba branch master lalu main)
#   2. Membandingkan dengan versi lokal.
#   3. Mengunduh asset rilis, memverifikasi SHA-256 dari checksums.txt,
#      lalu memasang binary baru secara atomik.
#
# URUTAN PENTING
#   Pada mode --apply, proses aplikasi waited (--wait-pid) DULUAN, sebelum
#   unduhan apa pun. Alasannya: pada Windows file .exe yang sedang berjalan
#   dikunci oleh sistem, jadi binary harus diganti SETELAH aplikasi keluar.
#   Karena aplikasi keluar begitu helper ini dijalankan, semua jalur keluar
#   (sukses maupun gagal) harus menjalankan ulang aplikasi.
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
#   GDB_INSTALL_DIR, GDB_RESTART_PATH, GDB_WAIT_PID, GDB_STATUS_FILE,
#   GDB_SELF_CLEANUP

set -eu
# pipefail is a bash extension. Enable it when the shell has it, but never let
# the attempt itself kill the script under dash (`set -e`).
if (set -o pipefail) 2>/dev/null; then
  set -o pipefail
fi

REPO="${GDB_UPDATE_REPO:-sufehmi/gdrive-backup}"
MANIFEST_URL="${GDB_UPDATE_MANIFEST_URL:-}"
ASSET_URL="${GDB_UPDATE_ASSET_URL:-}"
CHECKSUMS_URL="${GDB_UPDATE_CHECKSUMS_URL:-}"
CURRENT_VERSION="${GDB_CURRENT_VERSION:-}"
RELEASE_TAG="${GDB_UPDATE_TAG:-}"
INSTALL_DIR="${GDB_INSTALL_DIR:-}"
RESTART_PATH="${GDB_RESTART_PATH:-}"
WAIT_PID="${GDB_WAIT_PID:-}"
STATUS_FILE="${GDB_STATUS_FILE:-${XDG_CACHE_HOME:-$HOME/.cache}/gdrive-backup/update-last.txt}"

CHECK_ONLY=1
DRY_RUN=0
ASSET_NAME=""
MESSAGE=""
LATEST_VERSION=""
TMPDIR_=""
SELF_PATH="$0"
APPLY_MODE=0

log()  { printf '[auto-update] %s\n' "$*" >&2; }
out()  { printf '%s\n' "$*"; }

# ---------------------------------------------------------------- cleanup
# The temporary download directory is always removed. When the application
# materialised this script into a temporary directory (GDB_SELF_CLEANUP=1) the
# script removes itself too — the application may already have exited by then,
# so it cannot clean up afterwards.
cleanup() {
  if [ -n "$TMPDIR_" ] && [ -d "$TMPDIR_" ]; then
    rm -rf "$TMPDIR_"
  fi
  if [ "${GDB_SELF_CLEANUP:-}" = "1" ] && [ -n "$SELF_PATH" ]; then
    rm -f "$SELF_PATH" 2>/dev/null || true
  fi
}
trap cleanup EXIT INT TERM

# --------------------------------------------------------------- restart app
# Portable detach: `setsid` does not exist on macOS, so use nohup inside a
# subshell. On macOS the executable lives inside the .app bundle, so launch it
# through `open` to get a proper foreground application.
restart_app() {
  [ -n "$RESTART_PATH" ] || return 0
  [ -x "$RESTART_PATH" ] || return 0
  case "$RESTART_PATH" in
    *.app/Contents/MacOS/*)
      if command -v open >/dev/null 2>&1; then
        APP_DIR="${RESTART_PATH%%/Contents/MacOS/*}"
        ( nohup open -a "$APP_DIR" >/dev/null 2>&1 & ) || true
        return 0
      fi
      ;;
  esac
  ( nohup "$RESTART_PATH" >/dev/null 2>&1 & ) || true
}

# ---------------------------------------------------------------- status file
# The last outcome is written to a file so the application can show it on the
# next start. A failed update must not be invisible: the application may have
# exited already when the helper noticed the problem.
write_status() {
  local dir
  dir="$(dirname "$STATUS_FILE")"
  mkdir -p "$dir" 2>/dev/null || return 0
  {
    printf 'status=%s\n' "${1:-}"
    printf 'latest_version=%s\n' "${LATEST_VERSION:-}"
    printf 'current_version=%s\n' "${CURRENT_VERSION:-}"
    printf 'update_available=%s\n' "${UPDATE_AVAILABLE:-false}"
    printf 'message=%s\n' "${MESSAGE:-}"
  } > "$STATUS_FILE" 2>/dev/null || true
}

# Every exit path goes through finish(): it writes the status file and, in
# apply mode, restarts the application. The application has already exited by
# that point (the helper waited for it), so the user must never be left
# without a running application.
finish() {
  local code="$1"
  write_status "${2:-error}"
  if [ "$APPLY_MODE" -eq 1 ]; then
    restart_app
  fi
  exit "$code"
}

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
  finish 1 error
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

detect_platform() {
  # POSIX-safe split into the two globals OS and ARCH.
  OS="$(uname -s 2>/dev/null | tr '[:upper:]' '[:lower:]')"
  ARCH="$(uname -m 2>/dev/null)"
  case "$ARCH" in
    x86_64|amd64) ARCH="x86_64" ;;
    aarch64|arm64) ARCH="aarch64" ;;
    armv7l|armv8l) ARCH="armv7" ;;
  esac
}

default_asset_name() {
  detect_platform
  case "$OS" in
    linux)              printf 'gdrive-backup-linux-%s.tar.gz'  "$ARCH" ;;
    darwin)             printf 'gdrive-backup-macos-%s.tar.gz'  "$ARCH" ;;
    mingw*|msys*|cygwin*) printf 'gdrive-backup-windows-%s.zip' "$ARCH" ;;
    *)                  printf 'gdrive-backup-%s-%s.tar.gz'      "$OS" "$ARCH" ;;
  esac
}

binary_name_in_archive() {
  detect_platform
  case "$OS" in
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
  case "$url" in
    file://*) cat "${url#file://}" ;;
    *)
      if command -v curl >/dev/null 2>&1; then
        curl -fsSL --retry 3 --retry-delay 2 "$url"
      elif command -v wget >/dev/null 2>&1; then
        wget -q -O - "$url"
      else
        die "curl atau wget tidak tersedia"
      fi
      ;;
  esac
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

# Tunggu proses aplikasi keluar. Wajib di Windows: file .exe yang sedang
# berjalan tidak dapat ditimpa sebelum prosesnya selesai.
wait_for_app_exit() {
  [ -n "$WAIT_PID" ] || return 0
  log "menunggu proses ${WAIT_PID} keluar..."
  i=0
  while kill -0 "$WAIT_PID" 2>/dev/null; do
    i=$((i + 1))
    if [ "$i" -ge 60 ]; then
      die "proses ${WAIT_PID} tidak keluar dalam 60 detik"
    fi
    sleep 1
  done
  log "proses ${WAIT_PID} sudah keluar"
}

# ------------------------------------------------------------------ main flow
if [ "$CHECK_ONLY" -eq 0 ]; then
  APPLY_MODE=1
  # Aplikasi keluar sebelum helper menimpa binary-nya.
  wait_for_app_exit
fi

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
  MESSAGE="aplikasi sudah versi terbaru"
  UPDATE_AVAILABLE=false
  out "status=up_to_date"
  out "latest_version=$LATEST_VERSION"
  out "current_version=$CURRENT_VERSION"
  out "update_available=false"
  out "asset_url="
  out "sha256="
  out "message=$MESSAGE"
  finish 0 up_to_date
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
  MESSAGE="versi ${LATEST_VERSION} tersedia"
  UPDATE_AVAILABLE=true
  out "status=update_available"
  out "latest_version=$LATEST_VERSION"
  out "current_version=$CURRENT_VERSION"
  out "update_available=true"
  out "asset_url=$ASSET_URL"
  out "sha256="
  out "message=$MESSAGE"
  write_status "update_available"
  exit 10
fi

log "mengunduh ${ASSET_URL}"
TMPDIR_="$(mktemp -d)"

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

DEST_DIR="$(resolve_install_dir)"
DEST_BIN="${DEST_DIR}/${BIN_IN_ARCHIVE}"

if [ "$DRY_RUN" -eq 1 ]; then
  MESSAGE="dry-run: akan memasang ke ${DEST_BIN}"
  UPDATE_AVAILABLE=true
  out "status=ok"
  out "latest_version=$LATEST_VERSION"
  out "current_version=$CURRENT_VERSION"
  out "update_available=true"
  out "asset_url=$ASSET_URL"
  out "sha256=$ACTUAL_SHA"
  out "message=$MESSAGE"
  write_status "ok"
  finish 0 ok
fi

if ! mkdir -p "$DEST_DIR" 2>/dev/null; then
  die "tidak dapat membuat direktori ${DEST_DIR} (butuh hak administrator?)"
fi
if [ -f "$DEST_BIN" ]; then
  cp -p "$DEST_BIN" "${DEST_BIN}.bak" 2>/dev/null || true
fi

# pasang secara atomik: tulis di direktori yang sama lalu rename
STAGE="${DEST_BIN}.new.$$"
if ! cp "$NEW_BIN" "$STAGE" 2>/dev/null; then
  die "tidak dapat menulis ke ${STAGE} (butuh hak administrator?)"
fi
chmod 0755 "$STAGE" 2>/dev/null || true
if ! mv -f "$STAGE" "$DEST_BIN" 2>/dev/null; then
  rm -f "$STAGE" 2>/dev/null || true
  die "gagal mengganti binary ${DEST_BIN} (butuh hak administrator?)"
fi
log "terpasang: ${DEST_BIN} (v${LATEST_VERSION})"

# pada macOS binary berada di dalam bundle .app yang ditandatangani;
# menimpanya membatalkan tanda tangan, jadi tanda tangan ulang secara ad-hoc
case "$DEST_BIN" in
  *.app/Contents/MacOS/*)
    if command -v codesign >/dev/null 2>&1; then
      APP_DIR="${DEST_BIN%%/Contents/MacOS/*}"
      codesign --force --deep --sign - "$APP_DIR" 2>/dev/null || \
        log "PERINGATAN: gagal menandatangani ulang ${APP_DIR}"
    fi
    ;;
esac

MESSAGE="update selesai ke versi ${LATEST_VERSION}"
UPDATE_AVAILABLE=false
out "status=updated"
out "latest_version=$LATEST_VERSION"
out "current_version=$CURRENT_VERSION"
out "update_available=false"
out "asset_url=$ASSET_URL"
out "sha256=$ACTUAL_SHA"
out "message=$MESSAGE"
finish 0 updated
