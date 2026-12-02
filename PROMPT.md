# PROMPT — gDrive-Backup

Bangun aplikasi desktop **gDrive-Backup** (Rust + Tauri) untuk backup folder lokal ke
Google Drive secara **incremental**, lintas-platform **Windows / macOS / Linux**.

---

## 0. Ringkasan singkat

- **Nama produk**: `gDrive-Backup`; binary `gdrive-backup`; repo `sufehmi/gdrive-backup`.
- **Stack**: Rust (backend) + Tauri v2 (window & IPC). Frontend: HTML/CSS/JS statis
  (tanpa bundler/Node; CDN tidak dipakai pada saat runtime — semua asset di-bundle).
- **Alur utama**: otentikasi Google lewat **browser sistem** → token disimpan **aman**
  (OS keychain) → pengguna memilih folder sumber (bisa banyak / "semua") + folder tujuan
  di Drive → atur jadwal → aplikasi melakukan **incremental backup otomatis**.
- **Akses Drive = read-only terhadap isi Drive yang sudah ada.** Scope hanya
  `drive.file`, tanpa penghapusan dan tanpa menimpa file milik pengguna; satu-satunya tulis
  adalah membuat file backup baru di folder tujuan milik aplikasi (detail: §1.2, §6).
- **UI**: window utama menampilkan **progress backup** (real-time) + daftar job/riwayat.
- **Update**: tombol **Check for Updates** di menu **Settings** + auto-update diri sendiri,
  versi terbaru dibaca dari `auto-update.txt` di repo GitHub.

## 1. Fitur wajib

### 1.1 Otentikasi Google Drive via browser
- Tombol **Sign in with Google** di UI memanggil **browser default OS** (bukan webview
  Tauri) dengan URL OAuth2 Authorization Code + **PKCE**.
- Redirect ke **loopback** `http://127.0.0.1:<port-acak>/oauth2/callback`; aplikasi
  menjalankan server HTTP sementara yang menangkap `code` lalu menukarnya dengan token.
  Server di-shutdown otomatis setelah callback diterima atau timeout (default 5 menit).
- **Scope HANYA satu**: `https://www.googleapis.com/auth/drive.file`
  (aplikasi hanya bisa menyentuh file/folder yang ia buat sendiri).
  **Scope `drive` (full), `drive.metadata`, dan scope baca-tulis lain DILARANG.**
  Lihat §1.2 untuk alasan dan batasannya.
- Client ID/Secret diisi lewat Settings (OAuth client tipe **Desktop** dari Google Cloud
  Console), bukan hardcoded rahasia. Client ID boleh disimpan di config biasa; **client
  secret & token masuk ke penyimpanan aman** (lihat 1.3).
- Token **refresh otomatis** ketika expired; UI harus menampilkan status login
  (terhubung/expired/perlu login ulang) dan tombol **Sign out** (hapus token + revoke).
- **Verifikasi scope setelah login**: baca `scope` dari response token dan **tolak bila
  berisi scope di luar `drive.file`** (tampilkan pesan error, jangan lanjut).

### 1.2 Batasan akses Drive (least privilege, WAJIB)

- **Tidak ada penghapusan.** Aplikasi tidak pernah memanggil `files.delete`,
  `files.update` dengan `trashed=true`, `files.trash`, maupun `permissions.delete`.
  File lokal yang dihapus **tidak pernah** dipantulkan ke Drive — tidak ada opsi
  "mirror deletions" sama sekali.
- **Tidak menimpa milik orang lain.** `files.update` hanya boleh untuk `drive_file_id`
  yang tercatat di `state.json` (artinya file itu memang dibuat aplikasi). Untuk
  file id yang tidak dikenal → **skip + warning**, bukan update.
- **Tulis hanya di dalam folder tujuan.** Semua `files.create` wajib membawa
  `parents=[<id folder di bawah folder tujuan>]`; membuat folder/file di root Drive
  di luar folder tujuan dilarang.
- **Tidak mengubah sharing/permission** dan tidak memindahkan (`addParents/removeParents`)
  file yang sudah ada.
- Semua bacaan Drive (list folder, `md5Checksum`, metadata) memang **read-only**;
  satu-satunya operasi tulis adalah membuat/mengunggah **versi baru** file backup
  di dalam folder tujuan milik aplikasi.

### 1.3 Penyimpanan token yang aman
- Gunakan keychain OS via crate **`keyring`**:
  - Windows: Credential Manager.
  - macOS: Keychain.
  - Linux: Secret Service (GNOME Keyring / KWallet).
- Nama service: `gdrive-backup`, akun: `google-oauth`.
- Fallback bila keychain tidak tersedia: file `token.enc` dengan enkripsi lokal
  (mis. AES-256-GCM, kunci turunan dari passphrase pengguna / entropy OS) — **jangan pernah
  menulis token plaintext ke disk**, dan jangan log token ke file/console.
- Izin file fallback harus `0600` (Unix).

### 1.4 Pengaturan backup
Semua setting disimpan ke **file konfigurasi terstruktur** (JSON/TOML) di direktori data
aplikasi, dan **dibaca ulang setiap kali eksekusi** (termasuk saat job terjadwal berjalan
tanpa UI). Setting minimal:

```toml
# contoh: config.toml (lokasi: ~/.config/gdrive-backup/ atau ekuivalen OS)
[google]
client_id = "..."                 # rahasia (secret/token) ada di keychain
scopes = ["https://www.googleapis.com/auth/drive.file"]  # SATU-SATUNYA scope; tidak bisa ditambah

[backup]
destination_folder_id = "1abc..."  # folder tujuan di Google Drive
destination_folder_path = "/gDrive-Backup/my-laptop"
include_all = false                # true = seluruh root yang dipilih (mis. home)
sources = ["/home/user/Documents", "/home/user/Projects"]
exclude_globs = [".git/", "node_modules/", "*.tmp", ".cache/"]
follow_symlinks = false
max_file_size_mb = 0               # 0 = tanpa batas
preserve_permissions = true        # simpan metadata permission sebagai appProperties

[schedule]
enabled = true
frequency = "daily"                # manual|hourly|daily|weekly
at = "02:00"                       # untuk daily/weekly (HH:MM lokal)
weekday = "sunday"                 # hanya untuk weekly
run_on_start = true
only_if_idle = false

[app]
version = "1.0.0"
check_update_on_start = true
log_level = "info"
```

- Dialog pemilih folder memakai **native file dialog** Tauri (multi-select folder).
- **"Semua"**: opsi `include_all` mem-backup seluruh isi folder root yang dipilih
  (mis. home directory) dengan daftar exclude default yang aman.
- Validasi saat menyimpan: folder sumber harus ada & readable; folder tujuan harus valid di
  Drive; jadwal harus konsisten; tampilkan error yang jelas di UI.
- Karena scope hanya `drive.file`, aplikasi **tidak bisa** melihat folder/file Drive yang
  dibuat aplikasi lain. Konsekuensi desain: folder tujuan dibuat oleh aplikasi sendiri
  (default `/gDrive-Backup/<nama-komputer>`), dan pemilih folder tujuan hanya menampilkan
  folder yang memang terlihat oleh aplikasi.

### 1.5 Incremental backup
- **Definisi**: hanya file **baru atau berubah** yang diunggah pada run berikutnya.
- **Deteksi perubahan** dua lapis:
  1. *Fast path*: `size` + `mtime` berubah → kandidat upload.
  2. *Kepastian*: hash **SHA-256** (atau MD5 untuk pembandingan langsung dengan
     `md5Checksum` Drive) dihitung hanya bila fast path ragu.
- Simpan **state** di `state.json` (atau SQLite) di direktori data aplikasi:
  `path → {size, mtime, sha256, drive_file_id, drive_md5, uploaded_at}`.
  State dipakai untuk skip upload dan untuk **restore/verifikasi**.
- Upload memakai **resumable upload** Drive API (`uploadType=resumable`) agar file besar
  aman dari koneksi putus; retry dengan **exponential backoff** (mis. 1s,2s,4s,8s, maks 5x).
- Struktur folder lokal **direplikasi** di bawah folder tujuan Drive
  (`<dest>/<source-root>/<relative-path>`).
- File yang dihapus lokal **tidak pernah dihapus di Drive** — **tidak ada** opsi
  "mirror deletions". Riwayat hanya mencatat "file hilang dari sumber", tanpa aksi apa pun
  ke Drive (lihat §1.2).
- Batasi paralelisme upload (default 2–4) dan **rate limit**; hormati `429`/`5xx`
  dengan `Retry-After` bila ada.
- Jika ada **dua job berjalan bersamaan**, gunakan lock file agar tidak double-upload.

### 1.6 Penjadwalan
- Scheduler di proses utama: hitung waktu run berikutnya dari `schedule`, jalankan job,
  simpan `last_run`, `next_run`, `last_status`, `last_error`.
- Mode headless: binary menerima `gdrive-backup run --once` untuk dipanggil oleh
  systemd timer / Task Scheduler / launchd — tetap membaca config yang sama.
- Setelah run selesai (sukses/gagal), tulis entri ke **riwayat** dan tampilkan notifikasi
  ringkas bila window sedang terbuka.

### 1.7 UI & progress (window utama)
- **Progress real-time** di window utama lewat event Tauri (`emit`) dari Rust:
  - Nama file yang sedang diproses, ukuran, **byte terkirim/total**, kecepatan (MB/s), ETA.
  - Progress **total**: `files_done/files_total`, `bytes_done/bytes_total`, %.
  - Status job: `Idle / Scanning / Uploading / Verifying / Done / Error / Cancelled`.
- Tombol: **Start backup now**, **Pause/Resume**, **Cancel**, **Open destination folder**,
  **Settings**, **View history**.
- Tabel riwayat: waktu mulai/selesai, jumlah file, total byte, hasil, pesan error.
- Menu **Settings**: Google account, sumber/tujuan, jadwal, exclude, **Updates**, About.

### 1.8 Auto-update
- Di **Settings → Updates** ada tombol **Check for updates**, dan opsi
  **Automatically install updates**.
- Versi terbaru dibaca dari:
  `https://raw.githubusercontent.com/sufehmi/gdrive-backup/master/auto-update.txt`
  (fallback ke branch `main` bila `master` tidak ada — repo saat ini memakai `main`).
- Format manifest: baris pertama non-komentar = versi semver terbaru
  (contoh file ada di repo: `auto-update.txt`).
- Bandingkan dengan versi berjalan (`CARGO_PKG_VERSION`). Bila lebih baru:
  - Tampilkan dialog: versi sekarang → versi baru, catatan rilis, tombol **Update now**.
  - Panggil **helper script** (lihat §2) untuk unduh + verifikasi + pasang + restart.
  - UI menampilkan progress unduhan dan hasil; bila gagal, tampilkan pesan error yang bisa
    disalin, dan **jangan merusak instalasi lama** (helper membuat `.bak`).
- **Wajib verifikasi SHA-256** asset terhadap `checksums.txt` pada rilis sebelum memasang.
- Pada Windows, helper harus menunggu proses aplikasi keluar sebelum mengganti binary.

## 2. Helper auto-update (sudah tersedia di repo ini)

- `scripts/auto-update.sh` — Linux/macOS.
- `scripts/auto-update.ps1` — Windows (PowerShell).
- Keduanya punya **kontrak output identik** (satu `KEY=VALUE` per baris di stdout) supaya
  kode Rust memakai satu parser:

```
status=ok|up_to_date|update_available|updated|error
latest_version=1.1.0
current_version=1.0.0
update_available=true|false
asset_url=https://github.com/.../releases/download/v1.1.0/gdrive-backup-linux-x86_64.tar.gz
sha256=<hex>
message=...
```

- Exit code: `0` sukses/up-to-date, `10` update tersedia (mode `--check`), `1` error.
- Pemakaian dari Rust (contoh):

```bash
# cek saja
scripts/auto-update.sh --check --current-version "$CARGO_PKG_VERSION"

# pasang (aplikasi memanggil ini lalu keluar; helper menunggu PID lalu restart)
scripts/auto-update.sh --apply \
  --current-version "$CARGO_PKG_VERSION" \
  --install-dir "$(dirname "$(which gdrive-backup)")" \
  --wait-pid $$ --restart /usr/local/bin/gdrive-backup
```

- Konvensi **nama asset rilis** (harus diikuti CI saat membuat release):
  - `gdrive-backup-linux-x86_64.tar.gz`, `gdrive-backup-linux-aarch64.tar.gz`
  - `gdrive-backup-macos-x86_64.tar.gz`, `gdrive-backup-macos-aarch64.tar.gz`
  - `gdrive-backup-windows-x86_64.zip`
  - plus `checksums.txt` berisi `SHA256  <nama-file>` untuk semua asset.
- Arsip berisi binary bernama `gdrive-backup` (atau `gdrive-backup.exe` di Windows).

## 3. Struktur proyek yang diharapkan

```
gdrive-backup/
├── Cargo.toml
├── auto-update.txt
├── README.md
├── PROMPT.md
├── scripts/
│   ├── auto-update.sh
│   ├── auto-update.ps1
│   └── release.sh              # build + checksums + siap upload release
├── src-tauri/
│   ├── tauri.conf.json
│   ├── src/
│   │   ├── main.rs
│   │   ├── config.rs           # load/save config, validasi
│   │   ├── auth.rs             # OAuth loopback + PKCE + refresh
│   │   ├── secrets.rs          # keyring + fallback terenkripsi
│   │   ├── drive.rs            # Drive API: folder, resumable upload, md5
│   │   ├── backup.rs           # scan, diff incremental, state, job runner
│   │   ├── scheduler.rs        # jadwal + run-on-start
│   │   ├── updater.rs          # panggil helper script, parse KEY=VALUE
│   │   └── commands.rs         # #[tauri::command] + emit progress
│   └── icons/
└── ui/                         # HTML/CSS/JS statis (tanpa build step)
    ├── index.html
    ├── settings.html
    └── app.js
```

## 4. Detail teknis Drive API yang harus benar

- Buat folder bertingkat: `files.create` dengan `mimeType=application/vnd.google-apps.folder`
  dan `parents=[...]`; cache `folder_path → folder_id` selama satu run.
- Cek duplikat nama di parent yang sama sebelum membuat folder/file.
- Upload resumable:
  1. `POST https://www.googleapis.com/upload/drive/v3/files?uploadType=resumable`
     dengan metadata JSON → dapat header `Location` (session URI).
  2. `PUT` chunk (mis. 8 MB, kelipatan 256 KB) ke session URI; `308 Resume Incomplete`
     berarti lanjutkan; `200/201` berarti selesai.
  3. Bila `404/410`, session mati → mulai ulang session.
- Setelah upload, bandingkan `md5Checksum` Drive dengan hash lokal; bila beda → tandai gagal
  dan retry, jangan tulis ke state sebagai sukses.
- Setiap response Drive harus dicek statusnya; error `403 insufficientPermissions` atau
  `401` harus memicu status **perlu login ulang**, bukan retry tak berujung.
- **Endpoint yang DILARANG dipanggil** (harus tidak ada satupun referensinya di kode):
  `files.delete`, `files.update(trashed=true)`, `permissions.delete`, `files.copy` ke
  luar folder tujuan, dan semua pemanggilan dengan scope di luar `drive.file`.
- Bila ada kebutuhan membaca metadata Drive (mis. memilih folder tujuan), gunakan
  `files.list`/`files.get` **read-only** dengan `fields` yang minimal.

## 5. Kriteria penerimaan (Definition of Done)

1. `cargo build --release` sukses di Linux; build Windows/macOS disiapkan lewat CI
   (GitHub Actions matrix) dengan nama asset sesuai §2.
2. Login Google lewat browser berhasil, token tersimpan di keychain, dan **tidak ada token
   plaintext** di file config maupun log.
3. Memilih 2 folder sumber + folder tujuan Drive, lalu **Start backup now**:
   - Run pertama mengunggah semua file.
   - Run kedua **tanpa perubahan** mengunggah **0 file** (dibuktikan di log/UI).
   - Setelah mengubah 1 file, run ketiga mengunggah **tepat 1 file**.
4. Progress di window utama bergerak (byte & file counter) selama upload file besar,
   dan **Cancel** benar-benar menghentikan job.
5. Mengubah jadwal di Settings lalu restart aplikasi → jadwal baru yang dipakai
   (setting persisten & dibaca ulang).
6. **Check for updates** dengan `auto-update.txt` berisi versi lebih tinggi → dialog update
   muncul; dengan versi sama/lebih rendah → "sudah versi terbaru".
7. Helper auto-update diuji: `--check` mengembalikan exit `10` saat ada versi baru, dan
   `--apply --dry-run` menampilkan rencana tanpa mengubah binary.
8. Semua error jaringan/Drive menghasilkan pesan yang bisa dibaca manusia + entri riwayat,
   bukan panic.
9. **Scope OAuth terverifikasi**: token yang diterima hanya membawa `drive.file`; bila ada
   scope lain, login ditolak dengan pesan error.
10. **Tidak ada operasi destruktif**: grep terhadap kode sumber menemukan **0** pemanggilan
    `files.delete`, `permissions.delete`, dan `trashed=true`; uji menghapus file lokal lalu
    menjalankan backup → file di Drive **tetap ada**.

## 6. Batasan (aturan mutlak)

- **Akses ke Google Drive bersifat read-only terhadap isi Drive yang sudah ada.**
  Satu-satunya operasi tulis yang diizinkan adalah membuat file/folder backup **baru**
  di dalam folder tujuan milik aplikasi (scope `drive.file`). Tidak ada scope penuh,
  tidak ada penghapusan, tidak ada penimpaan file milik pengguna (lihat §1.2).
- **Verifikasi/QA terhadap akun Google sungguhan hanya dengan token read-only.**
  Jangan menjalankan uji yang mengunggah/mengubah/menghapus data Drive pengguna; uji
  tulis dilakukan pada mock server Drive, bukan pada akun nyata.
- Jangan menaruh rahasia (client secret, token) di repo maupun di log.
- Jangan menambahkan telemetri/analytics.
- Dependensi Rust pilih yang aktif dirawat; hindari crate yang mewajibkan Node/bundler.
- UI boleh sederhana, tapi progress & status harus jelas dan tidak memblokir thread UI.
