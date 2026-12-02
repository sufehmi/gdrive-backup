# gDrive-Backup

Backup folder lokal ke **Google Drive** secara **incremental**, berbasis **Rust + Tauri**,
berjalan di **Windows / macOS / Linux**.

Status repo saat ini: **spesifikasi + helper auto-update**. Kode aplikasi
(`src-tauri/`, `ui/`) dibangun mengikuti **[PROMPT.md](PROMPT.md)**.

## Isi repo

| Berkas | Keterangan |
|---|---|
| `PROMPT.md` | Prompt/spesifikasi lengkap untuk membangun aplikasi (pakai ini sebagai prompt untuk coding agent) |
| `auto-update.txt` | Manifest versi terbaru; baris pertama = semver terbaru |
| `scripts/auto-update.sh` | Helper auto-update (Linux/macOS) |
| `scripts/auto-update.ps1` | Helper auto-update (Windows/PowerShell) |
| `scripts/release.sh` | Build + paket asset + `checksums.txt` untuk GitHub Release |

## Auto-update

Versi terbaru dibaca dari:

```
https://raw.githubusercontent.com/sufehmi/gdrive-backup/master/auto-update.txt
```

(fallback ke branch `main` bila `master` tidak ada).

Cek saja:

```bash
scripts/auto-update.sh --check --current-version 1.0.0
```

Keluarannya berformat `KEY=VALUE` per baris (identik dengan versi Windows):

```
status=update_available
latest_version=1.1.0
current_version=1.0.0
update_available=true
asset_url=https://github.com/sufehmi/gdrive-backup/releases/download/v1.1.0/gdrive-backup-linux-x86_64.tar.gz
sha256=
message=versi 1.1.0 tersedia
```

Exit code: `0` sukses / up-to-date, `10` update tersedia (mode `--check`), `1` error.

Pasang versi baru:

```bash
scripts/auto-update.sh --apply \
  --current-version 1.0.0 \
  --install-dir /usr/local/bin \
  --wait-pid <PID-aplikasi> \
  --restart /usr/local/bin/gdrive-backup
```

Binary lama dibackup sebagai `.bak` sebelum diganti.

### Konvensi nama asset rilis

```
gdrive-backup-linux-x86_64.tar.gz
gdrive-backup-linux-aarch64.tar.gz
gdrive-backup-macos-x86_64.tar.gz
gdrive-backup-macos-aarch64.tar.gz
gdrive-backup-windows-x86_64.zip
checksums.txt      # baris: <SHA256>  <nama-file>
```

## Build

```bash
cargo build --release
scripts/release.sh            # build + paket ke dist/
```

## Lisensi

MIT
