//! End-to-end test of a complete incremental backup run against a mock Drive.
//!
//! Three runs are performed:
//!
//! 1. the first run uploads every file,
//! 2. the second run uploads nothing (state was saved),
//! 3. after changing one file, only that file is uploaded again.
//!
//! The mock server computes the MD5 of what it receives, so the client's
//! checksum verification is exercised with real content.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use gdrive_core::backup::{run_pass, RunRequest};
use gdrive_core::config::{BackupConfig, Config, ScheduleConfig};
use gdrive_core::drive::DriveClient;
use gdrive_core::state::StateStore;

#[derive(Clone)]
struct Captured {
    method: String,
    path: String,
}

struct Mock {
    port: u16,
    requests: Arc<Mutex<Vec<Captured>>>,
    counter: Arc<AtomicUsize>,
}

fn start_mock() -> Mock {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let requests: Arc<Mutex<Vec<Captured>>> = Arc::new(Mutex::new(Vec::new()));
    let counter = Arc::new(AtomicUsize::new(0));

    let sink = requests.clone();
    let ids = counter.clone();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { continue };
            let sink = sink.clone();
            let ids = ids.clone();
            thread::spawn(move || handle(stream, &sink, &ids, port));
        }
    });

    Mock {
        port,
        requests,
        counter,
    }
}

fn handle(
    mut stream: TcpStream,
    sink: &Arc<Mutex<Vec<Captured>>>,
    ids: &Arc<AtomicUsize>,
    port: u16,
) {
    let mut reader = BufReader::new(stream.try_clone().expect("clone"));
    let mut request_line = String::new();
    if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
        return;
    }
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let target = parts.next().unwrap_or("/").to_string();
    let path = target.split('?').next().unwrap_or("/").to_string();

    let mut headers = HashMap::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            break;
        }
        let line = line.trim_end();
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

    sink.lock().unwrap().push(Captured {
        method: method.clone(),
        path: path.clone(),
    });

    if method == "GET" {
        // No existing children: every folder must be created.
        return respond(&mut stream, &serde_json::json!({"files": []}));
    }
    if method == "POST" && path.starts_with("/upload/") {
        let id = ids.fetch_add(1, Ordering::SeqCst) + 1;
        let head = format!(
            "HTTP/1.1 200 OK\r\nLocation: http://127.0.0.1:{port}/session/{id}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
        let _ = stream.write_all(head.as_bytes());
        return;
    }
    if method == "POST" {
        let id = ids.fetch_add(1, Ordering::SeqCst) + 1;
        return respond(
            &mut stream,
            &serde_json::json!({
                "id": format!("folder-{id}"),
                "name": "folder",
                "mimeType": "application/vnd.google-apps.folder",
                "parents": ["root"]
            }),
        );
    }
    if method == "PUT" && path.starts_with("/session/") {
        let id = ids.fetch_add(1, Ordering::SeqCst) + 1;
        return respond(
            &mut stream,
            &serde_json::json!({
                "id": format!("file-{id}"),
                "name": "uploaded",
                "md5Checksum": md5_hex(&body),
            }),
        );
    }
    respond(&mut stream, &serde_json::json!({"error": "not found"}));
}

fn respond(stream: &mut TcpStream, body: &serde_json::Value) {
    let payload = body.to_string();
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
        payload.len()
    );
    let _ = stream.write_all(head.as_bytes());
}

fn md5_hex(bytes: &[u8]) -> String {
    use md5::Digest as _;
    md5::Md5::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn test_config(source: &std::path::Path) -> Config {
    Config {
        backup: BackupConfig {
            sources: vec![source.to_path_buf()],
            destination_folder_path: "Backups/Test".into(),
            preserve_permissions: false,
            follow_symlinks: false,
            max_file_size_mb: 10,
            include_all: true,
            ..Default::default()
        },
        schedule: ScheduleConfig::default(),
        app: Default::default(),
        google: Default::default(),
    }
}

/// Perform one complete backup pass against the mock Drive.
async fn run_once(
    client: &DriveClient,
    config: &Config,
    state: &mut StateStore,
    lock_path: &std::path::Path,
) -> Result<gdrive_core::backup::RunReport, String> {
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
async fn incremental_runs_upload_only_new_and_changed_files() {
    let dir = tempfile::tempdir().expect("tmpdir");
    let source = dir.path().join("source");
    std::fs::create_dir_all(&source).expect("source dir");
    std::fs::write(source.join("a.txt"), b"alpha").expect("a");
    std::fs::write(source.join("b.txt"), b"bravo").expect("b");

    let mock = start_mock();
    let client = DriveClient::new(reqwest::Client::new(), "test-token").with_base_urls(
        &format!("http://127.0.0.1:{}/drive/v3/files", mock.port),
        &format!("http://127.0.0.1:{}/upload/drive/v3/files", mock.port),
    );

    let config = test_config(&source);
    let state_path = dir.path().join("state.json");
    let lock_path = dir.path().join("run.lock");

    // --- run 1: everything is new --------------------------------------------
    let mut state = StateStore::load(&state_path).expect("load state");
    let report = run_once(&client, &config, &mut state, &lock_path)
        .await
        .expect("first run");
    assert_eq!(report.files_uploaded, 2, "both files must be uploaded");
    assert_eq!(report.errors, Vec::<String>::new(), "no errors expected");
    assert_eq!(state.len(), 2);
    assert!(state_path.exists(), "state.json must be persisted");

    // --- run 2: nothing changed ----------------------------------------------
    let mut state = StateStore::load(&state_path).expect("reload state");
    let report = run_once(&client, &config, &mut state, &lock_path)
        .await
        .expect("second run");
    assert_eq!(report.files_uploaded, 0, "no file may be re-uploaded");
    assert_eq!(report.files_unchanged, 2);

    // --- run 3: one file changed ---------------------------------------------
    std::fs::write(source.join("a.txt"), b"alpha, but longer now").expect("modify a");
    let mut state = StateStore::load(&state_path).expect("reload state");
    let report = run_once(&client, &config, &mut state, &lock_path)
        .await
        .expect("third run");
    assert_eq!(
        report.files_uploaded, 1,
        "only the changed file is uploaded again"
    );
    assert_eq!(report.files_unchanged, 1);

    // --- the client never performs a destructive request ----------------------
    let requests = mock.requests.lock().unwrap().clone();
    assert!(requests.len() > 4, "the mock did not see enough traffic");
    for request in &requests {
        assert!(
            request.method == "GET" || request.method == "POST" || request.method == "PUT",
            "unexpected HTTP method: {} {}",
            request.method,
            request.path
        );
        assert!(
            !request.path.contains("trash") && !request.path.contains("delete"),
            "destructive endpoint: {}",
            request.path
        );
    }
    assert!(mock.counter.load(Ordering::SeqCst) >= 3);
}
