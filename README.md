# gDrive-Backup

One-way, incremental backup of **Google Drive to a local folder**, built with
**Rust + Tauri**, running on **Windows / macOS / Linux**.

Google Drive is the **source**; a folder on your disk is the **destination**. Data only
ever travels *down* (Drive → local). The app never uploads, renames, moves or deletes
anything on Drive.

Repository status: **specification + auto-update helpers + application source**. The source
tree is the authoritative description of the implementation.

## Features

- **Browser-based Google sign-in** — OAuth2 Authorization Code + PKCE against a local
  loopback callback; the system browser is used, never an embedded webview.
- **Secure token storage** — OS keychain (Windows Credential Manager / macOS Keychain /
  Linux Secret Service) via the `keyring` crate, with an encrypted-file fallback.
- **Configurable source** — all of "My Drive", or one Drive folder (by id) including its
  sub-folders. Shared-with-you items and shortcuts are handled explicitly.
- **Configurable destination** — a local folder chosen with the native folder picker; the
  Drive directory tree is replicated underneath it.
- **Configurable schedule** — manual / hourly / daily / weekly, plus "run on start";
  settings are persisted and re-read on every execution (including headless runs).
- **Incremental backup** — each run lists the remote tree and compares it with the local
  state file; only files that are **new on Drive or changed on Drive** are downloaded.
  Resumable downloads (HTTP `Range`, `.part` files) with exponential backoff.
- **Google Workspace documents** — Docs / Sheets / Slides / Drawings are exported with
  `files.export` into a configurable, documented set of local formats (default `.odt`,
  `.ods`, `.odp`, `.png` — the OpenDocument formats), or skipped entirely.
- **Live progress** — the main window shows the file being downloaded, bytes transferred,
  throughput, ETA and overall counters, emitted from Rust over Tauri events.
- **Self-update** — a **Check for updates** button in **Settings**; the latest version is
  read from `auto-update.txt` in this repository, and a helper script performs the
  download, SHA-256 verification, atomic install and restart.

## Google Drive access policy (mandatory)

- **Strictly read-only on Google Drive.** Google Drive is the backup *source* and is never
  modified. The only filesystem the application writes to is the local destination folder.
- The OAuth scope is a single one: `https://www.googleapis.com/auth/drive.readonly`.
  The full `drive` scope, `drive.file` and every other write-capable scope are prohibited;
  a token carrying any extra scope is rejected at login.
- The Drive client contains **no write methods at all** — no `files.create`, no
  `files.update`, no `files.delete`, no `files.copy`, no permission changes, and no
  `POST` / `PUT` / `PATCH` / `DELETE` request against the Drive API. The only Drive calls
  are read-only `GET`s: `files.list`, `files.get`, `files.get?alt=media` and
  `files.export`.
- A file that disappears from Drive is **never** deleted locally; the run history records
  "no longer on Drive — local copy kept" and nothing is removed.
- Verification against a real Google account uses a read-only token; download tests run
  against a mock Drive server, so no real user data is ever touched by the test-suite.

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

### One helper contract, three platforms

The update mechanism is platform-specific in its implementation but identical in its
interface, so the application sends the *same* argument list everywhere:

| Platform | Helper | Interpreter |
| --- | --- | --- |
| Linux | `scripts/auto-update.sh` | `sh` (POSIX — `dash` on Debian/Ubuntu, `bash` on macOS) |
| macOS | `scripts/auto-update.sh` | `sh` |
| Windows | `scripts/auto-update.ps1` | `powershell` |

- Both helpers accept exactly the same flags: `--check`, `--apply`, `--current-version`,
  `--repo`, `--manifest-url`, `--asset-url`, `--asset-name`, `--checksums-url`, `--tag`,
  `--install-dir`, `--wait-pid`, `--restart`, `--dry-run`.
- Both helpers print the same `KEY=VALUE` block and use the same exit codes.
- The helpers are **embedded into the binary** (`include_str!`) and materialised into a
  temporary directory on demand. A download that contains only the executable therefore
  still has a working update mechanism — no separate script file is required next to the
  binary.
- The shell helper is strict POSIX `sh`: it is executed through `sh`, and `dash` rejects
  bash-only syntax (`<<<`, unguarded `set -o pipefail`).
- On Windows the executable cannot be overwritten while it is running. The helper is
  therefore started detached, waits for the application to exit (`--wait-pid`), replaces
  the binary, and starts the application again. The same flow is used on Linux and macOS
  so the behaviour is identical everywhere.
- The outcome of every update attempt is written to a status file
  (`gdrive-backup/update-last.txt` in the platform cache directory). Because the update
  runs detached, the application reports the result on its next start.
- The install directory must be writable. A system-wide location (`/usr/local/bin`,
  `C:\Program Files\…`) needs administrator rights; the helper reports that clearly
  instead of failing silently.

### Release asset naming

```
gdrive-backup-linux-x86_64.tar.gz
gdrive-backup-linux-aarch64.tar.gz
gdrive-backup-macos-x86_64.tar.gz
gdrive-backup-macos-aarch64.tar.gz
gdrive-backup-macos-x86_64-app.zip     # .app bundle for Intel Macs
gdrive-backup-macos-aarch64-app.zip    # .app bundle for Apple Silicon
gdrive-backup-windows-x86_64.zip
*.deb                                  # Linux x86_64 package
*.msi                                  # Windows installer
checksums.txt      # lines: <SHA256>  <file-name>
```

## Download

Pre-built binaries are attached to the GitHub release:

```
https://github.com/sufehmi/gdrive-backup/releases/latest
```

Pick the asset for your machine:

| File | Platform |
|---|---|
| `gdrive-backup-macos-aarch64-app.zip` | macOS Apple Silicon (M1/M2/M3/M4), double-clickable app |
| `gdrive-backup-macos-x86_64-app.zip` | macOS Intel, double-clickable app |
| `gdrive-backup-macos-aarch64.tar.gz` | macOS Apple Silicon, command-line binary |
| `gdrive-backup-linux-x86_64.tar.gz` | Linux x86_64 |
| `gdrive-backup-linux-aarch64.tar.gz` | Linux aarch64 / ARM64 |

Verify the SHA-256 before running:

```bash
sha256sum -c checksums.txt
```

**macOS:** the `.app` is unsigned, so clear the quarantine flag once after unzipping:

```bash
xattr -dr com.apple.quarantine ~/Downloads/gDrive-Backup.app
mv ~/Downloads/gDrive-Backup.app /Applications/
open /Applications/gDrive-Backup.app
```

**Linux:** unpack and run the binary (`tar -xzf ... && chmod +x gdrive-backup`). The
WebKitGTK runtime must be present (`libwebkit2gtk-4.1-0` and `libgtk-3-0` on
Debian/Ubuntu); on x86_64 the `.deb` package installs the dependencies for you.

## Build

```bash
# headless core (no GUI dependencies)
cargo test -p gdrive-core

# full desktop application (requires the Tauri system dependencies for your OS)
cargo tauri build
scripts/release.sh            # build + package into dist/
```

## Contents

| Path | Description |
|---|---|
| `crates/gdrive-core/` | GUI-independent core: config, state, incremental diff, OAuth, read-only Drive client, downloader, scheduler, updater |
| `src-tauri/` | Tauri application shell: commands, events, keyring-backed secrets, menus |
| `ui/` | Static frontend (HTML/CSS/JS, **no bundler / no Node**) |
| `auto-update.txt` | Latest-version manifest; first non-comment line = latest semver |
| `scripts/auto-update.sh` | Auto-update helper (Linux/macOS) |
| `scripts/auto-update.ps1` | Auto-update helper (Windows/PowerShell) |
| `scripts/release.sh` | Build + package assets + `checksums.txt` for a GitHub Release |
| `.github/workflows/ci.yml` | Core tests, clippy, shellcheck and cross-platform Tauri builds (Linux/macOS/Windows) |
| `.github/workflows/release.yml` | Tag-triggered release build: bundles, `checksums.txt`, GitHub Release assets |

## License

**GNU General Public License version 3 (GPLv3).** See the [LICENSE](LICENSE) file for the
full text.
