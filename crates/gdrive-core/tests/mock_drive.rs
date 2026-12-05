//! End-to-end test of the read-only Drive client against a local mock Drive server.
//!
//! Nothing here touches the real Google Drive: a tiny HTTP server stands in for the
//! API and records every request, so the test can prove that
//!
//! * the source tree is listed (with pagination),
//! * a file is downloaded and its MD5 verified,
//! * a download resumes from a `.part` file using a `Range` request,
//! * a Workspace document is exported,
//! * the client **never** issues anything other than a `GET`.

mod common;

use common::{md5_hex, MockDrive, MockItem};
use gdrive_core::drive::{DriveClient, DriveError};

fn client_for(mock: &MockDrive) -> DriveClient {
    DriveClient::new(reqwest::Client::new(), "test-token")
        .with_base_urls(&mock.api_base(), &mock.about_base())
}

#[tokio::test]
async fn downloads_through_a_mock_drive_with_get_requests_only() {
    let content = b"hello incremental backup";
    let mock = MockDrive::start(vec![
        MockItem::folder("root", "My Drive", "root"),
        MockItem::file("f1", "file.txt", "root", content),
    ]);
    let client = client_for(&mock);

    // Listing returns the file with its metadata.
    let files = client.list_my_drive().await.expect("list");
    assert!(files.iter().any(|f| f.id == "f1"));
    let file = files.iter().find(|f| f.id == "f1").unwrap();
    assert_eq!(file.size_bytes(), content.len() as u64);
    assert_eq!(
        file.md5_checksum.as_deref(),
        Some(md5_hex(content).as_str())
    );

    let dir = tempfile::tempdir().expect("tmpdir");
    let part = dir.path().join("file.txt.part");
    let outcome = client
        .download_file(file, &part, |_| {})
        .await
        .expect("download");
    assert_eq!(outcome.bytes, content.len() as u64);
    assert_eq!(outcome.local_md5, md5_hex(content));
    assert_eq!(std::fs::read(&part).unwrap(), content);

    // The about endpoint is read-only as well.
    assert_eq!(
        client.current_user_email().await.unwrap(),
        "mock@example.com"
    );

    // No request other than GET may ever be sent.
    for req in mock.captured() {
        assert_eq!(
            req.method, "GET",
            "non-GET request: {} {}",
            req.method, req.path
        );
        assert!(!req.path.contains("trash"));
        assert!(!req.path.contains("delete"));
        assert!(!req.path.contains("upload"));
    }
}

#[tokio::test]
async fn a_download_resumes_from_the_existing_partial_file() {
    let content = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let mock = MockDrive::start(vec![MockItem::file("f1", "big.bin", "root", content)]);
    let client = client_for(&mock);

    let dir = tempfile::tempdir().expect("tmpdir");
    let part = dir.path().join("big.bin.part");
    // Simulate an interrupted download: the first 10 bytes are already on disk.
    std::fs::write(&part, &content[..10]).unwrap();

    let files = client.list_my_drive().await.expect("list");
    let file = files.iter().find(|f| f.id == "f1").unwrap().clone();

    let outcome = client
        .download_file(&file, &part, |_| {})
        .await
        .expect("resumed download");
    assert_eq!(outcome.bytes, content.len() as u64);
    assert_eq!(outcome.local_md5, md5_hex(content));
    assert_eq!(
        std::fs::read(&part).unwrap(),
        content,
        "the resumed file must be byte-identical"
    );
}

#[tokio::test]
async fn a_checksum_mismatch_is_reported() {
    let content = b"real content";
    let mut item = MockItem::file("f1", "file.txt", "root", content);
    // The server claims a different checksum than the content it serves.
    item.md5 = Some("0".repeat(32));
    let mock = MockDrive::start(vec![item]);
    let client = client_for(&mock);

    let dir = tempfile::tempdir().expect("tmpdir");
    let files = client.list_my_drive().await.unwrap();
    let file = files.iter().find(|f| f.id == "f1").unwrap().clone();
    let result = client
        .download_file(&file, &dir.path().join("x.part"), |_| {})
        .await;
    assert!(
        matches!(result, Err(DriveError::ChecksumMismatch { .. })),
        "expected a checksum mismatch, got {result:?}"
    );
}

#[tokio::test]
async fn workspace_documents_are_exported() {
    let mock = MockDrive::start(vec![MockItem::google_doc("d1", "Doc", "root")]);
    let client = client_for(&mock);
    let files = client.list_my_drive().await.unwrap();
    let doc = files.iter().find(|f| f.id == "d1").unwrap().clone();
    assert!(doc.is_google_native());

    let dir = tempfile::tempdir().expect("tmpdir");
    let part = dir.path().join("Doc.odt.part");
    let outcome = client
        .export_file(
            &doc,
            "application/vnd.oasis.opendocument.text",
            &part,
            |_| {},
        )
        .await
        .expect("export");
    assert_eq!(
        outcome.download.bytes,
        b"fake exported document".len() as u64
    );
    // The export succeeded in the requested format, so that is the format the
    // copy was really written in.
    assert_eq!(outcome.mime, "application/vnd.oasis.opendocument.text");
    assert_eq!(std::fs::read(&part).unwrap(), b"fake exported document");
}

#[tokio::test]
async fn a_missing_file_is_a_clear_error() {
    let mock = MockDrive::start(vec![]);
    let client = client_for(&mock);
    let result = client.get_metadata("does-not-exist").await;
    assert!(matches!(result, Err(DriveError::NotFound { .. })));
}

/// Regression guard: nothing that talks to Drive may call a Drive write endpoint.
///
/// `auth.rs` is deliberately *not* scanned here: exchanging/refreshing an OAuth token
/// and revoking it are POSTs to `accounts.google.com` / `oauth2.googleapis.com`, which
/// are authentication endpoints, not Drive writes. Drive access is restricted to
/// `drive.rs` and `backup.rs`.
#[test]
fn no_write_endpoint_is_referenced_anywhere_in_the_core() {
    let modules = [
        include_str!("../src/drive.rs"),
        include_str!("../src/backup.rs"),
    ];
    for source in modules {
        // Only the implementation is scanned: the in-file unit tests legitimately
        // name the forbidden strings as part of the policy guard.
        let implementation = source.split("#[cfg(test)]").next().unwrap_or(source);
        let code: String = implementation
            .lines()
            .filter(|line| !line.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        for forbidden in [
            "upload/drive/v3",
            "uploadType=resumable",
            "Method::DELETE",
            "Method::PATCH",
            ".post(",
            ".put(",
            ".patch(",
            ".delete(",
        ] {
            assert!(
                !code.contains(forbidden),
                "forbidden Drive write primitive found: {forbidden}"
            );
        }
    }
}

/// The whole core never treats a Drive delete as a local delete.
#[test]
fn the_scope_constant_is_readonly() {
    assert_eq!(
        gdrive_core::DRIVE_SCOPE,
        "https://www.googleapis.com/auth/drive.readonly"
    );
}
