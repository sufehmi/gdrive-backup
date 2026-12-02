//! Google Drive client.
//!
//! # Access policy (enforced by construction)
//!
//! * OAuth scope is `drive.file` only, so the API itself refuses access to files
//!   this app did not create.
//! * There is **no** delete/trash/share/update-existing method in this client.
//! * Uploads always *create* a new file inside the destination folder owned by
//!   the app. When a file with the same name already exists in that folder, a new
//!   version is created through a **new** `files.create` with the same name (Drive
//!   keeps both; the app records the new id), never through `files.delete`.
//! * Reads (`files.list`, `files.get`, `about.get`) are read-only.

use std::path::Path;

use md5::Digest as _;
use serde::Deserialize;
use thiserror::Error;

use crate::auth::now_unix;
use crate::drive_endpoints;

const FOLDER_MIME: &str = "application/vnd.google-apps.folder";
/// Chunk size for resumable uploads (multiple of 256 KiB, 8 MiB).
const CHUNK_SIZE: usize = 8 * 1024 * 1024;

#[derive(Debug, Error)]
pub enum DriveError {
    #[error("network error: {0}")]
    Network(#[from] reqwest::Error),
    #[error("drive API error {status}: {body}")]
    Api { status: u16, body: String },
    #[error("authentication expired — sign in again ({body})")]
    NeedsReauth { body: String },
    #[error("permission denied — the app is read-only for content it did not create: {body}")]
    Forbidden { body: String },
    #[error("upload checksum mismatch: drive md5 {drive_md5} != local md5 {local_md5}")]
    ChecksumMismatch {
        drive_md5: String,
        local_md5: String,
    },
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("unexpected response: {0}")]
    Unexpected(String),
}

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
    #[serde(default)]
    pub parents: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct UploadOutcome {
    pub file_id: String,
    pub drive_md5: Option<String>,
    pub bytes: u64,
}

/// A single folder level resolved during a run (path component → folder id).
#[derive(Debug, Clone, Default)]
pub struct FolderCache {
    map: std::collections::HashMap<String, String>,
}

impl FolderCache {
    pub fn get(&self, path: &str) -> Option<&String> {
        self.map.get(path)
    }
    pub fn insert(&mut self, path: String, id: String) {
        self.map.insert(path, id);
    }
}

/// Thin asynchronous client for the small subset of the Drive API we need.
#[derive(Clone)]
pub struct DriveClient {
    http: reqwest::Client,
    token: String,
    /// Base URL for the metadata API (override in tests).
    api_base: String,
    /// Base URL for uploads (override in tests).
    upload_base: String,
    max_attempts: u32,
}

impl DriveClient {
    pub fn new(http: reqwest::Client, token: impl Into<String>) -> Self {
        Self {
            http,
            token: token.into(),
            api_base: drive_endpoints::FILES.to_string(),
            upload_base: drive_endpoints::UPLOAD.to_string(),
            max_attempts: 5,
        }
    }

    /// Point the client at a mock server (used by the test-suite; no real Drive is
    /// ever written to during tests).
    pub fn with_base_urls(mut self, api_base: &str, upload_base: &str) -> Self {
        self.api_base = api_base.to_string();
        self.upload_base = upload_base.to_string();
        self
    }

    /// Build a request with the standard authorization header applied.
    fn authorized(&self, builder: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        builder.bearer_auth(&self.token)
    }

    /// List the immediate children of `parent_id`, optionally filtered by exact name.
    pub async fn list_children(
        &self,
        parent_id: &str,
        name: Option<&str>,
    ) -> Result<Vec<DriveFile>, DriveError> {
        let mut query = format!("'{parent_id}' in parents and trashed=false");
        if let Some(name) = name {
            query.push_str(&format!(" and name='{}'", name.replace('\'', "\\'")));
        }

        let url = format!(
            "{}?q={}&fields=files(id,name,mimeType,md5Checksum,size,parents)&pageSize=100",
            self.api_base,
            crate::auth::urlencode(&query)
        );
        let resp = self.authorized(self.http.get(&url)).send().await?;
        let status = resp.status();
        let body = resp.text().await?;
        if !status.is_success() {
            return Err(map_api_error(status.as_u16(), body));
        }
        let parsed: serde_json::Value =
            serde_json::from_str(&body).map_err(|e| DriveError::Unexpected(e.to_string()))?;
        let files = parsed
            .get("files")
            .and_then(|f| serde_json::from_value::<Vec<DriveFile>>(f.clone()).ok())
            .unwrap_or_default();
        Ok(files)
    }

    /// Find a child by exact name within a parent folder (read-only).
    pub async fn find_child(
        &self,
        parent_id: &str,
        name: &str,
    ) -> Result<Option<DriveFile>, DriveError> {
        let mut children = self.list_children(parent_id, Some(name)).await?;
        Ok(children.pop())
    }

    /// Create a folder below `parent_id`. The parent must already exist and be
    /// owned by the app — creating content in arbitrary locations is not allowed.
    pub async fn create_folder(
        &self,
        name: &str,
        parent_id: &str,
    ) -> Result<DriveFile, DriveError> {
        let metadata = serde_json::json!({
            "name": name,
            "mimeType": FOLDER_MIME,
            "parents": [parent_id],
        });
        let resp = self
            .http
            .post(format!("{}?fields=id,name,mimeType,parents", self.api_base))
            .bearer_auth(&self.token)
            .header("Content-Type", "application/json")
            .json(&metadata)
            .send()
            .await?;
        let status = resp.status();
        let body = resp.text().await?;
        if !status.is_success() {
            return Err(map_api_error(status.as_u16(), body));
        }
        let file: DriveFile = serde_json::from_str(&body)
            .map_err(|e| DriveError::Unexpected(format!("create folder response: {e}")))?;
        Ok(file)
    }

    /// Resolve (and create if necessary) a path of folders under a known root id.
    ///
    /// `path` uses `/` separators; empty segments are ignored.
    pub async fn ensure_folder_path(
        &self,
        root_id: &str,
        path: &str,
        cache: &mut FolderCache,
    ) -> Result<String, DriveError> {
        let mut current_id = root_id.to_string();
        let mut current_path = String::new();
        for segment in path.split('/').filter(|s| !s.is_empty()) {
            current_path.push('/');
            current_path.push_str(segment);
            if let Some(id) = cache.get(&current_path) {
                current_id = id.clone();
                continue;
            }
            let existing = self.find_child(&current_id, segment).await?;
            let folder = match existing {
                Some(f) if f.mime_type == FOLDER_MIME => f,
                _ => self.create_folder(segment, &current_id).await?,
            };
            current_id = folder.id.clone();
            cache.insert(current_path.clone(), folder.id);
        }
        Ok(current_id)
    }

    /// Create the destination root folder if it does not exist yet.
    ///
    /// The root is created in the user's Drive root, which is the only place
    /// outside an existing app-owned folder where a create is permitted.
    pub async fn ensure_destination_root(&self, path: &str) -> Result<String, DriveError> {
        let mut cache = FolderCache::default();
        self.ensure_folder_path("root", path, &mut cache).await
    }

    /// Upload a file with the resumable protocol and verify its MD5 afterwards.
    ///
    /// `progress` is invoked after each chunk with the number of bytes confirmed
    /// by the server so far. A `404/410` session expiry restarts the session from
    /// the beginning (at most once), transient 5xx/429 responses are retried with
    /// exponential backoff, and auth/permission errors abort immediately.
    pub async fn upload_file<F>(
        &self,
        local_path: &Path,
        name: &str,
        parent_id: &str,
        progress: F,
    ) -> Result<UploadOutcome, DriveError>
    where
        F: Fn(u64),
    {
        let bytes = tokio::fs::read(local_path).await?;
        let size = bytes.len() as u64;
        let local_md5 = hex(md5::Md5::digest(&bytes));

        let metadata = serde_json::json!({
            "name": name,
            "parents": [parent_id],
            "description": "gDrive-Backup",
        });

        let mut session_url = self.initiate_resumable(&metadata).await?;
        let mut session_restarts = 0u32;
        let mut offset: u64 = 0;
        let mut attempts = 0u32;

        loop {
            if offset >= size {
                break;
            }
            let end = std::cmp::min(offset + CHUNK_SIZE as u64, size);
            let chunk = &bytes[offset as usize..end as usize];
            let range = format!("bytes {}-{}/{}", offset, end - 1, size);

            match self.send_chunk(&session_url, chunk, &range).await {
                Ok(ChunkResult::Complete { id, md5 }) => {
                    progress(size);
                    if let Some(md5) = &md5 {
                        if md5 != &local_md5 {
                            return Err(DriveError::ChecksumMismatch {
                                drive_md5: md5.clone(),
                                local_md5,
                            });
                        }
                    }
                    return Ok(UploadOutcome {
                        file_id: id,
                        drive_md5: md5,
                        bytes: size,
                    });
                }
                Ok(ChunkResult::Incomplete) => {
                    offset = end;
                    progress(offset);
                    attempts = 0;
                }
                Ok(ChunkResult::SessionExpired) => {
                    session_restarts += 1;
                    if session_restarts > 1 {
                        return Err(DriveError::Unexpected(
                            "upload session expired twice".into(),
                        ));
                    }
                    session_url = self.initiate_resumable(&metadata).await?;
                    offset = 0;
                    progress(0);
                }
                Err(e) => {
                    attempts += 1;
                    if attempts >= self.max_attempts || !is_transient(&e) {
                        return Err(e);
                    }
                    let delay = 2u64.pow(attempts - 1).min(30);
                    log::warn!("chunk upload failed ({e}); retrying in {delay}s");
                    tokio::time::sleep(std::time::Duration::from_secs(delay)).await;
                }
            }
        }

        Err(DriveError::Unexpected(
            "upload finished without a final response".into(),
        ))
    }

    async fn initiate_resumable(&self, metadata: &serde_json::Value) -> Result<String, DriveError> {
        let url = format!("{}?uploadType=resumable", self.upload_base);
        let resp = self
            .http
            .post(&url)
            .bearer_auth(&self.token)
            .header("Content-Type", "application/json; charset=UTF-8")
            .json(metadata)
            .send()
            .await?;
        let status = resp.status();
        let headers = resp.headers().clone();
        let body = resp.text().await?;
        if !status.is_success() {
            return Err(map_api_error(status.as_u16(), body));
        }
        headers
            .get("location")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string())
            .ok_or_else(|| {
                DriveError::Unexpected("resumable session had no Location header".into())
            })
    }

    async fn send_chunk(
        &self,
        session_url: &str,
        chunk: &[u8],
        range: &str,
    ) -> Result<ChunkResult, DriveError> {
        let resp = self
            .http
            .put(session_url)
            .bearer_auth(&self.token)
            .header("Content-Range", range)
            .header("Content-Type", "application/octet-stream")
            .body(chunk.to_vec())
            .send()
            .await?;

        let status = resp.status();
        let body = resp.text().await?;
        match status.as_u16() {
            200 | 201 => {
                let file: DriveFile = serde_json::from_str(&body)
                    .map_err(|e| DriveError::Unexpected(format!("final response: {e}")))?;
                Ok(ChunkResult::Complete {
                    id: file.id,
                    md5: file.md5_checksum,
                })
            }
            308 => Ok(ChunkResult::Incomplete),
            404 | 410 => Ok(ChunkResult::SessionExpired),
            401 => Err(DriveError::NeedsReauth { body }),
            403 => Err(DriveError::Forbidden { body }),
            _ if status.is_server_error() || status.as_u16() == 429 => Err(DriveError::Api {
                status: status.as_u16(),
                body,
            }),
            _ => Err(DriveError::Api {
                status: status.as_u16(),
                body,
            }),
        }
    }

    /// Fetch metadata of a single file (read-only).
    pub async fn get_metadata(&self, file_id: &str) -> Result<DriveFile, DriveError> {
        let resp = self
            .http
            .get(format!(
                "{}/{}?fields=id,name,mimeType,md5Checksum,size,parents",
                self.api_base, file_id
            ))
            .bearer_auth(&self.token)
            .send()
            .await?;
        let status = resp.status();
        let body = resp.text().await?;
        if !status.is_success() {
            return Err(map_api_error(status.as_u16(), body));
        }
        let file: DriveFile =
            serde_json::from_str(&body).map_err(|e| DriveError::Unexpected(e.to_string()))?;
        Ok(file)
    }

    /// Return the authenticated user's email (read-only).
    pub async fn current_user_email(&self) -> Result<String, DriveError> {
        let resp = self
            .http
            .get("https://www.googleapis.com/drive/v3/about?fields=user")
            .bearer_auth(&self.token)
            .send()
            .await?;
        let status = resp.status();
        let body = resp.text().await?;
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
}

#[derive(Debug)]
enum ChunkResult {
    Incomplete,
    Complete { id: String, md5: Option<String> },
    SessionExpired,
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
        _ => DriveError::Api { status, body },
    }
}

/// 5xx / 429 are retryable, authentication and permission errors are not.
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
    fn no_destructive_methods_exist_in_this_module() {
        // Regression guard for the read-only policy: the Drive client must never
        // grow a delete/trash/share entry point. Only the implementation part of
        // this file is scanned (the test module itself names the forbidden strings).
        let source = include_str!("drive.rs");
        let implementation = source.split("#[cfg(test)]").next().unwrap_or(source);
        // Strip line comments (including doc comments) so that prose mentioning a
        // forbidden endpoint does not trip the guard.
        let code: String = implementation
            .lines()
            .filter(|line| !line.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        for forbidden in [
            "files.delete",
            "permissions.delete",
            "trashed=true",
            "\"trashed\":true",
            "files.trash",
            "Method::DELETE",
        ] {
            assert!(
                !code.contains(forbidden),
                "forbidden Drive operation found in drive.rs: {forbidden}"
            );
        }
    }
}
