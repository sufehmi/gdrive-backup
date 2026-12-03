//! Google Drive client — **strictly read-only**.
//!
//! # Access policy (enforced by construction)
//!
//! * OAuth scope is `drive.readonly` only, so the API itself refuses every write.
//! * This client issues **only** HTTP `GET` requests:
//!   - `files.list`  — enumerate the source tree and its metadata,
//!   - `files.get`   — metadata of a single item,
//!   - `files.get?alt=media` — download the bytes of a binary file,
//!   - `files.export` — export a Google Workspace document.
//! * There is **no** create / update / delete / copy / trash / permission method here,
//!   and no `POST`, `PUT`, `PATCH` or `DELETE` request. A regression test scans this
//!   file to keep it that way.
//! * Downloads are written to a `.part` file and renamed only after the MD5 matches,
//!   so a half-downloaded file is never mistaken for a finished backup.

use std::path::Path;

use md5::Digest as _;
use serde::Deserialize;
use thiserror::Error;

use crate::auth::now_unix;
use crate::drive_endpoints;

/// Fields requested for every listed item.
///
/// `sharedWithMeTime` is only present on items other people shared with the user,
/// which is how the `include_shared_with_me` setting is implemented.
const LIST_FIELDS: &str = "nextPageToken,files(id,name,mimeType,md5Checksum,size,modifiedTime,parents,trashed,shortcutDetails,sharedWithMeTime)";
/// Fields requested for a single item.
const ITEM_FIELDS: &str =
    "id,name,mimeType,md5Checksum,size,modifiedTime,parents,trashed,shortcutDetails,sharedWithMeTime";
/// Buffer used while streaming a download to disk.
const COPY_BUFFER: usize = 256 * 1024;

#[derive(Debug, Error)]
pub enum DriveError {
    #[error("network error: {0}")]
    Network(#[from] reqwest::Error),
    #[error("drive API error {status}: {body}")]
    Api { status: u16, body: String },
    #[error("authentication expired — sign in again ({body})")]
    NeedsReauth { body: String },
    #[error("permission denied by Google Drive: {body}")]
    Forbidden { body: String },
    #[error("the item is not available on Drive: {body}")]
    NotFound { body: String },
    #[error(
        "download checksum mismatch for {file_id}: drive md5 {drive_md5} != local md5 {local_md5}"
    )]
    ChecksumMismatch {
        file_id: String,
        drive_md5: String,
        local_md5: String,
    },
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("unexpected response: {0}")]
    Unexpected(String),
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct ShortcutDetails {
    #[serde(default, rename = "targetId")]
    pub target_id: Option<String>,
}

/// One item of the Drive source tree.
#[derive(Debug, Clone, Deserialize, Default)]
pub struct DriveFile {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default, rename = "mimeType")]
    pub mime_type: String,
    #[serde(default, rename = "md5Checksum")]
    pub md5_checksum: Option<String>,
    #[serde(default)]
    pub size: Option<String>,
    #[serde(default, rename = "modifiedTime")]
    pub modified_time: Option<String>,
    #[serde(default)]
    pub parents: Vec<String>,
    #[serde(default)]
    pub trashed: bool,
    #[serde(default, rename = "shortcutDetails")]
    pub shortcut_details: Option<ShortcutDetails>,
    /// Present only on items that other people shared with the user.
    #[serde(default, rename = "sharedWithMeTime")]
    pub shared_with_me_time: Option<String>,
}

impl DriveFile {
    pub fn is_folder(&self) -> bool {
        self.mime_type == crate::FOLDER_MIME
    }

    /// Google-native document (Docs, Sheets, Slides, Drawings, Forms, ...).
    pub fn is_google_native(&self) -> bool {
        self.mime_type.starts_with(crate::GOOGLE_APPS_PREFIX) && !self.is_folder()
    }

    pub fn is_shortcut(&self) -> bool {
        self.mime_type == crate::SHORTCUT_MIME
    }

    /// True for items that appear in the user's "Shared with me" collection.
    ///
    /// The API only returns `sharedWithMeTime` for those items, so its presence is
    /// the filter used by `backup.include_shared_with_me`.
    pub fn is_shared_with_me(&self) -> bool {
        self.shared_with_me_time
            .as_deref()
            .map(|t| !t.trim().is_empty())
            .unwrap_or(false)
    }

    /// The id of the item a shortcut points at.
    pub fn shortcut_target_id(&self) -> Option<&str> {
        if !self.is_shortcut() {
            return None;
        }
        self.shortcut_details
            .as_ref()
            .and_then(|d| d.target_id.as_deref())
            .filter(|id| !id.trim().is_empty())
    }

    /// Size in bytes (Drive reports sizes as decimal strings).
    pub fn size_bytes(&self) -> u64 {
        self.size
            .as_deref()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or(0)
    }
}

/// Result of a completed download.
#[derive(Debug, Clone)]
pub struct DownloadOutcome {
    pub file_id: String,
    pub bytes: u64,
    /// MD5 of the bytes written to disk (lowercase hex).
    pub local_md5: String,
    /// SHA-256 of the bytes written to disk (lowercase hex).
    pub local_sha256: String,
}

#[derive(Debug, Deserialize, Default)]
struct ListPage {
    #[serde(default)]
    files: Vec<DriveFile>,
    #[serde(default, rename = "nextPageToken")]
    next_page_token: Option<String>,
}

/// Thin asynchronous client for the read-only subset of the Drive API we need.
#[derive(Clone)]
pub struct DriveClient {
    http: reqwest::Client,
    token: String,
    /// Base URL of the metadata API (override in tests).
    api_base: String,
    /// Base URL of the `about` endpoint (override in tests).
    about_base: String,
    max_attempts: u32,
}

impl DriveClient {
    pub fn new(http: reqwest::Client, token: impl Into<String>) -> Self {
        Self {
            http,
            token: token.into(),
            api_base: drive_endpoints::FILES.to_string(),
            about_base: drive_endpoints::ABOUT.to_string(),
            max_attempts: 5,
        }
    }

    /// Point the client at a mock server (used by the test-suite; no real Drive is
    /// ever contacted during tests).
    pub fn with_base_urls(mut self, api_base: &str, about_base: &str) -> Self {
        self.api_base = api_base.to_string();
        self.about_base = about_base.to_string();
        self
    }

    /// Lower the retry budget in tests so a failing fixture does not take minutes.
    pub fn with_max_attempts(mut self, attempts: u32) -> Self {
        self.max_attempts = attempts.max(1);
        self
    }

    fn authorized(&self, builder: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        builder.bearer_auth(&self.token)
    }

    /// List items matching a Drive query, following pagination until exhausted.
    ///
    /// `query` is the raw `q` expression (e.g. `'root' in parents and trashed = false`).
    pub async fn list_files(&self, query: &str) -> Result<Vec<DriveFile>, DriveError> {
        let mut out = Vec::new();
        let mut page_token: Option<String> = None;
        loop {
            let mut url = format!(
                "{}?q={}&fields={}&pageSize=1000&supportsAllDrives=true&includeItemsFromAllDrives=true",
                self.api_base,
                crate::auth::urlencode(query),
                crate::auth::urlencode(LIST_FIELDS)
            );
            if let Some(token) = &page_token {
                url.push_str("&pageToken=");
                url.push_str(&crate::auth::urlencode(token));
            }

            let resp = self
                .authorized(self.http.get(&url))
                .send()
                .await
                .map_err(DriveError::Network)?;
            let status = resp.status();
            let body = resp.text().await.map_err(DriveError::Network)?;
            if !status.is_success() {
                return Err(map_api_error(status.as_u16(), body));
            }
            let page: ListPage = serde_json::from_str(&body)
                .map_err(|e| DriveError::Unexpected(format!("files.list response: {e}")))?;
            out.extend(page.files);
            match page.next_page_token.filter(|t| !t.is_empty()) {
                Some(token) => page_token = Some(token),
                None => break,
            }
        }
        Ok(out)
    }

    /// List the immediate children of a folder.
    pub async fn list_children(&self, folder_id: &str) -> Result<Vec<DriveFile>, DriveError> {
        let query = format!("'{folder_id}' in parents and trashed = false");
        self.list_files(&query).await
    }

    /// List everything in "My Drive" (used by `source_mode = "my_drive"`).
    pub async fn list_my_drive(&self) -> Result<Vec<DriveFile>, DriveError> {
        self.list_files("trashed = false").await
    }

    /// Metadata of a single item.
    pub async fn get_metadata(&self, file_id: &str) -> Result<DriveFile, DriveError> {
        let url = format!(
            "{}/{}?fields={}&supportsAllDrives=true",
            self.api_base,
            file_id,
            crate::auth::urlencode(ITEM_FIELDS)
        );
        let resp = self
            .authorized(self.http.get(&url))
            .send()
            .await
            .map_err(DriveError::Network)?;
        let status = resp.status();
        let body = resp.text().await.map_err(DriveError::Network)?;
        if !status.is_success() {
            return Err(map_api_error(status.as_u16(), body));
        }
        serde_json::from_str(&body)
            .map_err(|e| DriveError::Unexpected(format!("files.get response: {e}")))
    }

    /// The id of the user's "My Drive" root folder.
    ///
    /// The API accepts the alias `root` for `files.get`; the returned id is what
    /// top-level items list as their parent. It is used to build relative paths
    /// without the root folder's own name in them.
    pub async fn root_folder_id(&self) -> Result<String, DriveError> {
        Ok(self.get_metadata("root").await?.id)
    }

    /// Return the authenticated user's email (read-only `about.get`).
    pub async fn current_user_email(&self) -> Result<String, DriveError> {
        let resp = self
            .authorized(self.http.get(format!("{}?fields=user", self.about_base)))
            .send()
            .await
            .map_err(DriveError::Network)?;
        let status = resp.status();
        let body = resp.text().await.map_err(DriveError::Network)?;
        if !status.is_success() {
            return Err(map_api_error(status.as_u16(), body));
        }
        let json: serde_json::Value = serde_json::from_str(&body).unwrap_or_default();
        Ok(json
            .get("user")
            .and_then(|u| u.get("emailAddress"))
            .and_then(|v| v.as_str())
            .unwrap_or("unknown")
            .to_string())
    }

    /// Download a binary file (`files.get?alt=media`) into `part_path`.
    ///
    /// The download is *resumable*: if `part_path` already contains `n` bytes the
    /// request is made with `Range: bytes=n-`. A `416` response means the offset is
    /// not valid any more, so the partial file is discarded and the download restarts.
    /// The caller is responsible for renaming the `.part` file once this returns.
    pub async fn download_file<F>(
        &self,
        file: &DriveFile,
        part_path: &Path,
        progress: F,
    ) -> Result<DownloadOutcome, DriveError>
    where
        F: Fn(u64) + Send + Sync,
    {
        let url = format!(
            "{}/{}?alt=media&supportsAllDrives=true",
            self.api_base, file.id
        );
        self.download_from_url(&url, file, part_path, progress)
            .await
    }

    /// Export a Google Workspace document into `part_path`.
    pub async fn export_file<F>(
        &self,
        file: &DriveFile,
        mime_type: &str,
        part_path: &Path,
        progress: F,
    ) -> Result<DownloadOutcome, DriveError>
    where
        F: Fn(u64) + Send + Sync,
    {
        let url = format!(
            "{}/{}/export?mimeType={}&supportsAllDrives=true",
            self.api_base,
            file.id,
            crate::auth::urlencode(mime_type)
        );
        self.download_from_url(&url, file, part_path, progress)
            .await
    }

    /// Shared download implementation for `alt=media` and `export`.
    async fn download_from_url<F>(
        &self,
        url: &str,
        file: &DriveFile,
        part_path: &Path,
        progress: F,
    ) -> Result<DownloadOutcome, DriveError>
    where
        F: Fn(u64) + Send + Sync,
    {
        if let Some(parent) = part_path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }

        let mut attempts = 0u32;
        let mut restart_count = 0u32;

        loop {
            let mut offset = match tokio::fs::metadata(part_path).await {
                Ok(m) => m.len(),
                Err(_) => 0,
            };

            let mut request = self.authorized(self.http.get(url));
            if offset > 0 {
                request = request.header("Range", format!("bytes={offset}-"));
            }

            let response = match request.send().await {
                Ok(r) => r,
                Err(e) => {
                    attempts += 1;
                    if attempts >= self.max_attempts {
                        return Err(DriveError::Network(e));
                    }
                    backoff(attempts).await;
                    continue;
                }
            };

            let status = response.status();
            match status.as_u16() {
                200 | 206 => {
                    // A 200 to a range request means the server ignored the range:
                    // start over rather than appending a duplicate prefix.
                    if status.as_u16() == 200 && offset > 0 {
                        offset = 0;
                    }
                    let append = status.as_u16() == 206 && offset > 0;
                    match self
                        .stream_to_disk(response, part_path, offset, append, &progress)
                        .await
                    {
                        Ok(outcome) => {
                            if let Some(expected) = file.md5_checksum.as_deref() {
                                if !expected.is_empty() && expected != outcome.local_md5 {
                                    return Err(DriveError::ChecksumMismatch {
                                        file_id: file.id.clone(),
                                        drive_md5: expected.to_string(),
                                        local_md5: outcome.local_md5,
                                    });
                                }
                            }
                            return Ok(outcome);
                        }
                        Err(e) if is_transient(&e) => {
                            attempts += 1;
                            if attempts >= self.max_attempts {
                                return Err(e);
                            }
                            log::warn!("download of {} failed ({e}); retrying", file.id);
                            backoff(attempts).await;
                            continue;
                        }
                        Err(e) => return Err(e),
                    }
                }
                416 => {
                    // The stored offset is invalid: drop the partial file and retry.
                    restart_count += 1;
                    if restart_count > 2 {
                        return Err(DriveError::Unexpected(
                            "download range repeatedly rejected (416)".into(),
                        ));
                    }
                    let _ = tokio::fs::remove_file(part_path).await;
                    continue;
                }
                _ => {
                    let body = response.text().await.unwrap_or_default();
                    let error = map_api_error(status.as_u16(), body);
                    if is_transient(&error) {
                        attempts += 1;
                        if attempts >= self.max_attempts {
                            return Err(error);
                        }
                        backoff(attempts).await;
                        continue;
                    }
                    return Err(error);
                }
            }
        }
    }

    /// Stream a response body to disk, hashing it on the way.
    ///
    /// When `append` is true the hashes are seeded from the bytes already on disk so
    /// that the final digest covers the complete file, not just the resumed tail.
    async fn stream_to_disk<F>(
        &self,
        response: reqwest::Response,
        part_path: &Path,
        offset: u64,
        append: bool,
        progress: &F,
    ) -> Result<DownloadOutcome, DriveError>
    where
        F: Fn(u64) + Send + Sync,
    {
        use tokio::io::AsyncWriteExt;

        let mut md5 = md5::Md5::new();
        let mut sha = sha2::Sha256::new();

        let mut file = if append {
            // Re-hash the already downloaded prefix so the final digest is complete.
            let existing = tokio::fs::read(part_path).await?;
            md5.update(&existing);
            sha.update(&existing);
            tokio::fs::OpenOptions::new()
                .append(true)
                .open(part_path)
                .await?
        } else {
            tokio::fs::File::create(part_path).await?
        };

        let mut total = if append { offset } else { 0 };
        let mut response = response;
        let mut buffer = Vec::with_capacity(COPY_BUFFER);
        while let Some(chunk) = response.chunk().await.map_err(DriveError::Network)? {
            md5.update(&chunk);
            sha.update(&chunk);
            buffer.extend_from_slice(&chunk);
            if buffer.len() >= COPY_BUFFER {
                file.write_all(&buffer).await?;
                buffer.clear();
            }
            total += chunk.len() as u64;
            progress(total);
        }
        if !buffer.is_empty() {
            file.write_all(&buffer).await?;
        }
        file.flush().await?;
        file.sync_all().await?;
        progress(total);

        Ok(DownloadOutcome {
            file_id: String::new(),
            bytes: total,
            local_md5: hex(md5.finalize()),
            local_sha256: hex(sha.finalize()),
        })
    }
}

async fn backoff(attempt: u32) {
    let delay = 2u64.saturating_pow(attempt.saturating_sub(1)).min(30);
    tokio::time::sleep(std::time::Duration::from_secs(delay)).await;
}

fn hex(bytes: impl AsRef<[u8]>) -> String {
    let mut s = String::with_capacity(bytes.as_ref().len() * 2);
    for b in bytes.as_ref() {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

fn map_api_error(status: u16, body: String) -> DriveError {
    match status {
        401 => DriveError::NeedsReauth { body },
        403 => DriveError::Forbidden { body },
        404 => DriveError::NotFound { body },
        _ => DriveError::Api { status, body },
    }
}

/// 5xx / 429 and network failures are retryable; auth and permission errors are not.
fn is_transient(err: &DriveError) -> bool {
    match err {
        DriveError::Network(_) => true,
        DriveError::Api { status, .. } => *status >= 500 || *status == 429,
        _ => false,
    }
}

/// Timestamp of the current run, used for file history entries.
pub fn run_started_at() -> i64 {
    now_unix()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permission_errors_are_not_retried() {
        assert!(!is_transient(&DriveError::NeedsReauth { body: "x".into() }));
        assert!(!is_transient(&DriveError::Forbidden { body: "x".into() }));
        assert!(!is_transient(&DriveError::NotFound { body: "x".into() }));
        assert!(is_transient(&DriveError::Api {
            status: 500,
            body: "oops".into()
        }));
        assert!(is_transient(&DriveError::Api {
            status: 429,
            body: "slow down".into()
        }));
        assert!(!is_transient(&DriveError::Api {
            status: 400,
            body: "bad request".into()
        }));
    }

    #[test]
    fn size_is_parsed_from_drive_strings() {
        let file = DriveFile {
            size: Some("12345".into()),
            ..Default::default()
        };
        assert_eq!(file.size_bytes(), 12345);
        assert_eq!(DriveFile::default().size_bytes(), 0);
    }

    #[test]
    fn google_native_and_shortcut_detection() {
        let doc = DriveFile {
            mime_type: "application/vnd.google-apps.document".into(),
            ..Default::default()
        };
        assert!(doc.is_google_native());
        let folder = DriveFile {
            mime_type: crate::FOLDER_MIME.into(),
            ..Default::default()
        };
        assert!(folder.is_folder());
        assert!(!folder.is_google_native());
        let binary = DriveFile {
            mime_type: "application/pdf".into(),
            ..Default::default()
        };
        assert!(!binary.is_google_native());
        let shortcut = DriveFile {
            mime_type: crate::SHORTCUT_MIME.into(),
            ..Default::default()
        };
        assert!(shortcut.is_shortcut());
    }

    #[test]
    fn client_is_strictly_read_only() {
        // Regression guard for the read-only policy: the Drive client must never grow
        // a write entry point. Only the implementation part is scanned (the test module
        // itself names the forbidden strings), and comments are stripped so that prose
        // describing the policy does not trip the guard.
        let source = include_str!("drive.rs");
        let implementation = source.split("#[cfg(test)]").next().unwrap_or(source);
        let code: String = implementation
            .lines()
            .filter(|line| !line.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        for forbidden in [
            "files.create",
            "files.update",
            "files.delete",
            "files.copy",
            "files.trash",
            "permissions.create",
            "permissions.delete",
            "revisions.delete",
            "upload/drive",
            "uploadType=",
            "Method::POST",
            "Method::PUT",
            "Method::PATCH",
            "Method::DELETE",
            ".post(",
            ".put(",
            ".patch(",
            ".delete(",
            "\"trashed\":true",
        ] {
            assert!(
                !code.contains(forbidden),
                "forbidden Drive write operation found in drive.rs: {forbidden}"
            );
        }
    }
}
