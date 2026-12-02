# gDrive-Backup

Incremental backup of local folders to **Google Drive**, built with **Rust + Tauri**,
running on **Windows / macOS / Linux**.

Repository status: **specification + auto-update helpers + application source**. The build
specification lives in [PROMPT.md](PROMPT.md); the implementation follows it.

## Contents

| Path | Description |
|---|---|
| `PROMPT.md` | Full build specification (also usable as a prompt for a coding agent) |
| `crates/gdrive-core/` | GUI-independent core: config, state, incremental diff, OAuth, Drive client, scheduler, updater |
| `src-tauri/` | Tauri application shell: commands, events, keyring-backed secrets, menus |
| `ui/` | Static frontend (HTML/CSS/JS, **no bundler / no Node**) |
| `auto-update.txt` | Latest-version manifest; first non-comment line = latest semver |
| `scripts/auto-update.sh` | Auto-update helper (Linux/macOS) |
| `scripts/auto-update.ps1` | Auto-update helper (Windows/PowerShell) |
| `scripts/release.sh` | Build + package assets + `checksums.txt` for a GitHub Release |
| `.github/workflows/ci.yml` | Core tests, clippy, shellcheck and cross-platform Tauri builds (Linux/macOS/Windows) |
| `.github/workflows/release.yml` | Tag-triggered release build: bundles, `checksums.txt`, GitHub Release assets |

## Features

- **Browser-based Google sign-in** — OAuth2 Authorization Code + PKCE against a local
  loopback callback; the system browser is used, never an embedded webview.
- **Secure token storage** — OS keychain (Windows Credential Manager / macOS Keychain /
  Linux Secret Service) via the `keyring` crate, with an encrypted-file fallback.
- **Configurable backup scope** — multiple source folders or "everything" in a chosen
  root, with exclude globs, symlink policy and a max file size.
- **Configurable destination** — a Google Drive folder owned by the app
  (default `/gDrive-Backup/<hostname>`).
- **Configurable schedule** — manual / hourly / daily / weekly, plus "run on start";
  settings are persisted and re-read on every execution (including headless runs).
- **Incremental backup** — two-tier change detection (size+mtime fast path, SHA-256/MD5
  confirmation), per-file state file, resumable uploads with exponential backoff.
- **Live progress** — the main window shows the file being uploaded, bytes transferred,
  throughput, ETA and overall counters, emitted from Rust over Tauri events.
- **Self-update** — a **Check for updates** button in **Settings**; the latest version is
  read from `auto-update.txt` in this repository, and a helper script performs the
  download, SHA-256 verification, atomic install and restart.

## Google Drive access policy (mandatory)

- **Read-only with respect to the Drive content that already exists.** The only write
  operation allowed is creating a **new** backup file/folder inside the app's own
  destination folder.
- The OAuth scope is a single one: `https://www.googleapis.com/auth/drive.file`.
  The full `drive` scope and every other read/write scope are prohibited, and a token
  carrying any extra scope is rejected at login.
- No `files.delete`, no `permissions.delete`, no `trashed=true`. A file deleted locally is
  **never** mirrored as a deletion on Drive.
- Existing user files are never overwritten: the client contains **no** `files.update`,
  `PATCH` or `DELETE` call at all. A file that changed locally is uploaded as a **new**
  Drive file with the same name, and the new id is recorded in the app's state file.
- Verification against a real Google account uses a **read-only token**; write tests run
  against a mock Drive server.

## Auto-update

The latest version is read from:

```
https://raw.githubusercontent.com/sufehmi/gdrive-backup/master/auto-update.txt
```

(falls back to the `main` branch when `master` is unavailable).

Check only:

```bash
scripts/auto-update.sh --check --current-version 1.0.0
```

Output is one `KEY=VALUE` per line — identical to the Windows helper, so a single parser
covers both platforms:

```
status=update_available
latest_version=1.1.0
current_version=1.0.0
update_available=true
asset_url=https://github.com/sufehmi/gdrive-backup/releases/download/v1.1.0/gdrive-backup-linux-x86_64.tar.gz
sha256=
message=version 1.1.0 available
```

Exit codes: `0` success / up-to-date, `10` update available (check mode), `1` error.

Install a new version:

```bash
scripts/auto-update.sh --apply \
  --current-version 1.0.0 \
  --install-dir /usr/local/bin \
  --wait-pid <APP_PID> \
  --restart /usr/local/bin/gdrive-backup
```

The previous binary is kept as `.bak` before being replaced.

### Release asset naming

```
gdrive-backup-linux-x86_64.tar.gz
gdrive-backup-linux-aarch64.tar.gz
gdrive-backup-macos-x86_64.tar.gz
gdrive-backup-macos-aarch64.tar.gz
gdrive-backup-windows-x86_64.zip
checksums.txt      # lines: <SHA256>  <file-name>
```

## Build

```bash
# headless core (no GUI dependencies)
cargo test -p gdrive-core

# full desktop application (requires the Tauri system dependencies for your OS)
cargo tauri build
scripts/release.sh            # build + package into dist/
```

## License

**GNU General Public License version 3 (GPLv3).** See the [LICENSE](LICENSE) file for the
full text.
