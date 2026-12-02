//! End-to-end test of the Drive client against a local mock Drive server.
//!
//! Nothing here touches the real Google Drive: a tiny HTTP server stands in for
//! the API and records every request, so the test can prove that
//!
//! * folders are resolved (read) and created when missing,
//! * a file is uploaded with the resumable protocol and the MD5 is verified,
//! * the client never issues a destructive request.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread;

use gdrive_core::drive::DriveClient;

/// A request captured by the mock server.
#[derive(Debug, Clone)]
struct Captured {
    method: String,
    path: String,
    #[allow(dead_code)]
    body: Vec<u8>,
}

/// The behaviour the mock server should answer with.
#[derive(Clone)]
struct MockConfig {
    port: u16,
    /// Existing children returned by the metadata list endpoint:
    /// (id, name, mimeType).
    children: Vec<(String, String, String)>,
    /// MD5 the mock reports for the uploaded file.
    upload_md5: String,
}

struct MockServer {
    port: u16,
    requests: Arc<Mutex<Vec<Captured>>>,
}

fn start_mock(config: MockConfig) -> MockServer {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock");
    let port = listener.local_addr().expect("addr").port();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let sink = requests.clone();
    let config = MockConfig { port, ..config };

    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { continue };
            let config = config.clone();
            let sink = sink.clone();
            thread::spawn(move || handle(stream, &config, &sink));
        }
    });

    MockServer { port, requests }
}

fn handle(mut stream: TcpStream, config: &MockConfig, sink: &Arc<Mutex<Vec<Captured>>>) {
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
        body: body.clone(),
    });

    // --- routing ---------------------------------------------------------
    if method == "GET" && path.ends_with("/files") {
        // Metadata list: honour the `name='…'` filter like the real API does.
        let decoded = gdrive_core::auth::urldecode(&query);
        let wanted = decoded
            .split("name='")
            .nth(1)
            .and_then(|rest| rest.split('\'').next())
            .map(|s| s.to_string());
        let files: Vec<serde_json::Value> = config
            .children
            .iter()
            .filter(|(_, name, _)| match &wanted {
                Some(w) => w == name,
                None => true,
            })
            .map(|(id, name, mime)| {
                serde_json::json!({
                    "id": id, "name": name, "mimeType": mime, "parents": ["root"]
                })
            })
            .collect();
        respond(
            &mut stream,
            json_response(200, &serde_json::json!({"files": files})),
        );
        return;
    }

    if method == "POST" && path.ends_with("/upload/drive/v3/files") {
        let location = format!("http://127.0.0.1:{}/session", config.port);
        let head = format!(
            "HTTP/1.1 200 OK\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
        let _ = stream.write_all(head.as_bytes());
        let _ = stream.flush();
        return;
    }

    if method == "POST" && path.ends_with("/files") {
        // Folder creation.
        let parsed: serde_json::Value =
            serde_json::from_slice(&body).unwrap_or(serde_json::json!({}));
        let name = parsed
            .get("name")
            .and_then(|n| n.as_str())
            .unwrap_or("folder")
            .to_string();
        respond(
            &mut stream,
            json_response(
                200,
                &serde_json::json!({
                    "id": format!("folder-{name}"),
                    "name": name,
                    "mimeType": "application/vnd.google-apps.folder",
                    "parents": ["root"]
                }),
            ),
        );
        return;
    }

    if method == "PUT" && path == "/session" {
        respond(
            &mut stream,
            json_response(
                200,
                &serde_json::json!({
                    "id": "file-1",
                    "name": "file.txt",
                    "md5Checksum": config.upload_md5,
                }),
            ),
        );
        return;
    }

    respond(
        &mut stream,
        json_response(404, &serde_json::json!({"error": "not found"})),
    );
}

fn respond(stream: &mut TcpStream, response: String) {
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.flush();
}

fn json_response(status: u16, body: &serde_json::Value) -> String {
    let payload = body.to_string();
    let reason = match status {
        200 => "OK",
        404 => "Not Found",
        _ => "Error",
    };
    format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
        payload.len()
    )
}

fn md5_hex(bytes: &[u8]) -> String {
    use md5::Digest as _;
    let digest = md5::Md5::digest(bytes);
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

#[tokio::test]
async fn uploads_through_a_mock_drive_without_destructive_calls() {
    let content = b"hello incremental backup";
    let md5 = md5_hex(content);

    let dir = tempfile::tempdir().expect("tmpdir");
    let file = dir.path().join("file.txt");
    std::fs::write(&file, content).expect("write file");

    let server = start_mock(MockConfig {
        port: 0,
        children: vec![(
            "existing-folder".into(),
            "docs".into(),
            "application/vnd.google-apps.folder".into(),
        )],
        upload_md5: md5.clone(),
    });

    let api_base = format!("http://127.0.0.1:{}/drive/v3/files", server.port);
    let upload_base = format!("http://127.0.0.1:{}/upload/drive/v3/files", server.port);

    let http = reqwest::Client::new();
    let client = DriveClient::new(http, "test-token").with_base_urls(&api_base, &upload_base);

    // An existing folder is reused, never re-created.
    let mut cache = Default::default();
    let parent = client
        .ensure_folder_path("root", "docs", &mut cache)
        .await
        .expect("resolve folder");
    assert_eq!(parent, "existing-folder");

    // A missing folder is created.
    let created = client
        .ensure_folder_path("root", "new-folder", &mut cache)
        .await
        .expect("create folder");
    assert_eq!(created, "folder-new-folder");

    let outcome = client
        .upload_file(&file, "file.txt", &parent, |_| {})
        .await
        .expect("upload");
    assert_eq!(outcome.file_id, "file-1");
    assert_eq!(outcome.bytes, content.len() as u64);
    assert_eq!(outcome.drive_md5.as_deref(), Some(md5.as_str()));

    let captured = server.requests.lock().unwrap().clone();
    assert!(!captured.is_empty(), "the mock server saw no request");
    for req in &captured {
        assert_ne!(
            req.method, "DELETE",
            "the client must never delete anything"
        );
        assert_ne!(
            req.method, "PATCH",
            "the client must never patch existing files"
        );
        assert!(
            !req.path.contains("trash") && !req.path.contains("delete"),
            "destructive endpoint called: {}",
            req.path
        );
    }
}
