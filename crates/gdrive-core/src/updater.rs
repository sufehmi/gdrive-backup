//! Auto-update client: drives the helper scripts and parses their output.
//!
//! The helper scripts (`scripts/auto-update.sh` / `scripts/auto-update.ps1`) print
//! one `KEY=VALUE` pair per line. Both scripts use the exact same contract, so a
//! single parser covers Linux, macOS and Windows.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum UpdateError {
    #[error("helper script not found: {0}")]
    HelperMissing(PathBuf),
    #[error("failed to run the helper script: {0}")]
    Spawn(std::io::Error),
    #[error("unexpected helper output: {0}")]
    Malformed(String),
}

/// The helpers are embedded into the binary so an installation never depends on
/// a separate file being shipped next to the executable. A plain download of the
/// `.tar.gz` / `.zip` asset used to contain only the binary, which made every
/// update check fail with "helper script not found".
///
/// `include_str!` reads the very same files that are shipped in `scripts/`, so
/// the embedded copy can never drift from the source.
const EMBEDDED_SH: &str = include_str!("../../../scripts/auto-update.sh");
const EMBEDDED_PS1: &str = include_str!("../../../scripts/auto-update.ps1");

/// Outcome of an update check or installation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateStatus {
    pub status: String,
    pub latest_version: String,
    pub current_version: String,
    pub update_available: bool,
    pub asset_url: String,
    pub sha256: String,
    pub message: String,
}

impl UpdateStatus {
    fn unknown(current: &str) -> Self {
        Self {
            status: "error".into(),
            latest_version: String::new(),
            current_version: current.to_string(),
            update_available: false,
            asset_url: String::new(),
            sha256: String::new(),
            message: "the helper script returned no usable output".into(),
        }
    }
}

/// Compare two dotted version strings. Returns `true` when `latest` is newer.
pub fn is_newer(latest: &str, current: &str) -> bool {
    let parse = |v: &str| -> Vec<u64> {
        v.trim()
            .trim_start_matches('v')
            .split(|c: char| !c.is_ascii_digit())
            .filter(|s| !s.is_empty())
            .map(|s| s.parse::<u64>().unwrap_or(0))
            .collect()
    };
    let l = parse(latest);
    let c = parse(current);
    let len = l.len().max(c.len());
    for i in 0..len {
        let a = l.get(i).copied().unwrap_or(0);
        let b = c.get(i).copied().unwrap_or(0);
        if a != b {
            return a > b;
        }
    }
    false
}

/// Parse the `KEY=VALUE` output of the helper scripts.
pub fn parse_output(stdout: &str, current_version: &str) -> UpdateStatus {
    let map: HashMap<String, String> = stdout
        .lines()
        .filter_map(|line| {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                return None;
            }
            line.split_once('=')
                .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
        })
        .collect();

    if !map.contains_key("status") {
        return UpdateStatus::unknown(current_version);
    }

    let status = map.get("status").cloned().unwrap_or_default();
    let latest = map.get("latest_version").cloned().unwrap_or_default();
    let update_available = map
        .get("update_available")
        .map(|v| v.eq_ignore_ascii_case("true"))
        .unwrap_or(false);

    UpdateStatus {
        status,
        latest_version: latest,
        current_version: map
            .get("current_version")
            .cloned()
            .unwrap_or_else(|| current_version.to_string()),
        update_available,
        asset_url: map.get("asset_url").cloned().unwrap_or_default(),
        sha256: map.get("sha256").cloned().unwrap_or_default(),
        message: map.get("message").cloned().unwrap_or_default(),
    }
}

/// Captured helper output (stdout, stderr and exit code).
#[derive(Debug, Clone)]
pub struct HelperOutput {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

/// Default location of the helper's status file for this platform.
///
/// The helper writes its outcome here (see `GDB_STATUS_FILE`). Because the
/// apply flow runs detached — the application exits before the update
/// finishes — the next application start reads this file to report what
/// actually happened.
pub fn default_status_file() -> Option<PathBuf> {
    let base = if cfg!(windows) {
        dirs::data_local_dir()
    } else {
        dirs::cache_dir()
    };
    base.map(|b| b.join("gdrive-backup").join("update-last.txt"))
}

/// Read the outcome of the last update the helper performed.
pub fn last_update_status() -> Option<UpdateStatus> {
    let path = default_status_file()?;
    let text = std::fs::read_to_string(path).ok()?;
    Some(parse_output(&text, ""))
}

/// Wrapper around the helper scripts.
#[derive(Debug, Clone)]
pub struct Updater {
    repo: String,
    current_version: String,
    helper: PathBuf,
    manifest_url: Option<String>,
}

impl Updater {
    /// Locate the helper script next to the binary, in the bundle resource
    /// directory, or in the repository `scripts/` folder.
    ///
    /// Windows uses `auto-update.ps1`; Linux and macOS use `auto-update.sh`
    /// (POSIX sh — it is executed through `sh`, so it must not use bash-isms).
    pub fn locate(repo: &str, current_version: &str, exe_dir: &Path) -> Self {
        let helper = Self::script_name();
        let candidates = [
            exe_dir.join("scripts").join(&helper),
            exe_dir.join(&helper),
            PathBuf::from("scripts").join(&helper),
        ];
        let helper = candidates
            .iter()
            .find(|p| p.exists())
            .cloned()
            .unwrap_or_else(|| candidates[0].clone());
        Self {
            repo: repo.to_string(),
            current_version: current_version.to_string(),
            helper,
            manifest_url: None,
        }
    }

    /// Override the version manifest URL (a `file://` URL works too).
    ///
    /// Besides testing, this keeps the manifest override scoped to the child
    /// process instead of mutating the process-wide environment.
    pub fn with_manifest_url(mut self, url: impl Into<String>) -> Self {
        self.manifest_url = Some(url.into());
        self
    }

    /// Add extra directories to search (used for the bundle resource folder).
    pub fn with_extra_dir(mut self, dir: PathBuf) -> Self {
        let helper = Self::script_name();
        for candidate in [dir.join(&helper), dir.join("scripts").join(&helper)] {
            if candidate.exists() {
                self.helper = candidate;
                break;
            }
        }
        self
    }

    fn script_name() -> PathBuf {
        if cfg!(windows) {
            PathBuf::from("auto-update.ps1")
        } else {
            PathBuf::from("auto-update.sh")
        }
    }

    pub fn helper_path(&self) -> &Path {
        &self.helper
    }

    /// Run the helper in `--check` mode.
    pub fn check(&self) -> Result<UpdateStatus, UpdateError> {
        let output = self.run(&["--check".into(), "--repo".into(), self.repo.clone()])?;
        Ok(parse_output(&output.stdout, &self.current_version))
    }

    /// Run the helper in `--apply` mode (download, verify, install, restart).
    ///
    /// The helper runs DETACHED from the application: it waits for the
    /// application process to exit (`--wait-pid`) before replacing the
    /// binary, because Windows locks a running `.exe`. A detached child must
    /// also clean up after itself, so a temporary helper removes itself
    /// (`GDB_SELF_CLEANUP=1`) and the application does not wait for it.
    #[allow(clippy::too_many_arguments)]
    pub fn apply(
        &self,
        install_dir: &Path,
        restart: Option<&Path>,
    ) -> Result<UpdateStatus, UpdateError> {
        let (helper_path, is_temporary) = self.resolve_helper()?;

        let pid = std::process::id().to_string();
        let mut args: Vec<String> = vec![
            "--apply".into(),
            "--repo".into(),
            self.repo.clone(),
            "--current-version".into(),
            self.current_version.clone(),
            "--install-dir".into(),
            install_dir.display().to_string(),
            "--wait-pid".into(),
            pid,
        ];
        if let Some(restart) = restart {
            args.push("--restart".into());
            args.push(restart.display().to_string());
        }

        let mut command = if cfg!(windows) {
            let mut c = Command::new("powershell");
            c.arg("-NoProfile")
                .arg("-ExecutionPolicy")
                .arg("Bypass")
                .arg("-File")
                .arg(&helper_path);
            c.args(&args);
            c
        } else {
            let mut c = Command::new("sh");
            c.arg(&helper_path);
            c.args(&args);
            c
        };
        command
            .env("GDB_UPDATE_REPO", &self.repo)
            .env("GDB_CURRENT_VERSION", &self.current_version);
        if let Some(url) = &self.manifest_url {
            command.env("GDB_UPDATE_MANIFEST_URL", url);
        }
        // Pass the status file path explicitly so the helper and the
        // application always agree on where it lives, whatever the platform
        // convention is (XDG cache dir on Linux, Library/Caches on macOS,
        // LocalAppData on Windows).
        if let Some(path) = default_status_file() {
            command.env("GDB_STATUS_FILE", path);
        }
        if is_temporary {
            // The helper outlives this process: it must delete its own
            // temporary file once it is done.
            command.env("GDB_SELF_CLEANUP", "1");
        }

        // Detach: the helper waits for THIS process to exit, so waiting for
        // the helper here would deadlock.
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        command.spawn().map_err(UpdateError::Spawn)?;

        // The helper has been started detached; the application exits now and
        // the helper finishes the update (download, verify, install, restart).
        // The status file records the outcome for the next start.
        Ok(UpdateStatus {
            status: "ok".into(),
            latest_version: String::new(),
            current_version: self.current_version.clone(),
            update_available: true,
            asset_url: String::new(),
            sha256: String::new(),
            message: "update dimulai di background — aplikasi akan restart otomatis".into(),
        })
    }

    fn run(&self, args: &[String]) -> Result<HelperOutput, UpdateError> {
        let (helper_path, is_temporary) = self.resolve_helper()?;

        let mut command = if cfg!(windows) {
            let mut c = Command::new("powershell");
            c.arg("-NoProfile")
                .arg("-ExecutionPolicy")
                .arg("Bypass")
                .arg("-File")
                .arg(&helper_path);
            c.args(args);
            c
        } else {
            // Run through `sh` so the helper does not need the executable bit
            // (bundled resources may lose it). The helper is POSIX sh, so this
            // works on both dash (Debian/Ubuntu) and bash (macOS).
            let mut c = Command::new("sh");
            c.arg(&helper_path);
            c.args(args);
            c
        };
        command
            .env("GDB_UPDATE_REPO", &self.repo)
            .env("GDB_CURRENT_VERSION", &self.current_version);
        if let Some(url) = &self.manifest_url {
            command.env("GDB_UPDATE_MANIFEST_URL", url);
        }
        // Pass the status file path explicitly so the helper and the
        // application always agree on where it lives, whatever the platform
        // convention is (XDG cache dir on Linux, Library/Caches on macOS,
        // LocalAppData on Windows).
        if let Some(path) = default_status_file() {
            command.env("GDB_STATUS_FILE", path);
        }
        let output = command.output().map_err(UpdateError::Spawn)?;
        // Only the temporary copy may be removed — a helper that lives in the
        // repository or in the bundle must stay untouched.
        if is_temporary {
            let _ = std::fs::remove_file(&helper_path);
        }
        Ok(HelperOutput {
            code: output.status.code().unwrap_or(1),
            stdout: String::from_utf8_lossy(&output.stdout).to_string(),
            stderr: String::from_utf8_lossy(&output.stderr).to_string(),
        })
    }

    /// The helper scripts are embedded in the binary (see `EMBEDDED_SH` /
    /// `EMBEDDED_PS1`). Release archives used to ship the binary alone, so
    /// `auto-update.sh` was never found and every update check failed with
    /// "helper script not found". Writing the embedded copy to a temp file
    /// makes the update path independent of how the application was packaged.
    ///
    /// Returns the path to run and whether it is a temporary file that this
    /// function created.
    fn resolve_helper(&self) -> Result<(PathBuf, bool), UpdateError> {
        // Prefer an existing file on disk when it is present (dev builds use
        // the repository `scripts/` directory) — it stays editable while
        // testing.
        if self.helper.exists() {
            return Ok((self.helper.clone(), false));
        }

        let (content, extension): (&str, &str) = if cfg!(windows) {
            (EMBEDDED_PS1, "ps1")
        } else {
            (EMBEDDED_SH, "sh")
        };

        let dir = std::env::temp_dir();
        let path = dir.join(format!(
            "gdrive-backup-helper-{}.{extension}",
            std::process::id()
        ));
        std::fs::write(&path, content).map_err(UpdateError::Spawn)?;
        Ok((path, true))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "status=update_available\n\
latest_version=1.1.0\n\
current_version=1.0.0\n\
update_available=true\n\
asset_url=https://example.invalid/a.tar.gz\n\
sha256=abc\n\
message=versi 1.1.0 tersedia\n";

    #[test]
    fn parses_helper_output() {
        let s = parse_output(SAMPLE, "1.0.0");
        assert_eq!(s.status, "update_available");
        assert_eq!(s.latest_version, "1.1.0");
        assert!(s.update_available);
        assert_eq!(s.sha256, "abc");
        assert_eq!(s.asset_url, "https://example.invalid/a.tar.gz");
    }

    #[test]
    fn parses_up_to_date_output() {
        let s = parse_output(
            "status=up_to_date\nlatest_version=1.0.0\ncurrent_version=1.0.0\nupdate_available=false\nasset_url=\nsha256=\nmessage=aplikasi sudah versi terbaru\n",
            "1.0.0",
        );
        assert_eq!(s.status, "up_to_date");
        assert!(!s.update_available);
    }

    #[test]
    fn parses_error_output() {
        let s = parse_output(
            "status=error\nlatest_version=\ncurrent_version=1.0.0\nupdate_available=false\nasset_url=\nsha256=\nmessage=boom\n",
            "1.0.0",
        );
        assert_eq!(s.status, "error");
        assert_eq!(s.message, "boom");
    }

    #[test]
    fn garbage_output_is_reported_as_error() {
        let s = parse_output("total garbage\n", "1.0.0");
        assert_eq!(s.status, "error");
        assert!(s.message.contains("no usable output"));
    }

    #[test]
    fn version_comparison() {
        assert!(is_newer("1.0.1", "1.0.0"));
        assert!(is_newer("1.1.0", "1.0.9"));
        assert!(is_newer("2.0.0", "1.99.99"));
        assert!(!is_newer("1.0.0", "1.0.0"));
        assert!(!is_newer("1.0.0", "1.0.1"));
        assert!(!is_newer("1.0.0", "v1.0.0"));
        assert!(is_newer("v1.0.1", "1.0.0"));
    }

    #[test]
    fn embedded_helpers_are_not_empty() {
        assert!(EMBEDDED_SH.contains("auto-update"));
        assert!(EMBEDDED_SH.contains("--current-version"));
        assert!(EMBEDDED_PS1.contains("auto-update"));
        assert!(EMBEDDED_PS1.contains("--current-version"));
    }

    /// The shell helper is executed through `sh`, which is `dash` on
    /// Debian/Ubuntu and `bash` in POSIX mode on macOS. A bash-ism would make
    /// every update check fail on Linux while working on macOS.
    ///
    /// Comments are stripped before checking: the source documents bash-isms
    /// in its header, and those mentions must not fail the audit.
    #[test]
    fn shell_helper_is_posix_compatible() {
        let code_only: String = EMBEDDED_SH
            .lines()
            .filter_map(|l| match l.find('#') {
                // A `#` inside quotes or after a command is still a comment
                // start for this audit — every line of concern here is pure
                // code, so being conservative is fine.
                Some(0) => None,
                _ => {
                    // strip trailing comments: naive but sufficient — the
                    // helper never uses `#` inside strings.
                    let code = match l.find('#') {
                        Some(i) => &l[..i],
                        None => l,
                    };
                    Some(code)
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        // The here-string is a bash-only redirect; dash aborts with
        // "Syntax error: redirection unexpected".
        assert!(
            !code_only.contains("<<<"),
            "helper shell tidak boleh memakai here-string (bashism)"
        );
        assert!(EMBEDDED_SH.starts_with("#!/usr/bin/env sh"));
        assert!(!code_only.contains("set -euo pipefail"));
        assert!(!code_only.contains("setsid "), "setsid tidak ada di macOS");
        // `local` outside functions is fine, but dash rejects `local` used as
        // a variable declaration keyword only inside functions — actually
        // dash supports `local` inside functions, so we check the riskier
        // bashism: `local -a` / `local -n` are rejected by dash.
        assert!(
            !code_only.contains("local -"),
            "local dengan flag (-a/-n/-i) adalah bashism"
        );
    }

    /// Both helpers must accept the exact same argument names, otherwise the
    /// application cannot send one argument list to every platform.
    #[test]
    fn both_helpers_share_the_same_argument_contract() {
        for flag in [
            "--check",
            "--apply",
            "--current-version",
            "--repo",
            "--manifest-url",
            "--asset-url",
            "--checksums-url",
            "--tag",
            "--install-dir",
            "--wait-pid",
            "--restart",
        ] {
            assert!(
                EMBEDDED_SH.contains(flag),
                "helper shell tidak menerima {flag}"
            );
            assert!(
                EMBEDDED_PS1.contains(flag),
                "helper powershell tidak menerima {flag}"
            );
        }
    }

    /// Regression test for the reported bug: the release archive contained only
    /// the binary, so the update helper was missing and "Check for updates"
    /// failed with "helper script not found". The helper is now embedded in
    /// the binary and materialised on demand.
    #[cfg(not(windows))]
    #[test]
    fn check_works_without_any_helper_file_on_disk() {
        let dir =
            std::env::temp_dir().join(format!("gdrive-backup-nohelper-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let manifest = dir.join("auto-update.txt");
        std::fs::write(
            &manifest,
            "version=9.9.9\nreleased_at=2026-01-01\nnotes=test\n",
        )
        .unwrap();

        let updater = Updater::locate("sufehmi/gdrive-backup", "1.0.0", &dir)
            .with_manifest_url(format!("file://{}", manifest.display()));
        assert!(
            !updater.helper_path().exists(),
            "test harus dijalankan tanpa helper di disk"
        );

        let status = updater.check().expect("check harus berhasil");
        assert_eq!(status.status, "update_available");
        assert_eq!(status.latest_version, "9.9.9");
        assert!(status.update_available);
        assert_eq!(status.current_version, "1.0.0");

        // The temporary helper must be cleaned up again.
        let leftover =
            std::env::temp_dir().join(format!("gdrive-backup-helper-{}.sh", std::process::id()));
        assert!(!leftover.exists(), "helper sementara tidak dibersihkan");

        std::fs::remove_dir_all(&dir).ok();
    }

    /// The helper that lives in the repository must never be deleted by the
    /// updater while it runs.
    #[cfg(not(windows))]
    #[test]
    fn repository_helper_is_not_deleted() {
        let dir =
            std::env::temp_dir().join(format!("gdrive-backup-rephelper-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let manifest = dir.join("auto-update.txt");
        std::fs::write(&manifest, "version=1.0.0\n").unwrap();

        let helper = dir.join("auto-update.sh");
        std::fs::write(&helper, EMBEDDED_SH).unwrap();

        let updater = Updater::locate("sufehmi/gdrive-backup", "1.0.0", &dir)
            .with_manifest_url(format!("file://{}", manifest.display()));
        let status = updater.check().expect("check harus berhasil");
        assert_eq!(status.status, "up_to_date");
        assert!(
            helper.exists(),
            "helper di disk tidak boleh dihapus oleh updater"
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    /// The status file lets the application report the outcome of the
    /// detached apply flow on its next start.
    #[test]
    fn status_file_is_parsed_like_helper_output() {
        let text = "status=updated\nlatest_version=1.2.0\ncurrent_version=1.1.0\n\
                    update_available=false\nmessage=update selesai ke versi 1.2.0\n";
        let s = parse_output(text, "");
        assert_eq!(s.status, "updated");
        assert_eq!(s.latest_version, "1.2.0");
        assert!(!s.update_available);
        assert!(s.message.contains("1.2.0"));
    }

    /// The apply flow must pass the current process id so the helper can wait
    /// for the application to exit before replacing a locked binary.
    #[test]
    fn apply_passes_wait_pid_and_restart() {
        let src = include_str!("../../../crates/gdrive-core/src/updater.rs");
        assert!(
            src.contains("\"--wait-pid\""),
            "apply harus mengirim --wait-pid"
        );
        assert!(src.contains("\"--restart\""));
        // The helper must be started detached, otherwise the application
        // would wait for the helper that waits for the application.
        assert!(src.contains("command.spawn()"));
    }

    /// The PowerShell helper must not contain the PowerShell-style parameter
    /// names the Rust side never sends.
    #[test]
    fn powershell_helper_uses_dash_prefixed_arguments() {
        assert!(
            !EMBEDDED_PS1.contains("'-Check'"),
            "helper powershell harus memakai --check, bukan -Check"
        );
        assert!(
            !EMBEDDED_PS1.contains("'-CurrentVersion'"),
            "helper powershell harus memakai --current-version"
        );
        // The old `param()` block with `-Check` is gone; the arguments are
        // parsed from $ScriptArgs instead.
        assert!(!EMBEDDED_PS1.contains("[switch] $Check"));
    }

    /// Check and apply are one mode flag, not two.
    ///
    /// With two separate flags (`$Check` defaulting to true, `$Apply` set by
    /// `--apply`), `--apply` still took the check path: the helper answered
    /// "update available" with exit code 10 and never installed anything. The
    /// Windows end-to-end test in CI caught this.
    #[test]
    fn both_helpers_use_one_mode_flag() {
        assert!(
            EMBEDDED_PS1.contains("$CheckOnly = $true"),
            "helper powershell harus memakai satu flag mode"
        );
        assert!(EMBEDDED_PS1.contains("'--apply'   { $CheckOnly = $false"));
        assert!(
            !EMBEDDED_PS1.contains("$Apply = $false"),
            "helper powershell tidak boleh punya flag mode terpisah"
        );
        // The shell helper has always used a single CHECK_ONLY flag.
        assert!(EMBEDDED_SH.contains("CHECK_ONLY=1"));
        assert!(EMBEDDED_SH.contains("--apply)            CHECK_ONLY=0"));
    }
}
