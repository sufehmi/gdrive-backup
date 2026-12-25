# gDrive-Backup release notes

## Install

Windows, macOS (Apple Silicon and Intel) and Linux (x86_64 and aarch64).

| File | Platform |
|---|---|
| `gdrive-backup-macos-aarch64.tar.gz` | macOS Apple Silicon (M1/M2/M3/M4) — command-line binary |
| `gdrive-backup-macos-aarch64-app.zip` | macOS Apple Silicon — double-clickable `.app` |
| `gdrive-backup-macos-x86_64.tar.gz` | macOS Intel — command-line binary |
| `gdrive-backup-macos-x86_64-app.zip` | macOS Intel — double-clickable `.app` |
| `gdrive-backup-linux-x86_64.tar.gz` | Linux x86_64 (plus a `.deb` package) |
| `gdrive-backup-linux-aarch64.tar.gz` | Linux aarch64 / ARM64 (Raspberry Pi, ARM servers) |
| `gdrive-backup-windows-x86_64.zip` | Windows x86_64 (plus an `.msi` installer) |
| `checksums.txt` | SHA-256 of every asset above |

Verify a download before running it:

```bash
sha256sum -c checksums.txt
```

### Install on macOS

The `.app` bundle is unsigned, so Gatekeeper blocks the first launch. Either move it to
`/Applications` and open it once via right-click → **Open**, or clear the quarantine flag:

```bash
unzip gdrive-backup-macos-aarch64-app.zip
xattr -dr com.apple.quarantine ~/Downloads/gDrive-Backup.app
mv ~/Downloads/gDrive-Backup.app /Applications/
open /Applications/gDrive-Backup.app
```

The command-line variant is a single binary:

```bash
tar -xzf gdrive-backup-macos-aarch64.tar.gz
chmod +x gdrive-backup
./gdrive-backup
```

### Install on Linux

```bash
tar -xzf gdrive-backup-linux-x86_64.tar.gz
chmod +x gdrive-backup
./gdrive-backup
```

On Debian/Ubuntu the `.deb` package is also provided. Its file name carries the
release version, for example:

```bash
sudo apt install ./gDrive-Backup_<version>_amd64.deb
```

Check the release page for the exact file name of the version you are installing
(`gDrive-Backup_<version>_amd64.deb` or `gDrive-Backup_<version>_arm64.deb`).

The aarch64 build needs the WebKitGTK runtime on the target machine
(`libwebkit2gtk-4.1-0`, `libgtk-3-0`); install them with the package manager of your
distribution before starting the application.

## Google Drive access policy

- **Strictly read-only.** Google Drive is only ever read; the application never creates,
  uploads, updates, renames, moves, shares or deletes anything on Drive.
- The OAuth scope is a single one: `https://www.googleapis.com/auth/drive.readonly`.
- The Drive client has no write methods at all — only `GET` requests (`files.list`,
  `files.get`, `files.get?alt=media`, `files.export`).
- A file that disappears from Drive is never deleted locally; the local copy is kept and
  the run is recorded in the history.

## 1.0.8

### Fixed

- **A backup no longer fails with "Google authentication expired" when it runs
  longer than an hour.** The access token was refreshed only before the run
  started; a full backup of a large Drive takes one to two hours, so the token
  expired halfway through and every remaining file failed. The token is now
  refreshed when Drive rejects it, and the very same request is repeated with
  the new token. The refreshed token is stored, so the next run starts with a
  valid one.
- **A run whose first listing fails no longer looks like a completely new
  Drive.** When the root folder could not be read, the run continued with an
  empty root, which changed every relative path — every existing file then
  looked like a new file. Such a run is now stopped instead, and the state is
  left untouched.
- **A file whose metadata cannot be read is no longer dropped from the
  state.** One unreadable file used to be enough to remove it from the state
  file, so the next run downloaded it again. The state entry is now kept until
  the file really is gone from Drive.

## 1.0.7

### Changed

- **A document Drive refuses in the configured format is now written in a
  fallback format instead of failing.** Drive refuses two kinds of exports: a
  document whose export is bigger than its 10 MB limit, and a document it
  cannot convert into the requested format at all. A document that is merely
  too big keeps its configured format — the export links of the document serve
  the very same conversion without that limit. A document that cannot be
  converted is written as PDF, or as plain text when even that fails.
- **The local file name follows the format the copy really has.** A document
  written as `Budget.pdf` because the configured format was refused is no
  longer left behind as `Budget.odt`; the copy is named after the format it
  has, and a copy of a previous run with the wrong extension is removed.
- **The refusal is not paid a second time.** The format that worked last time
  is asked for directly on the next run, so a document whose export is refused
  is not refused again on every run.
- The configured format and the format the copy really has are now told apart
  in the state file. A change of the configured format still exports the
  document again in the new format.

### Fixed

- **An upgrade does not download every document again.** The state of an
  older release does not know which format was configured — it only knows the
  format the copy was written in. Such a document was exported again once, no
  matter that nothing had changed on Drive. That happened after every upgrade
  and is fixed now.

## 1.0.6

### Changed

- **Google Workspace documents are now exported as OpenDocument files instead
  of Microsoft Office files.** Google Docs, Sheets and Slides are exported with
  `files.export` into `.odt` (OpenDocument Text), `.ods` (OpenDocument
  Spreadsheet) and `.odp` (OpenDocument Presentation); Google Drawings are
  exported as `.png`. These formats are open, documented and supported by
  LibreOffice, Collabora, OnlyOffice, WPS and recent Microsoft Office.
  The old `.docx` / `.xlsx` / `.pptx` export is no longer produced.
- An exported document is now written under a file name that matches its
  format — `Budget` becomes `Budget.odt`. A document that already carried a
  known Office extension is renamed accordingly (`Report.docx` becomes
  `Report.odt`); a file whose extension you chose deliberately is left alone.
- Existing installations are migrated automatically: a configuration file that
  still names the Microsoft Office export formats is rewritten to the
  OpenDocument ones the next time the settings are loaded. A format you chose
  yourself (for example PDF) is never overwritten.
- Documents that were exported to a Microsoft Office format before are exported
  again in the OpenDocument format, even when nothing changed on Drive — the
  old local copy is still in the old format.
- A Google Workspace document is no longer exported again on every run. Drive
  reports no size and no checksum for those files, so only the modification
  time is compared now; before, every document was downloaded again each time
  the backup ran.

## 1.0.5

### Fixed

- **"Installed version" in Settings now reports the version of the running
  binary.** It was read from the configuration file, which kept the version
  that was current when the settings were last saved — an installation
  updated by the updater still displayed `1.0.0`.
- **Google sign-in no longer ends in `invalid_request: client_secret is
  missing` after the whole browser login.** Google's token endpoint rejects
  the exchange of a Desktop-app client when no client secret is sent. The
  application now checks that a client secret is stored *before* the browser
  opens and says exactly where to paste it, and the token endpoint's error
  messages are translated into actionable ones instead of raw JSON.
- The Settings fields now explain where the OAuth client id comes from (a
  link to Google's guide, with "Desktop app" as the application type) and that
  the client secret is required as well.

### Changed

- **"Run when the app starts" is now off by default.** Opening the
  application no longer starts a backup unless the option is enabled in
  Settings. Existing configurations keep their saved value.

## 1.0.4

### Fixed

- **The "Check for updates" button now works on every platform.** The update
  helpers are embedded in the application binary, so an installation that
  contains only the executable no longer fails with
  `helper script not found: auto-update.sh`.
- The Linux and macOS helper is strict POSIX `sh`. It previously used
  bash-only syntax, which `dash` — the `/bin/sh` of Debian and Ubuntu —
  rejects, so the update check failed there while working on macOS.
- The Windows helper now accepts the same arguments as the shell helper
  (`--check`, `--current-version`, `--repo`, …) instead of PowerShell-style
  names. The application sends one identical argument list on all platforms.
- The update now runs detached: the helper waits for the application to exit
  before replacing the binary, installs the new version, and starts the
  application again. A running executable cannot be overwritten on Windows,
  and this flow behaves identically on Linux and macOS.
- The outcome of an update is written to a status file and shown in Settings
  on the next start, so a failed update is no longer silent.

## 1.0.3

### Fixed

- The release page body now shows only the notes of the current release.
  Previous releases accidentally included the full notes history, including an
  install command that named a `.deb` file from an older version.
- The Debian install example now uses the real `.deb` file name, which carries
  the release version and capital letters: `gDrive-Backup_1.0.3_amd64.deb`.

## 1.0.2

### Fixed

- The selected entry in a Settings dropdown is now dark text on the accent
  colour instead of white. White on that accent was only 2.85:1 and failed
  WCAG AA; it is now 6.60:1. The closed dropdown itself measures 13.92:1.
- The `.deb` and `.msi` file names now carry the release version. They were
  still named `1.0.0` in the `1.0.1` release.

## 1.0.1

Bug-fix release.

### Fixed

- **"Sign in with Google" did nothing on Linux.** The button now opens the system
  browser and starts the Google consent screen.
  - The keychain (Secret Service / D-Bus) is no longer read on the UI thread, so
    a slow secret service can no longer freeze the sign-in flow. Keychain calls
    now run on a helper thread with a 3 second deadline and fall back to the
    encrypted file when they time out.
  - The browser is launched *before* the keychain is touched, so the consent
    screen appears immediately.
  - The launcher (`xdg-open`, `gio`, `gnome-open`, `kde-open`, `sensible-browser`,
    `firefox`, `chromium`, `google-chrome`, plus `$BROWSER`) is started detached
    and is never waited for — the old helper blocked until the browser exited.
  - If no browser can be launched, the OAuth URL is shown in Settings as a
    clickable link with a "Copy sign-in link" button.
- **Settings dropdowns were unreadable.** The dropdown list was rendered light
  grey on white. The interface now declares a dark colour scheme, draws its own
  arrow, gives every option an explicit background, and marks the selected entry.
- **Sign-in errors were invisible.** They were written to the message line of the
  Backup tab. There is now a dedicated status line in Settings, and the account
  state in the header updates live.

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
  `.odt` / `.ods` / `.odp` / `.png` — the OpenDocument formats — or skipped.
- Manual / hourly / daily / weekly scheduling; settings are stored on disk and re-read on
  every execution, including head-less runs.
- Live progress in the main window: current file, bytes transferred, throughput and ETA,
  with pause, resume and cancel.
- Backup history persisted between runs.
- Self-update: check for a newer version from `auto-update.txt` and install it with the
  bundled helper script (SHA-256 verified, atomic install, `.bak` of the old binary).
