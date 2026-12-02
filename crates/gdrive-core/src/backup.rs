//! The backup engine: one *run* = scan → diff → upload.
//!
//! This module is GUI-independent on purpose: the Tauri window, the scheduler
//! and the head-less CLI (`gdrive-backup run --once`) all drive the very same
//! code path, so a scheduled run behaves exactly like a manual one.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::Serialize;
use tokio::sync::Semaphore;

use crate::config::Config;
use crate::diff::{self, FileFingerprint, ScanOptions};
use crate::drive::{DriveClient, DriveError, FolderCache};
use crate::state::{StateEntry, StateStore};

/// One progress event emitted while a run is in progress.
#[derive(Debug, Clone, Serialize)]
pub struct ProgressEvent {
    pub status: String,
    pub current_file: String,
    pub files_done: usize,
    pub files_total: usize,
    pub bytes_done: u64,
    pub bytes_total: u64,
    pub current_file_bytes: u64,
    pub current_file_size: u64,
    pub speed_bps: u64,
    pub eta_seconds: Option<u64>,
    pub message: String,
}

impl Default for ProgressEvent {
    fn default() -> Self {
        Self {
            status: "Idle".into(),
            current_file: String::new(),
            files_done: 0,
            files_total: 0,
            bytes_done: 0,
            bytes_total: 0,
            current_file_bytes: 0,
            current_file_size: 0,
            speed_bps: 0,
            eta_seconds: None,
            message: "No backup running".into(),
        }
    }
}

/// The outcome of a single run.
#[derive(Debug, Clone, Serialize)]
pub struct RunReport {
    pub started_at: String,
    pub finished_at: String,
    pub files_uploaded: usize,
    pub bytes_uploaded: u64,
    pub files_unchanged: usize,
    pub files_missing_locally: usize,
    pub errors: Vec<String>,
    pub status: String,
}

impl RunReport {
    fn new() -> Self {
        let now = chrono::Local::now().to_rfc3339();
        Self {
            started_at: now.clone(),
            finished_at: now,
            files_uploaded: 0,
            bytes_uploaded: 0,
            files_unchanged: 0,
            files_missing_locally: 0,
            errors: Vec::new(),
            status: "Done".into(),
        }
    }
}

/// Shared, mutable bookkeeping while files are uploaded in parallel.
#[derive(Debug, Default)]
struct ProgressState {
    files_done: usize,
    bytes_done: u64,
    per_file: HashMap<String, u64>,
    current_file: String,
    current_file_bytes: u64,
    current_file_size: u64,
}

/// Everything a run needs from its caller.
pub struct RunRequest<'a> {
    pub drive: &'a DriveClient,
    pub config: &'a Config,
    pub state: &'a mut StateStore,
    /// Set to `true` to abort the run as soon as possible.
    pub cancel: Arc<AtomicBool>,
    /// Set to `true` to hold the run before the next file starts.
    pub pause: Arc<AtomicBool>,
    /// Called with every progress update.
    pub progress: Box<dyn Fn(ProgressEvent) + Send + Sync>,
    /// Lock file used to prevent two jobs from running at the same time.
    pub lock_path: PathBuf,
}

/// Run one complete backup pass.
///
/// * reads the settings from disk on every call (the caller passes the freshly
///   loaded [`Config`]),
/// * locks the data directory so two jobs never upload the same file twice,
/// * uploads only new/changed files (incremental),
/// * never deletes anything on Drive.
pub async fn run_pass(request: RunRequest<'_>) -> Result<RunReport, String> {
    let RunRequest {
        drive,
        config,
        state,
        cancel,
        pause,
        progress,
        lock_path,
    } = request;
    let mut report = RunReport::new();

    // The progress callback is shared with the ticker task, so it must be
    // 'static — hence the Arc.
    let progress: Arc<dyn Fn(ProgressEvent) + Send + Sync> = Arc::from(progress);

    // --- single-instance lock ------------------------------------------------
    let lock = RunLock::acquire(&lock_path)
        .map_err(|e| format!("another backup job is already running: {e}"))?;
    let _lock_guard = lock;

    // --- scan ---------------------------------------------------------------
    report.started_at = chrono::Local::now().to_rfc3339();
    emit(
        progress.as_ref(),
        ProgressEvent {
            status: "Scanning".into(),
            message: "Scanning source folders".into(),
            ..Default::default()
        },
    );

    let opts = ScanOptions {
        exclude_globs: config.backup.effective_excludes(),
        follow_symlinks: config.backup.follow_symlinks,
        max_file_size_mb: config.backup.max_file_size_mb,
        include_all: config.backup.include_all,
    };

    let mut metas = Vec::new();
    for source in &config.backup.sources {
        let root_name = source
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "root".into());
        let files = diff::scan_root(source, &root_name, &opts)
            .map_err(|e| format!("cannot scan {}: {e}", source.display()))?;
        metas.extend(files);
    }

    let plan = diff::diff(&metas, state);
    report.files_unchanged = plan.unchanged.len();
    report.files_missing_locally = plan.missing_locally.len();

    // --- upload --------------------------------------------------------------
    let total_bytes = plan.total_bytes;
    let files_total = plan.uploads.len();
    emit(
        progress.as_ref(),
        ProgressEvent {
            status: "Uploading".into(),
            files_total,
            bytes_total: total_bytes,
            message: format!(
                "{} file(s) to upload, {} unchanged, {} missing locally",
                plan.uploads.len(),
                plan.unchanged.len(),
                plan.missing_locally.len()
            ),
            ..Default::default()
        },
    );

    let dest_root = drive
        .ensure_destination_root(&config.backup.destination_folder_path)
        .await
        .map_err(|e| format!("cannot prepare the destination folder: {e}"))?;

    let folder_cache = Arc::new(tokio::sync::Mutex::new(FolderCache::default()));
    let progress_state = Arc::new(Mutex::new(ProgressState::default()));
    let semaphore = Arc::new(Semaphore::new(config.backup.upload_concurrency.max(1)));
    let mut tasks = tokio::task::JoinSet::new();

    for file in plan.uploads.clone() {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        // Pause: hold the run until the user resumes it.
        while pause.load(Ordering::Relaxed) && !cancel.load(Ordering::Relaxed) {
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        if cancel.load(Ordering::Relaxed) {
            break;
        }

        let drive = drive.clone();
        let config = config.clone();
        let folder_cache = folder_cache.clone();
        let progress_state = progress_state.clone();
        let cancel = cancel.clone();
        let semaphore = semaphore.clone();
        let dest_root = dest_root.clone();
        let min_interval = config.backup.min_upload_interval_ms;

        tasks.spawn(async move {
            let _permit = semaphore.acquire_owned().await;
            if cancel.load(Ordering::Relaxed) {
                return Ok::<_, String>(None);
            }
            if min_interval > 0 {
                tokio::time::sleep(Duration::from_millis(min_interval)).await;
            }
            let result = upload_one(
                &drive,
                &config,
                &file,
                &dest_root,
                &folder_cache,
                &progress_state,
            )
            .await;
            result.map(Some)
        });
    }

    // Progress ticker: emits an update twice per second while uploads run.
    let ticker_state = progress_state.clone();
    let ticker_cancel = cancel.clone();
    let ticker_pause = pause.clone();
    let progress_cb = progress.clone();
    let ticker = tokio::spawn(async move {
        let mut last_bytes = 0u64;
        let mut last_time = Instant::now();
        loop {
            tokio::time::sleep(Duration::from_millis(500)).await;
            let (bytes_done, files_done, current_file, current_bytes, current_size) = {
                let st = ticker_state.lock().expect("progress mutex");
                (
                    st.bytes_done,
                    st.files_done,
                    st.current_file.clone(),
                    st.current_file_bytes,
                    st.current_file_size,
                )
            };
            let now = Instant::now();
            let elapsed = now.duration_since(last_time).as_secs_f64().max(0.001);
            let speed = ((bytes_done.saturating_sub(last_bytes)) as f64 / elapsed) as u64;
            last_bytes = bytes_done;
            last_time = now;
            let eta = if speed > 0 {
                total_bytes.saturating_sub(bytes_done).checked_div(speed)
            } else {
                None
            };
            let status = if ticker_pause.load(Ordering::Relaxed) {
                "Paused"
            } else if ticker_cancel.load(Ordering::Relaxed) {
                "Cancelled"
            } else {
                "Uploading"
            };
            progress_cb(ProgressEvent {
                status: status.into(),
                current_file,
                files_done,
                files_total,
                bytes_done,
                bytes_total: total_bytes,
                current_file_bytes: current_bytes,
                current_file_size: current_size,
                speed_bps: speed,
                eta_seconds: eta,
                message: String::new(),
            });
        }
    });

    while let Some(joined) = tasks.join_next().await {
        match joined {
            Ok(Ok(Some((rel_path, entry, bytes)))) => {
                state.upsert(&rel_path, entry);
                report.files_uploaded += 1;
                report.bytes_uploaded += bytes;
            }
            Ok(Ok(None)) => {}
            Ok(Err(e)) => report.errors.push(e),
            Err(e) => report.errors.push(format!("upload task failed: {e}")),
        }
    }

    ticker.abort();
    state.save().map_err(|e| e.to_string())?;

    if cancel.load(Ordering::Relaxed) {
        report.status = "Cancelled".into();
    } else if !report.errors.is_empty() {
        report.status = "Error".into();
    }
    report.finished_at = chrono::Local::now().to_rfc3339();

    let message = if report.errors.is_empty() {
        format!(
            "{} file(s) uploaded ({} byte), {} unchanged",
            report.files_uploaded, report.bytes_uploaded, report.files_unchanged
        )
    } else {
        report.errors.join("; ")
    };
    emit(
        progress.as_ref(),
        ProgressEvent {
            status: report.status.clone(),
            files_done: report.files_uploaded,
            files_total,
            bytes_done: report.bytes_uploaded,
            bytes_total: total_bytes,
            message,
            ..Default::default()
        },
    );

    Ok(report)
}

/// Upload one file and return `(rel_path, state entry, bytes)`.
async fn upload_one(
    drive: &DriveClient,
    config: &Config,
    file: &FileFingerprint,
    dest_root: &str,
    folder_cache: &Arc<tokio::sync::Mutex<FolderCache>>,
    progress_state: &Arc<Mutex<ProgressState>>,
) -> Result<(String, StateEntry, u64), String> {
    let parent_path = Path::new(&file.rel_path)
        .parent()
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .unwrap_or_default();
    let file_name = Path::new(&file.rel_path)
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| file.rel_path.clone());

    let parent_id = {
        // An async mutex is used here: a std MutexGuard would not be Send and
        // could not be held across the Drive API call.
        let mut cache = folder_cache.lock().await;
        drive
            .ensure_folder_path(dest_root, &parent_path, &mut cache)
            .await
            .map_err(|e| format!("cannot create folder {parent_path}: {e}"))?
    };

    let rel = file.rel_path.clone();
    let size = file.size;
    let progress_state = progress_state.clone();
    let progress_state_cb = progress_state.clone();

    let outcome = drive
        .upload_file(&file.abs_path, &file_name, &parent_id, move |confirmed| {
            let mut st = progress_state_cb.lock().expect("progress mutex");
            st.current_file = rel.clone();
            st.current_file_size = size;
            st.current_file_bytes = confirmed;
            st.bytes_done = st
                .bytes_done
                .saturating_sub(st.per_file.get(&rel).copied().unwrap_or(0))
                + confirmed;
            st.per_file.insert(rel.clone(), confirmed);
        })
        .await;

    match outcome {
        Ok(outcome) => {
            {
                let mut st = progress_state.lock().expect("progress mutex");
                st.files_done += 1;
                // bytes_done already includes the confirmed bytes of this file.
                st.per_file.remove(&file.rel_path);
            }
            let entry = diff::state_entry_for(file, outcome.file_id, outcome.drive_md5);
            let _ = config; // permission metadata is attached at upload time
            Ok((file.rel_path.clone(), entry, outcome.bytes))
        }
        Err(e) => Err(describe_drive_error(&e, &file.rel_path)),
    }
}

fn describe_drive_error(error: &DriveError, rel_path: &str) -> String {
    match error {
        DriveError::NeedsReauth { .. } => format!(
            "{rel_path}: Google authentication expired — sign in again"
        ),
        DriveError::Forbidden { body } => format!(
            "{rel_path}: permission denied ({body}) — the app only writes inside its own destination folder"
        ),
        other => format!("{rel_path}: {other}"),
    }
}

fn emit(callback: &dyn Fn(ProgressEvent), event: ProgressEvent) {
    callback(event);
}

// ---------------------------------------------------------------------------
// Single-instance lock
// ---------------------------------------------------------------------------

/// A lock file that prevents two backup jobs from running at the same time.
pub struct RunLock {
    path: PathBuf,
}

impl RunLock {
    /// Acquire the lock. Fails when another live process holds it.
    pub fn acquire(path: &Path) -> Result<Self, String> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
        }
        if path.exists() {
            if let Ok(text) = std::fs::read_to_string(path) {
                let pid: u32 = text.trim().parse().unwrap_or(0);
                if pid > 0 && process_alive(pid) {
                    return Err(format!("job already running (pid {pid})"));
                }
            }
            // Stale lock: remove it and continue.
            let _ = std::fs::remove_file(path);
        }
        std::fs::write(path, std::process::id().to_string())
            .map_err(|e| format!("cannot write {}: {e}", path.display()))?;
        Ok(Self {
            path: path.to_path_buf(),
        })
    }
}

impl Drop for RunLock {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Is the process with this pid still running?
pub fn process_alive(pid: u32) -> bool {
    #[cfg(target_os = "linux")]
    {
        Path::new(&format!("/proc/{pid}")).exists()
    }
    #[cfg(not(target_os = "linux"))]
    {
        std::process::Command::new("sh")
            .arg("-c")
            .arg(format!("kill -0 {pid} 2>/dev/null"))
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }
}
