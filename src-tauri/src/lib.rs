//! Tauri application shell for gDrive-Backup.
//!
//! All heavy lifting lives in `gdrive-core`; this crate only wires the UI to it.

pub mod secrets;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gdrive_core::auth::{self, TokenSet};
use gdrive_core::backup::{self, ProgressEvent, RunReport};
use gdrive_core::browser;
use gdrive_core::config::Config;
use gdrive_core::drive::DriveClient;
use gdrive_core::scheduler;
use gdrive_core::state::StateStore;
use gdrive_core::updater::{self, Updater};
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager, State};
use tauri_plugin_dialog::DialogExt;

const REPO: &str = "sufehmi/gdrive-backup";

/// History entry shown in the main window (and persisted to disk).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HistoryEntry {
    pub started_at: String,
    pub finished_at: String,
    pub files: usize,
    pub bytes: u64,
    pub status: String,
    pub message: String,
}

impl From<&RunReport> for HistoryEntry {
    fn from(r: &RunReport) -> Self {
        Self {
            started_at: r.started_at.clone(),
            finished_at: r.finished_at.clone(),
            files: r.files_downloaded,
            bytes: r.bytes_downloaded,
            status: r.status.clone(),
            message: if r.errors.is_empty() {
                format!(
                    "{} file(s) downloaded, {} unchanged, {} no longer on Drive (local copies kept)",
                    r.files_downloaded, r.files_unchanged, r.files_gone_from_drive
                )
            } else {
                r.errors.join("; ")
            },
        }
    }
}

pub struct AppState {
    pub runtime: tokio::runtime::Runtime,
    pub http: reqwest::Client,
    pub config_path: PathBuf,
    pub progress: Arc<Mutex<ProgressEvent>>,
    pub cancel: Arc<AtomicBool>,
    pub pause: Arc<AtomicBool>,
    pub running: Arc<AtomicBool>,
    pub history: Arc<Mutex<Vec<HistoryEntry>>>,
}

impl AppState {
    fn new() -> Self {
        Self {
            runtime: tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .expect("tokio runtime"),
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(300))
                .build()
                .expect("http client"),
            config_path: Config::default_path(),
            progress: Arc::new(Mutex::new(ProgressEvent::default())),
            cancel: Arc::new(AtomicBool::new(false)),
            pause: Arc::new(AtomicBool::new(false)),
            running: Arc::new(AtomicBool::new(false)),
            history: Arc::new(Mutex::new(load_history())),
        }
    }
}

// --------------------------------------------------------------------- config

#[tauri::command]
fn get_config(state: State<'_, AppState>) -> Result<Config, String> {
    Config::load(&state.config_path).map_err(|e| e.to_string())
}

/// Version of the *running* binary.
///
/// This must not be read from the configuration file: `app.version` there is
/// whatever the last save wrote, so an installation updated through the
/// updater still showed the old version (e.g. "1.0.0") in Settings.
#[tauri::command]
fn app_version() -> String {
    env!("CARGO_PKG_VERSION").to_string()
}

#[tauri::command]
fn save_config(mut config: Config, state: State<'_, AppState>) -> Result<(), String> {
    // Tokens and the client secret live in the keychain, never in this file.
    // The stored version is refreshed on every save so the file cannot keep
    // reporting the version of an older installation.
    config.app.version = env!("CARGO_PKG_VERSION").to_string();
    config.save(&state.config_path).map_err(|e| e.to_string())
}

#[tauri::command]
fn validate_destination(path: String) -> Result<(), String> {
    // The local destination folder must exist (or be creatable) and be writable.
    let path = PathBuf::from(path.trim());
    if path.as_os_str().is_empty() {
        return Err("choose a local destination folder first".into());
    }
    if path.exists() {
        if !path.is_dir() {
            return Err(format!("{} is not a folder", path.display()));
        }
        let probe = path.join(".gdrive-backup-write-test");
        if std::fs::write(&probe, b"").is_ok() {
            let _ = std::fs::remove_file(&probe);
            return Ok(());
        }
        return Err(format!("{} is not writable", path.display()));
    }
    match path.parent() {
        Some(parent) if parent.exists() => Ok(()),
        _ => Err(format!("{} does not exist yet", path.display())),
    }
}

#[tauri::command]
async fn pick_folder(app: AppHandle) -> Result<Option<String>, String> {
    // The blocking dialog call must not run on the main thread (it would
    // deadlock the dialog), so it is moved to the blocking thread pool.
    let result = tokio::task::spawn_blocking(move || app.dialog().file().blocking_pick_folder())
        .await
        .map_err(|e| e.to_string())?;
    Ok(result.map(|p| p.to_string()))
}

#[tauri::command]
async fn set_client_secret(secret: String) -> Result<(), String> {
    // The client secret goes to the OS keychain, never into config.toml.
    // Writing to the keychain talks to D-Bus on Linux, so it is moved off
    // the UI thread — otherwise "Sign in" would stall before it even starts.
    tokio::task::spawn_blocking(move || secrets::store_client_secret(secret.trim()))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn schedule_description(config: Config) -> Result<String, String> {
    Ok(scheduler::describe(&config.schedule))
}

#[tauri::command]
fn next_run_info(config: Config) -> Result<Option<String>, String> {
    Ok(scheduler::next_run(&config.schedule, chrono::Local::now()).map(|n| n.at.to_rfc3339()))
}

// ----------------------------------------------------------------------- auth

#[derive(Debug, Clone, Serialize)]
pub struct AuthStatus {
    pub signed_in: bool,
    pub email: Option<String>,
    pub scope: String,
    pub needs_reauth: bool,
}

#[tauri::command]
async fn auth_status() -> Result<AuthStatus, String> {
    // The keychain backend may talk to D-Bus, so the whole read is moved off
    // the main thread. `auth_status` is called on startup: a slow secret
    // service must not freeze the window before it is even visible.
    let json = tokio::task::spawn_blocking(secrets::load_tokens)
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;

    match json {
        Some(json) => {
            let tokens: TokenSet = serde_json::from_str(&json).map_err(|e| e.to_string())?;
            let expired = tokens.is_expired(auth::now_unix());
            Ok(AuthStatus {
                signed_in: true,
                email: None,
                scope: tokens.scope,
                needs_reauth: expired && tokens.refresh_token.is_none(),
            })
        }
        None => Ok(AuthStatus {
            signed_in: false,
            email: None,
            scope: String::new(),
            needs_reauth: false,
        }),
    }
}

#[tauri::command]
async fn sign_in(app: AppHandle) -> Result<String, String> {
    let state = app.state::<AppState>();
    let config = Config::load(&state.config_path).map_err(|e| e.to_string())?;
    if config.google.client_id.trim().is_empty() {
        return Err("Set your Google OAuth client id in Settings first".into());
    }

    let client_id = config.google.client_id.clone();
    let http = state.http.clone();
    let progress = state.progress.clone();
    let app_for_events = app.clone();

    // Google rejects the token exchange of a Desktop-app client when the
    // client secret is missing. Check *before* the browser opens: otherwise
    // the user signs in on Google's page and only then reads "client_secret
    // is missing" — a failure that looks like the app's fault.
    let secret = tokio::task::spawn_blocking(secrets::load_client_secret)
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;
    let secret =
        match secret {
            Some(s) if !s.trim().is_empty() => s,
            _ => return Err(
                "No OAuth client secret is stored. Open Settings, paste the client secret of your \
                 Google OAuth client (the same one that gave you the client id) and try again."
                    .into(),
            ),
        };

    // The loopback listener must live in the blocking thread pool.
    let handle = state.runtime.spawn(async move {
        let server = auth::LoopbackServer::bind().map_err(|e| e.to_string())?;
        let redirect_uri = server.redirect_uri.clone();
        let pkce = auth::Pkce::generate();
        let csrf = auth::random_state();
        let url = auth::authorization_url(&client_id, &redirect_uri, &csrf, &pkce.challenge);

        // Tell the UI about the URL *before* trying to open it, so the user
        // can still copy it by hand if no browser can be launched.
        let _ = app_for_events.emit("auth-browser-opened", url.clone());
        if let Ok(mut p) = progress.lock() {
            p.status = "Waiting for Google login in your browser…".into();
            p.message = url.clone();
        }

        // Open the *system* browser, never an embedded webview — and *before*
        // any keychain access, so a slow Secret Service/D-Bus can never delay
        // the browser from appearing. The launcher is spawned detached:
        // `xdg-open` can block until the browser exits, which would otherwise
        // stall the sign-in flow.
        let url_for_browser = url.clone();
        tokio::task::spawn_blocking(move || browser::open_url(&url_for_browser))
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| {
                format!("failed to open the browser: {e}. Open the link shown in the app manually.")
            })?;

        // The client secret was already read before the browser opened, so
        // the exchange never runs with a missing secret.
        let params =
            tokio::task::spawn_blocking(move || server.wait_for_callback(Duration::from_secs(300)))
                .await
                .map_err(|e| e.to_string())?
                .map_err(|e| e.to_string())?;

        let code = params
            .get("code")
            .cloned()
            .ok_or_else(|| "the callback did not contain a code".to_string())?;
        if params.get("state").cloned().unwrap_or_default() != csrf {
            return Err("OAuth state mismatch (possible CSRF)".into());
        }

        let tokens = auth::exchange_code(
            &http,
            &client_id,
            Some(secret.as_str()),
            &redirect_uri,
            &code,
            &pkce.verifier,
        )
        .await
        .map_err(|e| e.to_string())?;

        // Scope enforcement: only drive.readonly is acceptable.
        tokens.enforce_scope_policy().map_err(|e| e.to_string())?;
        let json = serde_json::to_string(&tokens).map_err(|e| e.to_string())?;
        // Storing the token touches the keychain again — off the runtime.
        tokio::task::spawn_blocking(move || secrets::store_tokens(&json))
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| e.to_string())?;

        let drive = DriveClient::new(http.clone(), tokens.access_token.clone());
        Ok::<String, String>(drive.current_user_email().await.unwrap_or_default())
    });

    let email = handle.await.map_err(|e| e.to_string())??;
    if let Ok(mut p) = app.state::<AppState>().progress.lock() {
        p.status = "Idle".into();
        p.message = format!("Signed in as {email}");
    }
    let _ = app.emit("auth-changed", email.clone());
    Ok(email)
}

#[tauri::command]
async fn sign_out(app: AppHandle) -> Result<(), String> {
    let state = app.state::<AppState>();
    let http = state.http.clone();
    let json = tokio::task::spawn_blocking(secrets::load_tokens)
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;
    if let Some(json) = json {
        if let Ok(tokens) = serde_json::from_str::<TokenSet>(&json) {
            let _ = auth::revoke(&http, &tokens.access_token).await;
        }
    }
    tokio::task::spawn_blocking(secrets::clear_tokens)
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;
    let _ = app.emit("auth-changed", String::new());
    Ok(())
}

/// Build a Drive client whose access token is refreshed while the run lasts.
///
/// `ensure_fresh_token` runs once, before the run starts. An access token,
/// however, lives for roughly an hour, and a full backup of a large Drive takes
/// longer than that. The callback installed here is invoked by the client when
/// Drive answers 401 mid-run: it refreshes the token, persists the new set, and
/// hands the new access token back so the very same request is retried.
///
/// The OAuth refresh POST stays here (and in `auth.rs`); `gdrive-core` only ever
/// sends GET requests to the Drive API, which its read-only guard enforces.
fn drive_client_with_refresh(
    http: &reqwest::Client,
    config: &Config,
    access_token: String,
) -> DriveClient {
    let client_id = config.google.client_id.clone();
    let refresh_http = http.clone();
    let refresher: gdrive_core::drive::TokenRefresher = Arc::new(move || {
        let http = refresh_http.clone();
        let client_id = client_id.clone();
        Box::pin(async move {
            // Keychain access blocks, and the head-less CLI runs on a
            // single-threaded runtime — keep it off the worker threads.
            let (refresh, secret) = tokio::task::spawn_blocking(|| {
                // Re-read the stored tokens: another run may have refreshed in
                // the meantime, and that set is the one to build on.
                let json = secrets::load_tokens()
                    .map_err(|e| e.to_string())?
                    .ok_or_else(|| "no stored Google session — sign in again".to_string())?;
                let tokens: TokenSet = serde_json::from_str(&json)
                    .map_err(|e| format!("stored session is unreadable: {e}"))?;
                let refresh = tokens
                    .refresh_token
                    .filter(|r| !r.is_empty())
                    .ok_or_else(|| "no refresh token in the stored session".to_string())?;
                let secret = secrets::load_client_secret().map_err(|e| e.to_string())?;
                Ok::<(String, Option<String>), String>((refresh, secret))
            })
            .await
            .map_err(|e| e.to_string())??;

            let fresh = auth::refresh_token(&http, &client_id, secret.as_deref(), &refresh)
                .await
                .map_err(|e| format!("cannot refresh the Google token: {e}"))?;
            // `refresh_token` already enforces the drive.readonly scope policy
            // and keeps the refresh token, so the stored set stays usable.
            let json = serde_json::to_string(&fresh).map_err(|e| e.to_string())?;
            tokio::task::spawn_blocking(move || secrets::store_tokens(&json))
                .await
                .map_err(|e| e.to_string())?
                .map_err(|e| e.to_string())?;
            Ok(fresh.access_token)
        })
    });
    DriveClient::new(http.clone(), access_token).with_token_refresher(refresher)
}

/// Refresh the access token when it is about to expire.
async fn ensure_fresh_token(http: &reqwest::Client, config: &Config) -> Result<TokenSet, String> {
    let json = secrets::load_tokens()
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "Sign in with Google before running a backup".to_string())?;
    let tokens: TokenSet = serde_json::from_str(&json).map_err(|e| e.to_string())?;

    if !tokens.is_expired(auth::now_unix()) {
        return Ok(tokens);
    }

    let refresh = tokens.refresh_token.clone().ok_or_else(|| {
        "Google session expired and there is no refresh token — sign in again".to_string()
    })?;
    let secret = secrets::load_client_secret().map_err(|e| e.to_string())?;
    let fresh = auth::refresh_token(http, &config.google.client_id, secret.as_deref(), &refresh)
        .await
        .map_err(|e| format!("cannot refresh the Google token: {e}"))?;
    fresh.enforce_scope_policy().map_err(|e| e.to_string())?;
    let json = serde_json::to_string(&fresh).map_err(|e| e.to_string())?;
    secrets::store_tokens(&json).map_err(|e| e.to_string())?;
    Ok(fresh)
}

// --------------------------------------------------------------------- backup

fn history_path() -> PathBuf {
    Config::data_dir().join("history.json")
}

fn load_history() -> Vec<HistoryEntry> {
    std::fs::read_to_string(history_path())
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

fn save_history(entries: &[HistoryEntry]) {
    let path = history_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(json) = serde_json::to_string_pretty(entries) {
        let _ = std::fs::write(path, json);
    }
}

fn push_history(state: &AppState, entry: HistoryEntry) {
    if let Ok(mut h) = state.history.lock() {
        h.insert(0, entry);
        h.truncate(50);
        save_history(&h);
    }
}

/// Run one backup pass. Used by the UI button, the scheduler and the head-less CLI.
pub async fn run_backup(app: AppHandle) -> Result<HistoryEntry, String> {
    let state = app.state::<AppState>();
    let http = state.http.clone();
    let progress_arc = state.progress.clone();
    let cancel = state.cancel.clone();
    let pause = state.pause.clone();
    let app_for_events = app.clone();

    // Settings are re-read on every execution, including scheduled runs.
    let config = Config::load(&state.config_path).map_err(|e| e.to_string())?;
    config.validate().map_err(|e| e.to_string())?;

    let tokens = ensure_fresh_token(&http, &config).await?;
    let drive = drive_client_with_refresh(&http, &config, tokens.access_token.clone());

    let state_path = StateStore::default_path();
    let mut store = StateStore::load(&state_path).map_err(|e| e.to_string())?;

    let progress_cb: Box<dyn Fn(ProgressEvent) + Send + Sync> = Box::new(move |event| {
        if let Ok(mut p) = progress_arc.lock() {
            *p = event.clone();
        }
        let _ = app_for_events.emit("backup-progress", event);
    });

    let request = backup::RunRequest {
        drive: &drive,
        config: &config,
        state: &mut store,
        cancel,
        pause,
        progress: progress_cb,
        lock_path: Config::data_dir().join("run.lock"),
    };

    let report = match backup::run_pass(request).await {
        Ok(r) => r,
        Err(e) => {
            let now = chrono::Local::now().to_rfc3339();
            let entry = HistoryEntry {
                started_at: now.clone(),
                finished_at: now,
                files: 0,
                bytes: 0,
                status: "Error".into(),
                message: e.clone(),
            };
            let st = app.state::<AppState>();
            push_history(&st, entry);
            if let Ok(mut p) = st.progress.lock() {
                p.status = "Error".into();
                p.message = e.clone();
            }
            let _ = app.emit("backup-error", e.clone());
            return Err(e);
        }
    };

    let entry = HistoryEntry::from(&report);
    push_history(&state, entry.clone());
    Ok(entry)
}

#[tauri::command]
async fn start_backup(app: AppHandle) -> Result<(), String> {
    let state = app.state::<AppState>();
    if state.running.swap(true, Ordering::SeqCst) {
        return Err("a backup is already running".into());
    }
    state.cancel.store(false, Ordering::SeqCst);
    state.pause.store(false, Ordering::SeqCst);
    let app2 = app.clone();
    let handle = state.runtime.spawn(async move {
        let result = run_backup(app2.clone()).await;
        let st = app2.state::<AppState>();
        st.running.store(false, Ordering::SeqCst);
        st.pause.store(false, Ordering::SeqCst);
        if let Err(e) = &result {
            let _ = app2.emit("backup-error", e.clone());
        }
        let status = result
            .map(|e| e.status)
            .unwrap_or_else(|e| format!("Error: {e}"));
        let _ = app2.emit("backup-finished", status);
    });
    // Detach: the UI keeps updating through events.
    std::mem::drop(handle);
    Ok(())
}

#[tauri::command]
fn cancel_backup(state: State<'_, AppState>) -> Result<(), String> {
    state.cancel.store(true, Ordering::SeqCst);
    state.pause.store(false, Ordering::SeqCst);
    Ok(())
}

#[tauri::command]
fn pause_backup(state: State<'_, AppState>) -> Result<(), String> {
    state.pause.store(true, Ordering::SeqCst);
    Ok(())
}

#[tauri::command]
fn resume_backup(state: State<'_, AppState>) -> Result<(), String> {
    state.pause.store(false, Ordering::SeqCst);
    Ok(())
}

#[tauri::command]
fn get_progress(state: State<'_, AppState>) -> Result<ProgressEvent, String> {
    state
        .progress
        .lock()
        .map(|p| p.clone())
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn get_history(state: State<'_, AppState>) -> Result<Vec<HistoryEntry>, String> {
    state
        .history
        .lock()
        .map(|h| h.clone())
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn open_backup_folder(state: State<'_, AppState>) -> Result<(), String> {
    // Open the *local* destination folder in the OS file manager.
    let config = Config::load(&state.config_path).map_err(|e| e.to_string())?;
    let path = config.backup.destination_dir;
    if !path.exists() {
        return Err(format!(
            "the backup folder {} does not exist yet",
            path.display()
        ));
    }
    let url = path
        .to_str()
        .ok_or_else(|| format!("folder path {} is not valid UTF-8", path.display()))?;
    // A local folder is opened in the file manager via the same detached,
    // non-blocking launcher chain (no URL handler is invoked).
    gdrive_core::browser::open_path(url)
        .map(|_| ())
        .map_err(|e| format!("cannot open {}: {e}", path.display()))
}

/// Hosts the help links in the UI are allowed to point at.
///
/// The webview cannot open `https://` links itself, so the UI asks the
/// backend to launch the system browser. Only these hosts are accepted —
/// a link in the UI must never be able to send the user somewhere else.
const HELP_HOSTS: [&str; 4] = [
    "support.google.com",
    "console.cloud.google.com",
    "console.developers.google.com",
    "developers.google.com",
];

/// Open a help link in the user's default browser.
#[tauri::command]
fn open_help_link(url: String) -> Result<(), String> {
    let url = url.trim();
    let rest = url
        .strip_prefix("https://")
        .ok_or_else(|| format!("refusing to open '{url}': only https URLs are allowed"))?;
    let host = rest.split('/').next().unwrap_or("");
    // Strip a port and a trailing dot from the authority.
    let host = host.split(':').next().unwrap_or("").trim_end_matches('.');
    if !HELP_HOSTS.contains(&host) {
        return Err(format!("refusing to open '{url}': host is not allowed"));
    }
    gdrive_core::browser::open_url(url)
        .map(|_| ())
        .map_err(|e| format!("cannot open the browser: {e}"))
}

#[tauri::command]
fn open_source_in_drive(state: State<'_, AppState>) -> Result<(), String> {
    // Read-only navigation in the user's browser: the Drive source folder.
    let config = Config::load(&state.config_path).map_err(|e| e.to_string())?;
    let url = if config.backup.source_mode == gdrive_core::config::SourceMode::Folder
        && !config.backup.source_folder_id.trim().is_empty()
    {
        format!(
            "https://drive.google.com/drive/folders/{}",
            config.backup.source_folder_id.trim()
        )
    } else {
        "https://drive.google.com/drive/my-drive".to_string()
    };
    gdrive_core::browser::open_url(&url)
        .map(|_| ())
        .map_err(|e| format!("cannot open the browser: {e}"))
}

// --------------------------------------------------------------------- update

fn updater_for(app: &AppHandle) -> Updater {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|p| p.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."));
    let mut updater = Updater::locate(REPO, env!("CARGO_PKG_VERSION"), &exe_dir);
    if let Ok(resource_dir) = app.path().resource_dir() {
        updater = updater.with_extra_dir(resource_dir);
    }
    updater
}

#[tauri::command]
async fn check_updates(app: AppHandle) -> Result<updater::UpdateStatus, String> {
    let updater = updater_for(&app);
    let result = tokio::task::spawn_blocking(move || updater.check())
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;
    let _ = app.emit("update-checked", result.clone());
    Ok(result)
}

#[tauri::command]
async fn apply_update(app: AppHandle) -> Result<updater::UpdateStatus, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let exe_dir = exe.parent().map(|p| p.to_path_buf()).unwrap_or_default();
    let updater = updater_for(&app);
    let result = tokio::task::spawn_blocking(move || updater.apply(&exe_dir, Some(&exe)))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;
    let _ = app.emit("update-applied", result.clone());

    // The update helper runs detached and waits for this process to exit
    // before it replaces the binary — a running executable cannot be
    // overwritten on Windows. Exiting here is what releases the file lock;
    // the helper then installs the new version and starts the application
    // again.
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(600));
        app.exit(0);
    });

    Ok(result)
}

/// Outcome of the last update attempt, read from the helper's status file.
///
/// The apply flow is detached: the application exits before the download
/// finishes, so the result is only known on the next start.
#[tauri::command]
fn last_update_status() -> Option<updater::UpdateStatus> {
    updater::last_update_status()
}

// ------------------------------------------------------------------- scheduler

fn spawn_scheduler(app: AppHandle) {
    std::thread::spawn(move || loop {
        std::thread::sleep(Duration::from_secs(60));
        let state = app.state::<AppState>();
        if state.running.load(Ordering::SeqCst) {
            continue;
        }
        let config = match Config::load(&state.config_path) {
            Ok(c) => c,
            Err(_) => continue,
        };
        let next = match scheduler::next_run(&config.schedule, chrono::Local::now()) {
            Some(n) => n,
            None => continue,
        };
        // Run when we are within one scheduler tick of the planned time.
        if next.in_seconds(chrono::Local::now()).abs() <= 60 {
            state.cancel.store(false, Ordering::SeqCst);
            state.pause.store(false, Ordering::SeqCst);
            state.running.store(true, Ordering::SeqCst);
            let app2 = app.clone();
            let handle = state.runtime.spawn(async move {
                let _ = run_backup(app2.clone()).await;
                let st = app2.state::<AppState>();
                st.running.store(false, Ordering::SeqCst);
            });
            std::mem::drop(handle);
        }
    });
}

// ------------------------------------------------------------------ headless

/// Head-less execution: `gdrive-backup run --once`.
///
/// Uses the very same core code path as the GUI (config is read from disk again),
/// so this can be called from a systemd timer, launchd agent or Task Scheduler.
pub fn run_headless() -> i32 {
    let config_path = Config::default_path();
    let config = match Config::load(&config_path) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("cannot read {}: {e}", config_path.display());
            return 2;
        }
    };
    if let Err(e) = config.validate() {
        eprintln!("invalid configuration: {e}");
        return 2;
    }

    let http = match reqwest::Client::builder()
        .timeout(Duration::from_secs(300))
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            eprintln!("cannot build the HTTP client: {e}");
            return 2;
        }
    };

    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(r) => r,
        Err(e) => {
            eprintln!("cannot start the async runtime: {e}");
            return 2;
        }
    };

    runtime.block_on(async move {
        let tokens = match ensure_fresh_token(&http, &config).await {
            Ok(t) => t,
            Err(e) => {
                eprintln!("{e}");
                return 3;
            }
        };
        let drive = drive_client_with_refresh(&http, &config, tokens.access_token.clone());
        let state_path = StateStore::default_path();
        let mut store = match StateStore::load(&state_path) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("cannot read the backup state: {e}");
                return 4;
            }
        };

        let cancel = Arc::new(AtomicBool::new(false));
        let pause = Arc::new(AtomicBool::new(false));
        let progress: Box<dyn Fn(ProgressEvent) + Send + Sync> = Box::new(|event| {
            println!(
                "[{}] {}/{} files — {}/{} bytes — {}",
                event.status,
                event.files_done,
                event.files_total,
                event.bytes_done,
                event.bytes_total,
                if event.message.is_empty() {
                    event.current_file
                } else {
                    event.message
                }
            );
        });

        let request = backup::RunRequest {
            drive: &drive,
            config: &config,
            state: &mut store,
            cancel,
            pause,
            progress,
            lock_path: Config::data_dir().join("run.lock"),
        };

        match backup::run_pass(request).await {
            Ok(report) => {
                println!(
                    "{}: {} file(s) downloaded, {} unchanged, {} no longer on Drive (local copies kept)",
                    report.status,
                    report.files_downloaded,
                    report.files_unchanged,
                    report.files_gone_from_drive
                );
                if !report.errors.is_empty() {
                    for e in &report.errors {
                        eprintln!("error: {e}");
                    }
                    return 1;
                }
                0
            }
            Err(e) => {
                eprintln!("backup failed: {e}");
                1
            }
        }
    })
}

/// Entry point used by `main.rs` when a window is wanted.
pub fn run() {
    let state = AppState::new();
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .manage(state)
        .invoke_handler(tauri::generate_handler![
            get_config,
            app_version,
            save_config,
            validate_destination,
            pick_folder,
            set_client_secret,
            schedule_description,
            next_run_info,
            auth_status,
            sign_in,
            sign_out,
            start_backup,
            cancel_backup,
            pause_backup,
            resume_backup,
            get_progress,
            get_history,
            open_backup_folder,
            open_source_in_drive,
            open_help_link,
            check_updates,
            apply_update,
            last_update_status,
        ])
        .setup(|app| {
            let handle = app.handle().clone();
            let state = app.state::<AppState>();
            // Run-on-start (optional, only when the schedule is enabled).
            if let Ok(config) = Config::load(&state.config_path) {
                if scheduler::should_run_on_start(&config.schedule, chrono::Local::now()) {
                    let app2 = handle.clone();
                    // Mark the job as running and spawn it from the app state,
                    // so the async block never borrows `app2`.
                    let st = app.state::<AppState>();
                    st.running.store(true, Ordering::SeqCst);
                    let handle = st.runtime.spawn(async move {
                        let _ = run_backup(app2.clone()).await;
                        let st = app2.state::<AppState>();
                        st.running.store(false, Ordering::SeqCst);
                    });
                    std::mem::drop(handle);
                }
            }
            spawn_scheduler(handle);
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("error while running the gDrive-Backup application");
}
