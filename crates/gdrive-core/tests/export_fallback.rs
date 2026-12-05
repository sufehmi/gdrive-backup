//! End-to-end tests of the export fallback of Google Workspace documents.
//!
//! Drive refuses some documents in the configured format — either because it
//! cannot convert them at all, or because they are too big for `files.export`.
//! The application then falls back to another format. Three things have to
//! hold:
//!
//! * the local name follows the format the copy was really written in,
//! * the refusal is **not paid again** on every following run,
//! * a state of an older release does not trigger a re-download of everything.

mod common;

use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use common::{MockDrive, MockItem};
use gdrive_core::backup::{run_pass, RunReport, RunRequest};
use gdrive_core::config::{BackupConfig, Config, ScheduleConfig, SourceMode};
use gdrive_core::drive::DriveClient;
use gdrive_core::state::StateStore;

/// The format the application is configured for.
const ODT: &str = "application/vnd.oasis.opendocument.text";
/// A second configured format — used to test a change of the configuration.
const DOCX: &str = "application/vnd.openxmlformats-officedocument.wordprocessingml.document";
/// The format Drive falls back to when the configured one is refused.
const PDF: &str = "application/pdf";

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

/// The mime types the export requests asked for, in the order they were made.
fn export_mimes(mock: &MockDrive) -> Vec<String> {
    mock.captured()
        .into_iter()
        .filter(|r| r.path.ends_with("/export"))
        .map(|r| {
            gdrive_core::auth::urldecode(
                r.query
                    .split('&')
                    .find_map(|p| p.strip_prefix("mimeType="))
                    .unwrap_or_default(),
            )
        })
        .collect()
}

/// The number of export requests the mock has seen.
fn export_count(mock: &MockDrive) -> usize {
    mock.captured()
        .iter()
        .filter(|r| r.path.ends_with("/export"))
        .count()
}

/// Write a state file of release 1.0.6: it knows the format the copy was
/// written in, but not the format that was configured — that field did not
/// exist yet.
fn write_legacy_state(path: &Path, local_sha256: &str, local_md5: &str) {
    let body = serde_json::json!({
        "entries": {
            "g-doc": {
                "drive_file_id": "g-doc",
                "rel_path": "Budget.odt",
                "size": 0,
                "modified_time": "2026-01-01T00:00:00.000Z",
                "drive_md5": null,
                "local_sha256": local_sha256,
                "local_md5": local_md5,
                "exported": true,
                "exported_mime": ODT,
                "downloaded_at": null
            }
        }
    });
    std::fs::write(path, serde_json::to_string_pretty(&body).unwrap()).expect("write state");
}

/// A state of an older release must not trigger a re-download of everything.
#[tokio::test]
async fn a_state_of_an_older_release_does_not_download_anything_again() {
    let dir = tempfile::tempdir().expect("tmpdir");
    let destination = dir.path().join("DriveBackup");
    std::fs::create_dir_all(&destination).expect("destination");

    // The copy of the previous run is still there.
    std::fs::write(destination.join("Budget.odt"), b"fake exported document").expect("copy");
    let (sha256, md5) =
        gdrive_core::diff::hash_file(&destination.join("Budget.odt")).expect("hash");

    let mock = MockDrive::start(vec![
        MockItem::folder("root", "My Drive", "root"),
        MockItem::google_doc("g-doc", "Budget", "root"),
    ]);
    let client = DriveClient::new(reqwest::Client::new(), "test-token")
        .with_base_urls(&mock.api_base(), &mock.about_base());

    let config = test_config(&destination);
    let state_path = dir.path().join("state.json");
    let lock_path = dir.path().join("run.lock");
    write_legacy_state(&state_path, &sha256, &md5);

    let mut state = StateStore::load(&state_path).expect("load state");
    let report = run_once(&client, &config, &mut state, &lock_path)
        .await
        .expect("run");
    assert_eq!(report.errors, Vec::<String>::new(), "no errors expected");
    assert_eq!(
        report.files_downloaded, 0,
        "a state of an older release must not re-download anything"
    );
    assert_eq!(report.files_unchanged, 1);
    assert_eq!(
        export_count(&mock),
        0,
        "the document must not be exported again either"
    );
    assert_eq!(
        std::fs::read(destination.join("Budget.odt")).unwrap(),
        b"fake exported document",
        "the local copy must not be touched"
    );
}

/// The format Drive really wrote is used for the local name, and the refusal
/// is not paid again on the next run.
#[tokio::test]
async fn a_refused_export_is_written_in_the_fallback_format_and_is_not_paid_again() {
    let dir = tempfile::tempdir().expect("tmpdir");
    let destination = dir.path().join("DriveBackup");

    // Drive refuses the configured format for this document.
    let mock = MockDrive::start(vec![
        MockItem::folder("root", "My Drive", "root"),
        MockItem::google_doc("g-doc", "Budget", "root").refusing_export(ODT, 400, "badRequest"),
    ]);
    let client = DriveClient::new(reqwest::Client::new(), "test-token")
        .with_base_urls(&mock.api_base(), &mock.about_base());

    let config = test_config(&destination);
    let state_path = dir.path().join("state.json");
    let lock_path = dir.path().join("run.lock");

    // --- run 1: the export is refused, the fallback is used ------------------
    let mut state = StateStore::load(&state_path).expect("load state");
    let report = run_once(&client, &config, &mut state, &lock_path)
        .await
        .expect("first run");
    assert_eq!(report.errors, Vec::<String>::new(), "no errors expected");
    assert_eq!(report.files_downloaded, 1);
    assert_eq!(
        export_mimes(&mock),
        vec![ODT.to_string(), PDF.to_string()],
        "the configured format is tried first, the fallback afterwards"
    );

    // The local name follows the format the copy was really written in.
    assert!(
        destination.join("Budget.pdf").exists(),
        "the copy must be named after the format it really has"
    );
    assert!(
        !destination.join("Budget.odt").exists(),
        "no copy may claim the refused format"
    );

    // The state tells the configured format and the real one apart.
    let state = StateStore::load(&state_path).expect("reload state");
    let entry = state.get("g-doc").expect("entry");
    assert_eq!(
        entry.export_requested_mime.as_deref(),
        Some(ODT),
        "the configured format must be remembered"
    );
    assert_eq!(
        entry.exported_mime.as_deref(),
        Some(PDF),
        "the format really written must be remembered"
    );
    assert_eq!(entry.rel_path, "Budget.pdf");

    // --- run 2: nothing changed on Drive -------------------------------------
    let exports_before = export_count(&mock);
    let mut state = StateStore::load(&state_path).expect("reload state");
    let report = run_once(&client, &config, &mut state, &lock_path)
        .await
        .expect("second run");
    assert_eq!(report.errors, Vec::<String>::new(), "no errors expected");
    assert_eq!(
        report.files_downloaded, 0,
        "an unchanged document must not be downloaded again"
    );
    assert_eq!(
        export_count(&mock),
        exports_before,
        "an unchanged document must not be exported again"
    );

    // --- run 3: the document changed on Drive --------------------------------
    // The fallback is asked for directly — the refusal is not paid a second
    // time.
    mock.set_content("g-doc", b"the document changed");
    let mut state = StateStore::load(&state_path).expect("reload state");
    let report = run_once(&client, &config, &mut state, &lock_path)
        .await
        .expect("third run");
    assert_eq!(report.errors, Vec::<String>::new(), "no errors expected");
    assert_eq!(
        report.files_downloaded, 1,
        "the changed document is downloaded"
    );
    assert_eq!(
        export_mimes(&mock).last().map(|s| s.as_str()),
        Some(PDF),
        "the fallback that worked must be asked for directly"
    );
    assert!(
        destination.join("Budget.pdf").exists(),
        "the name must not change when the format does not change"
    );
    assert_eq!(
        std::fs::read(destination.join("Budget.pdf")).unwrap(),
        b"the document changed"
    );
}

/// A change of the configured format re-exports the document in the new format.
#[tokio::test]
async fn a_changed_configured_format_exports_the_document_again() {
    let dir = tempfile::tempdir().expect("tmpdir");
    let destination = dir.path().join("DriveBackup");

    let mock = MockDrive::start(vec![
        MockItem::folder("root", "My Drive", "root"),
        MockItem::google_doc("g-doc", "Budget", "root").refusing_export(ODT, 400, "badRequest"),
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
    assert_eq!(report.files_downloaded, 1);
    assert!(destination.join("Budget.pdf").exists());

    // The user switches the configured format to Microsoft Office.
    let mut config = test_config(&destination);
    config.backup.export_docs_mime = DOCX.to_string();

    let mut state = StateStore::load(&state_path).expect("reload state");
    let report = run_once(&client, &config, &mut state, &lock_path)
        .await
        .expect("second run");
    assert_eq!(report.errors, Vec::<String>::new(), "no errors expected");
    assert_eq!(
        report.files_downloaded, 1,
        "a changed configured format must export the document again"
    );
    assert_eq!(
        export_mimes(&mock).last().map(|s| s.as_str()),
        Some(DOCX),
        "the new configured format must be asked for"
    );
    assert!(
        destination.join("Budget.docx").exists(),
        "the copy must carry the new format"
    );
    assert!(
        !destination.join("Budget.pdf").exists(),
        "the copy of the old format must not be left behind"
    );

    let state = StateStore::load(&state_path).expect("reload state");
    let entry = state.get("g-doc").expect("entry");
    assert_eq!(entry.export_requested_mime.as_deref(), Some(DOCX));
    assert_eq!(entry.exported_mime.as_deref(), Some(DOCX));
}

/// A document that is too big for `files.export` keeps its configured format:
/// the export link of the document serves it without the size limit.
#[tokio::test]
async fn a_document_that_is_too_big_keeps_its_configured_format() {
    let dir = tempfile::tempdir().expect("tmpdir");
    let destination = dir.path().join("DriveBackup");

    let mock = MockDrive::start(vec![
        MockItem::folder("root", "My Drive", "root"),
        MockItem::google_doc("g-doc", "Budget", "root")
            .refusing_export(ODT, 403, "exportSizeLimitExceeded")
            .offering_export_link(ODT),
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
    assert_eq!(report.errors, Vec::<String>::new(), "no errors expected");
    assert_eq!(report.files_downloaded, 1);
    assert!(
        destination.join("Budget.odt").exists(),
        "the configured format must be kept"
    );
    assert!(
        mock.captured()
            .iter()
            .any(|r| r.path.contains("export-link")),
        "the export link of the document must be used"
    );

    let state = StateStore::load(&state_path).expect("reload state");
    let entry = state.get("g-doc").expect("entry");
    assert_eq!(entry.export_requested_mime.as_deref(), Some(ODT));
    assert_eq!(entry.exported_mime.as_deref(), Some(ODT));
}
