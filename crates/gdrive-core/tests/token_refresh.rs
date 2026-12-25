//! Regression tests for a token that expires *during* a run.
//!
//! An access token lives for about an hour, but a full backup of a large Drive
//! takes longer. These tests prove that
//!
//! * a run whose token expires midway refreshes it once and finishes,
//! * a run without a refresher still reports "sign in again" (a real logout is
//!   never papered over),
//! * unchanged files cause no media or export request at all, and
//! * an item whose metadata cannot be resolved does not lose its state entry —
//!   an incomplete enumeration must never look like a mass deletion on Drive.

mod common;

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

use common::{MockDrive, MockItem};
use gdrive_core::backup::{run_pass, RunReport, RunRequest};
use gdrive_core::config::{BackupConfig, Config, ScheduleConfig, SourceMode};
use gdrive_core::drive::DriveClient;
use gdrive_core::state::StateStore;

fn test_config(destination: &Path) -> Config {
    Config {
        google: Default::default(),
        backup: BackupConfig {
            source_mode: SourceMode::MyDrive,
            source_folder_id: String::new(),
            destination_dir: destination.to_path_buf(),
            max_file_size_mb: 10,
            download_concurrency: 1,
            ..Default::default()
        },
        schedule: ScheduleConfig::default(),
        app: Default::default(),
    }
}

async fn run_once(
    client: &DriveClient,
    config: &Config,
    state: &mut StateStore,
    lock_path: &Path,
) -> Result<RunReport, String> {
    let request = RunRequest {
        drive: client,
        config,
        state,
        cancel: Arc::new(AtomicBool::new(false)),
        pause: Arc::new(AtomicBool::new(false)),
        progress: Box::new(|_| {}),
        lock_path: lock_path.to_path_buf(),
    };
    run_pass(request).await
}

/// A refresher that hands out `fresh-token` and counts how often it ran.
fn counting_refresher() -> (Arc<AtomicUsize>, gdrive_core::drive::TokenRefresher) {
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = calls.clone();
    let refresher: gdrive_core::drive::TokenRefresher = Arc::new(move || {
        counter.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Ok("fresh-token".to_string()) })
    });
    (calls, refresher)
}

#[tokio::test]
async fn a_token_expiring_mid_run_is_refreshed_once_and_the_run_succeeds() {
    let dir = tempfile::tempdir().expect("tmpdir");
    let destination = dir.path().join("DriveBackup");

    let mock = MockDrive::start(vec![
        MockItem::folder("root", "My Drive", "root"),
        MockItem::file("f-a", "a.txt", "root", b"alpha"),
        MockItem::file("f-b", "b.txt", "root", b"bravo"),
        MockItem::file("f-c", "c.txt", "root", b"charlie"),
    ]);
    let (calls, refresher) = counting_refresher();
    let client = DriveClient::new(reqwest::Client::new(), "test-token")
        .with_base_urls(&mock.api_base(), &mock.about_base())
        .with_token_refresher(refresher);

    // "test-token" is good for two more requests (the root lookup and the
    // listing) and is expired by the time the first download starts.
    mock.expire_token_after("test-token", 2);

    let config = test_config(&destination);
    let state_path = dir.path().join("state.json");
    let lock_path = dir.path().join("run.lock");

    let mut state = StateStore::load(&state_path).expect("load state");
    let report = run_once(&client, &config, &mut state, &lock_path)
        .await
        .expect("the run must survive an expiring token");

    assert_eq!(
        report.errors,
        Vec::<String>::new(),
        "no item may fail because of the expired token"
    );
    assert_eq!(report.files_downloaded, 3, "every file is downloaded");
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "the token is refreshed once"
    );

    // The old token was really in use, and the fresh one took over.
    let requests = mock.captured();
    assert!(
        requests
            .iter()
            .any(|r| r.authorization == "Bearer test-token"),
        "the run must start with the original token"
    );
    assert!(
        requests
            .iter()
            .any(|r| r.authorization == "Bearer fresh-token"),
        "the run must continue with the refreshed token"
    );

    // Every file landed on disk — none was lost to the 401.
    for (name, content) in [
        ("a.txt", &b"alpha"[..]),
        ("b.txt", &b"bravo"[..]),
        ("c.txt", &b"charlie"[..]),
    ] {
        assert_eq!(
            std::fs::read(destination.join(name)).unwrap(),
            content,
            "{name} must be complete"
        );
    }
}

#[tokio::test]
async fn without_a_refresher_an_expired_token_still_fails_the_run() {
    let dir = tempfile::tempdir().expect("tmpdir");
    let destination = dir.path().join("DriveBackup");

    let mock = MockDrive::start(vec![
        MockItem::folder("root", "My Drive", "root"),
        MockItem::file("f-a", "a.txt", "root", b"alpha"),
    ]);
    // No refresher installed: the client has no way to obtain a fresh token,
    // so the 401 must surface as the usual "sign in again" error.
    let client = DriveClient::new(reqwest::Client::new(), "test-token")
        .with_base_urls(&mock.api_base(), &mock.about_base());

    // The listing (root lookup + files.list) still works; the token dies right
    // after it, while the files are being downloaded.
    mock.expire_token_after("test-token", 2);

    let config = test_config(&destination);
    let state_path = dir.path().join("state.json");
    let lock_path = dir.path().join("run.lock");

    let mut state = StateStore::load(&state_path).expect("load state");
    let report = run_once(&client, &config, &mut state, &lock_path)
        .await
        .expect("the run itself completes");

    assert!(
        !report.errors.is_empty(),
        "an expired token without a refresher must produce an error"
    );
    assert!(
        report
            .errors
            .iter()
            .any(|e| e.contains("authentication expired")),
        "the error must tell the user to sign in again: {:?}",
        report.errors
    );
}

#[tokio::test]
async fn a_refresher_that_fails_reports_sign_in_again() {
    let dir = tempfile::tempdir().expect("tmpdir");
    let destination = dir.path().join("DriveBackup");

    let mock = MockDrive::start(vec![
        MockItem::folder("root", "My Drive", "root"),
        MockItem::file("f-a", "a.txt", "root", b"alpha"),
    ]);
    // The refresh token itself is revoked: the refresher cannot help.
    let refresher: gdrive_core::drive::TokenRefresher =
        Arc::new(|| Box::pin(async { Err("revoked".to_string()) }));
    let client = DriveClient::new(reqwest::Client::new(), "test-token")
        .with_base_urls(&mock.api_base(), &mock.about_base())
        .with_token_refresher(refresher);

    // The listing still works; the token dies right after it.
    mock.expire_token_after("test-token", 2);

    let config = test_config(&destination);
    let state_path = dir.path().join("state.json");
    let lock_path = dir.path().join("run.lock");

    let mut state = StateStore::load(&state_path).expect("load state");
    let report = run_once(&client, &config, &mut state, &lock_path)
        .await
        .expect("the run itself completes");

    assert!(
        report
            .errors
            .iter()
            .any(|e| e.contains("authentication expired")),
        "a failed refresh must surface as 'sign in again': {:?}",
        report.errors
    );
}

#[tokio::test]
async fn unchanged_files_are_never_downloaded_again_at_request_level() {
    let dir = tempfile::tempdir().expect("tmpdir");
    let destination = dir.path().join("DriveBackup");

    let mock = MockDrive::start(vec![
        MockItem::folder("root", "My Drive", "root"),
        MockItem::file("f-a", "a.txt", "root", b"alpha"),
        MockItem::file("f-b", "b.txt", "root", b"bravo"),
        MockItem::google_doc("g-doc", "Budget", "root"),
    ]);
    let client = DriveClient::new(reqwest::Client::new(), "test-token")
        .with_base_urls(&mock.api_base(), &mock.about_base());

    let config = test_config(&destination);
    let state_path = dir.path().join("state.json");
    let lock_path = dir.path().join("run.lock");

    // --- run 1: everything is downloaded once -------------------------------
    let mut state = StateStore::load(&state_path).expect("load state");
    let report = run_once(&client, &config, &mut state, &lock_path)
        .await
        .expect("first run");
    assert_eq!(report.files_downloaded, 3);
    assert_eq!(report.errors, Vec::<String>::new());

    // --- run 2: nothing changed ---------------------------------------------
    mock.clear_captured();
    let mut state = StateStore::load(&state_path).expect("reload state");
    let report = run_once(&client, &config, &mut state, &lock_path)
        .await
        .expect("second run");
    assert_eq!(report.files_downloaded, 0);
    assert_eq!(report.files_unchanged, 3);

    // The counter above could be fooled (a download that reports 0 bytes, say);
    // the request log cannot: not a single media or export request may occur.
    let content_requests = mock.content_requests();
    assert!(
        content_requests.is_empty(),
        "unchanged files must not be fetched again: {:?}",
        content_requests
            .iter()
            .map(|r| (r.method.as_str(), r.path.as_str(), r.query.as_str()))
            .collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn an_unresolvable_item_does_not_purge_its_state_entry() {
    let dir = tempfile::tempdir().expect("tmpdir");
    let destination = dir.path().join("DriveBackup");

    // A folder source containing one shortcut to a file outside the source.
    let mock = MockDrive::start(vec![
        MockItem::folder("root", "My Drive", "root"),
        MockItem::folder("src", "Photos", "root"),
        MockItem::shortcut("s-b", "b.txt", "src", "f-target"),
        MockItem::file("f-target", "target.bin", "root", b"target-content"),
    ]);
    let client = DriveClient::new(reqwest::Client::new(), "test-token")
        .with_base_urls(&mock.api_base(), &mock.about_base());

    let mut config = test_config(&destination);
    config.backup.source_mode = SourceMode::Folder;
    config.backup.source_folder_id = "src".into();
    config.backup.source_folder_name = "Photos".into();
    config.backup.follow_shortcuts = true;

    let state_path = dir.path().join("state.json");
    let lock_path = dir.path().join("run.lock");

    // --- run 1: the shortcut's target is downloaded -------------------------
    let mut state = StateStore::load(&state_path).expect("load state");
    let report = run_once(&client, &config, &mut state, &lock_path)
        .await
        .expect("first run");
    assert_eq!(report.files_downloaded, 1);
    assert_eq!(
        std::fs::read(destination.join("b.txt")).unwrap(),
        b"target-content"
    );

    // --- run 2: Drive fails to resolve the shortcut's target ----------------
    // The listing still contains the shortcut; only the metadata read fails.
    // The item is *not* known to be gone, so its state entry must survive —
    // otherwise the next run would download the file again for no reason.
    mock.fail_metadata("f-target", 500);

    let mut state = StateStore::load(&state_path).expect("reload state");
    let report = run_once(&client, &config, &mut state, &lock_path)
        .await
        .expect("second run");

    assert_eq!(
        report.files_gone_from_drive, 0,
        "a failed metadata read is not a deletion on Drive"
    );
    assert!(state.get("s-b").is_some(), "the state entry must survive");
    assert_eq!(state.len(), 1, "nothing may be purged from the state");

    // --- run 3: the metadata read works again — still no re-download --------
    mock.clear_metadata_failure("f-target");
    let mut state = StateStore::load(&state_path).expect("reload state");
    let report = run_once(&client, &config, &mut state, &lock_path)
        .await
        .expect("third run");
    assert_eq!(
        report.files_downloaded, 0,
        "the file was never gone, so it must not be downloaded again"
    );
}

#[tokio::test]
async fn a_failed_root_lookup_aborts_the_run_instead_of_purging_the_state() {
    let dir = tempfile::tempdir().expect("tmpdir");
    let destination = dir.path().join("DriveBackup");

    let mock = MockDrive::start(vec![
        MockItem::folder("root", "My Drive", "root"),
        MockItem::file("f-a", "a.txt", "root", b"alpha"),
        MockItem::file("f-b", "b.txt", "root", b"bravo"),
    ]);
    let client = DriveClient::new(reqwest::Client::new(), "test-token")
        .with_base_urls(&mock.api_base(), &mock.about_base());

    let config = test_config(&destination);
    let state_path = dir.path().join("state.json");
    let lock_path = dir.path().join("run.lock");

    // --- run 1: both files are downloaded and recorded ---------------------
    let mut state = StateStore::load(&state_path).expect("load state");
    let report = run_once(&client, &config, &mut state, &lock_path)
        .await
        .expect("first run");
    assert_eq!(report.files_downloaded, 2);

    // --- run 2: the root folder cannot be read ------------------------------
    // Without the root id every relative path would change, which reads as
    // "everything is new" and re-downloads the whole Drive. The run must fail
    // instead, leaving the state and the local copies untouched.
    mock.clear_captured();
    mock.fail_metadata("root", 500);

    let mut state = StateStore::load(&state_path).expect("reload state");
    let result = run_once(&client, &config, &mut state, &lock_path).await;
    assert!(
        result.is_err(),
        "a run without a usable root folder must not continue"
    );
    let message = result.unwrap_err();
    assert!(
        message.contains("root"),
        "the error must name the cause: {message}"
    );

    // Nothing was downloaded and nothing was purged.
    assert!(
        mock.content_requests().is_empty(),
        "a failed listing must not download anything"
    );
    let state = StateStore::load(&state_path).expect("reload state");
    assert_eq!(state.len(), 2, "no state entry may be dropped");
    assert!(state.get("f-a").is_some(), "the state entry must survive");
    assert!(state.get("f-b").is_some(), "the state entry must survive");
    assert!(
        destination.join("a.txt").exists(),
        "the local copy must stay"
    );
    assert!(
        destination.join("b.txt").exists(),
        "the local copy must stay"
    );
}

/// Regression guard: the refresher must actually be installed on every path
/// that runs a backup.
///
/// The mid-run tests above exercise `DriveClient::with_token_refresher`, but a
/// client that supports refreshing is worthless if the application builds it
/// without a refresher — which is exactly the defect that produced thousands of
/// "authentication expired" errors. `CI` only compiles `gdrive-core`, so this
/// assertion is what keeps the two production call sites wired.
#[test]
fn every_backup_path_installs_a_token_refresher() {
    let source = include_str!("../../../src-tauri/src/lib.rs");
    // Drop comments: prose must not satisfy the guard.
    let code = source
        .lines()
        .filter(|line| !line.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n");

    let installed = code
        .matches("drive_client_with_refresh(&http, &config")
        .count();
    assert_eq!(
        installed, 2,
        "the GUI run and the head-less CLI must both build a refreshing client"
    );
    assert!(
        code.contains("with_token_refresher(refresher)"),
        "the helper must install the callback on the client"
    );
    // The bare constructor may only remain for the one-shot sign-in lookup.
    let bare = code
        .matches("DriveClient::new(http.clone(), tokens.access_token.clone())")
        .count();
    assert_eq!(
        bare, 1,
        "only the sign-in e-mail lookup may build a client without a refresher"
    );
}

/// The refresh POST stays out of the read-only Drive client.
#[test]
fn the_refresher_is_supplied_from_outside_the_drive_client() {
    let drive = include_str!("../src/drive.rs");
    let implementation = drive.split("#[cfg(test)]").next().unwrap_or(drive);
    let code = implementation
        .lines()
        .filter(|line| !line.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !code.contains("refresh_token("),
        "drive.rs must not perform the OAuth refresh itself"
    );
    assert!(
        code.contains("refresher().await"),
        "the callback installed by the caller is what gets invoked"
    );
}
