//! End-to-end test of a complete incremental backup run against a mock Drive.
//!
//! Three runs are performed:
//!
//! 1. the first run **downloads** every file from Drive into the local folder,
//! 2. the second run downloads nothing (the state was saved),
//! 3. after changing one file on Drive, only that file is downloaded again.
//!
//! The mock server refuses every non-`GET` request, so a passing test also proves
//! that the backup never writes to Google Drive.

mod common;

use std::path::Path;
use std::sync::atomic::AtomicBool;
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

/// Perform one complete backup pass against the mock Drive.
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

#[tokio::test]
async fn incremental_runs_download_only_new_and_changed_files() {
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

    // --- run 1: everything is new --------------------------------------------
    let mut state = StateStore::load(&state_path).expect("load state");
    let report = run_once(&client, &config, &mut state, &lock_path)
        .await
        .expect("first run");
    assert_eq!(report.files_downloaded, 2, "both files must be downloaded");
    assert_eq!(report.errors, Vec::<String>::new(), "no errors expected");
    assert_eq!(state.len(), 2);
    assert!(state_path.exists(), "state.json must be persisted");
    assert_eq!(
        std::fs::read(destination.join("a.txt")).unwrap(),
        b"alpha",
        "the file must land in the local destination folder"
    );
    assert_eq!(std::fs::read(destination.join("b.txt")).unwrap(), b"bravo");

    // --- run 2: nothing changed ----------------------------------------------
    let mut state = StateStore::load(&state_path).expect("reload state");
    let report = run_once(&client, &config, &mut state, &lock_path)
        .await
        .expect("second run");
    assert_eq!(
        report.files_downloaded, 0,
        "no file may be downloaded again"
    );
    assert_eq!(report.files_unchanged, 2);

    // --- run 3: one file changed on Drive ------------------------------------
    mock.set_content("f-a", b"alpha, but longer now");
    let mut state = StateStore::load(&state_path).expect("reload state");
    let report = run_once(&client, &config, &mut state, &lock_path)
        .await
        .expect("third run");
    assert_eq!(
        report.files_downloaded, 1,
        "only the changed file is downloaded again"
    );
    assert_eq!(report.files_unchanged, 1);
    assert_eq!(
        std::fs::read(destination.join("a.txt")).unwrap(),
        b"alpha, but longer now"
    );

    // --- the client never performs a write request ---------------------------
    let requests = mock.captured();
    assert!(requests.len() > 4, "the mock did not see enough traffic");
    for request in &requests {
        assert_eq!(
            request.method, "GET",
            "unexpected HTTP method: {} {}",
            request.method, request.path
        );
        assert!(
            !request.path.contains("trash") && !request.path.contains("delete"),
            "destructive endpoint: {}",
            request.path
        );
        assert!(
            !request.path.contains("upload"),
            "upload endpoint: {}",
            request.path
        );
    }
}

#[tokio::test]
async fn a_file_removed_on_drive_keeps_its_local_copy() {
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

    let mut state = StateStore::load(&state_path).expect("load state");
    let report = run_once(&client, &config, &mut state, &lock_path)
        .await
        .expect("first run");
    assert_eq!(report.files_downloaded, 2);

    // The file disappears from Drive.
    mock.remove_item("f-b");

    let mut state = StateStore::load(&state_path).expect("reload state");
    let report = run_once(&client, &config, &mut state, &lock_path)
        .await
        .expect("second run");
    assert_eq!(report.files_gone_from_drive, 1);
    assert_eq!(report.files_downloaded, 0);
    assert!(
        destination.join("b.txt").exists(),
        "the local copy of a file deleted on Drive must be kept"
    );
}

#[tokio::test]
async fn workspace_documents_land_on_disk_as_opendocument_files() {
    let dir = tempfile::tempdir().expect("tmpdir");
    let destination = dir.path().join("DriveBackup");

    let mock = MockDrive::start(vec![
        MockItem::folder("root", "My Drive", "root"),
        MockItem::google_doc("g-doc", "Budget", "root"),
        MockItem::google_native(
            "g-sheet",
            "Figures",
            "root",
            "application/vnd.google-apps.spreadsheet",
        ),
        MockItem::google_native(
            "g-slides",
            "Deck",
            "root",
            "application/vnd.google-apps.presentation",
        ),
    ]);
    let client = DriveClient::new(reqwest::Client::new(), "test-token")
        .with_base_urls(&mock.api_base(), &mock.about_base());

    let config = test_config(&destination);
    let state_path = dir.path().join("state.json");
    let lock_path = dir.path().join("run.lock");

    let mut state = StateStore::load(&state_path).expect("load state");
    let report = run_once(&client, &config, &mut state, &lock_path)
        .await
        .expect("run");
    assert_eq!(
        report.files_downloaded, 3,
        "all three documents are exported"
    );
    assert_eq!(report.errors, Vec::<String>::new(), "no errors expected");

    // The files exist on disk under the OpenDocument extensions.
    for name in ["Budget.odt", "Figures.ods", "Deck.odp"] {
        assert!(
            destination.join(name).exists(),
            "{name} must exist in the destination folder"
        );
    }
    // No Microsoft Office file was produced.
    for name in ["Budget.docx", "Figures.xlsx", "Deck.pptx"] {
        assert!(
            !destination.join(name).exists(),
            "{name} must not be produced any more"
        );
    }
    // The exported bytes are the ones Drive returned.
    assert_eq!(
        std::fs::read(destination.join("Budget.odt")).unwrap(),
        b"fake exported document"
    );

    // The export request asked Drive for the OpenDocument mime type.
    let exports: Vec<_> = mock
        .captured()
        .into_iter()
        .filter(|r| r.path.ends_with("/export"))
        .collect();
    assert_eq!(exports.len(), 3, "three export requests expected");
    for request in &exports {
        assert!(
            request.query.contains("vnd.oasis.opendocument"),
            "export must ask for an OpenDocument type, got: {}",
            request.query
        );
        assert!(
            !request.query.contains("openxmlformats"),
            "no Microsoft Office type may be requested: {}",
            request.query
        );
    }

    // A second run must not export anything again.
    let mut state = StateStore::load(&state_path).expect("reload state");
    let report = run_once(&client, &config, &mut state, &lock_path)
        .await
        .expect("second run");
    assert_eq!(report.files_downloaded, 0, "nothing is exported twice");
}

#[tokio::test]
async fn a_single_folder_source_is_downloaded_with_its_structure() {
    let dir = tempfile::tempdir().expect("tmpdir");
    let destination = dir.path().join("DriveBackup");

    let mock = MockDrive::start(vec![
        MockItem::folder("root", "My Drive", "root"),
        MockItem::folder("src", "Photos", "root"),
        MockItem::file("f-1", "img.png", "src", b"png-bytes"),
        MockItem::file("f-other", "other.txt", "root", b"not in the source folder"),
    ]);
    let client = DriveClient::new(reqwest::Client::new(), "test-token")
        .with_base_urls(&mock.api_base(), &mock.about_base());

    let mut config = test_config(&destination);
    config.backup.source_mode = SourceMode::Folder;
    config.backup.source_folder_id = "src".into();
    config.backup.source_folder_name = "Photos".into();

    let state_path = dir.path().join("state.json");
    let lock_path = dir.path().join("run.lock");
    let mut state = StateStore::load(&state_path).expect("load state");
    let report = run_once(&client, &config, &mut state, &lock_path)
        .await
        .expect("run");

    assert_eq!(report.files_downloaded, 1);
    assert!(
        destination.join("img.png").exists(),
        "the file of the selected source folder must be downloaded"
    );
    assert!(
        !destination.join("other.txt").exists(),
        "a file outside the selected source folder must not be downloaded"
    );
}
