//! Auto-update client: drives the helper scripts and parses their output.
//!
//! The helper scripts (`scripts/auto-update.sh` / `scripts/auto-update.ps1`) print
//! one `KEY=VALUE` pair per line. Both scripts use the exact same contract, so a
//! single parser covers Linux, macOS and Windows.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;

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

/// Wrapper around the helper scripts.
#[derive(Debug, Clone)]
pub struct Updater {
    repo: String,
    current_version: String,
    helper: PathBuf,
}

impl Updater {
    /// Locate the helper script next to the executable, or in the repository.
    /// Locate the helper script next to the binary, in the bundle resource
    /// directory, or in the repository `scripts/` folder.
    pub fn locate(repo: &str, current_version: &str, exe_dir: &Path) -> Self {
        let script = if cfg!(windows) {
            "auto-update.ps1"
        } else {
            "auto-update.sh"
        };
        let candidates = [
            exe_dir.join("scripts").join(script),
            exe_dir.join(script),
            PathBuf::from("scripts").join(script),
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
        }
    }

    /// Add extra directories to search (used for the bundle resource folder).
    pub fn with_extra_dir(mut self, dir: PathBuf) -> Self {
        let script = if cfg!(windows) {
            "auto-update.ps1"
        } else {
            "auto-update.sh"
        };
        for candidate in [dir.join(script), dir.join("scripts").join(script)] {
            if candidate.exists() {
                self.helper = candidate;
                break;
            }
        }
        self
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
    pub fn apply(
        &self,
        install_dir: &Path,
        restart: Option<&Path>,
    ) -> Result<UpdateStatus, UpdateError> {
        let mut args: Vec<String> = vec![
            "--apply".into(),
            "--repo".into(),
            self.repo.clone(),
            "--current-version".into(),
            self.current_version.clone(),
            "--install-dir".into(),
            install_dir.display().to_string(),
        ];
        if let Some(restart) = restart {
            args.push("--restart".into());
            args.push(restart.display().to_string());
        }
        let output = self.run(&args)?;
        Ok(parse_output(&output.stdout, &self.current_version))
    }

    fn run(&self, args: &[String]) -> Result<HelperOutput, UpdateError> {
        if !self.helper.exists() {
            return Err(UpdateError::HelperMissing(self.helper.clone()));
        }
        let mut command = if cfg!(windows) {
            let mut c = Command::new("powershell");
            c.arg("-NoProfile")
                .arg("-ExecutionPolicy")
                .arg("Bypass")
                .arg("-File")
                .arg(&self.helper);
            c.args(args);
            c
        } else {
            // Run through `sh` so the helper does not need the executable bit
            // (bundled resources may lose it).
            let mut c = Command::new("sh");
            c.arg(&self.helper);
            c.args(args);
            c
        };
        command
            .env("GDB_UPDATE_REPO", &self.repo)
            .env("GDB_CURRENT_VERSION", &self.current_version);
        let output = command.output().map_err(UpdateError::Spawn)?;
        Ok(HelperOutput {
            code: output.status.code().unwrap_or(1),
            stdout: String::from_utf8_lossy(&output.stdout).to_string(),
            stderr: String::from_utf8_lossy(&output.stderr).to_string(),
        })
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
}
