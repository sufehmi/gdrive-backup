//! GUI-independent core of **gDrive-Backup**.
//!
//! Everything in this crate is free of Tauri/GTK/webkit dependencies so it can be
//! unit-tested head-less on any machine (CI, servers, CI runners for Windows/macOS).
//!
//! # Google Drive access policy (mandatory, see README)
//!
//! * The only OAuth scope used is `https://www.googleapis.com/auth/drive.file`.
//! * Nothing in this crate deletes, trashes, unshares or overwrites content that the
//!   app did not create — see [`drive::DriveClient`], which simply has no such method.
//! * The only write path is *creating a new backup file/folder inside the destination
//!   folder owned by the app*.

pub mod auth;
pub mod backup;
pub mod config;
pub mod diff;
pub mod drive;
pub mod scheduler;
pub mod state;
pub mod updater;

pub use backup::{RunReport, RunRequest};
pub use config::{Config, ConfigError, Frequency};
pub use diff::{DiffPlan, FileFingerprint, FileVerdict};
pub use drive::{DriveClient, DriveError, UploadOutcome};
pub use scheduler::{next_run, NextRun};
pub use state::{StateEntry, StateError, StateStore};
pub use updater::{UpdateStatus, Updater};

/// The one and only OAuth scope this application is allowed to request.
pub const DRIVE_SCOPE: &str = "https://www.googleapis.com/auth/drive.file";

/// Google OAuth endpoints (desktop-app client, loopback redirect).
pub mod endpoints {
    pub const AUTH: &str = "https://accounts.google.com/o/oauth2/v2/auth";
    pub const TOKEN: &str = "https://oauth2.googleapis.com/token";
    pub const REVOKE: &str = "https://oauth2.googleapis.com/revoke";
}

/// Drive API endpoints.
pub mod drive_endpoints {
    pub const FILES: &str = "https://www.googleapis.com/drive/v3/files";
    pub const UPLOAD: &str = "https://www.googleapis.com/upload/drive/v3/files";
    pub const ABOUT: &str = "https://www.googleapis.com/drive/v3/about";
}

/// Folder name used under the user's Drive root for all backups of this machine.
pub const DEFAULT_DEST_PREFIX: &str = "gDrive-Backup";
