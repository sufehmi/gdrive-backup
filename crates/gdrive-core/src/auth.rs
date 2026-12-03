//! Google OAuth 2.0 (Authorization Code + PKCE) with a loopback redirect.
//!
//! The system browser is used for the consent screen; the app listens on a
//! temporary loopback port and captures the redirect.
//!
//! The only scope ever requested is `drive.readonly` — see [`crate::DRIVE_SCOPE`].

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::time::Duration;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use rand::Rng;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::endpoints;
use crate::DRIVE_SCOPE;

#[derive(Debug, Error)]
pub enum AuthError {
    #[error("failed to bind the loopback callback listener: {0}")]
    Bind(#[source] std::io::Error),
    #[error("callback listener failed: {0}")]
    Io(#[from] std::io::Error),
    #[error("the browser callback did not arrive in time")]
    Timeout,
    #[error("callback did not contain an authorization code")]
    MissingCode,
    #[error("callback state does not match the request (possible CSRF)")]
    StateMismatch,
    #[error("the user denied access to Google Drive")]
    Denied,
    #[error("the OAuth client secret is missing — paste the client secret of your OAuth client into Settings and sign in again")]
    MissingClientSecret,
    #[error("Google rejected the OAuth client — the client id or the client secret is wrong")]
    InvalidClient,
    #[error("http error {status}: {body}")]
    Http { status: u16, body: String },
    #[error("network error: {0}")]
    Network(#[from] reqwest::Error),
    #[error("malformed token response: {0}")]
    Malformed(String),
    #[error("the granted scope '{granted}' is not permitted; only '{allowed}' may be used")]
    ScopeNotAllowed { granted: String, allowed: String },
}

/// PKCE verifier/challenge pair.
#[derive(Debug, Clone)]
pub struct Pkce {
    pub verifier: String,
    pub challenge: String,
}

impl Pkce {
    /// RFC 7636: 43–128 characters from the unreserved set.
    pub fn generate() -> Self {
        let mut rng = rand::thread_rng();
        let bytes: Vec<u8> = (0..64).map(|_| rng.gen::<u8>()).collect();
        let verifier = URL_SAFE_NO_PAD.encode(bytes);
        let challenge = Self::challenge_for(&verifier);
        Self {
            verifier,
            challenge,
        }
    }

    /// S256 challenge: BASE64URL(SHA256(verifier)).
    pub fn challenge_for(verifier: &str) -> String {
        let digest = Sha256::digest(verifier.as_bytes());
        URL_SAFE_NO_PAD.encode(digest)
    }
}

/// A short random anti-CSRF value.
pub fn random_state() -> String {
    let mut rng = rand::thread_rng();
    let bytes: Vec<u8> = (0..24).map(|_| rng.gen::<u8>()).collect();
    URL_SAFE_NO_PAD.encode(bytes)
}

/// Build the URL that is opened in the system browser.
pub fn authorization_url(
    client_id: &str,
    redirect_uri: &str,
    state: &str,
    challenge: &str,
) -> String {
    let mut url = format!(
        "{}?response_type=code&client_id={}&redirect_uri={}&scope={}&code_challenge={}&code_challenge_method=S256&access_type=offline&prompt=consent&state={}",
        endpoints::AUTH,
        urlencode(client_id),
        urlencode(redirect_uri),
        urlencode(DRIVE_SCOPE),
        urlencode(challenge),
        urlencode(state),
    );
    if !url.ends_with('&') {
        url.push('&');
    }
    url
}

/// Minimal percent-encoding (RFC 3986 unreserved set is kept verbatim).
pub fn urlencode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// Parse a query string into key/value pairs.
pub fn parse_query(query: &str) -> HashMap<String, String> {
    query
        .split('&')
        .filter(|p| !p.is_empty())
        .filter_map(|pair| {
            let mut it = pair.splitn(2, '=');
            let k = it.next()?;
            let v = it.next().unwrap_or("");
            Some((urldecode(k), urldecode(v)))
        })
        .collect()
}

/// Reverse of [`urlencode`].
pub fn urldecode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
                match u8::from_str_radix(hex, 16) {
                    Ok(b) => {
                        out.push(b);
                        i += 3;
                    }
                    Err(_) => {
                        out.push(bytes[i]);
                        i += 1;
                    }
                }
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).to_string()
}

/// A temporary loopback listener waiting for the OAuth redirect.
pub struct LoopbackServer {
    listener: TcpListener,
    pub redirect_uri: String,
}

impl LoopbackServer {
    /// Bind an ephemeral port on 127.0.0.1.
    pub fn bind() -> Result<Self, AuthError> {
        let listener = TcpListener::bind("127.0.0.1:0").map_err(AuthError::Bind)?;
        let port = listener.local_addr().map_err(AuthError::Bind)?.port();
        Ok(Self {
            listener,
            redirect_uri: format!("http://127.0.0.1:{port}/oauth2/callback"),
        })
    }

    /// Wait for the browser callback and return the parsed query parameters.
    pub fn wait_for_callback(
        &self,
        timeout: Duration,
    ) -> Result<HashMap<String, String>, AuthError> {
        self.listener.set_nonblocking(true)?;
        let deadline = std::time::Instant::now() + timeout;

        while std::time::Instant::now() < deadline {
            match self.listener.accept() {
                Ok((stream, _)) => {
                    stream.set_nonblocking(false)?;
                    return Self::handle(stream);
                }
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(e) => return Err(AuthError::Io(e)),
            }
        }
        Err(AuthError::Timeout)
    }

    fn handle(mut stream: TcpStream) -> Result<HashMap<String, String>, AuthError> {
        let mut reader = BufReader::new(stream.try_clone()?);
        let mut request_line = String::new();
        reader.read_line(&mut request_line)?;

        // Drain the headers so the browser does not see a connection reset.
        loop {
            let mut line = String::new();
            let n = reader.read_line(&mut line)?;
            if n == 0 || line.trim().is_empty() {
                break;
            }
        }

        let path = request_line.split_whitespace().nth(1).unwrap_or("/");
        let query = path.split_once('?').map(|(_, q)| q).unwrap_or("");
        let params = parse_query(query);

        let body = "<!doctype html><html><head><meta charset=\"utf-8\"><title>gDrive-Backup</title></head>\
<body style=\"font-family:system-ui;padding:3rem;text-align:center\">\
<h2>Login berhasil</h2><p>Anda dapat menutup tab ini dan kembali ke gDrive-Backup.</p></body></html>";
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        let _ = stream.write_all(response.as_bytes());
        let _ = stream.flush();
        Ok(params)
    }
}

/// Tokens returned by Google.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TokenSet {
    pub access_token: String,
    #[serde(default)]
    pub refresh_token: Option<String>,
    #[serde(default)]
    pub scope: String,
    #[serde(default)]
    pub expires_in: i64,
    #[serde(default)]
    pub token_type: String,
    /// Unix timestamp when the access token expires.
    #[serde(default)]
    pub expires_at: i64,
}

impl TokenSet {
    pub fn is_expired(&self, now_unix: i64) -> bool {
        self.expires_at != 0 && now_unix + 60 >= self.expires_at
    }

    /// Reject any token that carries more than the single permitted scope.
    pub fn enforce_scope_policy(&self) -> Result<(), AuthError> {
        let granted = self.scope.trim();
        if granted.is_empty() {
            return Ok(());
        }
        for scope in granted.split_whitespace() {
            if scope != DRIVE_SCOPE {
                return Err(AuthError::ScopeNotAllowed {
                    granted: scope.to_string(),
                    allowed: DRIVE_SCOPE.to_string(),
                });
            }
        }
        Ok(())
    }
}

/// Translate a non-success response from Google's token endpoint into an
/// actionable error.
///
/// The raw body ("invalid_request: client_secret is missing") tells the user
/// nothing about what to fix in the application, so the well-known cases are
/// mapped to messages that name the setting to change.
fn token_endpoint_error(status: reqwest::StatusCode, body: String) -> AuthError {
    if body.contains("access_denied") {
        return AuthError::Denied;
    }
    if body.contains("client_secret is missing") {
        return AuthError::MissingClientSecret;
    }
    if body.contains("invalid_client") {
        return AuthError::InvalidClient;
    }
    AuthError::Http {
        status: status.as_u16(),
        body,
    }
}

/// Google requires the client secret of a Desktop-app OAuth client at the
/// token endpoint (the "optional" column in the reference documentation does
/// not match what the endpoint enforces). Report that locally instead of
/// letting the user complete a whole browser login and fail at the end.
fn require_secret(secret: Option<&str>) -> Result<&str, AuthError> {
    match secret.map(str::trim) {
        Some(s) if !s.is_empty() => Ok(s),
        _ => Err(AuthError::MissingClientSecret),
    }
}

/// Exchange an authorization code for tokens.
pub async fn exchange_code(
    http: &reqwest::Client,
    client_id: &str,
    client_secret: Option<&str>,
    redirect_uri: &str,
    code: &str,
    verifier: &str,
) -> Result<TokenSet, AuthError> {
    let secret = require_secret(client_secret)?;
    let mut form: HashMap<&str, &str> = HashMap::new();
    form.insert("grant_type", "authorization_code");
    form.insert("code", code);
    form.insert("client_id", client_id);
    form.insert("redirect_uri", redirect_uri);
    form.insert("code_verifier", verifier);
    form.insert("client_secret", secret);

    let resp = http
        .post(endpoints::TOKEN)
        .form(&form)
        .send()
        .await
        .map_err(AuthError::Network)?;

    let status = resp.status();
    let body = resp.text().await.map_err(AuthError::Network)?;
    if !status.is_success() {
        return Err(token_endpoint_error(status, body));
    }

    let json: serde_json::Value =
        serde_json::from_str(&body).map_err(|e| AuthError::Malformed(e.to_string()))?;
    let mut tokens = TokenSet {
        access_token: json
            .get("access_token")
            .and_then(|v| v.as_str())
            .ok_or_else(|| AuthError::Malformed("access_token missing".into()))?
            .to_string(),
        refresh_token: json
            .get("refresh_token")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string()),
        scope: json
            .get("scope")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        expires_in: json
            .get("expires_in")
            .and_then(|v| v.as_i64())
            .unwrap_or(3600),
        token_type: json
            .get("token_type")
            .and_then(|v| v.as_str())
            .unwrap_or("Bearer")
            .to_string(),
        expires_at: 0,
    };
    if let Some(scope) = json.get("scope").and_then(|v| v.as_str()) {
        tokens.scope = scope.to_string();
    }
    tokens.expires_at = now_unix() + tokens.expires_in;
    tokens.enforce_scope_policy()?;
    Ok(tokens)
}

/// Refresh an access token using the stored refresh token.
pub async fn refresh_token(
    http: &reqwest::Client,
    client_id: &str,
    client_secret: Option<&str>,
    refresh: &str,
) -> Result<TokenSet, AuthError> {
    let secret = require_secret(client_secret)?;
    let mut form: HashMap<&str, &str> = HashMap::new();
    form.insert("grant_type", "refresh_token");
    form.insert("refresh_token", refresh);
    form.insert("client_id", client_id);
    form.insert("client_secret", secret);

    let resp = http
        .post(endpoints::TOKEN)
        .form(&form)
        .send()
        .await
        .map_err(AuthError::Network)?;

    let status = resp.status();
    let body = resp.text().await.map_err(AuthError::Network)?;
    if !status.is_success() {
        return Err(token_endpoint_error(status, body));
    }

    let json: serde_json::Value =
        serde_json::from_str(&body).map_err(|e| AuthError::Malformed(e.to_string()))?;
    let mut tokens = TokenSet {
        access_token: json
            .get("access_token")
            .and_then(|v| v.as_str())
            .ok_or_else(|| AuthError::Malformed("access_token missing".into()))?
            .to_string(),
        refresh_token: Some(refresh.to_string()),
        scope: json
            .get("scope")
            .and_then(|v| v.as_str())
            .unwrap_or(DRIVE_SCOPE)
            .to_string(),
        expires_in: json
            .get("expires_in")
            .and_then(|v| v.as_i64())
            .unwrap_or(3600),
        token_type: json
            .get("token_type")
            .and_then(|v| v.as_str())
            .unwrap_or("Bearer")
            .to_string(),
        expires_at: 0,
    };
    tokens.expires_at = now_unix() + tokens.expires_in;
    tokens.enforce_scope_policy()?;
    Ok(tokens)
}

/// Revoke the granted tokens (used by "Sign out").
pub async fn revoke(http: &reqwest::Client, token: &str) -> Result<(), AuthError> {
    let resp = http
        .post(endpoints::REVOKE)
        .form(&[("token", token)])
        .send()
        .await
        .map_err(AuthError::Network)?;
    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(AuthError::Http {
            status: status.as_u16(),
            body,
        });
    }
    Ok(())
}

/// Current unix timestamp in seconds.
pub fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkce_challenge_matches_rfc7636_vector() {
        // RFC 7636 Appendix B test vector.
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        let expected = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";
        assert_eq!(Pkce::challenge_for(verifier), expected);
    }

    #[test]
    fn pkce_generated_pair_is_consistent() {
        let pkce = Pkce::generate();
        assert_eq!(pkce.challenge, Pkce::challenge_for(&pkce.verifier));
        assert!(pkce.verifier.len() >= 43 && pkce.verifier.len() <= 128);
    }

    #[test]
    fn authorization_url_requests_only_the_readonly_scope() {
        let url = authorization_url("cid", "http://127.0.0.1:1234/cb", "st8", "chal");
        assert!(url.contains("scope=https%3A%2F%2Fwww.googleapis.com%2Fauth%2Fdrive.readonly"));
        assert!(!url.contains("auth%2Fdrive&"));
        assert!(!url.contains("drive.file"));
        assert!(url.contains("code_challenge_method=S256"));
        assert!(url.contains("access_type=offline"));
        assert!(url.contains("state=st8"));
    }

    #[test]
    fn query_parsing() {
        let q = parse_query("code=abc%2F123&scope=drive.readonly&state=xy");
        assert_eq!(q.get("code").unwrap(), "abc/123");
        assert_eq!(q.get("scope").unwrap(), "drive.readonly");
        assert_eq!(q.get("state").unwrap(), "xy");
    }

    /// Google answers "invalid_request: client_secret is missing" when the
    /// Desktop-app client secret was not sent. The raw body told the user
    /// nothing about what to fix, so the case is mapped to a named error.
    #[test]
    fn token_endpoint_error_names_the_missing_secret() {
        let status = reqwest::StatusCode::BAD_REQUEST;
        let body = r#"{"error":"invalid_request","error_description":"client_secret is missing."}"#;
        let err = token_endpoint_error(status, body.to_string());
        assert!(matches!(err, AuthError::MissingClientSecret));
        assert!(err.to_string().contains("client secret is missing"));
    }

    #[test]
    fn token_endpoint_error_names_a_rejected_client() {
        let status = reqwest::StatusCode::UNAUTHORIZED;
        let body = r#"{"error":"invalid_client","error_description":"Unauthorized"}"#;
        let err = token_endpoint_error(status, body.to_string());
        assert!(matches!(err, AuthError::InvalidClient));
    }

    #[test]
    fn token_endpoint_error_keeps_the_raw_body_for_anything_else() {
        let status = reqwest::StatusCode::BAD_REQUEST;
        let err = token_endpoint_error(status, "something else".to_string());
        match err {
            AuthError::Http { status: s, body } => {
                assert_eq!(s, 400);
                assert_eq!(body, "something else");
            }
            other => panic!("expected the raw http error, got {other}"),
        }
    }

    /// A missing or blank secret is refused locally, so the user is not sent
    /// through a whole browser login that is bound to fail at the end.
    #[test]
    fn a_missing_secret_is_refused_before_any_request() {
        assert!(matches!(
            require_secret(None),
            Err(AuthError::MissingClientSecret)
        ));
        assert!(matches!(
            require_secret(Some("   ")),
            Err(AuthError::MissingClientSecret)
        ));
        assert_eq!(require_secret(Some("secret")).unwrap(), "secret");
    }

    #[test]
    fn scope_policy_rejects_extra_scopes() {
        let ok = TokenSet {
            access_token: "a".into(),
            refresh_token: None,
            scope: "https://www.googleapis.com/auth/drive.readonly".into(),
            expires_in: 3600,
            token_type: "Bearer".into(),
            expires_at: 0,
        };
        assert!(ok.enforce_scope_policy().is_ok());

        let bad = TokenSet {
            scope:
                "https://www.googleapis.com/auth/drive https://www.googleapis.com/auth/drive.readonly"
                    .into(),
            ..ok.clone()
        };
        let err = bad.enforce_scope_policy().unwrap_err().to_string();
        assert!(err.contains("not permitted"), "{err}");
    }

    #[test]
    fn token_expiry_uses_a_safety_margin() {
        let t = TokenSet {
            access_token: "a".into(),
            refresh_token: None,
            scope: String::new(),
            expires_in: 0,
            token_type: "Bearer".into(),
            expires_at: 1000,
        };
        assert!(t.is_expired(950));
        assert!(!t.is_expired(800));
    }

    #[test]
    fn loopback_bind_uses_a_random_port() {
        let server = LoopbackServer::bind().unwrap();
        assert!(server.redirect_uri.starts_with("http://127.0.0.1:"));
        assert!(server.redirect_uri.ends_with("/oauth2/callback"));
        let other = LoopbackServer::bind().unwrap();
        assert_ne!(server.redirect_uri, other.redirect_uri);
    }

    #[test]
    fn loopback_server_captures_the_code() {
        use std::io::Write as _;
        let server = LoopbackServer::bind().unwrap();
        let uri = server.redirect_uri.clone();
        let handle = std::thread::spawn(move || {
            let params = server
                .wait_for_callback(Duration::from_secs(10))
                .expect("callback");
            (params, server)
        });

        // Simulate the browser hitting the redirect URL.
        let addr = uri
            .trim_start_matches("http://")
            .split('/')
            .next()
            .unwrap()
            .to_string();
        std::thread::sleep(Duration::from_millis(200));
        let mut stream = TcpStream::connect(&addr).unwrap();
        stream
            .write_all(
                b"GET /oauth2/callback?code=the-code&state=st HTTP/1.1\r\nHost: localhost\r\n\r\n",
            )
            .unwrap();

        let (params, _server) = handle.join().unwrap();
        assert_eq!(params.get("code").unwrap(), "the-code");
        assert_eq!(params.get("state").unwrap(), "st");
    }

    #[test]
    fn urlencode_roundtrip() {
        let raw = "https://www.googleapis.com/auth/drive.readonly";
        assert_eq!(urldecode(&urlencode(raw)), raw);
        assert_eq!(urlencode("a b"), "a%20b");
    }
}
