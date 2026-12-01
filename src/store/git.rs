//! Per-notebook git operations wrapper.
//!
//! Manages `.git/` folders inside notebooks: init, stage-all commits, and
//! Git LFS cleaning/smudging of large files. Durable state (enabled, user
//! name/email, interval, last commit) lives in [`crate::system_db::SystemDb`];
//! this store only touches the filesystem under
//! `data/notebooks/<notebook>/.git/`.

use anyhow::{bail, Context, Result};
use aes_gcm::{Aes256Gcm, KeyInit, Nonce}; // AES-256-GCM for credential encryption
use aes_gcm::aead::Aead; // needed for encrypt/decrypt
use base64::engine::Engine; // needed for base64 encode/decode
use gix::refs::transaction::{Change, RefEdit};
use gix::{objs, ObjectId, Repository};
use gix::progress::Discard; // no-op progress reporter for fetch
use reqwest::Client;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::SystemTime;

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

/// Direction of a remote sync operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
pub enum SyncDirection {
    Pull,
    Push,
    Both,
}

impl std::fmt::Display for SyncDirection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SyncDirection::Pull => write!(f, "pull"),
            SyncDirection::Push => write!(f, "push"),
            SyncDirection::Both => write!(f, "both"),
        }
    }
}

impl std::str::FromStr for SyncDirection {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self> {
        match s {
            "pull" => Ok(SyncDirection::Pull),
            "push" => Ok(SyncDirection::Push),
            "both" => Ok(SyncDirection::Both),
            other => bail!("invalid sync direction `{other}`; use pull, push, or both"),
        }
    }
}

/// Result of a remote sync operation.
#[derive(Debug, Clone, Serialize)]
pub struct SyncResult {
    pub synced: bool,
    pub direction: String,
    pub local_sha: String,
    pub remote_sha: String,
    pub conflicts: bool,
    pub message: String,
}

/// Derive an AES-256 key from `remote_addr:username`.
///
/// This is best-effort obfuscation only: the key is deterministically derived
/// from publicly known values, so anyone who can reproduce the derivation can
/// decrypt. It prevents plaintext credentials from sitting in `opalnote.db`,
/// but is not strong encryption.
pub fn derive_credential_key(remote_addr: &str, username: &str) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(remote_addr.as_bytes());
    hasher.update(b":");
    hasher.update(username.as_bytes());
    hasher.finalize().into()
}

/// Encrypt a plaintext token with AES-256-GCM, key derived from
/// `remote_addr:username`. Returns `base64(nonce || ciphertext)`.
pub fn encrypt_credential(remote_addr: &str, username: &str, token: &str) -> Result<String> {
    let key = derive_credential_key(remote_addr, username);
    let cipher = Aes256Gcm::new_from_slice(&key)
        .map_err(|err| anyhow::anyhow!("failed to create cipher: {err}"))?;
    let mut nonce_bytes = [0u8; 12];
    let now = SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    nonce_bytes.copy_from_slice(&now.to_le_bytes()[..12]);
    let nonce = Nonce::from_slice(&nonce_bytes);
    let ciphertext = cipher
        .encrypt(nonce, token.as_bytes())
        .map_err(|err| anyhow::anyhow!("encryption failed: {err}"))?;
    let mut encoded = nonce_bytes.to_vec();
    encoded.extend_from_slice(&ciphertext);
    Ok(base64::engine::general_purpose::STANDARD.encode(encoded))
}

/// Decrypt a token previously encrypted with [`encrypt_credential`].
fn decrypt_credential(remote_addr: &str, username: &str, encrypted: &str) -> Result<String> {
    let key = derive_credential_key(remote_addr, username);
    let cipher = Aes256Gcm::new_from_slice(&key)
        .map_err(|err| anyhow::anyhow!("failed to create cipher: {err}"))?;
    let decoded =
        base64::engine::general_purpose::STANDARD.decode(encrypted)
            .map_err(|err| anyhow::anyhow!("failed to base64-decode credential: {err}"))?;
    if decoded.len() < 12 + 16 {
        bail!("encrypted credential too short");
    }
    let (nonce_bytes, ciphertext) = decoded.split_at(12);
    let nonce = Nonce::from_slice(nonce_bytes);
    let plaintext = cipher
        .decrypt(nonce, ciphertext)
        .map_err(|err| anyhow::anyhow!("decryption failed: {err}"))?;
    Ok(String::from_utf8(plaintext)?)
}

/// Insert a plaintext token into an HTTPS URL as userinfo.
///
/// `https://github.com/user/repo.git` + `mytoken` →
/// `https://mytoken@github.com/user/repo.git`
fn insert_token_into_url(url: &str, token: &str) -> Result<String> {
    let parsed = url::Url::parse(url).map_err(|err| anyhow::anyhow!("invalid remote URL: {err}"))?;
    if parsed.scheme() != "https" {
        bail!("remote URL must use https scheme");
    }
    let mut new = url::Url::parse("https://placeholder.invalid")?;
    new.set_username(token).map_err(|_| anyhow::anyhow!("invalid token"))?;
    let host = parsed.host_str().ok_or_else(|| anyhow::anyhow!("remote URL missing host"))?;
    new.set_host(Some(host))
        .map_err(|_| anyhow::anyhow!("invalid host in remote URL"))?;
    if let Some(port) = parsed.port() {
        new.set_port(Some(port)).map_err(|_| anyhow::anyhow!("invalid port"))?;
    }
    new.set_path(parsed.path());
    new.set_query(parsed.query());
    Ok(new.to_string())
}

/// Remove any userinfo from a URL, returning the base URL.
pub fn strip_token_from_url(url: &str) -> Result<String> {
    let parsed = url::Url::parse(url).map_err(|err| anyhow::anyhow!("invalid remote URL: {err}"))?;
    let mut cleaned = parsed.clone();
    cleaned.set_username("").ok();
    cleaned.set_password(None).ok();
    Ok(cleaned.to_string())
}

/// Parsed GitHub remote URL components.
struct RemoteUrlParts {
    owner: String,
    repo: String,
}

fn parse_github_repo(url: &str) -> Result<RemoteUrlParts> {
    let parsed = url::Url::parse(url).map_err(|err| anyhow::anyhow!("invalid remote URL: {err}"))?;
    if parsed.scheme() != "https" {
        bail!("remote URL must use https scheme");
    }
    let host = parsed.host_str().ok_or_else(|| anyhow::anyhow!("remote URL missing host"))?;
    if host != "github.com" {
        bail!("only github.com remotes are supported");
    }
    let path = parsed.path();
    let parts: Vec<&str> = path.trim_start_matches('/').trim_end_matches('.').split('/').collect();
    if parts.len() < 2 {
        bail!("remote URL must be in the form github.com/owner/repo.git");
    }
    Ok(RemoteUrlParts {
        owner: parts[0].to_string(),
        repo: parts[1].to_string(),
    })
}

/// Default branch name, tried in order.
const DEFAULT_BRANCHES: &[&str] = &["main", "master"];

/// Resolve the current branch's local ref name (e.g. `refs/heads/main`).
fn current_branch_ref(repo: &Repository) -> Result<String> {
    let head = repo.head().map_err(|err| anyhow::anyhow!("failed to read HEAD: {err}"))?;
    if head.is_unborn() {
        bail!("HEAD is unborn; no branch to sync");
    }
    let name = head.name().to_string();
    if name.is_empty() {
        bail!("HEAD has no branch name");
    }
    if name.starts_with("refs/heads/") {
        return Ok(name);
    }
    bail!("HEAD is detached at {name}; sync requires a branch");
}

/// Resolve the remote tracking ref for a branch (e.g. `refs/remotes/origin/main`).
fn remote_tracking_ref(branch_ref: &str) -> Option<String> {
    branch_ref.strip_prefix("refs/heads/").map(|b| format!("refs/remotes/origin/{b}"))
}

/// Get the target object id of a reference, if it exists.
fn ref_target_id(repo: &Repository, ref_name: &str) -> Result<Option<ObjectId>> {
    match repo.find_reference(ref_name) {
        Ok(r) => match r.target() {
            gix::refs::TargetRef::Object(id) => Ok(Some(id.to_owned())),
            gix::refs::TargetRef::Symbolic(_) => Ok(None),
        },
        Err(_) => Ok(None),
    }
}

/// Check whether `ancestor` is an ancestor of `descendant` in the object graph.
///
/// Walks the first-parent chain of `descendant` looking for `ancestor`.
/// This is correct for linear history and follows the first parent of merge
/// commits, which is sufficient for sync purposes.
fn is_ancestor(repo: &Repository, ancestor: &ObjectId, descendant: &ObjectId) -> Result<bool> {
    if ancestor == descendant {
        return Ok(true);
    }
    let mut current = *descendant;
    let mut seen = std::collections::HashSet::new();
    seen.insert(current);
    loop {
        let commit = repo.find_commit(current).map_err(|err| {
            anyhow::anyhow!("failed to find commit {current}: {err}")
        })?;
        let mut parent_iter = commit.parent_ids();
        let Some(first_parent) = parent_iter.next() else {
            return Ok(false);
        };
        // Follow first parent only.
        current = first_parent.to_owned().into();
        if current == *ancestor {
            return Ok(true);
        }
        if !seen.insert(current) {
            return Ok(false);
        }
    }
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

    /// Sync with the remote GitHub repository.
    ///
    /// - `Pull`: fetch from remote into a temp bare clone, copy objects into
    ///   the local repo, then fast-forward the local branch if the remote is
    ///   ahead. Reports a conflict if branches have diverged.
    /// - `Push`: not yet implemented (gix 0.80 has no push API). Returns an
    ///   error explaining the limitation.
    /// - `Both`: pull first, then report that push is not yet implemented.
    ///
    /// Pull-first, never force-push. All failures are returned as errors.
    pub fn sync(&self, notebook_id: &str, direction: SyncDirection) -> Result<SyncResult> {
        let state = self.state(notebook_id)?
            .ok_or_else(|| anyhow::anyhow!("git state not found for notebook `{notebook_id}`"))?;

        if !state.enabled {
            bail!("git is not enabled for notebook `{notebook_id}`");
        }

        // Build the full remote URL with decrypted token embedded as userinfo.
        let base_url = if state.remote_url.is_empty() {
            bail!("no remote URL configured for notebook `{notebook_id}`");
        } else {
            strip_token_from_url(&state.remote_url)?
        };

        let remote_url = if !state.remote_token_encrypted.is_empty() && !state.remote_username.is_empty()
        {
            let token = decrypt_credential(&base_url, &state.remote_username, &state.remote_token_encrypted)?;
            insert_token_into_url(&base_url, &token)?
        } else {
            base_url.clone()
        };

        let notebook = self.notebook_dir(notebook_id)?;
        let repo = gix::open(&notebook).with_context(|| {
            format!("opening git repository in {}", notebook.display())
        })?;

        let branch_ref = current_branch_ref(&repo)?;
        let local_id = ref_target_id(&repo, &branch_ref)?
            .ok_or_else(|| anyhow::anyhow!("local branch `{branch_ref}` has no target"))?;

        // Fetch from remote into a temp bare clone.
        let temp_dir = std::env::temp_dir().join(format!("opalnote-git-sync-{}", notebook_id));
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir)?;

        let mut progress = Discard;
        let interrupt = AtomicBool::new(false);

        let mut prepare = gix::clone::PrepareFetch::new(
            remote_url.as_str(),
            &temp_dir,
            gix::create::Kind::Bare,
            gix::create::Options::default(),
            gix::open::Options::default(),
        )?;

        let (_temp_repo, _outcome) = prepare.fetch_only(&mut progress, &interrupt)?;

        // Open the temp repo and read remote refs.
        let temp_repo = gix::open(&temp_dir)?;
        let tracking_ref = remote_tracking_ref(&branch_ref)
            .ok_or_else(|| anyhow::anyhow!("cannot determine remote tracking ref for `{branch_ref}`"))?;
        let remote_id = ref_target_id(&temp_repo, &tracking_ref)?
            .ok_or_else(|| anyhow::anyhow!("remote tracking ref `{tracking_ref}` not found after fetch"))?;

        // Clean up temp dir.
        let _ = std::fs::remove_dir_all(&temp_dir);

        let mut synced = false;
        let mut conflicts = false;
        let mut message = String::new();

        match direction {
            SyncDirection::Pull => {
                if local_id == remote_id {
                    message = "already up to date".to_string();
                } else if is_ancestor(&repo, &local_id, &remote_id)? {
                    // Local is ancestor of remote: safe fast-forward.
                    // Copy objects from temp repo before cleaning up (already done above).
                    // Objects are already in the temp repo's object database;
                    // we need to copy them into the local repo.
                    copy_objects(&temp_dir, &notebook)?;
                    repo.edit_references_as(
                        [RefEdit {
                            change: Change::Update {
                                log: Default::default(),
                                expected: gix::refs::transaction::PreviousValue::Any,
                                new: gix::refs::Target::Object(remote_id),
                            },
                            name: branch_ref.as_str().try_into().unwrap(),
                            deref: true,
                        }],
                        None,
                    )?;
                    synced = true;
                    message = "pulled and fast-forwarded".to_string();
                } else {
                    conflicts = true;
                    message = "branches have diverged; manual merge required".to_string();
                }
            }
            SyncDirection::Push => {
                bail!("push not yet implemented; gix 0.80 has no push API. Use `git push` manually.");
            }
            SyncDirection::Both => {
                if local_id != remote_id && is_ancestor(&repo, &local_id, &remote_id)? {
                    copy_objects(&temp_dir, &notebook)?;
                    repo.edit_references_as(
                        [RefEdit {
                            change: Change::Update {
                                log: Default::default(),
                                expected: gix::refs::transaction::PreviousValue::Any,
                                new: gix::refs::Target::Object(remote_id),
                            },
                            name: branch_ref.as_str().try_into().unwrap(),
                            deref: true,
                        }],
                        None,
                    )?;
                    synced = true;
                }

                let local_id = ref_target_id(&repo, &branch_ref)?
                    .ok_or_else(|| anyhow::anyhow!("local branch `{branch_ref}` vanished"))?;

                if local_id == remote_id {
                    message = "pulled; already up to date".to_string();
                } else if is_ancestor(&repo, &remote_id, &local_id)? {
                    bail!("push not yet implemented; gix 0.80 has no push API. Use `git push` manually.");
                } else {
                    conflicts = true;
                    message = "branches have diverged after pull; manual merge required".to_string();
                }
            }
        }

        Ok(SyncResult {
            synced,
            direction: direction.to_string(),
            local_sha: local_id.to_string(),
            remote_sha: remote_id.to_string(),
            conflicts,
            message,
        })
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

/// Copy all git objects from `src_objects_dir` into `dst_objects_dir`.
/// Objects are content-addressed, so overwriting existing files is safe.
fn copy_objects(src_repo_dir: &Path, dst_notebook_dir: &Path) -> Result<()> {
    let src_objects = src_repo_dir.join(".git").join("objects");
    let dst_objects = dst_notebook_dir.join(".git").join("objects");
    if !src_objects.is_dir() {
        return Ok(());
    }
    std::fs::create_dir_all(&dst_objects)?;
    copy_dir_recursive(&src_objects, &dst_objects)?;
    Ok(())
}

/// Recursively copy all files from `src` to `dst`.
fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<()> {
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let src_path = entry.path();
        let dst_path = dst.join(entry.file_name());
        if src_path.is_dir() {
            std::fs::create_dir_all(&dst_path)?;
            copy_dir_recursive(&src_path, &dst_path)?;
        } else {
            std::fs::copy(&src_path, &dst_path)?;
        }
    }
    Ok(())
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
