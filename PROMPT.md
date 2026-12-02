# PROMPT — gDrive-Backup

Bangun aplikasi desktop **gDrive-Backup** (Rust + Tauri) untuk **backup incremental satu
arah dari Google Drive ke folder lokal**, lintas-platform **Windows / macOS / Linux**.

> **ARAH DATA (paling penting, jangan terbalik):**
> **Google Drive = SUMBER. Folder lokal = TUJUAN.**
> Data hanya mengalir **turun**: Drive → disk lokal. Aplikasi **tidak pernah** mengunggah,
> membuat, mengganti nama, memindahkan, atau menghapus apa pun di Google Drive.
> Ini *bukan* aplikasi backup folder-lokal-ke-Drive.

---

## 0. Ringkasan singkat

- **Nama produk**: `gDrive-Backup`; binary `gdrive-backup`; repo `sufehmi/gdrive-backup`.
- **Stack**: Rust (backend) + Tauri v2 (window & IPC). Frontend: HTML/CSS/JS statis
  (tanpa bundler/Node; semua asset di-bundle, tidak ada CDN pada runtime).
- **Alur utama**: otentikasi Google lewat **browser sistem** → token disimpan **aman**
  (OS keychain) → pengguna memilih **sumber di Drive** (seluruh "My Drive" atau satu
  folder Drive) + **folder tujuan lokal** → atur jadwal → aplikasi melakukan **incremental
  backup otomatis** dengan mengunduh file yang baru/berubah di Drive ke folder lokal.
- **Akses Drive = read-only murni.** Scope hanya `drive.readonly`. Client Drive tidak
  memiliki satupun method tulis; satu-satunya pemanggilan ke Drive adalah `GET`
  (`files.list`, `files.get`, `files.get?alt=media`, `files.export`). Yang ditulis aplikasi
  hanyalah **folder tujuan lokal** (detail: §1.2, §6).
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
- **Scope HANYA satu**: `https://www.googleapis.com/auth/drive.readonly`
  (baca metadata + isi file, tanpa kemampuan mengubah apa pun).
  **Scope `drive` (full), `drive.file`, dan semua scope lain yang mengandung kemampuan
  tulis DILARANG.** `drive.file` tidak dipakai karena ia hanya melihat file yang dibuat
  aplikasi sendiri — padahal aplikasi ini justru harus membaca file milik pengguna.
  Lihat §1.2 untuk alasan dan batasannya.
- Client ID/Secret diisi lewat Settings (OAuth client tipe **Desktop** dari Google Cloud
  Console), bukan hardcoded rahasia. Client ID boleh disimpan di config biasa; **client
  secret & token masuk ke penyimpanan aman** (lihat 1.3).
- Token **refresh otomatis** ketika expired; UI harus menampilkan status login
  (terhubung/expired/perlu login ulang) dan tombol **Sign out** (hapus token + revoke).
- **Verifikasi scope setelah login**: baca `scope` dari response token dan **tolak bila
  berisi scope di luar `drive.readonly`** (tampilkan pesan error, jangan lanjut).

### 1.2 Batasan akses Drive (read-only murni, WAJIB)

- **Tidak ada operasi tulis sama sekali ke Drive.** Aplikasi tidak pernah memanggil
  `files.create`, `files.update`, `files.delete`, `files.copy`, `files.trash`,
  `permissions.*`, maupun `revisions.delete`. Tidak ada `files.update(trashed=true)`.
- **Tidak ada method HTTP tulis ke Drive API**: dilarang `POST`, `PUT`, `PATCH`, dan
  `DELETE` terhadap endpoint Drive. Semua request Drive adalah `GET` read-only:
  - `GET /drive/v3/files` (`files.list`) — enumerasi sumber, metadata, `md5Checksum`.
  - `GET /drive/v3/files/{id}` (`files.get`) — metadata satu file.
  - `GET /drive/v3/files/{id}?alt=media` — unduh isi file biner.
  - `GET /drive/v3/files/{id}/export` (`files.export`) — ekspor dokumen Google Workspace.
  - `GET /drive/v3/about?fields=user` — email akun yang sedang login.
- **File yang hilang dari Drive TIDAK dihapus secara lokal.** Tidak ada opsi "mirror
  deletions". Riwayat cukup mencatat `no longer on Drive — local copy kept`.
- **Satu-satunya sisi yang ditulis adalah folder tujuan lokal.** Penulisan lokal harus
  aman: tulis ke `<nama>.part` lalu `rename` atomik setelah checksum cocok, sehingga file
  hasil unduhan setengah jadi tidak pernah dianggap final.
- **Tidak mengubah isi sumber** walau untuk "memperbaiki" nama/izin; nama file lokal boleh
  disanitasi agar sah di filesystem tujuan, tetapi Drive tidak disentuh.
- File lokal yang sudah ada tetapi **bukan** milik aplikasi (tidak ada di `state.json`)
  tidak boleh ditimpa diam-diam: beri nama alternatif atau catat konflik, sesuai §1.5.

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
scopes = ["https://www.googleapis.com/auth/drive.readonly"]  # SATU-SATUNYA scope

[backup]
# --- SUMBER: Google Drive (read-only) ---
source_mode = "my_drive"           # my_drive | folder
source_folder_id = ""              # wajib terisi bila source_mode = "folder"
source_folder_name = "Backups"     # hanya label untuk UI
include_shared_with_me = false     # item "Shared with me" ikut dibackup atau tidak
follow_shortcuts = false           # ikuti Drive shortcut ke targetnya (tetap read-only)

# --- TUJUAN: folder lokal ---
destination_dir = "/home/user/DriveBackup"
exclude_globs = ["*.tmp", ".cache/", "node_modules/"]   # pola pada path relatif Drive
max_file_size_mb = 0               # 0 = tanpa batas; file lebih besar di-skip + dicatat

# --- dokumen Google Workspace ---
export_workspace_docs = true
export_docs_mime = "application/vnd.openxmlformats-officedocument.wordprocessingml.document"   # .docx
export_sheets_mime = "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"       # .xlsx
export_slides_mime = "application/vnd.openxmlformats-officedocument.presentationml.presentation" # .pptx
export_drawings_mime = "image/png"                                                              # .png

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

- Folder tujuan lokal dipilih lewat **native file dialog** Tauri (pilih folder).
- **"Semua"**: `source_mode = "my_drive"` mem-backup seluruh "My Drive" yang terlihat oleh
  akun; `source_mode = "folder"` hanya satu folder Drive beserta seluruh sub-foldernya.
- Validasi saat menyimpan: folder tujuan lokal harus ada/dapat dibuat & **writable**;
  `source_folder_id` wajib valid bila mode `folder`; jadwal harus konsisten; tampilkan
  error yang jelas di UI.
- Dengan scope `drive.readonly`, aplikasi **dapat melihat seluruh Drive pengguna** untuk
  dibaca — inilah yang memungkinkan backup penuh, tanpa sekalipun menulis ke Drive.

### 1.5 Incremental backup (Drive → lokal)
- **Definisi**: hanya file yang **baru di Drive atau berubah di Drive** yang diunduh pada
  run berikutnya. File lokal yang sudah sesuai tidak diunduh ulang.
- **Enumerasi sumber**: `files.list` dengan `fields` minimal
  (`id, name, mimeType, size, md5Checksum, modifiedTime, parents, trashed, capabilities`),
  paginasi `pageToken` sampai habis, dan selalu `q = "... and trashed = false"`.
  Untuk mode `folder`, telusuri sub-folder secara rekursif (`'<id>' in parents`).
- **Deteksi perubahan** dua lapis terhadap `state.json`:
  1. *Fast path*: `drive_file_id` sama + `size` sama + `modifiedTime` sama → **skip**.
  2. *Kepastian*: bila `modifiedTime` berbeda tetapi `md5Checksum` sama dengan hash di
     state → **skip** (hanya metadata berubah); selain itu → **unduh**.
- Simpan **state** di `state.json` (atau SQLite) di direktori data aplikasi:
  `drive_file_id → {rel_path, name, size, modifiedTime, drive_md5, local_sha256, downloaded_at}`.
  State dipakai untuk skip unduhan dan untuk **verifikasi** hasil backup.
- **Unduhan resumable**: `files.get?alt=media` dengan header HTTP **`Range`**
  (`bytes=<offset>-`) dan file sementara `<nama>.part`; retry dengan **exponential
  backoff** (mis. 1s,2s,4s,8s, maks 5x). Hormati `206 Partial Content`, dan `416` berarti
  offset tidak sah → mulai ulang dari 0. Setelah selesai: verifikasi **MD5** terhadap
  `md5Checksum` Drive (bila tersedia), lalu **rename atomik** ke nama final.
- **Dokumen Google Workspace** tidak punya isi biner di Drive: gunakan `files.export`
  dengan MIME dari §1.4 (Docs→`.docx`, Sheets→`.xlsx`, Slides→`.pptx`, Drawings→`.png`).
  Ekspor tidak memiliki `md5Checksum`, jadi perubahan dideteksi lewat `modifiedTime`;
  bila `export_workspace_docs = false`, item ini di-skip dan dicatat di riwayat.
  Format yang tidak bisa diekspor (Forms, Sites, Apps Script, Maps) → **skip + catat**.
- **Struktur folder Drive direplikasi** di bawah folder tujuan lokal
  (`<destination_dir>/<relative-drive-path>`). Nama file/folder disanitasi untuk
  filesystem tujuan (`\ / : * ? " < > |`, trailing dot/spaces di Windows, nama reserved).
- **Kolisi nama**: dua item Drive dengan nama sama di folder yang sama → yang kedua
  mendapat suffix ` (<drive_file_id 8 char>)`; pemetaan ini disimpan di state agar stabil.
  Pada filesystem case-insensitive, perbandingan nama dilakukan case-folded.
- **File lokal yang berubah oleh pengguna**: bila hash lokal tidak cocok dengan state,
  perlakukan sebagai konflik — unduh ke `<nama>.from-drive` (jangan menimpa hasil edit
  pengguna) dan catat di riwayat. Tidak ada pengunggahan balik ke Drive, titik.
- **File hilang dari Drive**: biarkan salinan lokal tetap ada, catat
  `no longer on Drive — local copy kept`, dan hapus entri state-nya agar bila muncul lagi
  dengan id baru akan diunduh ulang.
- Batasi paralelisme unduhan (default 2–4) dan **rate limit**; hormati `429`/`5xx`
  dengan `Retry-After` bila ada.
- Jika ada **dua job berjalan bersamaan**, gunakan lock file agar tidak double-download.
- `401`/`403 insufficientPermissions` → status **perlu login ulang**, bukan retry tanpa
  henti. Kuota/izin per file (`403` pada satu item) → catat error item itu, lanjutkan item
  lain, jangan batalkan seluruh run.

### 1.6 Penjadwalan
- Scheduler di proses utama: hitung waktu run berikutnya dari `schedule`, jalankan job,
  simpan `last_run`, `next_run`, `last_status`, `last_error`.
- Mode headless: binary menerima `gdrive-backup run --once` untuk dipanggil oleh
  systemd timer / Task Scheduler / launchd — tetap membaca config yang sama.
- Setelah run selesai (sukses/gagal), tulis entri ke **riwayat** dan tampilkan notifikasi
  ringkas bila window sedang terbuka.

### 1.7 UI & progress (window utama)
- **Progress real-time** di window utama lewat event Tauri (`emit`) dari Rust:
  - Nama file yang sedang diunduh, ukuran, **byte diterima/total**, kecepatan (MB/s), ETA.
  - Progress **total**: `files_done/files_total`, `bytes_done/bytes_total`, %.
  - Status job: `Idle / Listing / Downloading / Verifying / Done / Error / Cancelled`.
- Ringkasan sumber & tujuan di window utama: `Google Drive: <My Drive | nama folder>` →
  `<folder tujuan lokal>`, plus tombol **Open backup folder** (membuka folder **lokal**
  di file manager OS) dan **Open source in Drive** (membuka
  `https://drive.google.com/drive/my-drive` atau `.../folders/<id>` di browser — murni
  navigasi baca).
- Tombol: **Start backup now**, **Pause/Resume**, **Cancel**, **Open backup folder**,
  **Settings**, **View history**.
- Tabel riwayat: waktu mulai/selesai, jumlah file diunduh, total byte, hasil, pesan error.
- Menu **Settings**: Google account, **sumber Drive**, **folder tujuan lokal**, jadwal,
  exclude, format ekspor Workspace, **Updates**, About.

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
- Self-update hanya menyentuh **binary aplikasi sendiri**, tidak ada hubungannya dengan
  Google Drive; aturan read-only Drive tetap berlaku penuh.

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
├── crates/
│   └── gdrive-core/            # inti bebas GUI (bisa dites headless)
│       └── src/
│           ├── lib.rs
│           ├── config.rs       # load/save config, validasi
│           ├── auth.rs         # OAuth loopback + PKCE + refresh + cek scope
│           ├── drive.rs        # Drive API READ-ONLY: list, get, alt=media, export
│           ├── diff.rs         # bandingkan listing Drive dengan state lokal
│           ├── state.rs        # state.json per drive_file_id
│           ├── backup.rs       # job runner: list → diff → download → verify
│           ├── scheduler.rs    # jadwal + run-on-start
│           └── updater.rs      # panggil helper script, parse KEY=VALUE
├── src-tauri/
│   ├── tauri.conf.json
│   ├── src/
│   │   ├── main.rs             # CLI: window / run --once
│   │   ├── lib.rs              # #[tauri::command] + emit progress
│   │   └── secrets.rs          # keyring + fallback terenkripsi
│   └── icons/
└── ui/                         # HTML/CSS/JS statis (tanpa build step)
    ├── index.html
    ├── styles.css
    └── app.js
```

## 4. Detail teknis Drive API yang harus benar

- **Semua pemanggilan Drive bersifat read-only (`GET`).** Tidak ada `POST`/`PUT`/`PATCH`/
  `DELETE` ke Drive API di mana pun dalam kode (test harus menjaganya, lihat §5.10).
- **Listing**: `GET https://www.googleapis.com/drive/v3/files` dengan parameter
  `q`, `fields=nextPageToken, files(id,name,mimeType,size,md5Checksum,modifiedTime,parents,trashed)`,
  `pageSize=1000`, `supportsAllDrives=false`, dan ikuti `nextPageToken` hingga habis.
  - Seluruh Drive: `q = "trashed = false"`.
  - Satu folder: `q = "'<folder_id>' in parents and trashed = false"`, lalu rekursi ke
    setiap item dengan `mimeType = application/vnd.google-apps.folder`.
- **Metadata satu file**: `GET /drive/v3/files/{id}?fields=...` bila perlu memvalidasi
  `source_folder_id` (harus ada dan `mimeType` folder; selain itu error yang jelas).
- **Unduh isi**: `GET /drive/v3/files/{id}?alt=media` dengan `Authorization: Bearer ...`
  dan opsional `Range: bytes=<offset>-` untuk melanjutkan `.part`.
  - `200 OK` = isi penuh; `206 Partial Content` = lanjutan; `416` = restart dari 0.
  - Hitung MD5 secara streaming selama penulisan; bandingkan dengan `md5Checksum`.
- **Ekspor Workspace**: `GET /drive/v3/files/{id}/export?mimeType=<target>`; perhatikan
  batas ukuran ekspor Google (±10 MB untuk beberapa format) → bila `403/413`, catat item
  itu sebagai `export_too_large` dan lanjutkan.
- Setiap response Drive harus dicek statusnya; error `403 insufficientPermissions` atau
  `401` harus memicu status **perlu login ulang**, bukan retry tak berujung.
- **Endpoint yang DILARANG dipanggil** (harus tidak ada satupun referensinya di kode):
  `files.create`, `files.update`, `files.delete`, `files.copy`, `permissions.create`,
  `permissions.delete`, `revisions.delete`, `upload/drive/v3/files`, dan semua pemanggilan
  dengan scope di luar `drive.readonly`.
- Token dikirim hanya lewat header `Authorization`, tidak pernah sebagai query parameter
  (agar tidak bocor ke log).

## 5. Kriteria penerimaan (Definition of Done)

1. `cargo build --release` sukses di Linux; build Windows/macOS disiapkan lewat CI
   (GitHub Actions matrix) dengan nama asset sesuai §2.
2. Login Google lewat browser berhasil, token tersimpan di keychain, dan **tidak ada token
   plaintext** di file config maupun log.
3. Memilih sumber Drive + folder tujuan lokal, lalu **Start backup now**:
   - Run pertama **mengunduh** semua file dari sumber Drive ke folder lokal.
   - Run kedua **tanpa perubahan di Drive** mengunduh **0 file** (dibuktikan di log/UI).
   - Setelah satu file **di Drive** berubah, run ketiga mengunduh **tepat 1 file**.
4. Progress di window utama bergerak (byte & file counter) selama unduhan file besar,
   dan **Cancel** benar-benar menghentikan job.
5. Mengubah jadwal di Settings lalu restart aplikasi → jadwal baru yang dipakai
   (setting persisten & dibaca ulang).
6. **Check for updates** dengan `auto-update.txt` berisi versi lebih tinggi → dialog update
   muncul; dengan versi sama/lebih rendah → "sudah versi terbaru".
7. Helper auto-update diuji: `--check` mengembalikan exit `10` saat ada versi baru, dan
   `--apply --dry-run` menampilkan rencana tanpa mengubah binary.
8. Semua error jaringan/Drive menghasilkan pesan yang bisa dibaca manusia + entri riwayat,
   bukan panic.
9. **Scope OAuth terverifikasi**: token yang diterima hanya membawa `drive.readonly`; bila
   ada scope lain, login ditolak dengan pesan error.
10. **Tidak ada operasi tulis ke Drive**: grep terhadap kode sumber menemukan **0**
    pemanggilan `files.create`, `files.update`, `files.delete`, `permissions.*`, dan
    `trashed=true` sebagai aksi tulis; mock server pada test harus **menolak** setiap
    request selain `GET`, dan uji menghapus satu file dari sumber mock → salinan lokal
    **tetap ada**.

## 6. Batasan (aturan mutlak)

- **Akses ke Google Drive bersifat read-only.** Google Drive hanyalah *sumber* backup.
  Tidak ada satu pun operasi tulis ke Drive — bukan hanya "tidak menghapus", tetapi juga
  tidak membuat, mengunggah, memperbarui, memindahkan, atau mengubah izin. Scope tunggal:
  `drive.readonly`. Satu-satunya yang ditulis adalah **folder tujuan lokal** (lihat §1.2).
- **Arah backup satu arah: Drive → lokal.** Tidak ada fitur sinkronisasi dua arah, tidak
  ada "upload kembali perubahan lokal", dan tidak ada mode restore-ke-Drive.
- **Verifikasi/QA terhadap akun Google sungguhan hanya dengan token read-only.**
  Jangan menjalankan uji yang mengunggah/mengubah/menghapus data Drive pengguna; seluruh
  uji otomatis dilakukan pada mock server Drive, bukan pada akun nyata.
- Jangan menaruh rahasia (client secret, token) di repo maupun di log.
- Jangan menambahkan telemetri/analytics.
- Dependensi Rust pilih yang aktif dirawat; hindari crate yang mewajibkan Node/bundler.
- UI boleh sederhana, tapi progress & status harus jelas dan tidak memblokir thread UI.
