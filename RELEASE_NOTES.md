# gDrive-Backup release notes

## 1.0.0

First release of the desktop application.

### Features

- One-way, incremental backup of **Google Drive to a local folder**: Google Drive is the
  source, a folder on your disk is the destination. Data only ever travels downwards.
- Google sign-in through the system browser (OAuth 2.0 Authorization Code + PKCE).
- Secure token storage in the OS keychain, with an AES-256-GCM encrypted file fallback.
- Configurable source (all of "My Drive", or a single Drive folder including its
  sub-folders), a local destination folder, exclude patterns, a maximum file size,
  download concurrency and a minimum interval between downloads.
- Resumable downloads (HTTP `Range` + `.part` files) with atomic rename and MD5
  verification against the Drive checksum.
- Google Workspace documents (Docs / Sheets / Slides / Drawings) are exported to
  `.docx` / `.xlsx` / `.pptx` / `.png`, or skipped.
- Manual / hourly / daily / weekly scheduling; settings are stored on disk and re-read on
  every execution, including head-less runs.
- Live progress in the main window: current file, bytes transferred, throughput and ETA,
  with pause, resume and cancel.
- Backup history persisted between runs.
- Self-update: check for a newer version from `auto-update.txt` and install it with the
  bundled helper script (SHA-256 verified, atomic install, `.bak` of the old binary).

### Google Drive access policy

- **Strictly read-only.** Google Drive is only ever read; the application never creates,
  uploads, updates, renames, moves, shares or deletes anything on Drive.
- The OAuth scope is a single one: `https://www.googleapis.com/auth/drive.readonly`.
- The Drive client has no write methods at all — only `GET` requests (`files.list`,
  `files.get`, `files.get?alt=media`, `files.export`).
- A file that disappears from Drive is never deleted locally; the local copy is kept and
  the run is recorded in the history.

### Platforms

Windows, macOS and Linux (x86_64 and aarch64).
