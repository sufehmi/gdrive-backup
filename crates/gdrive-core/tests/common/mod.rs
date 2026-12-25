//! Shared mock of the Google Drive API — **read-only by construction**.
//!
//! The mock serves `files.list`, `files.get`, `files.get?alt=media` and
//! `files.export`, and answers every non-`GET` request with `405 Method Not Allowed`
//! while recording it. The tests therefore prove that the application never writes
//! to Drive.
//!
//! No real Google account is ever contacted by the test-suite.

#![allow(dead_code)]

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread;

/// One item of the mock Drive.
#[derive(Clone, Debug)]
pub struct MockItem {
    pub id: String,
    pub name: String,
    pub mime_type: String,
    pub parents: Vec<String>,
    pub content: Vec<u8>,
    pub md5: Option<String>,
    pub modified_time: String,
    /// Present only on items other people shared with the user.
    pub shared_with_me_time: Option<String>,
    /// Target id of a Drive shortcut.
    pub shortcut_target: Option<String>,
    /// A refusal of the export of this item in one format.
    pub export_refusal: Option<MockExportRefusal>,
    /// The formats this item offers an export link for.
    pub export_link_mimes: Vec<String>,
}

/// A refusal of `files.export`, the way Drive answers it.
#[derive(Clone, Debug)]
pub struct MockExportRefusal {
    /// The mime type the refusal applies to.
    pub mime: String,
    /// The HTTP status Drive answers with.
    pub status: u16,
    /// The message of the refusal.
    pub message: String,
}

impl MockItem {
    pub fn file(id: &str, name: &str, parent: &str, content: &[u8]) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            mime_type: "application/octet-stream".into(),
            parents: vec![parent.into()],
            content: content.to_vec(),
            md5: Some(md5_hex(content)),
            modified_time: "2026-01-01T00:00:00.000Z".into(),
            shared_with_me_time: None,
            shortcut_target: None,
            export_refusal: None,
            export_link_mimes: Vec::new(),
        }
    }

    /// An item that another person shared with the user.
    pub fn shared_file(id: &str, name: &str, parent: &str, content: &[u8]) -> Self {
        let mut item = Self::file(id, name, parent, content);
        item.shared_with_me_time = Some("2026-01-02T00:00:00.000Z".into());
        item
    }

    /// A Drive shortcut pointing at another item.
    pub fn shortcut(id: &str, name: &str, parent: &str, target: &str) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            mime_type: "application/vnd.google-apps.shortcut".into(),
            parents: vec![parent.into()],
            content: Vec::new(),
            md5: None,
            modified_time: "2026-01-01T00:00:00.000Z".into(),
            shared_with_me_time: None,
            shortcut_target: Some(target.into()),
            export_refusal: None,
            export_link_mimes: Vec::new(),
        }
    }

    pub fn folder(id: &str, name: &str, parent: &str) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            mime_type: "application/vnd.google-apps.folder".into(),
            parents: vec![parent.into()],
            content: Vec::new(),
            md5: None,
            modified_time: "2026-01-01T00:00:00.000Z".into(),
            shared_with_me_time: None,
            shortcut_target: None,
            export_refusal: None,
            export_link_mimes: Vec::new(),
        }
    }

    pub fn google_doc(id: &str, name: &str, parent: &str) -> Self {
        Self::google_native(id, name, parent, "application/vnd.google-apps.document")
    }

    /// A Google-native document of an arbitrary type (Docs, Sheets, Slides, …).
    pub fn google_native(id: &str, name: &str, parent: &str, mime_type: &str) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            mime_type: mime_type.into(),
            parents: vec![parent.into()],
            content: b"fake exported document".to_vec(),
            md5: None,
            modified_time: "2026-01-01T00:00:00.000Z".into(),
            shared_with_me_time: None,
            shortcut_target: None,
            export_refusal: None,
            export_link_mimes: Vec::new(),
        }
    }

    /// The mock refuses to export this item in the given format.
    pub fn refusing_export(mut self, mime: &str, status: u16, message: &str) -> Self {
        self.export_refusal = Some(MockExportRefusal {
            mime: mime.into(),
            status,
            message: message.into(),
        });
        self
    }

    /// The mock offers an export link for the given format.
    ///
    /// The link is how Drive serves a format `files.export` refuses. It
    /// redirects to a signed URL, just like the real one.
    pub fn offering_export_link(mut self, mime: &str) -> Self {
        self.export_link_mimes.push(mime.into());
        self
    }
}

/// A request captured by the mock server.
#[derive(Clone, Debug)]
pub struct Captured {
    pub method: String,
    pub path: String,
    pub query: String,
    /// The `Authorization` header of the request.
    ///
    /// Recorded so a test can prove that a request Drive rejected with 401 was
    /// really repeated with a *fresh* token, and not merely retried.
    pub authorization: String,
}

/// The mock Drive server.
pub struct MockDrive {
    pub port: u16,
    pub requests: Arc<Mutex<Vec<Captured>>>,
    items: Arc<Mutex<Vec<MockItem>>>,
    /// Token → how many requests it is still good for.
    ///
    /// When the counter runs out the mock answers 401, which is what Google does
    /// once an access token has lived for about an hour.
    expiring: Arc<Mutex<HashMap<String, usize>>>,
    /// Drive id → status to answer for a plain metadata `files.get`.
    ///
    /// The item stays in the *listing*, so only resolving that one item breaks —
    /// the way a single unreadable shortcut or a failed root lookup behaves.
    metadata_failures: Arc<Mutex<HashMap<String, u16>>>,
}

impl MockDrive {
    /// Start a mock serving the given items.
    pub fn start(items: Vec<MockItem>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock drive");
        let port = listener.local_addr().expect("addr").port();
        let requests: Arc<Mutex<Vec<Captured>>> = Arc::new(Mutex::new(Vec::new()));
        let store: Arc<Mutex<Vec<MockItem>>> = Arc::new(Mutex::new(items));
        let expiring: Arc<Mutex<HashMap<String, usize>>> = Arc::new(Mutex::new(HashMap::new()));
        let metadata_failures: Arc<Mutex<HashMap<String, u16>>> =
            Arc::new(Mutex::new(HashMap::new()));

        let sink = requests.clone();
        let items = store.clone();
        let expiring_map = expiring.clone();
        let metadata_map = metadata_failures.clone();
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { continue };
                let sink = sink.clone();
                let items = items.clone();
                let expiring = expiring_map.clone();
                let metadata = metadata_map.clone();
                thread::spawn(move || handle(stream, &sink, &items, port, &expiring, &metadata));
            }
        });

        Self {
            port,
            requests,
            items: store,
            expiring,
            metadata_failures,
        }
    }

    /// Base URL of the Drive API used by the client.
    pub fn api_base(&self) -> String {
        format!("http://127.0.0.1:{}/drive/v3/files", self.port)
    }

    /// Base URL of the `about` endpoint.
    pub fn about_base(&self) -> String {
        format!("http://127.0.0.1:{}/drive/v3/about", self.port)
    }

    /// Replace the content of an item (simulates a change on Drive).
    pub fn set_content(&self, id: &str, content: &[u8]) {
        let mut items = self.items.lock().unwrap();
        if let Some(item) = items.iter_mut().find(|i| i.id == id) {
            item.content = content.to_vec();
            item.md5 = Some(md5_hex(content));
            item.modified_time = "2026-06-01T00:00:00.000Z".into();
        }
    }

    /// Change the modification time of an item (simulates a change on Drive
    /// that keeps the content — a Workspace document has no checksum).
    pub fn set_modified_time(&self, id: &str, modified_time: &str) {
        let mut items = self.items.lock().unwrap();
        if let Some(item) = items.iter_mut().find(|i| i.id == id) {
            item.modified_time = modified_time.into();
        }
    }

    /// Remove an item (simulates a file deleted on Drive).
    pub fn remove_item(&self, id: &str) {
        self.items.lock().unwrap().retain(|i| i.id != id);
    }

    /// All captured requests.
    pub fn captured(&self) -> Vec<Captured> {
        self.requests.lock().unwrap().clone()
    }

    /// Let `token` serve `remaining` more requests, then answer 401 for it.
    pub fn expire_token_after(&self, token: &str, remaining: usize) {
        self.expiring
            .lock()
            .unwrap()
            .insert(token.to_string(), remaining);
    }

    /// Make the plain metadata read of `id` fail with `status`.
    pub fn fail_metadata(&self, id: &str, status: u16) {
        self.metadata_failures
            .lock()
            .unwrap()
            .insert(id.to_string(), status);
    }

    /// Let the metadata read of `id` succeed again.
    pub fn clear_metadata_failure(&self, id: &str) {
        self.metadata_failures.lock().unwrap().remove(id);
    }

    /// Forget the requests seen so far.
    pub fn clear_captured(&self) {
        self.requests.lock().unwrap().clear();
    }

    /// The media and export requests seen so far.
    ///
    /// An incremental run that downloads nothing must produce none of these.
    pub fn content_requests(&self) -> Vec<Captured> {
        self.captured()
            .into_iter()
            .filter(|r| {
                r.query.contains("alt=media")
                    || r.path.ends_with("/export")
                    || r.path.contains("/export-content/")
            })
            .collect()
    }
}

fn handle(
    mut stream: TcpStream,
    sink: &Arc<Mutex<Vec<Captured>>>,
    items: &Arc<Mutex<Vec<MockItem>>>,
    port: u16,
    expiring: &Arc<Mutex<HashMap<String, usize>>>,
    metadata_failures: &Arc<Mutex<HashMap<String, u16>>>,
) {
    let mut reader = BufReader::new(stream.try_clone().expect("clone"));
    let mut request_line = String::new();
    if reader.read_line(&mut request_line).is_err() || request_line.trim().is_empty() {
        return;
    }
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let target = parts.next().unwrap_or("/").to_string();

    let mut headers: HashMap<String, String> = HashMap::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            break;
        }
        let line = line.trim_end().to_string();
        if line.is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }

    let mut body = Vec::new();
    if let Some(len) = headers
        .get("content-length")
        .and_then(|v| v.parse::<usize>().ok())
    {
        body.resize(len, 0);
        let _ = reader.read_exact(&mut body);
    }

    let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p.to_string(), q.to_string()),
        None => (target.clone(), String::new()),
    };

    sink.lock().unwrap().push(Captured {
        method: method.clone(),
        path: path.clone(),
        query: query.clone(),
        authorization: headers.get("authorization").cloned().unwrap_or_default(),
    });

    // The mock is read-only: anything that is not a GET is refused.
    if method != "GET" {
        respond_status(
            &mut stream,
            405,
            "Method Not Allowed",
            "text/plain",
            b"the mock Drive only accepts GET requests",
        );
        return;
    }

    // An access token that ran out: Google answers 401 until a fresh one is
    // presented. The request is already in the log above, so the retry shows up too.
    if let Some(token) = headers
        .get("authorization")
        .and_then(|h| h.strip_prefix("Bearer "))
    {
        let mut expiring = expiring.lock().unwrap();
        if let Some(remaining) = expiring.get_mut(token) {
            if *remaining == 0 {
                respond_json(
                    &mut stream,
                    401,
                    "Unauthorized",
                    &serde_json::json!({"error": {"code": 401,
                        "errors": [{"reason": "authError"}],
                        "message": "Invalid Credentials"}}),
                );
                return;
            }
            *remaining -= 1;
        }
    }

    let items = items.lock().unwrap().clone();
    let decoded = gdrive_core::auth::urldecode(&query);

    // --- export link → signed URL -------------------------------------------
    // The link is what Drive serves a format `files.export` refuses with.
    if let Some(rest) = path.strip_prefix("/drive/v3/export-link/") {
        let id = rest.trim_end_matches('/').to_string();
        let mime = query_param(&decoded, "mime").unwrap_or_default();
        let target = format!(
            "/drive/v3/export-content/{}?mime={}&token=signed",
            id,
            gdrive_core::auth::urlencode(&mime)
        );
        respond_redirect(&mut stream, 302, &target);
        return;
    }

    // --- the signed URL behind an export link -------------------------------
    if let Some(rest) = path.strip_prefix("/drive/v3/export-content/") {
        let id = rest.trim_end_matches('/').to_string();
        let mime = query_param(&decoded, "mime").unwrap_or_default();
        match items.iter().find(|i| i.id == id) {
            None => {
                respond_json(
                    &mut stream,
                    404,
                    "Not Found",
                    &serde_json::json!({"error": {"code": 404, "message": "file not found"}}),
                );
            }
            Some(_) => {
                let body = format!("exported via link: {mime}");
                respond_bytes(&mut stream, 200, "OK", body.as_bytes());
            }
        }
        return;
    }

    // --- files.list ---------------------------------------------------------
    if path == "/drive/v3/files" {
        let wanted_parent = if decoded.contains("in parents") {
            decoded
                .split("' in parents")
                .next()
                .and_then(|head| head.rsplit('\'').next())
                .map(|s| s.to_string())
        } else {
            None
        };
        let files: Vec<serde_json::Value> = items
            .iter()
            .filter(|item| {
                match &wanted_parent {
                    // `trashed = false` alone means "everything".
                    None => true,
                    Some(parent) => item.parents.iter().any(|p| p == parent),
                }
            })
            .map(item_json)
            .collect();
        respond_json(&mut stream, 200, "OK", &serde_json::json!({"files": files}));
        return;
    }

    // --- files.get / files.get?alt=media ------------------------------------
    if let Some(rest) = path.strip_prefix("/drive/v3/files/") {
        let is_export = rest.ends_with("/export");
        let id = rest
            .strip_suffix("/export")
            .unwrap_or(rest)
            .trim_end_matches('/')
            .to_string();
        let plain_metadata =
            !is_export && !decoded.contains("fields=exportLinks") && !decoded.contains("alt=media");
        if plain_metadata {
            if let Some(status) = metadata_failures.lock().unwrap().get(id.as_str()).copied() {
                respond_json(
                    &mut stream,
                    status,
                    reason_phrase(status),
                    &serde_json::json!({"error": {"code": status, "message": "metadata unavailable"}}),
                );
                return;
            }
        }
        let item = items.iter().find(|i| i.id == id);

        match item {
            None => {
                respond_json(
                    &mut stream,
                    404,
                    "Not Found",
                    &serde_json::json!({"error": {"code": 404, "message": "file not found"}}),
                );
            }
            Some(item) => {
                if is_export {
                    // Drive refuses some documents in some formats.
                    if let Some(refusal) = &item.export_refusal {
                        let asked = query_param(&decoded, "mimeType").unwrap_or_default();
                        if asked == refusal.mime {
                            respond_json(
                                &mut stream,
                                refusal.status,
                                reason_phrase(refusal.status),
                                &serde_json::json!({"error": {
                                    "code": refusal.status,
                                    "message": refusal.message,
                                }}),
                            );
                            return;
                        }
                    }
                    if item.mime_type.starts_with("application/vnd.google-apps.") {
                        respond_bytes(&mut stream, 200, "OK", &item.content);
                    } else {
                        respond_json(
                            &mut stream,
                            403,
                            "Forbidden",
                            &serde_json::json!({"error": {"code": 403, "message": "cannot export this file"}}),
                        );
                    }
                    return;
                }
                if decoded.contains("fields=exportLinks") {
                    let mut links = serde_json::Map::new();
                    for mime in &item.export_link_mimes {
                        links.insert(
                            mime.clone(),
                            serde_json::Value::String(format!(
                                "http://127.0.0.1:{port}/drive/v3/export-link/{}?mime={}",
                                item.id,
                                gdrive_core::auth::urlencode(mime)
                            )),
                        );
                    }
                    respond_json(
                        &mut stream,
                        200,
                        "OK",
                        &serde_json::json!({"exportLinks": links}),
                    );
                    return;
                }
                if decoded.contains("alt=media") {
                    // Range support for resumable downloads.
                    if let Some(range) = headers.get("range") {
                        let offset: usize = range
                            .trim_start_matches("bytes=")
                            .split('-')
                            .next()
                            .and_then(|v| v.trim().parse().ok())
                            .unwrap_or(0);
                        if offset >= item.content.len() {
                            respond_status(
                                &mut stream,
                                416,
                                "Range Not Satisfiable",
                                "text/plain",
                                b"",
                            );
                            return;
                        }
                        let slice = item.content[offset..].to_vec();
                        let head = format!(
                            "HTTP/1.1 206 Partial Content\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            slice.len()
                        );
                        let _ = stream.write_all(head.as_bytes());
                        let _ = stream.write_all(&slice);
                        let _ = stream.flush();
                        return;
                    }
                    respond_bytes(&mut stream, 200, "OK", &item.content);
                    return;
                }
                respond_json(&mut stream, 200, "OK", &item_json(item));
                return;
            }
        }
    }

    // --- about.get ----------------------------------------------------------
    if path == "/drive/v3/about" {
        respond_json(
            &mut stream,
            200,
            "OK",
            &serde_json::json!({"user": {"emailAddress": "mock@example.com"}}),
        );
        return;
    }

    respond_json(
        &mut stream,
        404,
        "Not Found",
        &serde_json::json!({"error": {"code": 404, "message": "unknown endpoint"}}),
    );
}

/// The value of a query parameter of a decoded query string.
fn query_param(query: &str, key: &str) -> Option<String> {
    query.split('&').find_map(|pair| {
        let (k, v) = pair.split_once('=')?;
        if k == key {
            Some(v.to_string())
        } else {
            None
        }
    })
}

/// The reason phrase of a status the mock answers with.
fn reason_phrase(status: u16) -> &'static str {
    match status {
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        500 => "Internal Server Error",
        _ => "Error",
    }
}

/// A redirect to another URL of the mock — the shape of a signed link.
fn respond_redirect(stream: &mut TcpStream, status: u16, location: &str) {
    let head = format!(
        "HTTP/1.1 {status} Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.flush();
}

fn item_json(item: &MockItem) -> serde_json::Value {
    let mut map = serde_json::Map::new();
    map.insert("id".into(), item.id.clone().into());
    map.insert("name".into(), item.name.clone().into());
    map.insert("mimeType".into(), item.mime_type.clone().into());
    map.insert("parents".into(), item.parents.clone().into());
    map.insert("modifiedTime".into(), item.modified_time.clone().into());
    if let Some(md5) = &item.md5 {
        map.insert("md5Checksum".into(), md5.clone().into());
        map.insert("size".into(), item.content.len().to_string().into());
    }
    if let Some(shared) = &item.shared_with_me_time {
        map.insert("sharedWithMeTime".into(), shared.clone().into());
    }
    if let Some(target) = &item.shortcut_target {
        map.insert(
            "shortcutDetails".into(),
            serde_json::json!({"targetId": target}),
        );
    }
    serde_json::Value::Object(map)
}

fn respond_json(stream: &mut TcpStream, status: u16, reason: &str, body: &serde_json::Value) {
    let payload = body.to_string();
    respond_status(
        stream,
        status,
        reason,
        "application/json",
        payload.as_bytes(),
    );
}

fn respond_bytes(stream: &mut TcpStream, status: u16, reason: &str, body: &[u8]) {
    respond_status(stream, status, reason, "application/octet-stream", body);
}

fn respond_status(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    content_type: &str,
    body: &[u8],
) {
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body);
    let _ = stream.flush();
}

/// MD5 of a byte slice, lowercase hex.
pub fn md5_hex(bytes: &[u8]) -> String {
    use md5::Digest as _;
    md5::Md5::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}
