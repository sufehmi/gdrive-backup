//! Change detection for a **Drive → local** backup.
//!
//! The remote side is the source of truth. For every item of the Drive listing we
//! decide whether it has to be downloaded:
//!
//! 1. *fast path* — the Drive id, size and `modifiedTime` match the previous run →
//!    **skip** (nothing is downloaded),
//! 2. *certainty* — the `modifiedTime` moved but the Drive `md5Checksum` is unchanged
//!    → **skip** (only metadata changed),
//! 3. otherwise → **download**.
//!
//! Items that disappeared from Drive are reported as such and their **local copy is
//! kept** — nothing is ever deleted locally because of a remote change.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use sha2::Digest;

use crate::config::{WorkspaceExport, DEFAULT_EXCLUDES};
use crate::state::{StateEntry, StateStore};

/// One item of the remote source tree, with its path relative to the source root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteEntry {
    /// Stable Drive file id. This is the **state key**, so it identifies the item
    /// even when it is renamed on Drive.
    pub drive_file_id: String,
    /// The Drive id whose bytes are downloaded. Equal to `drive_file_id` for normal
    /// files; for a followed shortcut it is the id of the shortcut's target.
    pub source_id: String,
    /// File name as shown in Drive.
    pub name: String,
    /// Path relative to the source root, `/`-separated, already sanitised.
    pub rel_path: String,
    /// Size in bytes (0 for Workspace documents, which have no binary size).
    pub size: u64,
    /// Drive `modifiedTime`.
    pub modified_time: Option<String>,
    /// Drive `md5Checksum` (absent for Workspace documents).
    pub drive_md5: Option<String>,
    /// Drive mime type.
    pub mime_type: String,
    /// True for Google-native documents (Docs, Sheets, Slides, Drawings, ...).
    pub is_workspace_doc: bool,
}

/// One file that has to be downloaded in this run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadTarget {
    /// State key of the item (the shortcut id for a followed shortcut).
    pub drive_file_id: String,
    /// The Drive id whose bytes are downloaded.
    pub source_id: String,
    pub name: String,
    /// Logical path relative to the destination folder, derived from the Drive
    /// tree. This is *not* necessarily where the file is written.
    pub rel_path: String,
    /// Path (relative to the destination folder) the copy is actually written to.
    ///
    /// It differs from `rel_path` when the normal destination is occupied by a
    /// file the application does not own — the copy then goes to
    /// `<name>.from-drive` so that nothing of the user is overwritten.
    pub write_rel_path: String,
    pub size: u64,
    pub modified_time: Option<String>,
    pub drive_md5: Option<String>,
    pub mime_type: String,
    /// The mime type that is **asked for** when the item is exported
    /// (`None` → plain download).
    ///
    /// It is normally the configured format. It is the format of the last run
    /// when Drive refused the configured format then: asking for the fallback
    /// again would pay the refusal a second time.
    pub export_mime: Option<String>,
    /// The mime type that was **configured** for this kind of document.
    ///
    /// It is remembered in the state, so a change of the configuration is told
    /// apart from a fallback Drive chose on its own.
    pub export_requested_mime: Option<String>,
    /// The mime type the local file name is derived from.
    ///
    /// Normally the same as `export_mime`, but a document Drive refuses in the
    /// configured format is written in a fallback format — the name follows the
    /// format that was really written, and this field remembers what the name
    /// was built from.
    pub export_path_mime: Option<String>,
    /// The mime type the copy was really written in.
    ///
    /// It is only known after the download: Drive may refuse the requested
    /// format and write the document in a fallback format instead. The state
    /// records it, so the next run keeps the format — and the name — the copy
    /// already has.
    pub export_actual_mime: Option<String>,
    /// SHA-256 of the copy of the previous run, when there was one.
    ///
    /// It tells the application apart from a file of the user that sits at the
    /// same path.
    pub previous_local_sha256: Option<String>,
    /// True when the copy is written next to an existing file instead of over it.
    pub local_conflict: bool,
}

/// Why an item was not downloaded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SkipReason {
    /// Matched an exclude pattern.
    Excluded,
    /// Bigger than the configured limit.
    TooLarge,
    /// A Workspace document and exporting is disabled.
    WorkspaceNotExported,
    /// The Drive export of this document is not available.
    NotExportable,
}

/// The outcome of comparing the Drive listing against the local state.
#[derive(Debug, Clone, Default)]
pub struct DownloadPlan {
    /// Items that must be downloaded, in listing order.
    pub downloads: Vec<DownloadTarget>,
    /// Drive ids that are unchanged since the last successful download.
    pub unchanged: Vec<String>,
    /// Drive ids that are no longer on Drive (their local copy is kept).
    pub gone_from_drive: Vec<String>,
    /// Items skipped for a reason, with that reason.
    pub skipped: Vec<(String, SkipReason)>,
    /// Items whose local copy already had the right content and was therefore
    /// adopted instead of downloaded.
    pub adopted: Vec<StateEntry>,
    /// Total number of files considered.
    pub total_files: usize,
    /// Total bytes of the files that must be downloaded.
    pub total_bytes: u64,
}

/// Options controlling the comparison.
#[derive(Debug, Clone)]
pub struct DiffOptions {
    pub exclude_globs: Vec<String>,
    /// 0 = unlimited.
    pub max_file_size_mb: u64,
    pub workspace_export: WorkspaceExport,
    pub export_docs_mime: String,
    pub export_sheets_mime: String,
    pub export_slides_mime: String,
    pub export_drawings_mime: String,
}

impl Default for DiffOptions {
    fn default() -> Self {
        Self {
            exclude_globs: DEFAULT_EXCLUDES.iter().map(|s| (*s).to_string()).collect(),
            max_file_size_mb: 0,
            workspace_export: WorkspaceExport::Binary,
            export_docs_mime: "application/vnd.oasis.opendocument.text".into(),
            export_sheets_mime: "application/vnd.oasis.opendocument.spreadsheet".into(),
            export_slides_mime: "application/vnd.oasis.opendocument.presentation".into(),
            export_drawings_mime: "image/png".into(),
        }
    }
}

/// Compute the SHA-256 and MD5 of a file in a single read pass.
pub fn hash_file(path: &Path) -> std::io::Result<(String, String)> {
    let mut file = fs::File::open(path)?;
    let mut sha = sha2::Sha256::new();
    let mut md5 = md5::Md5::new();
    let mut buf = vec![0u8; 128 * 1024];
    loop {
        let n = std::io::Read::read(&mut file, &mut buf)?;
        if n == 0 {
            break;
        }
        sha.update(&buf[..n]);
        md5.update(&buf[..n]);
    }
    Ok((hex(&sha.finalize()), hex(&md5.finalize())))
}

fn hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

/// A single glob pattern from the configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pattern {
    components: Vec<String>,
    /// Patterns without a `/` match a file/directory name at any depth.
    match_basename: bool,
    /// Patterns ending with `/` only match directories.
    dir_only: bool,
}

impl Pattern {
    pub fn parse(raw: &str) -> Self {
        let trimmed = raw.trim();
        let dir_only = trimmed.ends_with('/');
        let body = trimmed.trim_end_matches('/');
        let match_basename = !body.contains('/');
        Self {
            components: body
                .split('/')
                .filter(|c| !c.is_empty())
                .map(|c| c.to_string())
                .collect(),
            match_basename,
            dir_only,
        }
    }

    /// Does this pattern match the given path (relative, `/`-separated)?
    pub fn matches(&self, rel_path: &str, is_dir: bool) -> bool {
        if self.dir_only && !is_dir {
            return false;
        }
        if self.match_basename {
            return rel_path
                .split('/')
                .any(|comp| component_matches(&self.components[0], comp));
        }
        let path_parts: Vec<&str> = rel_path.split('/').collect();
        match_components(&self.components, &path_parts)
    }
}

/// Glob matching for a single path component: `*` and `?` are supported.
fn component_matches(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    fn helper(p: &[char], t: &[char]) -> bool {
        if p.is_empty() {
            return t.is_empty();
        }
        match p[0] {
            '*' => {
                for i in 0..=t.len() {
                    if helper(&p[1..], &t[i..]) {
                        return true;
                    }
                }
                false
            }
            '?' => !t.is_empty() && helper(&p[1..], &t[1..]),
            c => !t.is_empty() && t[0] == c && helper(&p[1..], &t[1..]),
        }
    }
    helper(&p, &t)
}

/// Match pattern components against path components, `**` matching any depth.
fn match_components(pattern: &[String], path: &[&str]) -> bool {
    if pattern.is_empty() {
        return path.is_empty();
    }
    if pattern[0] == "**" {
        if match_components(&pattern[1..], path) {
            return true;
        }
        if !path.is_empty() {
            return match_components(pattern, &path[1..]);
        }
        return false;
    }
    if path.is_empty() {
        return false;
    }
    component_matches(&pattern[0], path[0]) && match_components(&pattern[1..], &path[1..])
}

/// Characters that are illegal in a file name on Windows (and mostly harmless but
/// confusing elsewhere).
const ILLEGAL_CHARS: [char; 9] = ['\\', '/', ':', '*', '?', '"', '<', '>', '|'];

/// Windows reserved device names (case-insensitive, without extension).
const RESERVED_NAMES: [&str; 22] = [
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// Linux limits every path component to 255 bytes (`NAME_MAX`).
///
/// The limit counts **bytes**, not characters: a name of 200 accented
/// characters is 400 bytes long and is rejected by the kernel with
/// `File name too long (os error 36)`.
const NAME_MAX: usize = 255;

/// Room kept free in a path component for the suffixes that are added to it
/// later on: the export extension, the drive-id suffix (` (abc12345)`), the
/// conflict marker (`.from-drive.999`) and the `.part` suffix of a running
/// download.
const NAME_RESERVED: usize = 40;

/// Make a Drive name safe as a local file name.
///
/// Illegal characters are replaced by `_`, trailing dots and spaces are removed
/// (Windows does not allow them), reserved device names get an underscore prefix and
/// an empty name becomes `unnamed`.
///
/// A name that is too long for the filesystem is shortened (see
/// [`truncate_component`]).
pub fn sanitize_component(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| {
            if c.is_control() || ILLEGAL_CHARS.contains(&c) {
                '_'
            } else {
                c
            }
        })
        .collect();
    let trimmed = cleaned.trim_end_matches(['.', ' ']).trim().to_string();
    if trimmed.is_empty() {
        return "unnamed".into();
    }
    let stem = trimmed.split('.').next().unwrap_or(&trimmed);
    let candidate = if RESERVED_NAMES.iter().any(|r| r.eq_ignore_ascii_case(stem)) {
        format!("_{trimmed}")
    } else {
        trimmed
    };
    truncate_component(candidate)
}

/// Shorten a path component to what the filesystem accepts.
///
/// The limit is counted in bytes, so the cut happens on a UTF-8 character
/// boundary — never in the middle of a multi-byte character.
///
/// The shortened name keeps a short fingerprint of the original at its end.
/// Two different names that share a long prefix therefore still produce two
/// different files, and the name stays the same from run to run: the
/// fingerprint is derived from the name itself, not from a counter.
fn truncate_component(name: String) -> String {
    let budget = NAME_MAX - NAME_RESERVED;
    if name.len() <= budget {
        return name;
    }
    let digest = sha2::Sha256::digest(name.as_bytes());
    let suffix = format!("~{}", &hex(&digest)[..8]);

    // The extension is kept: the file must still claim the format it has.
    // Only the *stem* is shortened.
    let (stem, ext) = match name.rsplit_once('.') {
        Some((stem, ext))
            if !stem.is_empty()
                && ext.len() <= 10
                && ext.chars().all(|c| c.is_ascii_alphanumeric()) =>
        {
            (stem.to_string(), Some(ext.to_string()))
        }
        _ => (name.clone(), None),
    };
    let ext_len = ext.as_ref().map(|e| e.len() + 1).unwrap_or(0);
    let room = budget - suffix.len() - ext_len;
    let mut cut = room.min(stem.len());
    while cut > 0 && !stem.is_char_boundary(cut) {
        cut -= 1;
    }
    let mut shortened = format!("{}{}", &stem[..cut], suffix);
    if let Some(ext) = ext {
        shortened.push('.');
        shortened.push_str(&ext);
    }
    shortened
}

/// Sanitise a whole relative path, component by component.
pub fn sanitize_rel_path(rel_path: &str) -> String {
    rel_path
        .split('/')
        .filter(|c| !c.is_empty())
        .map(sanitize_component)
        .collect::<Vec<_>>()
        .join("/")
}

/// Resolve name collisions between two Drive items mapping to the same local path.
///
/// The second item gets a ` (<drive id>)` suffix so both survive. The comparison is
/// case-folded because the destination filesystem may be case-insensitive.
pub fn unique_rel_path(
    rel_path: &str,
    drive_file_id: &str,
    taken: &mut HashMap<String, String>,
) -> String {
    let key = rel_path.to_lowercase();
    if let Some(existing) = taken.get(&key) {
        if existing == drive_file_id {
            return rel_path.to_string();
        }
        let (dir, name) = match rel_path.rfind('/') {
            Some(i) => (&rel_path[..=i], &rel_path[i + 1..]),
            None => ("", rel_path),
        };
        // Take the first 8 characters (not bytes) so a non-ASCII id can never
        // split a character boundary.
        let short: String = drive_file_id.chars().take(8).collect();
        let candidate = format!("{dir}{name} ({short})");
        let candidate_key = candidate.to_lowercase();
        taken.insert(candidate_key, drive_file_id.to_string());
        return candidate;
    }
    taken.insert(key, drive_file_id.to_string());
    rel_path.to_string()
}

/// Should this item be downloaded, given the previous state?
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// New on Drive or changed on Drive — download it.
    Download,
    /// Identical to the previous run — skip entirely.
    Unchanged,
}

/// Decide what to do with a single remote item.
pub fn verdict_for(entry: &RemoteEntry, previous: Option<&StateEntry>) -> Verdict {
    verdict_for_export(entry, previous, None)
}

/// The same decision, but aware of the format a Workspace document is
/// exported to.
///
/// A document that was exported to one format and is now configured for
/// another has to be exported again, even when nothing changed on Drive:
/// the local copy is still in the old format.
///
/// The comparison is between the **configured** formats — the one of this run
/// and the one of the last run (`export_requested_mime`). A document Drive
/// refused in the configured format was written in a fallback format; that
/// fallback must not be paid for again on every single run.
///
/// A state of an older release does not know the configured format — it only
/// knows the format the copy was written in. That release had no fallback at
/// all, so the two are the same and the state stays usable: such a document
/// is **not** exported again just because its state is older.
pub fn verdict_for_export(
    entry: &RemoteEntry,
    previous: Option<&StateEntry>,
    requested_mime: Option<&str>,
) -> Verdict {
    let previous = match previous {
        Some(p) => p,
        None => return Verdict::Download,
    };

    // The export format changed → the local copy is in the wrong format.
    //
    // The comparison is against the format that was **requested** last time,
    // not against the format the copy really has: a document Drive refused in
    // the configured format was written in a fallback format, and that
    // fallback must not be paid for again on every run.
    if let Some(mime) = requested_mime {
        // The format that was **configured** in the last run. A state of an
        // older release does not know it; it only knows the format the copy
        // was written in — and that release had no fallback, so the written
        // format stands in for the configured one.
        let previous_requested = previous
            .export_requested_mime
            .as_deref()
            .or(previous.exported_mime.as_deref());
        if previous_requested != Some(mime) {
            return Verdict::Download;
        }
    }

    // Certainty first: the content hash decides, not the timestamp.
    if let (Some(current_md5), Some(prev_md5)) = (&entry.drive_md5, &previous.drive_md5) {
        if !current_md5.is_empty() && current_md5 == prev_md5 {
            return Verdict::Unchanged;
        }
    } else if entry.size == previous.size
        && entry.modified_time == previous.modified_time
        // A zero size is only meaningful for a real file: an empty file must
        // not be taken for "unchanged" just because it is empty. A Google
        // Workspace document is different — Drive reports no size and no
        // checksum for it, so its modification time is the only signal there
        // is. Without this, every document would be exported again on every
        // single run.
        && (entry.size > 0 || entry.is_workspace_doc)
    {
        return Verdict::Unchanged;
    }

    Verdict::Download
}

/// Compare the Drive listing against the local state and build the download plan.
///
/// `destination_dir` is used to decide *where* a copy is written:
///
/// * the normal destination is used when it is free, or when the application owns
///   the file that is already there (the copy it wrote in an earlier run),
/// * otherwise the copy goes to `<name>.from-drive` (or `<name>.from-drive.N`),
///   so **a file the application does not own is never overwritten**.
///
/// A local file whose content is byte-identical to the Drive item is *adopted*:
/// it is recorded in the state without being downloaded again.
pub fn build_plan(
    entries: &[RemoteEntry],
    state: &StateStore,
    options: &DiffOptions,
    destination_dir: &Path,
) -> DownloadPlan {
    let mut plan = DownloadPlan {
        total_files: entries.len(),
        ..Default::default()
    };
    let patterns: Vec<Pattern> = options
        .exclude_globs
        .iter()
        .map(|g| Pattern::parse(g))
        .filter(|p| !p.components.is_empty())
        .collect();

    let mut taken: HashMap<String, String> = HashMap::new();
    let mut current_ids: Vec<String> = Vec::with_capacity(entries.len());

    for entry in entries {
        current_ids.push(entry.drive_file_id.clone());

        if patterns.iter().any(|p| p.matches(&entry.rel_path, false)) {
            plan.skipped
                .push((entry.drive_file_id.clone(), SkipReason::Excluded));
            continue;
        }
        if options.max_file_size_mb > 0
            && entry.size > options.max_file_size_mb.saturating_mul(1024 * 1024)
        {
            plan.skipped
                .push((entry.drive_file_id.clone(), SkipReason::TooLarge));
            continue;
        }

        // The format the user configured for this kind of document.
        let export_requested_mime = if entry.is_workspace_doc {
            match options.workspace_export {
                WorkspaceExport::Skip => {
                    plan.skipped.push((
                        entry.drive_file_id.clone(),
                        SkipReason::WorkspaceNotExported,
                    ));
                    continue;
                }
                WorkspaceExport::Binary => match export_mime_for(&entry.mime_type, options) {
                    Some(mime) => Some(mime),
                    None => {
                        plan.skipped
                            .push((entry.drive_file_id.clone(), SkipReason::NotExportable));
                        continue;
                    }
                },
            }
        } else {
            None
        };

        let previous = state.get(&entry.drive_file_id);

        // The three formats of a Workspace document, kept apart:
        //
        // * the **configured** format — what the user asked for,
        // * the format that is **asked for** in this run,
        // * the format the local **name** is based on.
        //
        // Drive refuses some documents in the configured format and exports
        // them in a fallback format instead. Asking for that fallback again
        // would pay the refusal a second time, so the format of the last run
        // is asked for directly.
        let previous_requested = previous.and_then(|p| {
            p.export_requested_mime
                .as_deref()
                .or(p.exported_mime.as_deref())
        });
        let format_changed = match (&export_requested_mime, previous_requested) {
            (Some(requested), Some(previous_requested)) => previous_requested != requested.as_str(),
            (Some(_), None) => true,
            (None, _) => false,
        };

        let (export_mime, export_path_mime) = match (&export_requested_mime, previous) {
            (Some(requested), Some(prev)) if !format_changed => {
                // The configured format did not change: ask for the format the
                // copy really has, and name it after that format. Asking for
                // the configured format again would pay the refusal a second
                // time — Drive refused it once already.
                let actual = prev
                    .exported_mime
                    .clone()
                    .unwrap_or_else(|| requested.clone());
                (Some(actual.clone()), Some(actual))
            }
            (Some(requested), _) => (Some(requested.clone()), Some(requested.clone())),
            (None, _) => (None, None),
        };

        let rel_path = if let Some(mime) = &export_path_mime {
            with_export_extension(&entry.rel_path, mime)
        } else {
            entry.rel_path.clone()
        };
        let rel_path = unique_rel_path(&rel_path, &entry.drive_file_id, &mut taken);

        match verdict_for_export(entry, previous, export_requested_mime.as_deref()) {
            Verdict::Unchanged => {
                plan.unchanged.push(entry.drive_file_id.clone());
            }
            Verdict::Download => {
                let destination = resolve_destination(
                    destination_dir,
                    previous,
                    &rel_path,
                    entry.drive_md5.as_deref(),
                );

                match destination {
                    Destination::Adopted(local_sha256, local_md5) => {
                        // The file is already there and identical: record it in the
                        // state instead of downloading it again.
                        plan.adopted.push(state_entry_for_entry(
                            entry,
                            &rel_path,
                            local_sha256,
                            local_md5,
                        ));
                        plan.unchanged.push(entry.drive_file_id.clone());
                    }
                    Destination::Write(write_rel_path, local_conflict) => {
                        plan.downloads.push(DownloadTarget {
                            drive_file_id: entry.drive_file_id.clone(),
                            source_id: entry.source_id.clone(),
                            name: entry.name.clone(),
                            rel_path,
                            write_rel_path,
                            size: entry.size,
                            modified_time: entry.modified_time.clone(),
                            drive_md5: entry.drive_md5.clone(),
                            mime_type: entry.mime_type.clone(),
                            export_mime,
                            export_requested_mime,
                            export_path_mime: export_path_mime.clone(),
                            export_actual_mime: None,
                            previous_local_sha256: previous.map(|p| p.local_sha256.clone()),
                            local_conflict,
                        });
                        plan.total_bytes += entry.size;
                    }
                }
            }
        }
    }

    plan.gone_from_drive = state.gone_from_drive(&current_ids);
    plan
}

/// Where the local copy of one Drive item has to be written.
enum Destination {
    /// The file is already there with the right content — record it, do not copy.
    Adopted(String, String),
    /// Write the copy here (`local_conflict` is true when it is written next to
    /// an existing file instead of over it).
    Write(String, bool),
}

/// Decide where the copy of one item goes.
///
/// The rules, in order:
///
/// 1. the application owns the file at the previous path → the copy is written
///    there (overwriting its own copy is fine),
/// 2. the item was renamed on Drive and the new path is free → the old copy is
///    moved along, so no duplicate is left behind,
/// 3. the destination is occupied by a file the application does not own → the
///    copy is written next to it as `<name>.from-drive`,
/// 4. the destination holds a file with the same content as the Drive item → the
///    file is adopted (no download).
fn resolve_destination(
    destination_dir: &Path,
    previous: Option<&StateEntry>,
    desired: &str,
    drive_md5: Option<&str>,
) -> Destination {
    let desired_path = destination_dir.join(desired);
    let desired_exists = desired_path.exists();

    let Some(prev) = previous else {
        // First time we see this item.
        if !desired_exists {
            return Destination::Write(desired.to_string(), false);
        }
        // Something is already there. If it is byte-identical to the Drive item
        // we adopt it, otherwise it belongs to the user and stays untouched.
        return match (drive_md5, hash_file(&desired_path)) {
            (Some(expected), Ok((sha256, md5)))
                if !expected.is_empty() && expected.eq_ignore_ascii_case(&md5) =>
            {
                Destination::Adopted(sha256, md5)
            }
            _ => Destination::Write(conflict_rel_path(destination_dir, desired, drive_md5), true),
        };
    };

    if prev.rel_path == desired {
        // We own this path.
        if desired_exists {
            match hash_file(&desired_path) {
                Ok((sha256, _)) if sha256 == prev.local_sha256 => {
                    // Our own copy, untouched: overwrite it with the new version.
                    Destination::Write(desired.to_string(), false)
                }
                Ok(_) => {
                    // The user edited our copy: never overwrite their work.
                    Destination::Write(conflict_rel_path(destination_dir, desired, drive_md5), true)
                }
                Err(_) => Destination::Write(desired.to_string(), false),
            }
        } else {
            // Our copy was deleted locally: put it back.
            Destination::Write(desired.to_string(), false)
        }
    } else {
        // The item was renamed on Drive (or our copy lives under a conflict name).
        let owned_copy = destination_dir.join(&prev.rel_path);
        if !desired_exists {
            if owned_copy.exists() {
                // Move our copy along so that no stale duplicate is left behind.
                let _ = fs::rename(&owned_copy, &desired_path);
            }
            Destination::Write(desired.to_string(), false)
        } else if owned_copy.exists() {
            // The new name is taken by a foreign file; keep updating our own copy.
            match hash_file(&owned_copy) {
                Ok((sha256, _)) if sha256 == prev.local_sha256 => {
                    Destination::Write(prev.rel_path.clone(), true)
                }
                _ => {
                    Destination::Write(conflict_rel_path(destination_dir, desired, drive_md5), true)
                }
            }
        } else {
            Destination::Write(conflict_rel_path(destination_dir, desired, drive_md5), true)
        }
    }
}

/// The path used when the normal destination is occupied by a file the application
/// does not own: `<name>.from-drive`, or `<name>.from-drive.N` when that name is
/// taken as well.
fn conflict_rel_path(destination_dir: &Path, desired: &str, drive_md5: Option<&str>) -> String {
    for index in 0..1000 {
        let candidate = if index == 0 {
            format!("{desired}.from-drive")
        } else {
            format!("{desired}.from-drive.{index}")
        };
        let path = destination_dir.join(&candidate);
        if !path.exists() {
            return candidate;
        }
        // The file is ours (we wrote it in an earlier run) → it may be replaced.
        if let (Some(expected), Ok((_, md5))) = (drive_md5, hash_file(&path)) {
            if !expected.is_empty() && expected.eq_ignore_ascii_case(&md5) {
                return candidate;
            }
        }
    }
    format!("{desired}.from-drive")
}

/// The path a copy is written to when its name changed after the download.
///
/// A file of the user that occupies the name is never overwritten: the copy
/// goes next to it as `<name>.from-drive`. A file the application wrote
/// itself may be replaced.
pub fn conflict_free_path(
    destination_dir: &Path,
    desired: &str,
    owned_sha256: Option<&str>,
) -> String {
    let path = destination_dir.join(desired);
    if !path.exists() {
        return desired.to_string();
    }
    if let Some(expected) = owned_sha256 {
        if let Ok((sha256, _)) = hash_file(&path) {
            if sha256 == expected {
                return desired.to_string();
            }
        }
    }
    for index in 0..1000 {
        let candidate = if index == 0 {
            format!("{desired}.from-drive")
        } else {
            format!("{desired}.from-drive.{index}")
        };
        if !destination_dir.join(&candidate).exists() {
            return candidate;
        }
    }
    format!("{desired}.from-drive")
}

/// Which export mime type to use for a Google-native document.
pub fn export_mime_for(mime_type: &str, options: &DiffOptions) -> Option<String> {
    Some(match mime_type {
        "application/vnd.google-apps.document" => options.export_docs_mime.clone(),
        "application/vnd.google-apps.spreadsheet" => options.export_sheets_mime.clone(),
        "application/vnd.google-apps.presentation" => options.export_slides_mime.clone(),
        "application/vnd.google-apps.drawing" => options.export_drawings_mime.clone(),
        // Forms, Sites, Apps Script, Maps, … have no exportable binary form.
        _ => return None,
    })
}

/// The canonical file extension for an export target mime type.
///
/// A Workspace document has no Drive-side file name, so its local copy carries
/// the export format's extension: an OpenDocument Text export of "Budget" is
/// written as `Budget.odt`. An unknown mime type yields no extension, which
/// keeps the name exactly as it was.
pub fn extension_for_export_mime(mime_type: &str) -> Option<&'static str> {
    Some(match mime_type {
        "application/vnd.oasis.opendocument.text" => "odt",
        "application/vnd.oasis.opendocument.spreadsheet" => "ods",
        "application/vnd.oasis.opendocument.presentation" => "odp",
        "application/vnd.oasis.opendocument.graphics" => "odg",
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document" => "docx",
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet" => "xlsx",
        "application/vnd.openxmlformats-officedocument.presentationml.presentation" => "pptx",
        "application/pdf" => "pdf",
        "application/epub+zip" => "epub",
        "application/rtf" => "rtf",
        "text/plain" => "txt",
        "text/csv" => "csv",
        "text/tab-separated-values" => "tsv",
        "text/html" => "html",
        "text/markdown" => "md",
        "image/png" => "png",
        "image/jpeg" => "jpg",
        "image/svg+xml" => "svg",
        "application/zip" => "zip",
        _ => return None,
    })
}

/// Ensure a relative path carries the extension of `export_mime`.
///
/// A Workspace document has no file name of its own on Drive, so its local
/// copy is named after the export format: an OpenDocument Text export of
/// "Budget" is written as `Budget.odt`.
///
/// * A name without an extension gets the canonical one (`Budget` → `Budget.odt`).
/// * A name that already carries a *known export* extension has it replaced, so
///   a document named `Report.docx` becomes `Report.odt` when the format
///   changes (`Report.docx` → `Report.odt`).
/// * A name with any other extension is left alone — the user named that file
///   deliberately (`Notes.v2` stays `Notes.v2`).
pub fn with_export_extension(rel_path: &str, export_mime: &str) -> String {
    let Some(want) = extension_for_export_mime(export_mime) else {
        return rel_path.to_string();
    };
    match export_stem_path(rel_path) {
        Some(stem) => format!("{stem}.{want}"),
        // The user named this file deliberately; keep their extension.
        None => rel_path.to_string(),
    }
}

/// The path of an exported item **without** its export extension.
///
/// The extension is taken off here and added again at the very end, so that
/// it can be replaced when the copy turns out to have another format than the
/// one its name was built from.
///
/// `None` means the name carries an extension of its own: the user named the
/// file that way and it must not be touched.
pub fn export_stem_path(rel_path: &str) -> Option<String> {
    let file_name = rel_path.rsplit('/').next().unwrap_or(rel_path);
    let prefix = &rel_path[..rel_path.len() - file_name.len()];
    match file_name.rsplit_once('.') {
        Some((stem, ext)) => {
            if stem.is_empty() {
                // A name that is nothing but an extension.
                return Some(rel_path.to_string());
            }
            if is_known_export_extension(&ext.to_ascii_lowercase()) {
                Some(format!("{prefix}{stem}"))
            } else {
                None
            }
        }
        None => Some(rel_path.to_string()),
    }
}

/// The name a copy gets when the format it was written in is another one
/// than its name claims.
///
/// Drive refuses some documents in the configured format and writes them in a
/// fallback format instead — the name has to follow the format the copy
/// really has. The extension of the planned name is replaced by the one of
/// that format; the uniqueness suffix (` (<id>)`) is kept.
///
/// `None` when the name carries no export extension: the user named the file
/// that way and it must not be touched.
pub fn correct_export_extension(
    rel_path: &str,
    drive_file_id: &str,
    actual_mime: &str,
) -> Option<String> {
    let want = extension_for_export_mime(actual_mime)?;
    let (dir, file_name) = match rel_path.rfind('/') {
        Some(i) => (&rel_path[..=i], &rel_path[i + 1..]),
        None => ("", rel_path),
    };
    // The uniqueness suffix sits behind the extension.
    let short: String = drive_file_id.chars().take(8).collect();
    let unique = format!(" ({short})");
    let (head, tail) = match file_name.strip_suffix(&unique) {
        Some(head) => (head, unique.as_str()),
        None => (file_name, ""),
    };
    let (stem, ext) = head.rsplit_once('.')?;
    if stem.is_empty() || !is_known_export_extension(&ext.to_ascii_lowercase()) {
        return None;
    }
    Some(format!("{dir}{stem}.{want}{tail}"))
}

/// Is this the extension of a format the application can export to?
fn is_known_export_extension(ext: &str) -> bool {
    [
        "odt", "ods", "odp", "odg", "docx", "xlsx", "pptx", "pdf", "epub", "rtf", "txt", "csv",
        "tsv", "html", "md", "png", "jpg", "jpeg", "svg", "zip",
    ]
    .contains(&ext)
}

/// Build the state entry for a successfully downloaded file.
pub fn state_entry_for(
    target: &DownloadTarget,
    local_sha256: String,
    local_md5: String,
    exported: bool,
) -> StateEntry {
    StateEntry {
        drive_file_id: target.drive_file_id.clone(),
        // The path the copy was actually written to — a conflict copy keeps its
        // own name, so the next run updates the right file.
        rel_path: target.write_rel_path.clone(),
        size: target.size,
        modified_time: target.modified_time.clone(),
        drive_md5: target.drive_md5.clone(),
        local_sha256,
        local_md5,
        exported,
        // The format the copy **really** has — not necessarily the one that
        // was asked for.
        exported_mime: target
            .export_actual_mime
            .clone()
            .or_else(|| target.export_mime.clone()),
        // The format that was asked for, so that a change of the configuration
        // is told apart from a fallback Drive chose on its own.
        export_requested_mime: target.export_requested_mime.clone(),
        downloaded_at: Some(chrono::Utc::now()),
    }
}

/// Build the state entry for an item that was adopted (the local file already had
/// the right content).
pub fn state_entry_for_entry(
    entry: &RemoteEntry,
    rel_path: &str,
    local_sha256: String,
    local_md5: String,
) -> StateEntry {
    StateEntry {
        drive_file_id: entry.drive_file_id.clone(),
        rel_path: rel_path.to_string(),
        size: entry.size,
        modified_time: entry.modified_time.clone(),
        drive_md5: entry.drive_md5.clone(),
        local_sha256,
        local_md5,
        exported: false,
        exported_mime: None,
        export_requested_mime: None,
        downloaded_at: Some(chrono::Utc::now()),
    }
}

/// The local path of a downloaded item inside the destination folder.
pub fn local_path(destination_dir: &Path, rel_path: &str) -> PathBuf {
    destination_dir.join(rel_path)
}

/// The path used while the download is still running.
pub fn part_path(destination_dir: &Path, rel_path: &str) -> PathBuf {
    let mut p = local_path(destination_dir, rel_path).into_os_string();
    p.push(".part");
    PathBuf::from(p)
}

/// The path used when the local copy was edited by the user.
pub fn conflict_path(destination_dir: &Path, rel_path: &str) -> PathBuf {
    let mut p = local_path(destination_dir, rel_path).into_os_string();
    p.push(".from-drive");
    PathBuf::from(p)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: &str, rel: &str, size: u64, md5: Option<&str>) -> RemoteEntry {
        RemoteEntry {
            drive_file_id: id.into(),
            source_id: id.into(),
            name: rel.rsplit('/').next().unwrap_or(rel).into(),
            rel_path: rel.into(),
            size,
            modified_time: Some("2026-01-01T00:00:00.000Z".into()),
            drive_md5: md5.map(|m| m.to_string()),
            mime_type: "application/pdf".into(),
            is_workspace_doc: false,
        }
    }

    #[test]
    fn glob_component_matching() {
        assert!(component_matches("*.tmp", "a.tmp"));
        assert!(!component_matches("*.tmp", "a.tmpx"));
        assert!(component_matches("file?.txt", "file1.txt"));
        assert!(component_matches("*", "anything"));
    }

    #[test]
    fn pattern_matching_semantics() {
        let git = Pattern::parse(".git/");
        assert!(git.matches("repo/.git", true));
        assert!(!git.matches("repo/.git", false));

        let tmp = Pattern::parse("*.tmp");
        assert!(tmp.matches("a/b/c.tmp", false));

        let deep = Pattern::parse("a/*/c.txt");
        assert!(deep.matches("a/b/c.txt", false));
        assert!(!deep.matches("a/b/d/c.txt", false));

        let deepstar = Pattern::parse("**/c.txt");
        assert!(deepstar.matches("a/b/c.txt", false));
        assert!(deepstar.matches("c.txt", false));
    }

    #[test]
    fn sanitising_removes_illegal_characters() {
        assert_eq!(sanitize_component("a/b"), "a_b");
        assert_eq!(sanitize_component("a:b*c?.txt"), "a_b_c_.txt");
        assert_eq!(sanitize_component("trailing.  "), "trailing");
        assert_eq!(sanitize_component(""), "unnamed");
        assert_eq!(sanitize_component("CON"), "_CON");
        assert_eq!(sanitize_component("con.txt"), "_con.txt");
    }

    #[test]
    fn sanitising_a_relative_path_keeps_the_structure() {
        assert_eq!(sanitize_rel_path("docs/a:b/c.txt"), "docs/a_b/c.txt");
        assert_eq!(sanitize_rel_path("/docs//a/"), "docs/a");
    }

    #[test]
    fn collisions_get_a_disambiguating_suffix() {
        let mut taken = HashMap::new();
        assert_eq!(unique_rel_path("a.txt", "id-1", &mut taken), "a.txt");
        assert_eq!(unique_rel_path("a.txt", "id-2", &mut taken), "a.txt (id-2)");
        // The same id twice must not change the path.
        assert_eq!(unique_rel_path("a.txt", "id-1", &mut taken), "a.txt");
    }

    #[test]
    fn case_differences_are_treated_as_a_collision() {
        let mut taken = HashMap::new();
        assert_eq!(unique_rel_path("A.txt", "id-1", &mut taken), "A.txt");
        assert_eq!(unique_rel_path("a.txt", "id-2", &mut taken), "a.txt (id-2)");
    }

    #[test]
    fn verdict_skips_unchanged_and_downloads_new_or_changed() {
        let mut state = StateStore::default();
        let e = entry(
            "id-1",
            "a.txt",
            10,
            Some("d41d8cd98f00b204e9800998ecf8427e"),
        );
        assert_eq!(verdict_for(&e, None), Verdict::Download);

        let entry_obj = state_entry_for(
            &DownloadTarget {
                drive_file_id: "id-1".into(),
                source_id: "id-1".into(),
                name: "a.txt".into(),
                rel_path: "a.txt".into(),
                write_rel_path: "a.txt".into(),
                size: 10,
                modified_time: None,
                drive_md5: e.drive_md5.clone(),
                mime_type: "application/pdf".into(),
                export_mime: None,
                export_requested_mime: None,
                export_path_mime: None,
                export_actual_mime: None,
                previous_local_sha256: None,
                local_conflict: false,
            },
            "a".repeat(64),
            "b".repeat(32),
            false,
        );
        state.upsert("id-1", entry_obj);

        // Same md5 → unchanged even though the metadata moved.
        let mut changed = e.clone();
        changed.modified_time = Some("2026-02-02T00:00:00.000Z".into());
        assert_eq!(verdict_for(&changed, state.get("id-1")), Verdict::Unchanged);

        // Different md5 → download.
        let mut changed = e.clone();
        changed.drive_md5 = Some("0".repeat(32));
        changed.size = 11;
        assert_eq!(verdict_for(&changed, state.get("id-1")), Verdict::Download);
    }

    #[test]
    fn plan_downloads_new_files_and_skips_unchanged_ones() {
        let dir = tempfile::tempdir().unwrap();
        let options = DiffOptions::default();
        let entries = vec![
            entry("id-1", "a.txt", 10, Some("m1")),
            entry("id-2", "b.txt", 20, Some("m2")),
        ];
        let state = StateStore::default();

        let plan = build_plan(&entries, &state, &options, dir.path());
        assert_eq!(plan.downloads.len(), 2);
        assert_eq!(plan.total_bytes, 30);
        assert_eq!(plan.unchanged.len(), 0);

        // Simulate both files having been downloaded.
        let mut state = StateStore::default();
        for t in &plan.downloads {
            state.upsert(
                &t.drive_file_id,
                state_entry_for(t, "a".repeat(64), "b".repeat(32), false),
            );
        }

        // Second run without changes on Drive: nothing to download.
        let plan = build_plan(&entries, &state, &options, dir.path());
        assert_eq!(plan.downloads.len(), 0);
        assert_eq!(plan.unchanged.len(), 2);

        // Third run: one file changed → exactly one download.
        let mut changed = entries.clone();
        changed[1].drive_md5 = Some("m2-new".into());
        changed[1].size = 21;
        let plan = build_plan(&changed, &state, &options, dir.path());
        assert_eq!(plan.downloads.len(), 1);
        assert_eq!(plan.downloads[0].drive_file_id, "id-2");
    }

    #[test]
    fn excluded_and_oversized_items_are_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let options = DiffOptions {
            exclude_globs: vec!["*.tmp".into()],
            max_file_size_mb: 1,
            ..Default::default()
        };
        let entries = vec![
            entry("id-1", "a.tmp", 1, None),
            entry("id-2", "big.bin", 3 * 1024 * 1024, None),
            entry("id-3", "c.txt", 10, None),
        ];
        let state = StateStore::default();
        let plan = build_plan(&entries, &state, &options, dir.path());
        assert_eq!(plan.downloads.len(), 1);
        assert_eq!(plan.downloads[0].drive_file_id, "id-3");
        assert_eq!(plan.skipped.len(), 2);
        assert!(plan
            .skipped
            .iter()
            .any(|(_, r)| matches!(r, SkipReason::Excluded)));
        assert!(plan
            .skipped
            .iter()
            .any(|(_, r)| matches!(r, SkipReason::TooLarge)));
    }

    #[test]
    fn workspace_documents_are_exported_or_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let mut doc = entry("id-doc", "Doc", 0, None);
        doc.mime_type = "application/vnd.google-apps.document".into();
        doc.is_workspace_doc = true;

        let mut options = DiffOptions::default();
        let state = StateStore::default();
        let plan = build_plan(&[doc.clone()], &state, &options, dir.path());
        assert_eq!(plan.downloads.len(), 1);
        assert_eq!(
            plan.downloads[0].export_mime.as_deref(),
            Some("application/vnd.oasis.opendocument.text")
        );
        // The local copy carries the OpenDocument extension.
        assert_eq!(plan.downloads[0].rel_path, "Doc.odt");

        options.workspace_export = WorkspaceExport::Skip;
        let plan = build_plan(&[doc], &state, &options, dir.path());
        assert_eq!(plan.downloads.len(), 0);
        assert!(plan
            .skipped
            .iter()
            .any(|(_, r)| matches!(r, SkipReason::WorkspaceNotExported)));
    }

    #[test]
    fn workspace_documents_are_exported_as_opendocument() {
        let dir = tempfile::tempdir().unwrap();
        let state = StateStore::default();
        let options = DiffOptions::default();

        for (google_mime, expected_mime, expected_ext) in [
            (
                "application/vnd.google-apps.document",
                "application/vnd.oasis.opendocument.text",
                "odt",
            ),
            (
                "application/vnd.google-apps.spreadsheet",
                "application/vnd.oasis.opendocument.spreadsheet",
                "ods",
            ),
            (
                "application/vnd.google-apps.presentation",
                "application/vnd.oasis.opendocument.presentation",
                "odp",
            ),
        ] {
            let mut doc = entry("id-doc", "Doc", 0, None);
            doc.mime_type = google_mime.into();
            doc.is_workspace_doc = true;

            let plan = build_plan(&[doc], &state, &options, dir.path());
            assert_eq!(plan.downloads.len(), 1);
            assert_eq!(
                plan.downloads[0].export_mime.as_deref(),
                Some(expected_mime),
                "wrong export mime for {google_mime}"
            );
            assert_eq!(plan.downloads[0].rel_path, format!("Doc.{expected_ext}"));
        }
    }

    #[test]
    fn a_changed_export_format_forces_a_new_export() {
        let mut doc = entry("id-doc", "Budget", 0, None);
        doc.mime_type = "application/vnd.google-apps.document".into();
        doc.is_workspace_doc = true;

        let mut previous = StateEntry {
            drive_file_id: doc.drive_file_id.clone(),
            rel_path: "Budget.odt".into(),
            size: 0,
            modified_time: doc.modified_time.clone(),
            drive_md5: None,
            local_sha256: "a".repeat(64),
            local_md5: "b".repeat(32),
            exported: true,
            exported_mime: Some("application/vnd.oasis.opendocument.text".into()),
            export_requested_mime: Some("application/vnd.oasis.opendocument.text".into()),
            downloaded_at: None,
        };

        // Same format, nothing changed on Drive → nothing to do.
        assert_eq!(
            verdict_for_export(
                &doc,
                Some(&previous),
                Some("application/vnd.oasis.opendocument.text")
            ),
            Verdict::Unchanged
        );

        // The configured format changed (Microsoft Office → OpenDocument): the
        // local copy is still in the old format and must be written again.
        previous.exported_mime =
            Some("application/vnd.openxmlformats-officedocument.wordprocessingml.document".into());
        previous.export_requested_mime = previous.exported_mime.clone();
        assert_eq!(
            verdict_for_export(
                &doc,
                Some(&previous),
                Some("application/vnd.oasis.opendocument.text")
            ),
            Verdict::Download
        );

        // A state written by an older release carries no mime at all — it also
        // has to be exported again, because the format of the local copy is
        // unknown.
        previous.exported_mime = None;
        previous.export_requested_mime = None;
        assert_eq!(
            verdict_for_export(
                &doc,
                Some(&previous),
                Some("application/vnd.oasis.opendocument.text")
            ),
            Verdict::Download
        );
    }

    /// A state of an older release knows the format the copy was written in,
    /// but not the format that was configured — that release had no fallback,
    /// so the two are the same. Such a document must not be exported again
    /// just because its state is older: that would download every document of
    /// the backup a second time after an upgrade.
    #[test]
    fn a_state_of_an_older_release_is_not_exported_again() {
        let mut doc = entry("id-doc", "Budget", 0, None);
        doc.mime_type = "application/vnd.google-apps.document".into();
        doc.is_workspace_doc = true;

        let previous = StateEntry {
            drive_file_id: doc.drive_file_id.clone(),
            rel_path: "Budget.odt".into(),
            size: 0,
            modified_time: doc.modified_time.clone(),
            drive_md5: None,
            local_sha256: "a".repeat(64),
            local_md5: "b".repeat(32),
            exported: true,
            // The format of the copy — known.
            exported_mime: Some("application/vnd.oasis.opendocument.text".into()),
            // The configured format — unknown, the field did not exist yet.
            export_requested_mime: None,
            downloaded_at: None,
        };

        assert_eq!(
            verdict_for_export(
                &doc,
                Some(&previous),
                Some("application/vnd.oasis.opendocument.text")
            ),
            Verdict::Unchanged,
            "an older state must not trigger a re-export"
        );
    }

    #[test]
    fn export_extension_replaces_a_known_office_extension() {
        // A document named `Report.docx` becomes `Report.odt` once the export
        // format is OpenDocument — the old Microsoft Office extension must not
        // survive, or the file would claim a format it does not have.
        assert_eq!(
            with_export_extension("Report.docx", "application/vnd.oasis.opendocument.text"),
            "Report.odt"
        );
        assert_eq!(
            with_export_extension(
                "Docs/Budget.xlsx",
                "application/vnd.oasis.opendocument.spreadsheet"
            ),
            "Docs/Budget.ods"
        );
        // A name without an extension gets the canonical one.
        assert_eq!(
            with_export_extension("Budget", "application/vnd.oasis.opendocument.spreadsheet"),
            "Budget.ods"
        );
        // A deliberate extension is left alone.
        assert_eq!(
            with_export_extension("Notes.v2", "application/vnd.oasis.opendocument.text"),
            "Notes.v2"
        );
        // An unknown mime type keeps the name as it is.
        assert_eq!(
            with_export_extension("Budget", "application/x-not-a-known-type"),
            "Budget"
        );
    }

    #[test]
    fn plain_files_keep_their_drive_name() {
        let dir = tempfile::tempdir().unwrap();
        let mut pdf = entry("id-pdf", "Report.pdf", 10, None);
        pdf.mime_type = "application/pdf".into();
        let plan = build_plan(
            &[pdf],
            &StateStore::default(),
            &DiffOptions::default(),
            dir.path(),
        );
        assert_eq!(plan.downloads.len(), 1);
        assert_eq!(plan.downloads[0].rel_path, "Report.pdf");
        assert!(plan.downloads[0].export_mime.is_none());
    }

    #[test]
    fn items_gone_from_drive_are_reported() {
        let dir = tempfile::tempdir().unwrap();
        let options = DiffOptions::default();
        let mut state = StateStore::default();
        state.upsert(
            "id-old",
            state_entry_for(
                &DownloadTarget {
                    drive_file_id: "id-old".into(),
                    source_id: "id-old".into(),
                    name: "old.txt".into(),
                    rel_path: "old.txt".into(),
                    write_rel_path: "old.txt".into(),
                    size: 1,
                    modified_time: None,
                    drive_md5: None,
                    mime_type: "text/plain".into(),
                    export_mime: None,
                    export_requested_mime: None,
                    export_path_mime: None,
                    export_actual_mime: None,
                    previous_local_sha256: None,
                    local_conflict: false,
                },
                "a".repeat(64),
                "b".repeat(32),
                false,
            ),
        );
        let plan = build_plan(&[], &state, &options, dir.path());
        assert_eq!(plan.gone_from_drive, vec!["id-old".to_string()]);
    }

    #[test]
    fn a_locally_edited_file_is_not_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let options = DiffOptions::default();
        let target = DownloadTarget {
            drive_file_id: "id-1".into(),
            source_id: "id-1".into(),
            name: "a.txt".into(),
            rel_path: "a.txt".into(),
            write_rel_path: "a.txt".into(),
            size: 5,
            modified_time: None,
            drive_md5: Some("m1".into()),
            mime_type: "text/plain".into(),
            export_mime: None,
            export_requested_mime: None,
            export_path_mime: None,
            export_actual_mime: None,
            previous_local_sha256: None,
            local_conflict: false,
        };
        let mut state = StateStore::default();
        state.upsert(
            "id-1",
            state_entry_for(&target, "a".repeat(64), "b".repeat(32), false),
        );
        // The user changed the local copy.
        fs::write(dir.path().join("a.txt"), "edited by the user").unwrap();

        let entries = vec![entry("id-1", "a.txt", 6, Some("m2"))];
        let plan = build_plan(&entries, &state, &options, dir.path());
        assert_eq!(plan.downloads.len(), 1);
        assert!(plan.downloads[0].local_conflict);
    }

    #[test]
    fn hashing_produces_known_digests() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("x.txt");
        fs::write(&f, "abc").unwrap();
        let (sha, md5) = hash_file(&f).unwrap();
        assert_eq!(
            sha,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(md5, "900150983cd24fb0d6963f7d28e17f72");
    }

    #[test]
    fn part_and_conflict_paths_live_next_to_the_target() {
        let base = Path::new("/data");
        assert_eq!(
            part_path(base, "a/b.txt"),
            PathBuf::from("/data/a/b.txt.part")
        );
        assert_eq!(
            conflict_path(base, "a/b.txt"),
            PathBuf::from("/data/a/b.txt.from-drive")
        );
    }
}
