# gDrive-Backup release notes

## 1.0.0

First release of the desktop application.

### Features

- Incremental backup of one or more local folders to Google Drive.
- Google sign-in through the system browser (OAuth 2.0 Authorization Code + PKCE).
- Secure token storage in the OS keychain, with an AES-256-GCM encrypted file fallback.
- Configurable destination folder, exclude patterns, maximum file size, upload concurrency
  and a minimum interval between uploads.
- Manual / hourly / daily / weekly scheduling; settings are stored on disk and re-read on
  every execution, including head-less runs.
- Live progress in the main window: current file, bytes transferred, throughput and ETA,
  with pause, resume and cancel.
- Backup history persisted between runs.
- Self-update: check for a newer version from `auto-update.txt` and install it with the
  bundled helper script (SHA-256 verified, atomic install, `.bak` of the old binary).

### Google Drive access policy

- Read-only with respect to the Drive content that already exists: the only write
  operation is creating a new backup file or folder inside the app's own destination
  folder.
- The OAuth scope is a single one: `https://www.googleapis.com/auth/drive.file`.
- No delete, trash, permission or update-existing calls exist in the client. A file that
  was removed locally is never mirrored as a deletion on Drive.

### Platforms

Windows, macOS and Linux (x86_64 and aarch64).
