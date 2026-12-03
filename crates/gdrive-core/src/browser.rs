//! Opening a URL in the user's default browser.
//!
//! The OAuth consent screen must run in the *system* browser, never in an
//! embedded webview: the user has to see (and can inspect) the Google login
//! page. This module therefore lives in the GUI-independent core crate so it
//! can be unit-tested head-less on any machine.
//!
//! Two rules matter here:
//!
//! * **Never block.** The launcher is spawned detached and is not waited for;
//!   a launcher that hangs must not freeze the application.
//! * **Only `http`/`https`.** Anything else is refused, so a value that
//!   reached this function from a file or a remote response cannot be used to
//!   launch an arbitrary handler (`file://`, `sh://`, …).

use std::process::{Command, Stdio};

/// A program that can open a URL, with the arguments it needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Launcher {
    /// The executable to run.
    pub program: String,
    /// Arguments, in order. The URL is normally the last one.
    pub args: Vec<String>,
}

impl Launcher {
    fn new(program: impl Into<String>, args: &[&str]) -> Self {
        Self {
            program: program.into(),
            args: args.iter().map(|a| (*a).to_string()).collect(),
        }
    }

    /// A short human readable description, used in error messages.
    pub fn describe(&self) -> String {
        if self.args.is_empty() {
            self.program.clone()
        } else {
            format!("{} {}", self.program, self.args.join(" "))
        }
    }
}

/// The launchers to try, in order.
///
/// `browser_env` is the value of the `BROWSER` environment variable; when it
/// is set it wins, because the user configured it explicitly.
pub fn candidates(url: &str, browser_env: Option<&str>) -> Vec<Launcher> {
    let mut list: Vec<Launcher> = Vec::new();

    if let Some(raw) = browser_env.map(str::trim).filter(|s| !s.is_empty()) {
        list.push(from_browser_env(raw, url));
    }

    list.extend(platform_candidates(url));
    list
}

/// Turn a `BROWSER` value into a launcher.
///
/// The value may contain arguments and the `%s` placeholder, e.g.
/// `firefox %s` or `google-chrome --incognito`.
fn from_browser_env(raw: &str, url: &str) -> Launcher {
    let mut parts = raw.split_whitespace();
    let program = parts.next().unwrap_or("").to_string();
    let mut args: Vec<String> = parts.map(|s| s.to_string()).collect();

    if args.iter().any(|a| a == "%s") {
        args = args
            .iter()
            .map(|a| {
                if a == "%s" {
                    url.to_string()
                } else {
                    a.clone()
                }
            })
            .collect();
    } else {
        args.push(url.to_string());
    }

    Launcher { program, args }
}

#[cfg(target_os = "linux")]
fn platform_candidates(url: &str) -> Vec<Launcher> {
    vec![
        Launcher::new("xdg-open", &[url]),
        Launcher::new("gio", &["open", url]),
        Launcher::new("gnome-open", &[url]),
        Launcher::new("kde-open", &[url]),
        Launcher::new("sensible-browser", &[url]),
        Launcher::new("x-www-browser", &[url]),
        Launcher::new("firefox", &[url]),
        Launcher::new("chromium", &[url]),
        Launcher::new("google-chrome", &[url]),
    ]
}

#[cfg(target_os = "macos")]
fn platform_candidates(url: &str) -> Vec<Launcher> {
    vec![Launcher::new("open", &[url])]
}

#[cfg(target_os = "windows")]
fn platform_candidates(url: &str) -> Vec<Launcher> {
    vec![
        Launcher::new("rundll32", &["url.dll,FileProtocolHandler", url]),
        Launcher::new("cmd", &["/C", "start", "", url]),
    ]
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
fn platform_candidates(url: &str) -> Vec<Launcher> {
    vec![Launcher::new("xdg-open", &[url])]
}

/// Open `url` in the user's default browser.
///
/// The launcher is started detached and the function returns as soon as the
/// process exists — it never waits for the browser to close. When several
/// launchers are available the first one that starts is used.
///
/// Returns the description of the launcher that was used.
pub fn open_url(url: &str) -> Result<String, String> {
    let url = url.trim();
    if url.is_empty() {
        return Err("no URL to open".into());
    }
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return Err(format!(
            "refusing to open '{url}': only http and https URLs are allowed"
        ));
    }

    let browser_env = std::env::var("BROWSER").ok();
    let mut failures: Vec<String> = Vec::new();

    for launcher in candidates(url, browser_env.as_deref()) {
        match spawn(&launcher) {
            Ok(()) => return Ok(launcher.describe()),
            Err(e) => failures.push(format!("{} ({e})", launcher.describe())),
        }
    }

    if failures.is_empty() {
        Err("no browser launcher is available on this system".into())
    } else {
        Err(format!(
            "no browser could be launched, tried: {}",
            failures.join(", ")
        ))
    }
}

/// Open a local path (a folder) in the OS file manager.
///
/// The path is handed to the same launcher chain as a URL, but without the
/// `http`/`https` restriction: only a path that the application itself
/// constructed (the configured backup folder) is ever passed here.
pub fn open_path(path: &str) -> Result<String, String> {
    let path = path.trim();
    if path.is_empty() {
        return Err("no path to open".into());
    }
    if path.contains('\0') {
        return Err("path contains a NUL byte".into());
    }

    let mut failures: Vec<String> = Vec::new();

    for launcher in path_candidates(path) {
        match spawn(&launcher) {
            Ok(()) => return Ok(launcher.describe()),
            Err(e) => failures.push(format!("{} ({e})", launcher.describe())),
        }
    }

    if failures.is_empty() {
        Err("no file manager is available on this system".into())
    } else {
        Err(format!(
            "the folder could not be opened, tried: {}",
            failures.join(", ")
        ))
    }
}

/// The launchers to try for a local folder, in order.
///
/// Unlike URLs, a folder is *not* handed to `$BROWSER`: that variable names a
/// web browser, and the destination belongs in the file manager.
fn path_candidates(path: &str) -> Vec<Launcher> {
    platform_path_candidates(path)
}

#[cfg(target_os = "linux")]
fn platform_path_candidates(path: &str) -> Vec<Launcher> {
    vec![
        Launcher::new("xdg-open", &[path]),
        Launcher::new("gio", &["open", path]),
        Launcher::new("gnome-open", &[path]),
        Launcher::new("kde-open", &[path]),
        Launcher::new("nautilus", &[path]),
        Launcher::new("dolphin", &[path]),
        Launcher::new("thunar", &[path]),
        Launcher::new("explorer.exe", &[path]),
    ]
}

#[cfg(target_os = "macos")]
fn platform_path_candidates(path: &str) -> Vec<Launcher> {
    vec![Launcher::new("open", &[path])]
}

#[cfg(target_os = "windows")]
fn platform_path_candidates(path: &str) -> Vec<Launcher> {
    vec![
        Launcher::new("explorer", &[path]),
        Launcher::new("cmd", &["/C", "start", "", path]),
    ]
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
fn platform_path_candidates(path: &str) -> Vec<Launcher> {
    vec![Launcher::new("xdg-open", &[path])]
}

/// Start the launcher without waiting for it.
///
/// The child is reaped on a helper thread: on Unix a child that is never
/// waited for stays as a zombie for the lifetime of the app. Reaping happens
/// off-thread precisely so a launcher that hangs cannot stall the caller.
fn spawn(launcher: &Launcher) -> std::io::Result<()> {
    let mut child = Command::new(&launcher.program)
        .args(&launcher.args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;

    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn candidates_start_with_the_browser_environment_variable() {
        let list = candidates("https://example.com", Some("firefox %s"));
        assert_eq!(list[0].program, "firefox");
        assert_eq!(list[0].args, vec!["https://example.com"]);
    }

    #[test]
    fn browser_environment_placeholder_is_replaced() {
        let list = candidates("https://example.com", Some("google-chrome --incognito %s"));
        assert_eq!(list[0].program, "google-chrome");
        assert_eq!(
            list[0].args,
            vec!["--incognito".to_string(), "https://example.com".to_string()]
        );
    }

    #[test]
    fn browser_environment_without_arguments_gets_the_url_appended() {
        let list = candidates("https://example.com", Some("firefox"));
        assert_eq!(list[0].args, vec!["https://example.com"]);
    }

    #[test]
    fn empty_browser_environment_is_ignored() {
        let list = candidates("https://example.com", Some("   "));
        assert!(!list.is_empty());
        assert_ne!(list[0].program, "");
    }

    #[test]
    fn platform_candidates_always_include_a_known_launcher() {
        let list = candidates("https://example.com", None);
        assert!(!list.is_empty());
        assert!(list
            .iter()
            .all(|l| l.args.iter().any(|a| a == "https://example.com")));
    }

    #[test]
    fn only_http_and_https_urls_are_accepted() {
        let err = open_url("file:///etc/passwd").unwrap_err();
        assert!(err.contains("only http and https"), "{err}");
        let err = open_url("sh -c 'touch /tmp/pwn'").unwrap_err();
        assert!(err.contains("only http and https"), "{err}");
        let err = open_url("").unwrap_err();
        assert!(err.contains("no URL"), "{err}");
    }

    #[test]
    fn path_candidates_ignore_the_browser_environment_variable() {
        // `$BROWSER` names a web browser; a local folder belongs in the file
        // manager, so it must not end up in the browser candidate list.
        let list = path_candidates("/home/user/DriveBackup");
        assert!(!list.is_empty());
        assert!(
            list.iter()
                .all(|l| !l.program.contains("firefox") && !l.program.contains("chrome")),
            "a browser was used to open a folder: {list:?}"
        );
        assert!(list
            .iter()
            .all(|l| l.args.iter().any(|a| a == "/home/user/DriveBackup")));
    }

    #[test]
    fn open_path_rejects_empty_and_nul_paths() {
        let err = open_path("   ").unwrap_err();
        assert!(err.contains("no path"), "{err}");
        let err = open_path("/tmp/\0bad").unwrap_err();
        assert!(err.contains("NUL"), "{err}");
    }

    #[test]
    fn open_url_does_not_accept_local_file_urls() {
        // `file://` must not go through the URL launcher chain; the local
        // backup folder is opened with `open_path` instead.
        let err = open_url("file:///home/user/backup").unwrap_err();
        assert!(err.contains("only http and https"), "{err}");
    }

    #[test]
    fn describe_mentions_the_program() {
        let l = Launcher::new("xdg-open", &["https://example.com"]);
        assert_eq!(l.describe(), "xdg-open https://example.com");
        let l = Launcher::new("firefox", &[]);
        assert_eq!(l.describe(), "firefox");
    }

    /// A launcher is really executed and receives the URL.
    ///
    /// This is the behaviour the "Sign in with Google" button depends on: on
    /// Linux the system browser has to be started with the OAuth URL.
    #[test]
    fn open_url_really_launches_a_program_with_the_url() {
        use std::sync::{Mutex, MutexGuard, OnceLock};

        // The environment is process-wide, so only one test may change it.
        static ENV_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        let _guard: MutexGuard<()> = ENV_LOCK.get_or_init(|| Mutex::new(())).lock().unwrap();

        let dir = std::env::temp_dir().join(format!("gdrive-browser-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let marker = dir.join("launched.txt");
        let script = dir.join("fake-browser.sh");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\n",
                marker.display()
            ),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        let previous = std::env::var("BROWSER").ok();
        std::env::set_var("BROWSER", &script);

        let result = open_url("https://accounts.google.com/o/oauth2/v2/auth?client_id=test");

        match previous {
            Some(v) => std::env::set_var("BROWSER", v),
            None => std::env::remove_var("BROWSER"),
        }

        assert!(result.is_ok(), "the launcher was not started: {result:?}");

        // The launcher runs detached, so give it a moment to write the file.
        let mut args = String::new();
        for _ in 0..50 {
            if let Ok(text) = std::fs::read_to_string(&marker) {
                if !text.trim().is_empty() {
                    args = text;
                    break;
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }

        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            args.contains("https://accounts.google.com/o/oauth2/v2/auth?client_id=test"),
            "the launcher did not receive the URL, got: {args:?}"
        );
    }
}
