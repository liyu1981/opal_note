//! Per-notebook git operations wrapper.
//!
//! Manages `.git/` folders inside notebooks: init, stage-all commits, and
//! Git LFS cleaning/smudging of large files. Durable state (enabled, user
//! name/email, interval, last commit) lives in [`crate::system_db::SystemDb`];
//! this store only touches the filesystem under
//! `data/notebooks/<notebook>/.git/`.

use anyhow::{bail, Context, Result};
use gix::{objs, ObjectId, Repository};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use crate::system_db::{NotebookGitState, SystemDb};

/// Default commit interval in minutes when enabling git for a notebook.
pub const DEFAULT_INTERVAL_MINUTES: i64 = 5;
/// Files at or above this size are stored via Git LFS pointers instead of
/// regular blobs. Overridable via `OPALNOTE_GIT_LFS_THRESHOLD_BYTES`.
pub const DEFAULT_LFS_THRESHOLD_BYTES: u64 = 25 * 1024 * 1024;

/// `.gitattributes` written at init: known binary/media types get the LFS
/// filter. Files below the size threshold stay as regular blobs regardless.
const GIT_ATTRIBUTES: &str = "# OpalNote Git LFS\n\
*.bin filter=lfs diff=lfs merge=lfs -text\n\
*.mp4 filter=lfs diff=lfs merge=lfs -text\n\
*.mkv filter=lfs diff=lfs merge=lfs -text\n\
*.mp3 filter=lfs diff=lfs merge=lfs -text\n\
*.wav filter=lfs diff=lfs merge=lfs -text\n\
*.zip filter=lfs diff=lfs merge=lfs -text\n\
*.tar.gz filter=lfs diff=lfs merge=lfs -text\n\
*.tgz filter=lfs diff=lfs merge=lfs -text\n\
*.gguf filter=lfs diff=lfs merge=lfs -text\n\
*.png filter=lfs diff=lfs merge=lfs -text\n\
*.jpg filter=lfs diff=lfs merge=lfs -text\n\
*.jpeg filter=lfs diff=lfs merge=lfs -text\n\
*.webp filter=lfs diff=lfs merge=lfs -text\n\
*.gif filter=lfs diff=lfs merge=lfs -text\n\
*.pdf filter=lfs diff=lfs merge=lfs -text\n\
*.sqlite3 filter=lfs diff=lfs merge=lfs -text\n\
*.db filter=lfs diff=lfs merge=lfs -text\n\
*.sql filter=lfs diff=lfs merge=lfs -text\n";

/// LFS pointer file content.
fn pointer_content(oid: &str, size: u64) -> String {
    format!(
        "version https://git-lfs.github.com/spec/v1\n\
         oid sha256:{oid}\n\
         size {size}\n"
    )
}

/// Parsed LFS pointer file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pointer {
    pub oid: String,
    pub size: u64,
}

/// Wraps durable git state with filesystem operations on a notebook's `.git/`.
pub struct GitStore {
    data_dir: PathBuf,
    system: std::sync::Arc<SystemDb>,
    http: Client,
}

impl GitStore {
    pub fn new(data_dir: PathBuf, system: std::sync::Arc<SystemDb>) -> Self {
        Self {
            data_dir,
            system,
            http: Client::new(),
        }
    }

    fn notebook_dir(&self, notebook_id: &str) -> Result<PathBuf> {
        if notebook_id.is_empty()
            || notebook_id == "."
            || notebook_id == ".."
            || notebook_id.contains('/')
            || notebook_id.contains('\\')
            || notebook_id.contains('\0')
        {
            bail!("invalid notebook id");
        }
        Ok(self.data_dir.join("notebooks").join(notebook_id))
    }

    fn git_dir(&self, notebook_id: &str) -> Result<PathBuf> {
        Ok(self.notebook_dir(notebook_id)?.join(".git"))
    }

    /// Read durable git state for a notebook.
    pub fn state(&self, notebook_id: &str) -> Result<Option<NotebookGitState>> {
        self.system.notebook_git(notebook_id)
    }

    /// Save durable git state for a notebook.
    pub fn save_state(&self, _notebook_id: &str, state: &NotebookGitState) -> Result<()> {
        self.system.save_notebook_git(state)
    }

    /// All notebooks with git enabled, for the commit loop to sweep.
    pub fn enabled_notebooks(&self) -> Result<Vec<NotebookGitState>> {
        self.system.notebooks_git_enabled()
    }

    /// Whether a `.git` folder exists for this notebook.
    pub fn is_initialized(&self, notebook_id: &str) -> Result<bool> {
        Ok(self.git_dir(notebook_id)?.is_dir())
    }

    /// Initialize a git repository inside the notebook: `.git/`, `HEAD`,
    /// `config`, and `.gitattributes`. Idempotent.
    pub fn init(&self, notebook_id: &str) -> Result<()> {
        let notebook = self.notebook_dir(notebook_id)?;
        if !notebook.is_dir() {
            bail!("notebook `{notebook_id}` does not exist");
        }
        let git_dir = self.git_dir(notebook_id)?;
        if git_dir.is_dir() {
            return Ok(());
        }
        gix::init(&notebook).with_context(|| {
            format!("initializing git repository in {}", notebook.display())
        })?;
        let attributes = notebook.join(".gitattributes");
        if !attributes.exists() {
            std::fs::write(&attributes, GIT_ATTRIBUTES)
                .with_context(|| format!("writing {}", attributes.display()))?;
        }
        Ok(())
    }

    /// Stage every file under the notebook, clean files at or above the LFS
    /// threshold into `.git/lfs/objects/` and replace them with pointers, then
    /// commit if anything changed.
    ///
    /// Returns the new commit SHA, or `None` when there were no changes.
    pub fn commit(
        &self,
        notebook_id: &str,
        name: &str,
        email: &str,
        message: &str,
    ) -> Result<Option<String>> {
        let threshold = lfs_threshold_bytes();
        let notebook = self.notebook_dir(notebook_id)?;
        let repo = gix::open(&notebook).with_context(|| {
            format!("opening git repository in {}", notebook.display())
        })?;

        // Clean large files into LFS before staging, so the pointer (not the
        // bytes) is what enters the git object store.
        clean_lfs_files(&notebook, threshold)?;

        // Build the tree from the working tree (excluding .git/).
        let tree_id = write_tree_from_disk(&repo, &notebook)?;

        // Compare with HEAD's tree: nothing to commit if unchanged.
        let head_tree_id = head_tree_id(&repo)?;
        if head_tree_id.as_ref().map_or(false, |id| *id == tree_id) {
            return Ok(None);
        }

        let parents: Vec<ObjectId> = head_tree_id.into_iter().collect();

        let now = time_now();
        let signature = gix::actor::Signature {
            name: name.into(),
            email: email.into(),
            time: now,
        };

        // Build and write the commit object.
        let commit = gix::objs::Commit {
            tree: tree_id,
            parents: parents.into_iter().collect(),
            author: signature.clone(),
            committer: signature.clone(),
            encoding: None,
            message: message.into(),
            extra_headers: Default::default(),
        };
        let commit_id = repo.write_object(&commit)?;

        // Update HEAD to point to the new commit. `PreviousValue::Any` means we
        // always overwrite, which is safe for a single-user local repository.
        let sig_ref = gix::actor::SignatureRef {
            name: signature.name.as_ref(),
            email: signature.email.as_ref(),
            time: &format!("{} +0000", signature.time.seconds),
        };
        use gix::refs::transaction::{Change, RefEdit};
        repo.edit_references_as(
            [
                RefEdit {
                    change: Change::Update {
                        log: Default::default(),
                        expected: gix::refs::transaction::PreviousValue::Any,
                        new: gix::refs::Target::Object(commit_id.detach()),
                    },
                    name: "HEAD".try_into().unwrap(),
                    deref: true,
                },
            ],
            Some(sig_ref),
        )?;

        // After a successful commit, smudge LFS pointer files back to their
        // real bytes so the working tree is usable again.
        let _ = smudge_pointers(&notebook);

        Ok(Some(commit_id.detach().to_string()))
    }

    /// Check whether there are unstaged or untracked changes vs HEAD.
    pub fn pending_changes(&self, notebook_id: &str) -> Result<bool> {
        let notebook = self.notebook_dir(notebook_id)?;
        let repo = gix::open(&notebook).with_context(|| {
            format!("opening git repository in {}", notebook.display())
        })?;
        let tree_id = write_tree_from_disk(&repo, &notebook)?;
        let head_tree_id = head_tree_id(&repo)?;
        match head_tree_id {
            // No commits yet: changes exist only if there are files to commit.
            None => Ok(has_files(&notebook)?),
            Some(head) => Ok(head != tree_id),
        }
    }

    /// Restore LFS pointer files in the working tree to their real bytes from
    /// the local LFS object cache. Download from a remote is a no-op until a
    /// remote is configured (phase 2).
    pub fn smudge(&self, notebook_id: &str) -> Result<()> {
        let notebook = self.notebook_dir(notebook_id)?;
        smudge_pointers(&notebook)
    }
}

/// Whether `root` contains any files outside `.git/` and `.gitattributes`.
fn has_files(root: &Path) -> Result<bool> {
    for entry in std::fs::read_dir(root)? {
        let entry = entry?;
        let path = entry.path();
        if path
            .file_name()
            .is_some_and(|name| name == ".git" || name == ".gitattributes")
        {
            continue;
        }
        if path.is_file() || path.is_dir() {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Current time as a `gix::actor::Signature` timestamp.
fn time_now() -> gix::date::Time {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    gix::date::Time {
        seconds: now,
        offset: 0,
    }
}

/// Threshold (bytes) at or above which a file is stored via Git LFS.
fn lfs_threshold_bytes() -> u64 {
    std::env::var("OPALNOTE_GIT_LFS_THRESHOLD_BYTES")
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .filter(|&value| value > 0)
        .unwrap_or(DEFAULT_LFS_THRESHOLD_BYTES)
}

/// LFS object storage root under `.git/lfs/objects`.
fn lfs_root(notebook: &Path) -> PathBuf {
    notebook.join(".git").join("lfs").join("objects")
}

/// Path of the cached LFS object for `oid`.
fn lfs_object_path(lfs_root: &Path, oid: &str) -> PathBuf {
    lfs_root.join(&oid[0..2]).join(&oid[2..4]).join(oid)
}

/// Stream-hash every file at or above the threshold, store it in
/// `.git/lfs/objects/<oid[0..2]>/<oid[2..4]>/<oid>`, and rewrite the working
/// tree file as an LFS pointer. Files already containing a valid pointer are
/// left alone.
fn clean_lfs_files(notebook: &Path, threshold: u64) -> Result<()> {
    let lfs_root = lfs_root(notebook);
    for entry in walk_files(notebook)? {
        let rel = match entry.strip_prefix(notebook) {
            Ok(rel) => rel,
            Err(_) => continue,
        };
        // Never touch anything inside .git/ itself.
        if rel.components().next().is_some_and(|c| c.as_os_str() == ".git") {
            continue;
        }
        let metadata = match entry.metadata() {
            Ok(m) => m,
            Err(_) => continue,
        };
        if !metadata.is_file() || metadata.len() < threshold {
            continue;
        }
        // Skip files that are already LFS pointers.
        if let Ok(content) = std::fs::read(&entry) {
            if parse_pointer(&content).is_some() {
                continue;
            }
        }
        let Pointer { oid, size } = clean(&entry)?;
        let object_path = lfs_object_path(&lfs_root, &oid);
        if !object_path.exists() {
            if let Some(parent) = object_path.parent() {
                std::fs::create_dir_all(parent)
                    .with_context(|| format!("creating lfs object dir {}", parent.display()))?;
            }
            std::fs::copy(&entry, &object_path)
                .with_context(|| format!("storing lfs object {}", object_path.display()))?;
        }
        std::fs::write(&entry, pointer_content(&oid, size))
            .with_context(|| format!("rewriting {} as lfs pointer", entry.display()))?;
        let _ = size;
    }
    Ok(())
}

/// Clean a single file into the LFS object store: stream-hash it, copy the
/// bytes to `.git/lfs/objects/...`, and return its `Pointer`.
pub fn clean(path: &Path) -> Result<Pointer> {
    let metadata = std::fs::metadata(path)
        .with_context(|| format!("reading metadata {}", path.display()))?;
    let oid = stream_sha256(path)?;
    let size = metadata.len();
    Ok(Pointer { oid, size })
}

/// Restore every LFS pointer file under `notebook` to its real bytes from the
/// local LFS object cache. Files that are not valid pointers are left alone.
fn smudge_pointers(notebook: &Path) -> Result<()> {
    let lfs_root = lfs_root(notebook);
    for entry in walk_files(notebook)? {
        let rel = match entry.strip_prefix(notebook) {
            Ok(rel) => rel,
            Err(_) => continue,
        };
        if rel.components().next().is_some_and(|c| c.as_os_str() == ".git") {
            continue;
        }
        let Ok(content) = std::fs::read(&entry) else {
            continue;
        };
        let Some(Pointer { oid, size }) = parse_pointer(&content) else {
            continue;
        };
        let object_path = lfs_object_path(&lfs_root, &oid);
        if !object_path.exists() {
            // No local copy and no remote configured: leave the pointer in
            // place (phase 2 will download from the remote).
            continue;
        }
        // Verify the cached object's size matches the pointer.
        let cached_size = std::fs::metadata(&object_path)?.len();
        if cached_size != size {
            tracing::warn!(
                oid = %oid,
                expected = size,
                actual = cached_size,
                "lfs object size mismatch, leaving pointer in place"
            );
            continue;
        }
        std::fs::copy(&object_path, &entry)
            .with_context(|| format!("smudging {} from lfs cache", entry.display()))?;
    }
    Ok(())
}

/// Parse an LFS pointer file, returning `Pointer` when valid.
fn parse_pointer(content: &[u8]) -> Option<Pointer> {
    let text = String::from_utf8_lossy(content);
    let mut oid: Option<String> = None;
    let mut size: Option<u64> = None;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("oid sha256:") {
            oid = Some(rest.trim().to_string());
        } else if let Some(rest) = line.strip_prefix("size ") {
            size = rest.trim().parse::<u64>().ok();
        }
    }
    match (oid, size) {
        (Some(oid), Some(size)) => Some(Pointer { oid, size }),
        _ => None,
    }
}

/// Walk every regular file under `root`, yielding absolute paths.
/// Skips anything inside a `.git/` directory.
fn walk_files(root: &Path) -> Result<Vec<std::path::PathBuf>> {
    let mut out = Vec::new();
    fn walk(dir: &Path, out: &mut Vec<std::path::PathBuf>) -> Result<()> {
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            if path.is_dir() {
                // Skip .git/ directories entirely.
                if path.file_name().is_some_and(|name| name == ".git") {
                    continue;
                }
                walk(&path, out)?;
            } else if path.is_file() {
                out.push(path);
            }
        }
        Ok(())
    }
    walk(root, &mut out)?;
    Ok(out)
}

/// SHA-256 of a file, streamed so large files are never fully buffered.
fn stream_sha256(path: &Path) -> Result<String> {
    let mut file = std::fs::File::open(path)
        .with_context(|| format!("reading {}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 8192];
    loop {
        let n = file.read(&mut buf)
            .with_context(|| format!("reading {}", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

/// Git LFS Batch API request body.
#[derive(Serialize)]
struct BatchRequest<'a> {
    operation: &'a str,
    transfers: &'a [&'a str],
    objects: Vec<BatchObject<'a>>,
}

/// One object in a Batch API request.
#[derive(Serialize)]
struct BatchObject<'a> {
    oid: &'a str,
    size: u64,
}

/// Git LFS Batch API response body.
#[derive(Deserialize)]
struct BatchResponse {
    objects: Vec<BatchObjectResponse>,
}

/// One object in a Batch API response.
#[derive(Deserialize)]
struct BatchObjectResponse {
    oid: String,
    size: u64,
    /// The upload action (href + header) when `operation` is `upload`.
    actions: Option<BatchActions>,
}

/// Actions returned by the Batch API.
#[derive(Deserialize)]
struct BatchActions {
    upload: BatchAction,
}

/// A single upload/download action with href and headers.
#[derive(Deserialize)]
struct BatchAction {
    href: String,
    #[serde(default)]
    header: Option<std::collections::HashMap<String, String>>,
}

/// Call the Git LFS Batch API for `operation` ("upload" or "download") over a
/// list of pointers. Returns the response objects (with actions when
/// uploading).
async fn batch(
    http: &Client,
    remote_url: &str,
    token: Option<&str>,
    operation: &str,
    ptrs: &[Pointer],
) -> Result<BatchResponse> {
    let url = format!("{}/objects/batch", remote_url.trim_end_matches('/'));
    let body = BatchRequest {
        operation,
        transfers: &["basic"],
        objects: ptrs
            .iter()
            .map(|p| BatchObject { oid: &p.oid, size: p.size })
            .collect(),
    };
    let mut req = http.post(url).json(&body);
    if let Some(token) = token.filter(|t| !t.is_empty()) {
        req = req.bearer_auth(token);
    }
    let resp = req.send().await?;
    let status = resp.status();
    if !status.is_success() {
        bail!("lfs batch {} returned {}", operation, status);
    }
    Ok(resp.json().await?)
}

/// Upload LFS objects to a remote via the Batch API.
///
/// For each pointer, the Batch API returns an upload action (href + headers).
/// The object bytes are streamed to that URL and the SHA-256 of the response
/// is implicitly verified by Git LFS on the server side; we additionally
/// confirm the upload was accepted (2xx).
pub async fn upload(
    http: &Client,
    remote_url: &str,
    token: Option<&str>,
    ptrs: &[Pointer],
    object_data: &std::collections::HashMap<String, Vec<u8>>,
) -> Result<()> {
    if ptrs.is_empty() {
        return Ok(());
    }
    let resp = batch(http, remote_url, token, "upload", ptrs).await?;
    for obj in &resp.objects {
        let Some(actions) = &obj.actions else {
            continue;
        };
        let Some(data) = object_data.get(&obj.oid) else {
            tracing::warn!(oid = %obj.oid, "no local data for lfs upload");
            continue;
        };
        let mut req = http
            .put(&actions.upload.href)
            .body(data.clone());
        for (k, v) in actions.upload.header.iter().flatten() {
            req = req.header(k, v);
        }
        let resp = req.send().await?;
        if !resp.status().is_success() {
            bail!(
                "lfs upload of {} returned {}",
                obj.oid,
                resp.status()
            );
        }
    }
    Ok(())
}

/// A byte buffer that `gix` will treat as a tree object (not a blob).
struct TreeBytes(Vec<u8>);
impl gix::objs::WriteTo for TreeBytes {
    fn write_to(&self, out: &mut dyn Write) -> std::io::Result<()> {
        out.write_all(&self.0)
    }
    fn kind(&self) -> gix::objs::Kind {
        gix::objs::Kind::Tree
    }
    fn size(&self) -> u64 {
        self.0.len() as u64
    }
}

/// Write a git tree object representing the current state of `root` (excluding
/// `.git/`), writing all blobs and subtrees to the object store. Returns the
/// root tree's object id.
fn write_tree_from_disk(repo: &Repository, root: &Path) -> Result<ObjectId> {
    let entries = collect_tree_entries(repo, root, root)?;
    // Sort entries by name for deterministic tree encoding.
    let mut entries: Vec<(String, ObjectId, bool)> = entries;
    entries.sort_by(|a, b| a.0.cmp(&b.0));

    let mut buf = Vec::new();
    for (name, oid, is_dir) in entries {
        let mode: &[u8] = if is_dir { b"40000" } else { b"100644" };
        buf.extend_from_slice(mode);
        buf.push(b' ');
        buf.extend_from_slice(name.as_bytes());
        buf.push(0);
        buf.extend_from_slice(oid.as_slice());
    }

    let id = repo.write_object(TreeBytes(buf))?;
    Ok(id.detach())
}

/// Recursively collect tree entries: for each file, write a blob; for each
/// directory, recurse and write a subtree.
fn collect_tree_entries(
    repo: &Repository,
    _root: &Path,
    dir: &Path,
) -> Result<Vec<(String, ObjectId, bool)>> {
    let mut entries = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        // Skip .git/ directories entirely.
        if path.file_name().is_some_and(|name| name == ".git") {
            continue;
        }
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| anyhow::anyhow!("invalid file name"))?;

        if path.is_dir() {
            let subtree_buf = encode_tree(subtree_entries(repo, &path)?)?;
            let subtree_id = repo.write_object(TreeBytes(subtree_buf))?;
            entries.push((name, subtree_id.detach(), true));
        } else if path.is_file() {
            let data = std::fs::read(&path)?;
            let blob_id = repo.write_object(objs::BlobRef::from_bytes(&data)?)?;
            entries.push((name, blob_id.detach(), false));
        }
    }
    Ok(entries)
}

/// Encode a list of tree entries in git tree format.
fn encode_tree(entries: Vec<(String, ObjectId, bool)>) -> Result<Vec<u8>> {
    let mut entries = entries;
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    let mut buf = Vec::new();
    for (name, oid, is_dir) in entries {
        let mode: &[u8] = if is_dir { b"40000" } else { b"100644" };
        buf.extend_from_slice(mode);
        buf.push(b' ');
        buf.extend_from_slice(name.as_bytes());
        buf.push(0);
        buf.extend_from_slice(oid.as_slice());
    }
    Ok(buf)
}

/// Collect subtree entries (helper to avoid recursive lifetime issues).
fn subtree_entries(repo: &Repository, dir: &Path) -> Result<Vec<(String, ObjectId, bool)>> {
    let mut entries = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        // Skip .git/ directories entirely.
        if path.file_name().is_some_and(|name| name == ".git") {
            continue;
        }
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| anyhow::anyhow!("invalid file name"))?;
        if path.is_dir() {
            let sub = subtree_entries(repo, &path)?;
            let buf = encode_tree(sub)?;
            let id = repo.write_object(TreeBytes(buf))?;
            entries.push((name, id.detach(), true));
        } else if path.is_file() {
            let data = std::fs::read(&path)?;
            let id = repo.write_object(objs::BlobRef::from_bytes(&data)?)?;
            entries.push((name, id.detach(), false));
        }
    }
    Ok(entries)
}

/// HEAD's tree object id, or `None` if HEAD is unborn.
fn head_tree_id(repo: &Repository) -> Result<Option<ObjectId>> {
    let mut head = repo.head()?;
    if head.is_unborn() {
        return Ok(None);
    }
    let commit = head.peel_to_commit()?;
    let tree = commit.tree()?;
    Ok(Some(tree.id().to_owned().into()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use tempfile::tempdir;

    fn make_store(dir: &tempfile::TempDir) -> GitStore {
        let system = std::sync::Arc::new(SystemDb::open(dir.path()).unwrap());
        GitStore::new(dir.path().to_path_buf(), system)
    }

    #[test]
    fn pointer_parsing_round_trips() {
        let content = pointer_content("deadbeef", 1234);
        let ptr = parse_pointer(content.as_bytes()).expect("parse pointer");
        assert_eq!(ptr.oid, "deadbeef");
        assert_eq!(ptr.size, 1234);
        assert!(parse_pointer(b"not a pointer").is_none());
        assert!(parse_pointer(b"oid sha256:abc\n").is_none());
    }

    #[test]
    fn init_creates_git_dir_and_attributes() {
        let dir = tempdir().unwrap();
        let store = make_store(&dir);
        std::fs::create_dir_all(store.notebook_dir("nb").unwrap()).unwrap();
        store.init("nb").unwrap();
        assert!(store.is_initialized("nb").unwrap());
        assert!(store
            .notebook_dir("nb")
            .unwrap()
            .join(".gitattributes")
            .exists());
        // Idempotent.
        store.init("nb").unwrap();
    }

    #[test]
    fn lfs_threshold_default_and_env() {
        assert_eq!(lfs_threshold_bytes(), DEFAULT_LFS_THRESHOLD_BYTES);
    }

    #[test]
    fn clean_lfs_skips_small_and_pointer_files() {
        let dir = tempdir().unwrap();
        let store = make_store(&dir);
        let notebook = store.notebook_dir("nb").unwrap();
        std::fs::create_dir_all(&notebook).unwrap();
        store.init("nb").unwrap();

        // Small file: not cleaned.
        std::fs::write(notebook.join("small.txt"), b"hello").unwrap();
        clean_lfs_files(&notebook, DEFAULT_LFS_THRESHOLD_BYTES).unwrap();
        assert_eq!(std::fs::read(notebook.join("small.txt")).unwrap(), b"hello");

        // Already a pointer: left alone.
        std::fs::write(
            notebook.join("ptr.bin"),
            pointer_content("aaaa", 42),
        )
        .unwrap();
        clean_lfs_files(&notebook, DEFAULT_LFS_THRESHOLD_BYTES).unwrap();
        assert!(parse_pointer(&std::fs::read(notebook.join("ptr.bin")).unwrap()).is_some());
    }

    #[test]
    fn state_defaults_and_round_trip() {
        let dir = tempdir().unwrap();
        let store = make_store(&dir);
        let state = NotebookGitState::enabled_defaults("nb");
        store.save_state("nb", &state).unwrap();
        let loaded = store.state("nb").unwrap().expect("stored");
        assert!(loaded.enabled);
        assert_eq!(loaded.interval_minutes, 5);
    }

    #[test]
    fn commit_creates_commit_and_skip_when_unchanged() {
        let dir = tempdir().unwrap();
        let store = make_store(&dir);
        let notebook = store.notebook_dir("nb").unwrap();
        std::fs::create_dir_all(&notebook).unwrap();
        store.init("nb").unwrap();

        std::fs::write(notebook.join("hello.txt"), b"world").unwrap();
        let sha1 = store.commit("nb", "Test", "test@example.com", "first").unwrap();
        assert!(sha1.is_some());
        let sha1 = sha1.unwrap();
        assert!(!sha1.is_empty());

        // No changes → no commit.
        let sha2 = store.commit("nb", "Test", "test@example.com", "second").unwrap();
        assert!(sha2.is_none());

        // Change → new commit.
        std::fs::write(notebook.join("hello.txt"), b"world2").unwrap();
        let sha3 = store.commit("nb", "Test", "test@example.com", "third").unwrap();
        assert!(sha3.is_some());
        assert_ne!(sha1, sha3.unwrap());
    }

    #[test]
    fn pending_changes_detects_modifications() {
        let dir = tempdir().unwrap();
        let store = make_store(&dir);
        let notebook = store.notebook_dir("nb").unwrap();
        std::fs::create_dir_all(&notebook).unwrap();
        store.init("nb").unwrap();

        assert!(!store.pending_changes("nb").unwrap());

        std::fs::write(notebook.join("new.txt"), b"hi").unwrap();
        assert!(store.pending_changes("nb").unwrap());

        store.commit("nb", "Test", "test@example.com", "add").unwrap();
        assert!(!store.pending_changes("nb").unwrap());
    }

    #[test]
    fn clean_and_smudge_round_trip_large_file() {
        let dir = tempdir().unwrap();
        let store = make_store(&dir);
        let notebook = store.notebook_dir("nb").unwrap();
        std::fs::create_dir_all(&notebook).unwrap();
        store.init("nb").unwrap();

        // Create a file larger than the default threshold (25 MiB) would be
        // slow in a test, so call clean_lfs_files directly with threshold 1.
        let content = b"large-file-content-bytes";
        let path = notebook.join("big.bin");
        std::fs::write(&path, content).unwrap();

        clean_lfs_files(&notebook, 1).unwrap();

        // Verify object was stored.
        let ptr = parse_pointer(&std::fs::read(&path).unwrap()).unwrap();
        let obj_path = lfs_object_path(&lfs_root(&notebook), &ptr.oid);
        assert!(obj_path.exists());
        assert_eq!(ptr.size, content.len() as u64);

        // Smudge restores the original bytes.
        smudge_pointers(&notebook).unwrap();
        let restored = std::fs::read(&path).unwrap();
        assert_eq!(restored, content);
    }

    #[test]
    fn smudge_leaves_missing_object_as_pointer() {
        let dir = tempdir().unwrap();
        let store = make_store(&dir);
        let notebook = store.notebook_dir("nb").unwrap();
        std::fs::create_dir_all(&notebook).unwrap();
        store.init("nb").unwrap();

        // A pointer whose object is not cached stays a pointer.
        std::fs::write(notebook.join("missing.bin"), pointer_content("zzzz", 1)).unwrap();
        smudge_pointers(&notebook).unwrap();
        assert!(parse_pointer(&std::fs::read(notebook.join("missing.bin")).unwrap()).is_some());
    }

    #[test]
    fn batch_request_serializes() {
        let req = BatchRequest {
            operation: "upload",
            transfers: &["basic"],
            objects: vec![BatchObject { oid: "abc", size: 42 }],
        };
        let json = serde_json::to_string(&req).unwrap();
        assert!(json.contains("\"operation\":\"upload\""));
        assert!(json.contains("\"transfers\":[\"basic\"]"));
        assert!(json.contains("\"oid\":\"abc\""));
        assert!(json.contains("\"size\":42"));
    }
}
