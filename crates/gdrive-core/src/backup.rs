//! The backup engine: one *run* = **list → diff → download → verify**.
//!
//! Google Drive is the **source**, a local folder is the **destination**. This module
//! never uploads anything; it only reads from Drive and writes into the local
//! destination folder.
//!
//! This module is GUI-independent on purpose: the Tauri window, the scheduler and the
//! head-less CLI (`gdrive-backup run --once`) all drive the very same code path, so a
//! scheduled run behaves exactly like a manual one.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::Serialize;
use tokio::sync::Semaphore;

use crate::config::{Config, SourceMode};
use crate::diff::{self, DiffOptions, DownloadTarget, RemoteEntry};
use crate::drive::{DriveClient, DriveError, DriveFile};
use crate::state::StateStore;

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
    pub files_downloaded: usize,
    pub bytes_downloaded: u64,
    pub files_unchanged: usize,
    /// Items that are no longer on Drive; their local copy was kept.
    pub files_gone_from_drive: usize,
    pub errors: Vec<String>,
    pub status: String,
}

impl RunReport {
    fn new() -> Self {
        let now = chrono::Local::now().to_rfc3339();
        Self {
            started_at: now.clone(),
            finished_at: now,
            files_downloaded: 0,
            bytes_downloaded: 0,
            files_unchanged: 0,
            files_gone_from_drive: 0,
            errors: Vec::new(),
            status: "Done".into(),
        }
    }
}

/// Shared, mutable bookkeeping while files are downloaded in parallel.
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
/// * locks the data directory so two jobs never download the same file twice,
/// * downloads only items that are new or changed on Drive (incremental),
/// * never deletes anything locally, and never writes anything to Drive.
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

    // --- list ----------------------------------------------------------------
    report.started_at = chrono::Local::now().to_rfc3339();
    emit(
        progress.as_ref(),
        ProgressEvent {
            status: "Listing".into(),
            message: "Listing files on Google Drive".into(),
            ..Default::default()
        },
    );

    let destination_dir = config.backup.destination_dir.clone();
    std::fs::create_dir_all(&destination_dir).map_err(|e| {
        format!(
            "cannot create the destination folder {}: {e}",
            destination_dir.display()
        )
    })?;

    let (entries, unresolved_ids) = list_source(drive, config).await?;

    let options = DiffOptions {
        exclude_globs: config.backup.effective_excludes(),
        max_file_size_mb: config.backup.max_file_size_mb,
        workspace_export: config.backup.workspace_export,
        export_docs_mime: config.backup.export_docs_mime.clone(),
        export_sheets_mime: config.backup.export_sheets_mime.clone(),
        export_slides_mime: config.backup.export_slides_mime.clone(),
        export_drawings_mime: config.backup.export_drawings_mime.clone(),
    };

    let mut plan = diff::build_plan(&entries, state, &options, &destination_dir);
    // An item the listing *saw* but whose entry could not be built (say a
    // shortcut whose target metadata could not be fetched) is still on Drive.
    // Dropping its state entry would mark it "gone" and make the next run
    // download it again — a single failed metadata read must not look like a
    // deletion, so those ids are excluded from the purge.
    plan.gone_from_drive
        .retain(|id| !unresolved_ids.contains(id));
    report.files_unchanged = plan.unchanged.len();
    // Items whose local copy already had the right content are recorded in the
    // state right away, so they are never downloaded again.
    for adopted in plan.adopted.iter() {
        state.upsert(adopted.drive_file_id.as_str(), adopted.clone());
    }
    report.files_gone_from_drive = plan.gone_from_drive.len();
    for (id, reason) in &plan.skipped {
        log::info!("skipping {id}: {reason:?}");
    }

    // --- download ------------------------------------------------------------
    let total_bytes = plan.total_bytes;
    let files_total = plan.downloads.len();
    emit(
        progress.as_ref(),
        ProgressEvent {
            status: "Downloading".into(),
            files_total,
            bytes_total: total_bytes,
            message: format!(
                "{} file(s) to download, {} unchanged, {} no longer on Drive (local copies kept)",
                plan.downloads.len(),
                plan.unchanged.len(),
                plan.gone_from_drive.len()
            ),
            ..Default::default()
        },
    );

    let progress_state = Arc::new(Mutex::new(ProgressState::default()));
    let semaphore = Arc::new(Semaphore::new(config.backup.download_concurrency.max(1)));
    let mut tasks = tokio::task::JoinSet::new();

    for target in plan.downloads.clone() {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        while pause.load(Ordering::Relaxed) && !cancel.load(Ordering::Relaxed) {
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        if cancel.load(Ordering::Relaxed) {
            break;
        }

        let drive = drive.clone();
        let config = config.clone();
        let progress_state = progress_state.clone();
        let cancel = cancel.clone();
        let semaphore = semaphore.clone();
        let min_interval = config.backup.min_download_interval_ms;
        let dest = destination_dir.clone();

        tasks.spawn(async move {
            let _permit = semaphore.acquire_owned().await;
            if cancel.load(Ordering::Relaxed) {
                return Ok::<_, String>(None);
            }
            if min_interval > 0 {
                tokio::time::sleep(Duration::from_millis(min_interval)).await;
            }
            let result = download_one(&drive, &config, &target, &dest, &progress_state).await;
            result.map(Some)
        });
    }

    // Progress ticker: emits an update twice per second while downloads run.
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
                "Downloading"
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
            Ok(Ok(Some((target, outcome)))) => {
                state.upsert(
                    &target.drive_file_id,
                    diff::state_entry_for(
                        &target,
                        outcome.local_sha256,
                        outcome.local_md5,
                        outcome.exported,
                    ),
                );
                report.files_downloaded += 1;
                report.bytes_downloaded += outcome.bytes;
            }
            Ok(Ok(None)) => {}
            Ok(Err(e)) => report.errors.push(e),
            Err(e) => report.errors.push(format!("download task failed: {e}")),
        }
    }

    ticker.abort();

    // Items that disappeared from Drive: the local copy is kept, only the state
    // entry is dropped so a re-created file would be downloaded again.
    for id in &plan.gone_from_drive {
        state.remove(id);
    }

    state.save().map_err(|e| e.to_string())?;

    if cancel.load(Ordering::Relaxed) {
        report.status = "Cancelled".into();
    } else if !report.errors.is_empty() {
        report.status = "Error".into();
    }
    report.finished_at = chrono::Local::now().to_rfc3339();

    let message = if report.errors.is_empty() {
        format!(
            "{} file(s) downloaded ({} byte), {} unchanged",
            report.files_downloaded, report.bytes_downloaded, report.files_unchanged
        )
    } else {
        report.errors.join("; ")
    };
    emit(
        progress.as_ref(),
        ProgressEvent {
            status: report.status.clone(),
            files_done: report.files_downloaded,
            files_total,
            bytes_done: report.bytes_downloaded,
            bytes_total: total_bytes,
            message,
            ..Default::default()
        },
    );

    Ok(report)
}

/// Result of one downloaded item.
#[derive(Debug, Clone)]
pub struct ItemOutcome {
    pub bytes: u64,
    pub local_md5: String,
    pub local_sha256: String,
    pub exported: bool,
}

/// Download one item and return `(target, outcome)`.
async fn download_one(
    drive: &DriveClient,
    config: &Config,
    target: &DownloadTarget,
    destination_dir: &Path,
    progress_state: &Arc<Mutex<ProgressState>>,
) -> Result<(DownloadTarget, ItemOutcome), String> {
    let exported = target.export_mime.is_some();
    // The destination was already resolved by the diff: it may be a conflict name
    // (`<name>.from-drive`) when the normal path holds a file of the user.
    let planned_path = diff::local_path(destination_dir, &target.write_rel_path);

    // Downloads are written to a `.part` file and renamed only after verification.
    let part_path = {
        let mut p = planned_path.clone().into_os_string();
        p.push(".part");
        PathBuf::from(p)
    };

    let drive_file = DriveFile {
        // For a followed shortcut this is the id of the shortcut's target.
        id: target.source_id.clone(),
        name: target.name.clone(),
        mime_type: target.mime_type.clone(),
        md5_checksum: target.drive_md5.clone(),
        size: Some(target.size.to_string()),
        modified_time: target.modified_time.clone(),
        ..Default::default()
    };

    let rel = target.rel_path.clone();
    let size = target.size;
    let progress_state_cb = progress_state.clone();

    let callback = move |confirmed: u64| {
        let mut st = progress_state_cb.lock().expect("progress mutex");
        st.current_file = rel.clone();
        st.current_file_size = size;
        st.current_file_bytes = confirmed;
        st.bytes_done = st
            .bytes_done
            .saturating_sub(st.per_file.get(&rel).copied().unwrap_or(0))
            + confirmed;
        st.per_file.insert(rel.clone(), confirmed);
    };

    // An export also says which format the copy was really written in: Drive
    // refuses some documents in the configured format and writes them in a
    // fallback format instead.
    let (download, actual_mime) = match &target.export_mime {
        Some(mime) => {
            let outcome = drive
                .export_file(&drive_file, mime, &part_path, callback)
                .await
                .map_err(|e| describe_drive_error(&e, &target.rel_path))?;
            (outcome.download, Some(outcome.mime))
        }
        None => (
            drive
                .download_file(&drive_file, &part_path, callback)
                .await
                .map_err(|e| describe_drive_error(&e, &target.rel_path))?,
            None,
        ),
    };

    // The name of the copy must follow the format it was really written in.
    let mut updated = target.clone();
    let mut final_rel_path = target.write_rel_path.clone();
    if let Some(actual) = &actual_mime {
        updated.export_actual_mime = Some(actual.clone());
        if target.export_path_mime.as_deref() != Some(actual.as_str()) {
            if let Some(corrected) =
                diff::correct_export_extension(&target.rel_path, &target.drive_file_id, actual)
            {
                let write_path = diff::conflict_free_path(
                    destination_dir,
                    &corrected,
                    target.previous_local_sha256.as_deref(),
                );
                if write_path != target.write_rel_path {
                    final_rel_path = write_path.clone();
                    updated.write_rel_path = write_path;
                    updated.rel_path = corrected;
                }
            }
        }
    }

    let final_path = diff::local_path(destination_dir, &final_rel_path);

    // Verification (MD5) already happened inside the client. Now make the
    // file visible under its final name.
    if let Some(parent) = final_path.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|e| format!("{}: cannot create folder: {e}", target.rel_path))?;
    }
    tokio::fs::rename(&part_path, &final_path)
        .await
        .map_err(|e| format!("{}: cannot finalise the download: {e}", target.rel_path))?;

    // The copy that was written under the planned name is ours and is
    // superseded by the new one — it is removed, so no stale duplicate with a
    // wrong extension is left behind.
    if final_rel_path != target.write_rel_path {
        let stale = diff::local_path(destination_dir, &target.write_rel_path);
        if stale.exists() {
            let ours = match (
                target.previous_local_sha256.as_deref(),
                diff::hash_file(&stale),
            ) {
                (Some(expected), Ok((sha256, _))) => sha256 == expected,
                _ => false,
            };
            if ours {
                let _ = tokio::fs::remove_file(&stale).await;
            }
        }
    }

    {
        let mut st = progress_state.lock().expect("progress mutex");
        st.files_done += 1;
        st.per_file.remove(&target.rel_path);
    }
    let _ = config;
    Ok((
        updated,
        ItemOutcome {
            bytes: download.bytes,
            local_md5: download.local_md5,
            local_sha256: download.local_sha256,
            exported,
        },
    ))
}

/// Enumerate the configured source on Drive and turn it into relative paths.
///
/// Returns the entries plus the ids of items that were *listed* but could not be
/// resolved (a shortcut whose target metadata read failed). The second list is
/// what keeps an incomplete enumeration from purging state: those items are
/// known to exist on Drive, only their content could not be planned this time.
async fn list_source(
    drive: &DriveClient,
    config: &Config,
) -> Result<(Vec<RemoteEntry>, Vec<String>), String> {
    let include_shared = config.backup.include_shared_with_me;
    let follow_shortcuts = config.backup.follow_shortcuts;

    match config.backup.source_mode {
        SourceMode::MyDrive => {
            // A failed root lookup must not be papered over with an empty id:
            // the relative paths of *every* item would change, which reads as
            // "everything is new" and re-downloads the whole Drive. Aborting the
            // run keeps the state and the local copies untouched.
            let root_id = drive
                .root_folder_id()
                .await
                .map_err(|e| format!("cannot resolve the root folder of My Drive: {e}"))?;
            let files = drive
                .list_my_drive()
                .await
                .map_err(|e| format!("cannot list My Drive: {e}"))?;
            let mut entries = Vec::new();
            let mut unresolved = Vec::new();
            for (file, rel) in entries_from_flat_listing(&files, &root_id, include_shared) {
                match build_entry(drive, &file, rel, follow_shortcuts).await {
                    Ok(Some(entry)) => entries.push(entry),
                    Ok(None) => {}
                    Err(e) => {
                        log::warn!("cannot resolve {}: {e}", file.id);
                        unresolved.push(file.id);
                    }
                }
            }
            Ok((entries, unresolved))
        }
        SourceMode::Folder => {
            let folder_id = config.backup.source_folder_id.trim();
            let mut entries = Vec::new();
            let mut unresolved = Vec::new();
            // Iterative walk so no recursive async boxing is needed.
            let mut pending: Vec<(String, String)> = vec![(folder_id.to_string(), String::new())];
            let mut visited: usize = 0;
            while let Some((id, prefix)) = pending.pop() {
                visited += 1;
                if visited > 100_000 {
                    return Err("the Drive source tree is unexpectedly large".into());
                }
                let children = drive
                    .list_children(&id)
                    .await
                    .map_err(|e| format!("cannot list Drive folder {id}: {e}"))?;
                for child in children {
                    if child.trashed {
                        continue;
                    }
                    if child.is_shared_with_me() && !include_shared {
                        continue;
                    }
                    let rel = if prefix.is_empty() {
                        diff::sanitize_component(&child.name)
                    } else {
                        format!("{}/{}", prefix, diff::sanitize_component(&child.name))
                    };
                    if child.is_folder() {
                        pending.push((child.id.clone(), rel));
                    } else {
                        match build_entry(drive, &child, rel, follow_shortcuts).await {
                            Ok(Some(entry)) => entries.push(entry),
                            Ok(None) => {}
                            Err(e) => {
                                log::warn!("cannot resolve {}: {e}", child.id);
                                unresolved.push(child.id);
                            }
                        }
                    }
                }
            }
            Ok((entries, unresolved))
        }
    }
}

/// Turn a flat `files.list` result into relative paths by walking the parent links.
///
/// `root_id` is the id of the source root (the "My Drive" root folder). Its own name
/// is *not* part of the relative path — the backup root is the local destination
/// folder, so a file directly under the Drive root lands at `<dest>/<name>`.
fn entries_from_flat_listing(
    files: &[DriveFile],
    root_id: &str,
    include_shared: bool,
) -> Vec<(DriveFile, String)> {
    let by_id: HashMap<&str, &DriveFile> = files.iter().map(|f| (f.id.as_str(), f)).collect();
    let mut paths: HashMap<&str, String> = HashMap::new();

    fn path_for<'a>(
        id: &'a str,
        root_id: &str,
        by_id: &HashMap<&'a str, &'a DriveFile>,
        paths: &mut HashMap<&'a str, String>,
        depth: usize,
    ) -> String {
        if id == root_id {
            return String::new();
        }
        if let Some(p) = paths.get(id) {
            return p.clone();
        }
        // Guard against parent cycles (Drive should not have any, but be safe).
        if depth > 100 {
            return String::new();
        }
        let path = match by_id.get(id) {
            Some(file) => {
                let name = diff::sanitize_component(&file.name);
                match file.parents.first() {
                    Some(parent) if *parent != root_id && by_id.contains_key(parent.as_str()) => {
                        let parent_path = path_for(parent, root_id, by_id, paths, depth + 1);
                        if parent_path.is_empty() {
                            name
                        } else {
                            format!("{parent_path}/{name}")
                        }
                    }
                    // The root itself, or an item whose parent is not in the listing.
                    _ => name,
                }
            }
            None => String::new(),
        };
        paths.insert(id, path.clone());
        path
    }

    let mut out = Vec::new();
    for file in files {
        if file.is_folder() || file.trashed {
            continue;
        }
        // Items other people shared with the user are only backed up on request.
        if file.is_shared_with_me() && !include_shared {
            continue;
        }
        let rel = path_for(&file.id, root_id, &by_id, &mut paths, 0);
        if rel.is_empty() {
            continue;
        }
        out.push((file.clone(), rel));
    }
    out
}

/// Convert a Drive item into a [`RemoteEntry`].
///
/// A shortcut is only followed when `follow_shortcuts` is enabled: the copy then
/// holds the *content of the target* while keeping the shortcut's own name and
/// path. The target's metadata is fetched with a read-only `files.get`, so the
/// change detection and the checksum verification stay correct.
///
/// `Ok(None)` means "deliberately not backed up" (a folder, a trashed item, a
/// shortcut the user chose not to follow). `Err` means the item exists on Drive
/// but could not be resolved — the caller must not treat that as a deletion.
async fn build_entry(
    drive: &DriveClient,
    file: &DriveFile,
    rel_path: String,
    follow_shortcuts: bool,
) -> Result<Option<RemoteEntry>, String> {
    if file.trashed || file.is_folder() {
        return Ok(None);
    }
    let name = rel_path
        .rsplit('/')
        .next()
        .unwrap_or(file.name.as_str())
        .to_string();

    if file.is_shortcut() {
        if !follow_shortcuts {
            return Ok(None);
        }
        let target_id = file
            .shortcut_target_id()
            .ok_or_else(|| "shortcut without a target id".to_string())?;
        // A failed metadata read is *not* proof that the item disappeared.
        let target = drive
            .get_metadata(target_id)
            .await
            .map_err(|e| format!("cannot resolve the shortcut target {target_id}: {e}"))?;
        if target.trashed {
            return Ok(None);
        }
        return Ok(Some(RemoteEntry {
            drive_file_id: file.id.clone(),
            source_id: target.id.clone(),
            name,
            rel_path,
            size: target.size_bytes(),
            modified_time: target.modified_time.clone(),
            drive_md5: target.md5_checksum.clone(),
            is_workspace_doc: target.is_google_native(),
            mime_type: target.mime_type.clone(),
        }));
    }

    Ok(Some(RemoteEntry {
        drive_file_id: file.id.clone(),
        source_id: file.id.clone(),
        name,
        rel_path,
        size: file.size_bytes(),
        modified_time: file.modified_time.clone(),
        drive_md5: file.md5_checksum.clone(),
        is_workspace_doc: file.is_google_native(),
        mime_type: file.mime_type.clone(),
    }))
}

fn describe_drive_error(error: &DriveError, rel_path: &str) -> String {
    match error {
        DriveError::NeedsReauth { .. } => {
            format!("{rel_path}: Google authentication expired — sign in again")
        }
        DriveError::Forbidden { body } => {
            format!("{rel_path}: permission denied by Drive ({body}); this item was skipped")
        }
        DriveError::NotFound { .. } => {
            format!("{rel_path}: no longer available on Drive")
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    fn file(id: &str, name: &str, parent: Option<&str>, folder: bool) -> DriveFile {
        DriveFile {
            id: id.into(),
            name: name.into(),
            mime_type: if folder {
                crate::FOLDER_MIME.into()
            } else {
                "application/pdf".into()
            },
            parents: parent.map(|p| vec![p.to_string()]).unwrap_or_default(),
            size: Some("10".into()),
            ..Default::default()
        }
    }

    #[test]
    fn flat_listing_is_turned_into_a_tree() {
        let files = vec![
            file("root-id", "My Drive", None, true),
            file("dir-a", "Photos", Some("root-id"), true),
            file("file-1", "a.txt", Some("dir-a"), false),
            file("file-2", "b.txt", Some("root-id"), false),
        ];
        let entries = entries_from_flat_listing(&files, "root-id", false);
        let mut paths: Vec<String> = entries.iter().map(|(_, rel)| rel.clone()).collect();
        paths.sort();
        // The name of the Drive root is not part of the local path.
        assert_eq!(paths, vec!["Photos/a.txt".to_string(), "b.txt".to_string()]);
    }

    #[tokio::test]
    async fn shortcuts_and_trashed_items_are_not_downloaded() {
        let mut shortcut = file("s1", "link", Some("root-id"), false);
        shortcut.mime_type = crate::SHORTCUT_MIME.into();
        let mut trashed = file("t1", "old.txt", Some("root-id"), false);
        trashed.trashed = true;
        let files = vec![
            file("root-id", "My Drive", None, true),
            shortcut,
            trashed,
            file("f1", "keep.txt", Some("root-id"), false),
        ];
        let entries = entries_from_flat_listing(&files, "root-id", false);
        // The trashed item is not even part of the listing; the shortcut is, but
        // it is never turned into a download.
        let mut paths: Vec<String> = entries.iter().map(|(_, rel)| rel.clone()).collect();
        paths.sort();
        assert_eq!(paths, vec!["keep.txt".to_string(), "link".to_string()]);

        let client = DriveClient::new(reqwest::Client::new(), "test-token");
        let mut kept = Vec::new();
        for (file, rel) in entries {
            if let Ok(Some(entry)) = build_entry(&client, &file, rel, false).await {
                kept.push(entry.rel_path);
            }
        }
        assert_eq!(kept, vec!["keep.txt".to_string()]);
    }

    #[test]
    fn illegal_characters_are_sanitised_in_paths() {
        let files = vec![
            file("root-id", "My Drive", None, true),
            file("f1", "a:b.txt", Some("root-id"), false),
        ];
        let entries = entries_from_flat_listing(&files, "root-id", false);
        assert_eq!(entries[0].1, "a_b.txt");
    }
}
