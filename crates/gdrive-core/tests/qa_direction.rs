//! QA suite for the Drive → local direction.
//!
//! These tests probe behaviours that are easy to get wrong when the direction of
//! the backup is reversed:
//!
//! * a local file that the app does not own must never be overwritten silently,
//! * a conflict download must not turn into an endless re-download loop,
//! * items in "Shared with me" are included only on request,
//! * Drive shortcuts are followed only on request,
//! * a configuration file written by the previous (local → Drive) version still
//!   loads without error.

mod common;

use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use common::{MockDrive, MockItem};
use gdrive_core::backup::{run_pass, RunRequest};
use gdrive_core::config::{BackupConfig, Config, ScheduleConfig, SourceMode};
use gdrive_core::drive::DriveClient;
use gdrive_core::state::StateStore;

fn config_for(destination: &Path) -> Config {
    Config {
        google: Default::default(),
        backup: BackupConfig {
            source_mode: SourceMode::MyDrive,
            destination_dir: destination.to_path_buf(),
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
) -> gdrive_core::backup::RunReport {
    let request = RunRequest {
        drive: client,
        config,
        state,
        cancel: Arc::new(AtomicBool::new(false)),
        pause: Arc::new(AtomicBool::new(false)),
        progress: Box::new(|_| {}),
        lock_path: lock_path.to_path_buf(),
    };
    run_pass(request).await.expect("backup run")
}

// ---------------------------------------------------------------------------
// QA-1: a local file the app does not own must not be overwritten
// ---------------------------------------------------------------------------

#[tokio::test]
async fn qa1_an_unknown_local_file_is_not_overwritten() {
    let dir = tempfile::tempdir().expect("tmpdir");
    let destination = dir.path().join("DriveBackup");
    std::fs::create_dir_all(&destination).expect("destination");
    // A file the user put there themselves, unrelated to the backup.
    std::fs::write(destination.join("notes.txt"), b"my own notes").expect("write");

    let mock = MockDrive::start(vec![
        MockItem::folder("root", "My Drive", "root"),
        MockItem::file("f-1", "notes.txt", "root", b"from drive"),
    ]);
    let client = DriveClient::new(reqwest::Client::new(), "test-token")
        .with_base_urls(&mock.api_base(), &mock.about_base());

    let config = config_for(&destination);
    let state_path = dir.path().join("state.json");
    let lock_path = dir.path().join("run.lock");
    let mut state = StateStore::load(&state_path).expect("state");
    let report = run_once(&client, &config, &mut state, &lock_path).await;

    assert_eq!(report.files_downloaded, 1);
    assert!(
        std::fs::read_to_string(destination.join("notes.txt"))
            .unwrap()
            .contains("my own notes"),
        "the user's own file must not be overwritten"
    );
    assert!(
        destination.join("notes.txt.from-drive").exists(),
        "the Drive copy must land next to it, expected files: {:?}",
        std::fs::read_dir(&destination)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
            .collect::<Vec<_>>()
    );
    assert_eq!(
        std::fs::read(destination.join("notes.txt.from-drive")).unwrap(),
        b"from drive"
    );
}

// ---------------------------------------------------------------------------
// QA-2: a conflict must not cause an endless re-download loop
// ---------------------------------------------------------------------------

#[tokio::test]
async fn qa2_a_conflict_does_not_re_download_on_every_run() {
    let dir = tempfile::tempdir().expect("tmpdir");
    let destination = dir.path().join("DriveBackup");
    std::fs::create_dir_all(&destination).expect("destination");
    std::fs::write(destination.join("notes.txt"), b"my own notes").expect("write");

    let mock = MockDrive::start(vec![
        MockItem::folder("root", "My Drive", "root"),
        MockItem::file("f-1", "notes.txt", "root", b"from drive"),
    ]);
    let client = DriveClient::new(reqwest::Client::new(), "test-token")
        .with_base_urls(&mock.api_base(), &mock.about_base());

    let config = config_for(&destination);
    let state_path = dir.path().join("state.json");
    let lock_path = dir.path().join("run.lock");

    let mut state = StateStore::load(&state_path).expect("state");
    let first = run_once(&client, &config, &mut state, &lock_path).await;
    assert_eq!(first.files_downloaded, 1);

    // Second run, nothing changed on Drive: the file must NOT be downloaded again.
    let mut state = StateStore::load(&state_path).expect("state");
    let second = run_once(&client, &config, &mut state, &lock_path).await;
    assert_eq!(
        second.files_downloaded, 0,
        "an unchanged Drive file must not be downloaded again"
    );
    assert_eq!(second.files_unchanged, 1);
}

// ---------------------------------------------------------------------------
// QA-3: "Shared with me" items are included only on request
// ---------------------------------------------------------------------------

#[tokio::test]
async fn qa3_shared_items_are_included_only_when_requested() {
    let dir = tempfile::tempdir().expect("tmpdir");

    let owned = MockItem::file("f-owned", "owned.txt", "root", b"owned");
    let shared = MockItem::shared_file("f-shared", "shared.txt", "shared-root", b"shared");

    let mock = MockDrive::start(vec![
        MockItem::folder("root", "My Drive", "root"),
        owned.clone(),
        shared.clone(),
    ]);
    let client = DriveClient::new(reqwest::Client::new(), "test-token")
        .with_base_urls(&mock.api_base(), &mock.about_base());

    // Default: shared items are excluded.
    let destination = dir.path().join("without-shared");
    let config = config_for(&destination);
    let state_path = dir.path().join("state-a.json");
    let lock_path = dir.path().join("run-a.lock");
    let mut state = StateStore::load(&state_path).expect("state");
    let report = run_once(&client, &config, &mut state, &lock_path).await;
    assert_eq!(report.files_downloaded, 1);
    assert!(destination.join("owned.txt").exists());
    assert!(
        !destination.join("shared.txt").exists(),
        "a shared item must not be downloaded by default"
    );

    // Explicitly enabled: the shared item is included.
    let destination = dir.path().join("with-shared");
    let mut config = config_for(&destination);
    config.backup.include_shared_with_me = true;
    let state_path = dir.path().join("state-b.json");
    let lock_path = dir.path().join("run-b.lock");
    let mut state = StateStore::load(&state_path).expect("state");
    let report = run_once(&client, &config, &mut state, &lock_path).await;
    assert_eq!(
        report.files_downloaded, 2,
        "the shared item must be downloaded when it is enabled"
    );
    assert!(destination.join("shared.txt").exists());
}

// ---------------------------------------------------------------------------
// QA-4: Drive shortcuts are followed only on request
// ---------------------------------------------------------------------------

#[tokio::test]
async fn qa4_shortcuts_are_followed_only_when_requested() {
    let dir = tempfile::tempdir().expect("tmpdir");

    let mock = MockDrive::start(vec![
        MockItem::folder("root", "My Drive", "root"),
        MockItem::file("f-target", "target.txt", "root", b"target content"),
        MockItem::shortcut("f-link", "link.txt", "root", "f-target"),
    ]);
    let client = DriveClient::new(reqwest::Client::new(), "test-token")
        .with_base_urls(&mock.api_base(), &mock.about_base());

    // Default: the shortcut is skipped.
    let destination = dir.path().join("without-shortcut");
    let config = config_for(&destination);
    let state_path = dir.path().join("state-a.json");
    let lock_path = dir.path().join("run-a.lock");
    let mut state = StateStore::load(&state_path).expect("state");
    let report = run_once(&client, &config, &mut state, &lock_path).await;
    assert_eq!(report.files_downloaded, 1);
    assert!(destination.join("target.txt").exists());
    assert!(!destination.join("link.txt").exists());

    // Enabled: the shortcut's target is downloaded under the shortcut's name.
    let destination = dir.path().join("with-shortcut");
    let mut config = config_for(&destination);
    config.backup.follow_shortcuts = true;
    let state_path = dir.path().join("state-b.json");
    let lock_path = dir.path().join("run-b.lock");
    let mut state = StateStore::load(&state_path).expect("state");
    let report = run_once(&client, &config, &mut state, &lock_path).await;
    assert_eq!(report.files_downloaded, 2);
    assert_eq!(
        std::fs::read(destination.join("link.txt")).unwrap(),
        b"target content",
        "the shortcut must resolve to the target's content"
    );
}

// ---------------------------------------------------------------------------
// QA-5: an old configuration file still loads
// ---------------------------------------------------------------------------

#[test]
fn qa5_a_configuration_from_the_previous_direction_still_loads() {
    let dir = tempfile::tempdir().expect("tmpdir");
    let path = dir.path().join("config.toml");
    // The old (local → Drive) format: local sources and a Drive destination path.
    std::fs::write(
        &path,
        r#"
[google]
client_id = "abc.apps.googleusercontent.com"

[backup]
sources = ["/home/user/Documents"]
destination_folder_path = "/gDrive-Backup/laptop"
include_all = true
upload_concurrency = 4

[schedule]
enabled = true
frequency = "daily"
at = "02:00"
"#,
    )
    .expect("write config");

    let cfg = Config::load(&path).expect("old config must still load");
    assert_eq!(cfg.google.client_id, "abc.apps.googleusercontent.com");
    assert_eq!(cfg.schedule.frequency, gdrive_core::Frequency::Daily);
    // The new fields fall back to their defaults.
    assert_eq!(cfg.backup.source_mode, SourceMode::MyDrive);
    assert!(!cfg.backup.destination_dir.as_os_str().is_empty());
}
