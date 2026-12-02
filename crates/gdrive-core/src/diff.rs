//! Source scanning and incremental change detection.
//!
//! The scan is deliberately split in two phases so that unchanged files cost
//! almost nothing:
//!
//! 1. **Metadata scan** — collect `size` + `mtime` of every candidate file.
//! 2. **Diff** — compare against the state file. Only when the metadata differs
//!    the content hash is computed, and the file is uploaded only if the hash
//!    really changed.
//!
//! Files that disappeared locally are reported as `missing_locally` and are
//! **never** deleted on Drive (see the read-only access policy in the README).

use std::fs;
use std::path::{Component, Path, PathBuf};

use sha2::Digest;

use crate::state::{StateEntry, StateStore};

/// Metadata of a single file, collected without reading its content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileMeta {
    pub abs_path: PathBuf,
    /// Path relative to the backup root, always with `/` separators.
    pub rel_path: String,
    pub size: u64,
    pub mtime_unix: i64,
}

/// A file plus its content hashes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileFingerprint {
    pub abs_path: PathBuf,
    pub rel_path: String,
    pub size: u64,
    pub mtime_unix: i64,
    pub sha256: String,
    pub md5: String,
}

/// What should happen with a file during this run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileVerdict {
    /// New or changed file — needs to be uploaded.
    Upload,
    /// Identical to the previous run — skipped entirely.
    Unchanged,
    /// Not eligible (too large, excluded, symlink, ...).
    Skipped(String),
}

/// The result of comparing the current scan against the state file.
#[derive(Debug, Clone, Default)]
pub struct DiffPlan {
    /// Files that must be uploaded, in scan order.
    pub uploads: Vec<FileFingerprint>,
    /// Relative paths that are unchanged since the last successful upload.
    pub unchanged: Vec<String>,
    /// Files that existed in the state but are gone locally (reported only).
    pub missing_locally: Vec<String>,
    /// Files skipped for a reason, with that reason.
    pub skipped: Vec<(String, String)>,
    /// Total number of files considered.
    pub total_files: usize,
    /// Total bytes of the files that must be uploaded.
    pub total_bytes: u64,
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
            // Match against every path component so that ".git/" excludes the
            // directory anywhere in the tree.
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

/// Options controlling the scan.
#[derive(Debug, Clone, Default)]
pub struct ScanOptions {
    pub exclude_globs: Vec<String>,
    pub follow_symlinks: bool,
    /// 0 = unlimited.
    pub max_file_size_mb: u64,
    /// When true the *entire* content of the selected root is scanned.
    pub include_all: bool,
}

/// Scan one backup root, returning the metadata of every eligible file.
///
/// `root_name` is the folder name used as the first path component below the
/// destination folder on Drive.
pub fn scan_root(
    root: &Path,
    root_name: &str,
    opts: &ScanOptions,
) -> std::io::Result<Vec<FileMeta>> {
    let mut out = Vec::new();
    let patterns: Vec<Pattern> = opts
        .exclude_globs
        .iter()
        .map(|g| Pattern::parse(g))
        .filter(|p| !p.components.is_empty())
        .collect();
    walk(root, root, root_name, opts, &patterns, &mut out)?;
    out.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
    Ok(out)
}

fn walk(
    _root: &Path,
    dir: &Path,
    prefix: &str,
    opts: &ScanOptions,
    patterns: &[Pattern],
    out: &mut Vec<FileMeta>,
) -> std::io::Result<()> {
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        let rel = format!("{prefix}/{name}");

        let file_type = match entry.file_type() {
            Ok(ft) => ft,
            Err(_) => continue,
        };

        if file_type.is_symlink() && !opts.follow_symlinks {
            continue;
        }

        let is_dir = if file_type.is_symlink() {
            path.is_dir()
        } else {
            file_type.is_dir()
        };

        if patterns.iter().any(|p| p.matches(&rel, is_dir)) {
            continue;
        }

        if is_dir {
            walk(_root, &path, &rel, opts, patterns, out)?;
            continue;
        }

        let meta = match entry.metadata() {
            Ok(m) => m,
            Err(_) => continue,
        };
        if !meta.is_file() {
            continue;
        }
        if opts.max_file_size_mb > 0 && meta.len() > opts.max_file_size_mb * 1024 * 1024 {
            continue;
        }
        let mtime_unix = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);

        out.push(FileMeta {
            abs_path: path,
            rel_path: rel,
            size: meta.len(),
            mtime_unix,
        });
    }
    Ok(())
}

/// Decide what to do with every scanned file, given the previous state.
///
/// * metadata identical → `Unchanged` (no hashing, no upload)
/// * metadata differs, hash identical → `Unchanged` (only the mtime moved)
/// * metadata differs, hash differs → `Upload`
pub fn diff(metas: &[FileMeta], state: &StateStore) -> DiffPlan {
    let mut plan = DiffPlan {
        total_files: metas.len(),
        ..Default::default()
    };
    let mut seen: Vec<String> = Vec::with_capacity(metas.len());

    for meta in metas {
        seen.push(meta.rel_path.clone());
        let previous = state.get(&meta.rel_path);
        match previous {
            Some(prev) if prev.size == meta.size && prev.mtime_unix == meta.mtime_unix => {
                plan.unchanged.push(meta.rel_path.clone());
            }
            Some(prev) => {
                // Metadata moved: hash to be sure before uploading.
                match hash_file(&meta.abs_path) {
                    Ok((sha256, md5)) => {
                        if sha256 == prev.sha256 {
                            plan.unchanged.push(meta.rel_path.clone());
                        } else {
                            plan.uploads.push(FileFingerprint {
                                abs_path: meta.abs_path.clone(),
                                rel_path: meta.rel_path.clone(),
                                size: meta.size,
                                mtime_unix: meta.mtime_unix,
                                sha256,
                                md5,
                            });
                        }
                    }
                    Err(e) => {
                        plan.skipped.push((meta.rel_path.clone(), e.to_string()));
                    }
                }
            }
            None => match hash_file(&meta.abs_path) {
                Ok((sha256, md5)) => plan.uploads.push(FileFingerprint {
                    abs_path: meta.abs_path.clone(),
                    rel_path: meta.rel_path.clone(),
                    size: meta.size,
                    mtime_unix: meta.mtime_unix,
                    sha256,
                    md5,
                }),
                Err(e) => {
                    plan.skipped.push((meta.rel_path.clone(), e.to_string()));
                }
            },
        }
    }

    plan.total_bytes = plan.uploads.iter().map(|f| f.size).sum();
    plan.missing_locally = state.missing_from(&seen);
    plan
}

/// Build the state entry for a successfully uploaded file.
pub fn state_entry_for(
    fingerprint: &FileFingerprint,
    drive_file_id: String,
    drive_md5: Option<String>,
) -> StateEntry {
    StateEntry {
        size: fingerprint.size,
        mtime_unix: fingerprint.mtime_unix,
        sha256: fingerprint.sha256.clone(),
        md5: fingerprint.md5.clone(),
        drive_file_id: Some(drive_file_id),
        drive_md5,
        uploaded_at: Some(chrono::Utc::now()),
    }
}

/// Normalise a relative path so it always uses `/` and has no leading separator.
pub fn normalise_rel(path: &Path) -> String {
    let mut parts: Vec<String> = Vec::new();
    for c in path.components() {
        match c {
            Component::Normal(p) => parts.push(p.to_string_lossy().to_string()),
            Component::RootDir | Component::CurDir | Component::Prefix(_) => {}
            Component::ParentDir => {}
        }
    }
    parts.join("/")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: &Path, content: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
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

        let nested = Pattern::parse("target/");
        assert!(nested.matches("src/target", true));
        assert!(!nested.matches("src/target", false));

        let deep = Pattern::parse("a/*/c.txt");
        assert!(deep.matches("a/b/c.txt", false));
        assert!(!deep.matches("a/b/d/c.txt", false));

        let deepstar = Pattern::parse("**/c.txt");
        assert!(deepstar.matches("a/b/c.txt", false));
        assert!(deepstar.matches("c.txt", false));
    }

    #[test]
    fn scan_respects_excludes_and_size_limit() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        write(&root.join("a.txt"), "hello");
        write(&root.join("sub/b.txt"), "world");
        write(&root.join(".git/config"), "x");
        write(&root.join("big.bin"), &"x".repeat(1024 * 1024 * 3));

        let opts = ScanOptions {
            exclude_globs: vec![".git/".into()],
            follow_symlinks: false,
            max_file_size_mb: 0,
            include_all: false,
        };
        let files = scan_root(&root, "root", &opts).unwrap();
        let names: Vec<String> = files.iter().map(|f| f.rel_path.clone()).collect();
        // No size limit in `opts`: big.bin is included, .git/ is excluded.
        assert_eq!(
            names,
            vec![
                "root/a.txt".to_string(),
                "root/big.bin".to_string(),
                "root/sub/b.txt".to_string(),
            ]
        );

        let limited = ScanOptions {
            max_file_size_mb: 1,
            ..opts.clone()
        };
        let small = scan_root(&root, "root", &limited).unwrap();
        assert!(small.iter().all(|f| f.size < 1024 * 1024));
        assert!(!small.iter().any(|f| f.rel_path.ends_with("big.bin")));
    }

    #[test]
    fn diff_detects_new_changed_and_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        write(&root.join("a.txt"), "hello");
        write(&root.join("b.txt"), "world");
        let opts = ScanOptions::default();

        // First run: everything is new.
        let metas = scan_root(&root, "root", &opts).unwrap();
        let mut state = StateStore::default();
        let plan = diff(&metas, &state);
        assert_eq!(plan.uploads.len(), 2);
        assert_eq!(plan.total_bytes, 10);

        // Simulate a successful upload of both files.
        for f in &plan.uploads {
            state.upsert(
                &f.rel_path,
                state_entry_for(f, format!("drive-{}", f.rel_path), Some(f.md5.clone())),
            );
        }

        // Second run without changes: nothing to upload.
        let metas = scan_root(&root, "root", &opts).unwrap();
        let plan = diff(&metas, &state);
        assert_eq!(
            plan.uploads.len(),
            0,
            "unchanged files must not be re-uploaded"
        );
        assert_eq!(plan.unchanged.len(), 2);

        // Third run: one file changed -> exactly one upload.
        std::thread::sleep(std::time::Duration::from_millis(1100));
        write(&root.join("b.txt"), "world changed");
        let metas = scan_root(&root, "root", &opts).unwrap();
        let plan = diff(&metas, &state);
        assert_eq!(plan.uploads.len(), 1);
        assert_eq!(plan.uploads[0].rel_path, "root/b.txt");
    }

    #[test]
    fn touch_without_content_change_is_not_reuploaded() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        write(&root.join("a.txt"), "same");
        let opts = ScanOptions::default();

        let metas = scan_root(&root, "root", &opts).unwrap();
        let mut state = StateStore::default();
        for f in diff(&metas, &state).uploads {
            state.upsert(&f.rel_path, state_entry_for(&f, "id".into(), None));
        }

        std::thread::sleep(std::time::Duration::from_millis(1100));
        write(&root.join("a.txt"), "same"); // identical content, new mtime
        let metas = scan_root(&root, "root", &opts).unwrap();
        let plan = diff(&metas, &state);
        assert_eq!(
            plan.uploads.len(),
            0,
            "mtime-only change must not trigger an upload"
        );
    }

    #[test]
    fn deleted_local_file_is_reported_not_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        write(&root.join("a.txt"), "hello");
        write(&root.join("gone.txt"), "bye");
        let opts = ScanOptions::default();

        let mut state = StateStore::default();
        for f in diff(&scan_root(&root, "root", &opts).unwrap(), &state).uploads {
            state.upsert(&f.rel_path, state_entry_for(&f, "id".into(), None));
        }

        fs::remove_file(root.join("gone.txt")).unwrap();
        let plan = diff(&scan_root(&root, "root", &opts).unwrap(), &state);
        assert_eq!(plan.missing_locally, vec!["root/gone.txt".to_string()]);
        assert_eq!(plan.uploads.len(), 0);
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
}
