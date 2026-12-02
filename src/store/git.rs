//! Per-notebook git operations wrapper.
//!
//! Manages `.git/` folders inside notebooks: init, stage-all commits, and
//! Git LFS cleaning/smudging of large files. Durable state (enabled, user
//! name/email, interval, last commit, remote) lives in
//! [`crate::system_db::SystemDb`]; this store only touches the filesystem
//! under `data/notebooks/<notebook>/`.
//!
//! All git plumbing and the remote transport are provided by `grit-lib`
//! (pure Rust, no external `git` binary): object reads/writes, refs, the
//! smart-HTTP/local fetch and push transports.

use aes_gcm::aead::Aead;
use aes_gcm::{Aes256Gcm, KeyInit, Nonce};
use anyhow::{bail, Context, Result};
use base64::engine::Engine;
use grit_lib::config::environment::RepositoryOptions;
use grit_lib::ident::Signature;
use grit_lib::objects::{FileMode, NewCommit, ObjectKind, ObjectId, TreeEntry};
use grit_lib::progress::{CancelToken, NullProgress};
use grit_lib::refs::commit_ref_update_on_store;
use grit_lib::refs::store::{RawRef, RefName, RefNameRef, RefUpdate};
use grit_lib::remote::transfer::{FetchOptions, PushOptions, PushRefSpec};
use grit_lib::remote::{ListRefsOptions, Remote};
use grit_lib::repo::{InitOptions, Repository};
use grit_lib::state::HeadState;
use reqwest::blocking::Client;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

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
///
/// Serde speaks lowercase (`"pull"`/`"push"`/`"both"`), matching [`FromStr`]
/// and [`Display`](Self::fmt) and the documented API shape.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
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

/// The username half of the URL/Basic credential: GitHub accepts any user
/// with a PAT as the password, and an empty configured name uses the
/// conventional `x-access-token` placeholder.
fn auth_username(username: &str) -> &str {
    if username.trim().is_empty() {
        "x-access-token"
    } else {
        username.trim()
    }
}

/// Insert a plaintext token into an HTTPS URL as `username:password` userinfo.
///
/// `https://github.com/user/repo.git` + `octocat` + `mytoken` →
/// `https://octocat:mytoken@github.com/user/repo.git`
///
/// Both fields must be set: grit's HTTP transport only builds a Basic auth
/// header when the URL userinfo is complete (non-empty user *and* password).
/// An empty username falls back to `x-access-token`, GitHub's conventional
/// placeholder for token-only authentication.
fn insert_token_into_url(url: &str, username: &str, token: &str) -> Result<String> {
    let parsed = url::Url::parse(url).map_err(|err| anyhow::anyhow!("invalid remote URL: {err}"))?;
    if parsed.scheme() != "https" {
        bail!("remote URL must use https scheme");
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| anyhow::anyhow!("remote URL missing host"))?;
    let user = auth_username(username);
    let mut new = url::Url::parse("https://placeholder.invalid")?;
    new.set_username(user)
        .map_err(|_| anyhow::anyhow!("invalid username"))?;
    new.set_password(Some(token))
        .map_err(|_| anyhow::anyhow!("invalid token"))?;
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
    #[allow(dead_code)]
    owner: String,
    #[allow(dead_code)]
    repo: String,
}

/// Validate that `url` is an `https://github.com/owner/repo` remote.
///
/// Only GitHub Fine-Grained PATs over HTTPS are supported for authenticated
/// sync, so a token-carrying remote must point at github.com.
fn parse_github_repo(url: &str) -> Result<RemoteUrlParts> {
    let parsed = url::Url::parse(url).map_err(|err| anyhow::anyhow!("invalid remote URL: {err}"))?;
    if parsed.scheme() != "https" {
        bail!("remote URL must use https scheme");
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| anyhow::anyhow!("remote URL missing host"))?;
    if host != "github.com" {
        bail!("only github.com remotes are supported");
    }
    let path = parsed.path();
    let parts: Vec<&str> = path
        .trim_start_matches('/')
        .trim_end_matches('.')
        .split('/')
        .collect();
    if parts.len() < 2 {
        bail!("remote URL must be in the form github.com/owner/repo.git");
    }
    Ok(RemoteUrlParts {
        owner: parts[0].to_string(),
        repo: parts[1].to_string(),
    })
}

/// Open the notebook's repository with its work tree attached.
fn open_repo(notebook: &Path) -> Result<Repository> {
    let git_dir = notebook.join(".git");
    Repository::open(
        &git_dir,
        &RepositoryOptions::empty().with_work_tree(notebook),
    )
    .with_context(|| format!("opening git repository in {}", notebook.display()))
}

/// Resolve HEAD to `(refname, commit_oid)`.
///
/// A symbolic HEAD yields its branch ref (e.g. `refs/heads/main`); a detached
/// HEAD yields the literal `HEAD` so callers update it directly. An unborn
/// branch yields `oid: None`.
fn head_state(repo: &Repository) -> Result<(String, Option<ObjectId>)> {
    match repo.references().head()? {
        HeadState::Branch { refname, oid, .. } => Ok((refname, oid)),
        HeadState::Detached { oid, .. } => Ok(("HEAD".to_string(), Some(oid))),
        HeadState::Invalid => bail!("HEAD is invalid"),
    }
}

/// HEAD's tree object id, or `None` when HEAD is unborn.
fn head_tree_id(repo: &Repository) -> Result<Option<ObjectId>> {
    let head = repo.references().head()?;
    Ok(head.tree(repo.odb())?)
}

/// Read a direct ref's target, or `None` when the ref is missing/symbolic.
fn ref_target_id(repo: &Repository, ref_name: &str) -> Result<Option<ObjectId>> {
    let name = RefNameRef::new(ref_name)?;
    match repo.ref_store().read_raw(name)? {
        Some(RawRef::Direct(oid)) => Ok(Some(oid)),
        _ => Ok(None),
    }
}

/// Whether `ancestor` is an ancestor of `descendant` in the object graph.
///
/// Walks every parent edge of `descendant` (merge-aware) with a visited set.
/// A commit that cannot be read — e.g. one written by an older build whose
/// parent slot holds a tree oid — stops that branch instead of failing the
/// whole walk, so sync still reports a definite answer.
fn is_ancestor(repo: &Repository, ancestor: &ObjectId, descendant: &ObjectId) -> Result<bool> {
    if ancestor == descendant {
        return Ok(true);
    }
    let mut stack = vec![*descendant];
    let mut seen = BTreeSet::new();
    while let Some(oid) = stack.pop() {
        if oid == *ancestor {
            return Ok(true);
        }
        if !seen.insert(oid) {
            continue;
        }
        let Ok(commit) = repo.objects().read_commit(&oid) else {
            continue;
        };
        stack.extend(commit.parents);
    }
    Ok(false)
}

/// Rewrite `.gitattributes` if a checkout removed it.
fn ensure_gitattributes(notebook: &Path) -> Result<()> {
    let attributes = notebook.join(".gitattributes");
    if !attributes.exists() {
        std::fs::write(&attributes, GIT_ATTRIBUTES)
            .with_context(|| format!("writing {}", attributes.display()))?;
    }
    Ok(())
}

/// Push `branch_ref` to the remote with force-with-lease semantics.
///
/// `expected_old` is the remote tip we observed: `Some` pins the update to
/// that exact value, `None` requires the branch to be absent (create-only).
/// `force` is always `false` — a stale lease or a non-fast-forward update is
/// rejected by the remote rather than overwriting someone else's work.
fn push_branch(
    remote: &Remote,
    repo: &Repository,
    branch_ref: &str,
    local: ObjectId,
    expected_old: Option<ObjectId>,
) -> Result<()> {
    let base = PushRefSpec::default()
        .with_src(Some(local))
        .with_src_ref(Some(branch_ref.to_string()))
        .with_dst(branch_ref.to_string())
        .with_force(false);
    let spec = match expected_old {
        Some(oid) => base.with_expected_old(Some(oid)),
        None => base.with_expect_absent(true),
    };
    let mut progress = NullProgress;
    let outcome = remote.push(
        repo,
        std::slice::from_ref(&spec),
        PushOptions::default(),
        &mut progress,
        CancelToken::never_ref(),
        None,
    )?;
    if outcome.results.is_empty() {
        bail!("push of {branch_ref} produced no result");
    }
    for result in &outcome.results {
        if result.status.is_error() {
            bail!(
                "push rejected for {}: {}",
                result.remote_ref,
                result.message.as_deref().unwrap_or("rejected by remote")
            );
        }
    }
    Ok(())
}

/// Wraps durable git state with filesystem operations on a notebook's `.git/`.
pub struct GitStore {
    data_dir: PathBuf,
    system: std::sync::Arc<SystemDb>,
}

impl GitStore {
    pub fn new(data_dir: PathBuf, system: std::sync::Arc<SystemDb>) -> Self {
        Self {
            data_dir,
            system,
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
        Repository::init(&notebook, &InitOptions::default())
            .with_context(|| format!("initializing git repository in {}", notebook.display()))?;
        ensure_gitattributes(&notebook)
    }

    /// Stage every file under the notebook — large files become LFS pointer
    /// blobs without touching the working tree — then commit if anything
    /// changed.
    ///
    /// Returns the new commit SHA, or `None` when there were no changes.
    pub fn commit(
        &self,
        notebook_id: &str,
        name: &str,
        email: &str,
        message: &str,
    ) -> Result<Option<String>> {
        let notebook = self.notebook_dir(notebook_id)?;
        let repo = open_repo(&notebook)?;

        // Build the tree from the working tree (excluding .git/). Files at or
        // above the LFS threshold contribute pointer blobs; the real bytes
        // stay on disk and are cached under .git/lfs/objects/.
        let tree_id = write_tree_from_disk(&repo, &notebook)?;

        let (refname, head_oid) = head_state(&repo)?;
        if head_tree_id(&repo)? == Some(tree_id) {
            return Ok(None);
        }

        let signature = Signature::cleaned(name, email, repo.identity_now())?;
        let mut commit = NewCommit::new(tree_id, signature.clone(), signature, message);
        if let Some(parent) = head_oid {
            commit = commit.with_parents([parent]);
        }
        let commit_id = repo.objects().write_commit(&commit)?;

        // Move the branch (or a detached HEAD) to the new commit.
        let ref_name = RefName::new(&refname)?;
        commit_ref_update_on_store(
            repo.ref_store(),
            RefUpdate::new(ref_name, Some(RawRef::Direct(commit_id))),
        )?;

        Ok(Some(commit_id.to_hex()))
    }

    /// Check whether there are unstaged or untracked changes vs HEAD.
    pub fn pending_changes(&self, notebook_id: &str) -> Result<bool> {
        let notebook = self.notebook_dir(notebook_id)?;
        let repo = open_repo(&notebook)?;
        let tree_id = write_tree_from_disk(&repo, &notebook)?;
        match head_tree_id(&repo)? {
            // No commits yet: changes exist only if there are files to commit.
            None => Ok(has_files(&notebook)?),
            Some(head) => Ok(head != tree_id),
        }
    }

    /// Restore LFS pointer files in the working tree to their real bytes from
    /// the local LFS object cache. Objects the local cache does not have (the
    /// remote's, not yet downloadable) stay as pointers.
    pub fn smudge(&self, notebook_id: &str) -> Result<()> {
        let notebook = self.notebook_dir(notebook_id)?;
        smudge_pointers(&notebook)
    }

    /// Sync with the remote repository.
    ///
    /// Pull-first, never force-push, all failures returned as errors:
    ///
    /// - Uncommitted work is checkpointed first (a checkout must never
    ///   silently overwrite local edits).
    /// - The remote tip is listed first (no object transfer), objects are
    ///   fetched only when the tips differ, so ancestry can be decided locally.
    /// - `Pull`: fast-forward the local branch when the remote is ahead;
    ///   populate an empty local history from the remote; report divergence
    ///   as a conflict instead of merging.
    /// - `Push`: update the remote branch with force-with-lease (`Some`
    ///   pins the observed tip, `None` requires absence); a remote that is
    ///   ahead or diverged is never overwritten.
    /// - `Both`: pull first, then push only if the pull left no conflict.
    pub fn sync(&self, notebook_id: &str, direction: SyncDirection) -> Result<SyncResult> {
        let state = self.state(notebook_id)?
            .ok_or_else(|| anyhow::anyhow!("git state not found for notebook `{notebook_id}`"))?;

        if !state.enabled {
            bail!("git is not enabled for notebook `{notebook_id}`");
        }
        if state.remote_url.trim().is_empty() {
            bail!("no remote URL configured for notebook `{notebook_id}`");
        }

        // Build the remote URL: an encrypted token becomes `user:token@`
        // userinfo, which grit's HTTP transport turns into a Basic header.
        // `lfs_auth` carries the same credential for the LFS endpoint, which
        // wants it as a header rather than in the URL.
        let base_url = strip_token_from_url(&state.remote_url)?;
        let (remote_url, lfs_auth) = if state.remote_token_encrypted.trim().is_empty() {
            (base_url.clone(), None)
        } else {
            // Authenticated sync means a Fine-Grained PAT over HTTPS on GitHub.
            parse_github_repo(&base_url)?;
            let token = decrypt_credential(
                &base_url,
                &state.remote_username,
                &state.remote_token_encrypted,
            )?;
            let url = insert_token_into_url(&base_url, &state.remote_username, &token)?;
            let user = auth_username(&state.remote_username).to_string();
            (url, Some((user, token)))
        };

        // Make sure the repository exists, then commit any pending work so the
        // checkout below can only touch files the remote actually changed.
        self.init(notebook_id)?;
        if self.pending_changes(notebook_id)? {
            let name = state.git_user_name.trim();
            let email = state.git_user_email.trim();
            if name.is_empty() || email.is_empty() {
                bail!(
                    "uncommitted changes; set the git user name and email \
                     (or commit) before syncing"
                );
            }
            self.commit(notebook_id, name, email, "OpalNote pre-sync checkpoint")?;
        }

        let notebook = self.notebook_dir(notebook_id)?;
        let repo = open_repo(&notebook)?;
        let (branch_ref, mut local_oid) = head_state(&repo)?;
        if !branch_ref.starts_with("refs/heads/") {
            bail!("HEAD is detached at {branch_ref}; sync requires a branch");
        }
        let short = branch_ref.trim_start_matches("refs/heads/").to_string();

        // Cheap listing first: the remote tip decides everything (up-to-date,
        // lease, ancestry) and costs no object transfer.
        let remote = Remote::from_url(&remote_url)?;
        let listing = remote.list_refs(
            Some(&repo),
            &ListRefsOptions::default().with_heads(true),
            None,
        )?;
        let mut remote_oid = listing
            .iter()
            .find(|r| r.name == branch_ref)
            .map(|r| r.oid);

        // Ancestry and fast-forward both need the remote's commits locally.
        if remote_oid.is_some() && remote_oid != local_oid {
            let tracking = format!("refs/remotes/origin/{short}");
            let mut opts = FetchOptions::new();
            opts.refspecs = vec![format!("+{branch_ref}:{tracking}")];
            let mut progress = NullProgress;
            remote
                .fetch(&repo, opts, &mut progress, CancelToken::never_ref(), None)
                .with_context(|| format!("fetching `{branch_ref}` from remote"))?;
            // The tracking ref is the authoritative post-fetch tip.
            if let Some(oid) = ref_target_id(&repo, &tracking)? {
                remote_oid = Some(oid);
            }
        }

        let mut synced = false;
        let mut conflicts = false;
        let mut message = String::new();

        // ---- PULL ----
        if matches!(direction, SyncDirection::Pull | SyncDirection::Both) {
            match (local_oid, remote_oid) {
                (_, None) => {
                    message = format!("remote has no branch `{short}`");
                }
                (None, Some(target)) => {
                    // Empty local history: populate the worktree from remote.
                    let tree = repo.objects().commit_tree(&target)?;
                    let mut progress = NullProgress;
                    repo.checkout()
                        .checkout(None, &tree, &mut progress, CancelToken::never_ref())?;
                    let name = RefName::new(&branch_ref)?;
                    commit_ref_update_on_store(
                        repo.ref_store(),
                        RefUpdate::new(name, Some(RawRef::Direct(target))),
                    )?;
                    ensure_gitattributes(&notebook)?;
                    smudge_pointers(&notebook)?;
                    local_oid = Some(target);
                    synced = true;
                    message = "cloned remote content".to_string();
                }
                (Some(local), Some(target)) if local == target => {
                    synced = true;
                    message = "already up to date".to_string();
                }
                (Some(local), Some(target)) => {
                    if is_ancestor(&repo, &local, &target)? {
                        // Safe fast-forward: update files first, then the ref,
                        // so an interrupted pull never leaves HEAD ahead of
                        // the working tree.
                        let old_tree = head_tree_id(&repo)?;
                        let new_tree = repo.objects().commit_tree(&target)?;
                        if old_tree != Some(new_tree) {
                            let mut progress = NullProgress;
                            repo.checkout().checkout(
                                old_tree.as_ref(),
                                &new_tree,
                                &mut progress,
                                CancelToken::never_ref(),
                            )?;
                        }
                        let name = RefName::new(&branch_ref)?;
                        commit_ref_update_on_store(
                            repo.ref_store(),
                            RefUpdate::new(name, Some(RawRef::Direct(target))),
                        )?;
                        ensure_gitattributes(&notebook)?;
                        smudge_pointers(&notebook)?;
                        local_oid = Some(target);
                        synced = true;
                        message = "pulled and fast-forwarded".to_string();
                    } else if is_ancestor(&repo, &target, &local)? {
                        synced = true;
                        message = "local is ahead of remote; push to update".to_string();
                    } else {
                        conflicts = true;
                        message = "branches have diverged; manual merge required".to_string();
                    }
                }
            }
        }

        // ---- PUSH ----
        // Skipped entirely when the pull phase found a conflict: pushing on top
        // of a diverged history would need a force, which we never do.
        if matches!(direction, SyncDirection::Push | SyncDirection::Both) && !conflicts {
            match (local_oid, remote_oid) {
                (None, _) => {
                    if message.is_empty() {
                        message = "nothing to push (no local commits)".to_string();
                    }
                }
                (Some(local), None) => {
                    push_branch(&remote, &repo, &branch_ref, local, None)?;
                    remote_oid = Some(local);
                    synced = true;
                    message = "pushed (created remote branch)".to_string();
                }
                (Some(local), Some(target)) if local == target => {
                    if message.is_empty() {
                        synced = true;
                        message = "already up to date".to_string();
                    }
                }
                (Some(local), Some(target)) => {
                    if is_ancestor(&repo, &target, &local)? {
                        push_branch(&remote, &repo, &branch_ref, local, Some(target))?;
                        remote_oid = Some(local);
                        synced = true;
                        message = "pushed".to_string();
                    } else if is_ancestor(&repo, &local, &target)? {
                        if message.is_empty() {
                            message = "remote is ahead of local; pull first".to_string();
                        }
                    } else {
                        conflicts = true;
                        message = "branches have diverged; pull first".to_string();
                    }
                }
            }

            // The remote now points at the local tip (or already did): every
            // LFS object our pointers reference has to reach the server too,
            // or a clone gets pointers with no bytes. The batch API reports
            // what the remote already holds, so this doubles as a retry after
            // an earlier failure. A failed upload never fails the push.
            if local_oid.is_some() && remote_oid == local_oid {
                let auth = lfs_auth
                    .as_ref()
                    .map(|(user, token)| (user.as_str(), token.as_str()));
                match upload_lfs_objects(&notebook, &base_url, auth) {
                    Ok(0) => {}
                    Ok(count) => {
                        message.push_str(&format!("; uploaded {count} LFS object(s)"));
                    }
                    Err(err) => {
                        tracing::warn!(notebook = notebook_id, error = %err, "lfs upload failed");
                        message.push_str("; LFS upload failed; sync again to retry");
                    }
                }
            }
        }

        Ok(SyncResult {
            synced,
            direction: direction.to_string(),
            local_sha: local_oid.map(|oid| oid.to_hex()).unwrap_or_default(),
            remote_sha: remote_oid.map(|oid| oid.to_hex()).unwrap_or_default(),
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

/// Hash `path`, cache its bytes under `.git/lfs/objects/`, and return the
/// pointer describing them. Idempotent: an object already in the cache is not
/// copied again.
fn store_lfs_object(path: &Path, lfs: &Path) -> Result<Pointer> {
    let pointer = clean(path)?;
    let object_path = lfs_object_path(lfs, &pointer.oid);
    if !object_path.exists() {
        if let Some(parent) = object_path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating lfs object dir {}", parent.display()))?;
        }
        std::fs::copy(path, &object_path)
            .with_context(|| format!("storing lfs object {}", object_path.display()))?;
    }
    Ok(pointer)
}

/// Hash a single file into an LFS pointer without modifying it.
#[cfg(test)]
fn clean_lfs_files(notebook: &Path, threshold: u64) -> Result<()> {
    let lfs = lfs_root(notebook);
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
        let object_path = lfs_object_path(&lfs, &oid);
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
    }
    Ok(())
}

/// Stream-hash a file and describe it as an LFS pointer. The file itself is
/// not modified.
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
    let lfs = lfs_root(notebook);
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
        let object_path = lfs_object_path(&lfs, &oid);
        if !object_path.exists() {
            // No local copy: leave the pointer in place (a remote download is
            // not implemented; the file stays usable as a link target).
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
    let mut file =
        std::fs::File::open(path).with_context(|| format!("reading {}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 8192];
    loop {
        let n = file
            .read(&mut buf)
            .with_context(|| format!("reading {}", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

/// The blob bytes a tree entry should hold for `path`.
///
/// Small files are their own bytes. Files at or above the LFS threshold become
/// `pointer_content` — their bytes are streamed into `.git/lfs/objects/` but
/// the working-tree file is left untouched, so the tree matches what a
/// clean-filtered `git add` would produce while the file stays usable on disk.
/// An already-pointer file (e.g. freshly pulled, object not local) is its own
/// bytes too: the pointer *is* the blob.
fn git_blob_bytes(path: &Path, lfs: &Path, threshold: u64) -> Result<Vec<u8>> {
    let size = std::fs::metadata(path)
        .with_context(|| format!("reading metadata {}", path.display()))?
        .len();
    if size < threshold {
        return Ok(std::fs::read(path)?);
    }
    // A genuine LFS pointer is ~130 bytes, so anything larger cannot be one;
    // the small-file check only fires when the threshold is configured tiny.
    if size <= 512 {
        let data = std::fs::read(path)?;
        if parse_pointer(&data).is_some() {
            return Ok(data);
        }
    }
    let pointer = store_lfs_object(path, lfs)?;
    Ok(pointer_content(&pointer.oid, pointer.size).into_bytes())
}

/// Write a git tree object representing the current state of `root` (excluding
/// `.git/`), writing all blobs and subtrees to the object store. Returns the
/// root tree's object id.
fn write_tree_from_disk(repo: &Repository, root: &Path) -> Result<ObjectId> {
    let threshold = lfs_threshold_bytes();
    let lfs = lfs_root(root);
    let entries = collect_tree_entries(repo, root, &lfs, threshold)?;
    Ok(repo.objects().write_tree(entries)?)
}

/// Recursively collect tree entries: for each file, write a blob; for each
/// directory, recurse and write a subtree. Sorting and validation are
/// `write_tree`'s job.
fn collect_tree_entries(
    repo: &Repository,
    dir: &Path,
    lfs: &Path,
    threshold: u64,
) -> Result<Vec<TreeEntry>> {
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
            let sub = collect_tree_entries(repo, &path, lfs, threshold)?;
            let oid = repo.objects().write_tree(sub)?;
            entries.push(TreeEntry::new(name, FileMode::TREE, oid));
        } else if path.is_file() {
            let data = git_blob_bytes(&path, lfs, threshold)?;
            let oid = repo.objects().write(ObjectKind::Blob, &data)?;
            entries.push(TreeEntry::new(name, FileMode::REGULAR, oid));
        }
    }
    Ok(entries)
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
    #[allow(dead_code)]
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
/// list of pointers. The endpoint is `<remote-url>/info/lfs/objects/batch`;
/// credentials travel in an Authorization header, never in the URL.
fn batch(
    client: &Client,
    remote_url: &str,
    auth: Option<(&str, &str)>,
    operation: &str,
    ptrs: &[Pointer],
) -> Result<BatchResponse> {
    let base = strip_token_from_url(remote_url)?;
    let url = format!("{}/info/lfs/objects/batch", base.trim_end_matches('/'));
    let body = BatchRequest {
        operation,
        transfers: &["basic"],
        objects: ptrs
            .iter()
            .map(|p| BatchObject { oid: &p.oid, size: p.size })
            .collect(),
    };
    let mut req = client
        .post(&url)
        .header("Accept", "application/vnd.git-lfs+json")
        .json(&body);
    if let Some((user, pass)) = auth {
        req = req.basic_auth(user, Some(pass));
    }
    let resp = req.send()?;
    let status = resp.status();
    if !status.is_success() {
        bail!("lfs batch {} returned {}", operation, status);
    }
    Ok(resp.json()?)
}

/// Upload every object in the notebook's local LFS cache to the remote's LFS
/// endpoint.
///
/// The batch request lists everything we hold; the server answers per object
/// with an upload action, or with none when it already has the bytes — so only
/// missing objects move, and a previously failed upload is retried by simply
/// running again. Returns how many objects were uploaded. Remotes without an
/// LFS endpoint (local `file://` paths, used by tests) are skipped.
fn upload_lfs_objects(
    notebook: &Path,
    remote_url: &str,
    auth: Option<(&str, &str)>,
) -> Result<usize> {
    let scheme = url::Url::parse(remote_url)
        .map_err(|err| anyhow::anyhow!("invalid remote URL: {err}"))?
        .scheme()
        .to_string();
    if scheme != "https" && scheme != "http" {
        return Ok(0);
    }
    let objects = collect_lfs_cache(notebook)?;
    if objects.is_empty() {
        return Ok(0);
    }
    let client = Client::builder()
        .connect_timeout(Duration::from_secs(30))
        // Deterministic direct connection: never route the credential through
        // an ambient proxy the git transport itself would not have used.
        .no_proxy()
        .build()?;
    let ptrs: Vec<Pointer> = objects.iter().map(|(ptr, _)| ptr.clone()).collect();
    let response = batch(&client, remote_url, auth, "upload", &ptrs)?;
    let mut uploaded = 0usize;
    for (ptr, path) in &objects {
        let Some(entry) = response.objects.iter().find(|o| o.oid == ptr.oid) else {
            tracing::warn!(oid = %ptr.oid, "lfs batch response omitted the object");
            continue;
        };
        let Some(actions) = &entry.actions else {
            continue; // the remote already has this object
        };
        upload_one(&client, auth, &actions.upload, ptr, path)?;
        uploaded += 1;
    }
    Ok(uploaded)
}

/// Collect the notebook's local LFS cache as `(pointer, path)` pairs, sorted
/// for a deterministic request. Cache files are named by their SHA-256 oid and
/// their byte length is the pointer's size.
fn collect_lfs_cache(notebook: &Path) -> Result<Vec<(Pointer, PathBuf)>> {
    let root = lfs_root(notebook);
    if !root.is_dir() {
        return Ok(Vec::new());
    }
    let mut objects = Vec::new();
    for path in walk_files(&root)? {
        let Some(oid) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if oid.len() != 64 || !oid.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            continue; // stray file, not an object
        }
        let size = std::fs::metadata(&path)?.len();
        objects.push((Pointer { oid: oid.to_string(), size }, path));
    }
    objects.sort_by(|a, b| a.0.oid.cmp(&b.0.oid));
    Ok(objects)
}

/// PUT one object to the action URL the batch response handed out. The bytes
/// stream from disk with a known length, so the request carries a
/// Content-Length instead of chunked transfer encoding.
fn upload_one(
    client: &Client,
    auth: Option<(&str, &str)>,
    action: &BatchAction,
    ptr: &Pointer,
    path: &Path,
) -> Result<()> {
    let file = std::fs::File::open(path)
        .with_context(|| format!("opening lfs object {}", path.display()))?;
    let mut req = client
        .put(&action.href)
        .header("Content-Type", "application/octet-stream")
        .body(reqwest::blocking::Body::sized(file, ptr.size));
    for (key, value) in action.header.iter().flatten() {
        req = req.header(key, value);
    }
    // The batch response may carry short-lived upload credentials (GitHub
    // issues them); only fall back to the repository token when it does not.
    let has_auth = action.header.as_ref().is_some_and(|header| {
        header
            .keys()
            .any(|key| key.eq_ignore_ascii_case("authorization"))
    });
    if !has_auth {
        if let Some((user, pass)) = auth {
            req = req.basic_auth(user, Some(pass));
        }
    }
    let resp = req.send()?;
    let status = resp.status();
    if !status.is_success() {
        bail!("lfs upload of {} returned {}", ptr.oid, status);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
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
        std::fs::write(notebook.join("ptr.bin"), pointer_content("aaaa", 42)).unwrap();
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

    /// Build a state row pointing at a local bare remote (grit's local
    /// transport — no network, no token, so no GitHub validation applies).
    fn remote_state(notebook: &str, remote: &Path) -> NotebookGitState {
        let mut state = NotebookGitState::enabled_defaults(notebook);
        state.git_user_name = "Test".to_string();
        state.git_user_email = "test@example.com".to_string();
        state.remote_url = format!("file://{}", remote.display());
        state
    }

    /// Read a direct ref from any repository (worktree or bare).
    fn ref_hex(repo: &Repository, name: &str) -> Option<String> {
        ref_target_id(repo, name).unwrap().map(|oid| oid.to_hex())
    }

    #[test]
    fn sync_push_and_pull_with_local_remote() {
        let dir = tempdir().unwrap();
        let store = make_store(&dir);

        // A bare remote on disk.
        let remote_dir = dir.path().join("remote.git");
        Repository::init(
            &remote_dir,
            &InitOptions::new().with_bare(true).with_initial_branch("main"),
        )
        .unwrap();

        // First notebook: one commit, pushed to the (empty) remote.
        let nb1 = store.notebook_dir("nb1").unwrap();
        std::fs::create_dir_all(&nb1).unwrap();
        store.init("nb1").unwrap();
        std::fs::write(nb1.join("a.txt"), b"one").unwrap();
        let first = store
            .commit("nb1", "Test", "test@example.com", "first")
            .unwrap()
            .unwrap();
        store.save_state("nb1", &remote_state("nb1", &remote_dir)).unwrap();

        let out = store.sync("nb1", SyncDirection::Push).unwrap();
        assert!(out.synced, "{}", out.message);
        assert!(!out.conflicts, "{}", out.message);
        assert_eq!(out.local_sha, first);

        let bare = Repository::open(&remote_dir, &RepositoryOptions::empty()).unwrap();
        assert_eq!(ref_hex(&bare, "refs/heads/main").as_deref(), Some(first.as_str()));

        // Second notebook: empty history, pulls (populates) from the remote.
        let nb2 = store.notebook_dir("nb2").unwrap();
        std::fs::create_dir_all(&nb2).unwrap();
        store.init("nb2").unwrap();
        store.save_state("nb2", &remote_state("nb2", &remote_dir)).unwrap();

        let out = store.sync("nb2", SyncDirection::Pull).unwrap();
        assert!(out.synced, "{}", out.message);
        assert!(!out.conflicts, "{}", out.message);
        assert_eq!(std::fs::read(nb2.join("a.txt")).unwrap(), b"one".to_vec());

        // nb2 advances the remote; nb1 fast-forwards on pull.
        std::fs::write(nb2.join("a.txt"), b"two").unwrap();
        let second = store
            .commit("nb2", "Test", "test@example.com", "second")
            .unwrap()
            .unwrap();
        let out = store.sync("nb2", SyncDirection::Push).unwrap();
        assert!(out.synced, "{}", out.message);

        let out = store.sync("nb1", SyncDirection::Pull).unwrap();
        assert!(out.synced, "{}", out.message);
        assert!(!out.conflicts, "{}", out.message);
        assert_eq!(out.local_sha, second);
        assert_eq!(std::fs::read(nb1.join("a.txt")).unwrap(), b"two".to_vec());

        // Diverged histories: the pull reports a conflict and Both must not
        // push on top of it (never force-push).
        std::fs::write(nb1.join("local.txt"), b"local").unwrap();
        store
            .commit("nb1", "Test", "test@example.com", "local work")
            .unwrap();
        std::fs::write(nb2.join("other.txt"), b"other").unwrap();
        let other = store
            .commit("nb2", "Test", "test@example.com", "other work")
            .unwrap()
            .unwrap();

        let out = store.sync("nb2", SyncDirection::Push).unwrap();
        assert!(out.synced, "{}", out.message); // nb2 is strictly ahead → OK

        let out = store.sync("nb1", SyncDirection::Both).unwrap();
        assert!(out.conflicts, "{}", out.message);
        assert!(!out.synced, "{}", out.message);
        // The remote still holds nb2's tip: nothing was overwritten.
        let bare = Repository::open(&remote_dir, &RepositoryOptions::empty()).unwrap();
        assert_eq!(ref_hex(&bare, "refs/heads/main").as_deref(), Some(other.as_str()));
    }

    #[test]
    fn sync_push_reports_remote_ahead_instead_of_force() {
        let dir = tempdir().unwrap();
        let store = make_store(&dir);

        let remote_dir = dir.path().join("remote.git");
        Repository::init(
            &remote_dir,
            &InitOptions::new().with_bare(true).with_initial_branch("main"),
        )
        .unwrap();

        let nb1 = store.notebook_dir("nb1").unwrap();
        std::fs::create_dir_all(&nb1).unwrap();
        store.init("nb1").unwrap();
        std::fs::write(nb1.join("a.txt"), b"one").unwrap();
        store
            .commit("nb1", "Test", "test@example.com", "first")
            .unwrap();
        store.save_state("nb1", &remote_state("nb1", &remote_dir)).unwrap();
        store.sync("nb1", SyncDirection::Push).unwrap();

        // nb2 pulls, then advances the remote.
        let nb2 = store.notebook_dir("nb2").unwrap();
        std::fs::create_dir_all(&nb2).unwrap();
        store.init("nb2").unwrap();
        store.save_state("nb2", &remote_state("nb2", &remote_dir)).unwrap();
        store.sync("nb2", SyncDirection::Pull).unwrap();
        std::fs::write(nb2.join("b.txt"), b"from nb2").unwrap();
        store
            .commit("nb2", "Test", "test@example.com", "nb2 work")
            .unwrap();
        store.sync("nb2", SyncDirection::Push).unwrap();

        // nb1 is behind: a push must refuse (pull first), not force.
        let out = store.sync("nb1", SyncDirection::Push).unwrap();
        assert!(!out.synced, "{}", out.message);
        assert!(!out.conflicts, "{}", out.message);
        assert!(out.message.contains("pull first"), "{}", out.message);
    }

    /// The sync endpoint speaks lowercase direction names (documented shape);
    /// the settings UI sends them verbatim.
    #[test]
    fn sync_direction_serde_is_lowercase() {
        assert_eq!(
            serde_json::to_string(&SyncDirection::Both).unwrap(),
            "\"both\""
        );
        let parsed: SyncDirection = serde_json::from_str("\"pull\"").unwrap();
        assert_eq!(parsed, SyncDirection::Pull);
        let parsed: SyncDirection = serde_json::from_str("\"push\"").unwrap();
        assert_eq!(parsed, SyncDirection::Push);
    }

    #[test]
    fn insert_token_builds_complete_userinfo() {
        let url = insert_token_into_url(
            "https://github.com/owner/repo.git",
            "octocat",
            "github_pat_abc",
        )
        .unwrap();
        assert_eq!(
            url,
            "https://octocat:github_pat_abc@github.com/owner/repo.git"
        );

        // An empty username still yields complete userinfo (grit requires a
        // non-empty password too, otherwise no auth header is built).
        let url =
            insert_token_into_url("https://github.com/owner/repo.git", "", "tok").unwrap();
        assert!(url.starts_with("https://x-access-token:tok@github.com/"));

        // Non-HTTPS is rejected: the token only ever goes into an HTTPS URL.
        assert!(insert_token_into_url("http://github.com/o/r.git", "u", "t").is_err());
    }

    /// One recorded HTTP request from the mock LFS server.
    struct RecordedRequest {
        /// Request line, e.g. `POST /owner/repo.git/info/lfs/objects/batch HTTP/1.1`.
        line: String,
        headers: String,
        body: Vec<u8>,
    }

    /// Minimal raw-HTTP Git LFS server on loopback: answers the batch endpoint
    /// with an upload action per requested object and records every request.
    fn spawn_lfs_mock() -> (String, std::sync::Arc<std::sync::Mutex<Vec<RecordedRequest>>>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let recorded = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = recorded.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let sink = sink.clone();
                std::thread::spawn(move || {
                    let mut buf: Vec<u8> = Vec::new();
                    let mut chunk = [0u8; 8192];
                    loop {
                        // Read until the header block is complete.
                        let header_end = loop {
                            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                break pos;
                            }
                            match stream.read(&mut chunk) {
                                Ok(0) => return,
                                Ok(n) => buf.extend_from_slice(&chunk[..n]),
                                Err(_) => return,
                            }
                        };
                        let headers = String::from_utf8_lossy(&buf[..header_end]).to_string();
                        let content_length = headers
                            .lines()
                            .find_map(|line| {
                                line.to_ascii_lowercase()
                                    .strip_prefix("content-length:")
                                    .and_then(|value| value.trim().parse::<usize>().ok())
                            })
                            .unwrap_or(0);
                        let body_start = header_end + 4;
                        while buf.len() < body_start + content_length {
                            match stream.read(&mut chunk) {
                                Ok(0) => return,
                                Ok(n) => buf.extend_from_slice(&chunk[..n]),
                                Err(_) => return,
                            }
                        }
                        let body = buf[body_start..body_start + content_length].to_vec();
                        let line = headers.lines().next().unwrap_or("").to_string();
                        buf.drain(..body_start + content_length);

                        let mut parts = line.split_whitespace();
                        let method = parts.next().unwrap_or("");
                        let path = parts.next().unwrap_or("");
                        sink.lock().unwrap().push(RecordedRequest {
                            line: line.clone(),
                            headers,
                            body: body.clone(),
                        });

                        if method == "POST" && path.ends_with("/info/lfs/objects/batch") {
                            let requested: serde_json::Value = serde_json::from_slice(&body)
                                .unwrap_or_else(|_| serde_json::json!({}));
                            let actions: Vec<serde_json::Value> = requested
                                .get("objects")
                                .and_then(|objects| objects.as_array())
                                .cloned()
                                .unwrap_or_default()
                                .iter()
                                .map(|object| {
                                    serde_json::json!({
                                        "oid": object["oid"],
                                        "size": object["size"],
                                        "actions": { "upload": {
                                            "href": format!("http://{addr}/upload/{}", object["oid"]),
                                            "header": { "X-Mock-Upload": "1" },
                                        }},
                                    })
                                })
                                .collect();
                            let response = serde_json::json!({ "objects": actions }).to_string();
                            let _ = write!(
                                stream,
                                "HTTP/1.1 200 OK\r\nContent-Type: application/vnd.git-lfs+json\r\nContent-Length: {}\r\n\r\n{}",
                                response.len(),
                                response
                            );
                        } else {
                            let _ = write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n");
                        }
                        let _ = stream.flush();
                    }
                });
            }
        });
        (format!("http://{addr}/owner/repo.git"), recorded)
    }

    #[test]
    fn lfs_upload_streams_objects_to_the_batch_endpoint() {
        let dir = tempdir().unwrap();
        let store = make_store(&dir);
        let notebook = store.notebook_dir("nb").unwrap();
        std::fs::create_dir_all(&notebook).unwrap();

        // One object in the local cache, named by its SHA-256.
        let content = b"large-lfs-object-bytes";
        let oid = {
            let seed = notebook.join("seed.bin");
            std::fs::write(&seed, content).unwrap();
            let oid = stream_sha256(&seed).unwrap();
            std::fs::remove_file(seed).unwrap();
            oid
        };
        let object_path = lfs_object_path(&lfs_root(&notebook), &oid);
        std::fs::create_dir_all(object_path.parent().unwrap()).unwrap();
        std::fs::write(&object_path, content).unwrap();

        let (remote_url, recorded) = spawn_lfs_mock();
        let uploaded =
            upload_lfs_objects(&notebook, &remote_url, Some(("octocat", "github_pat_test")))
                .unwrap();
        assert_eq!(uploaded, 1);

        let recorded = recorded.lock().unwrap();
        let batch = recorded
            .iter()
            .find(|request| request.line.starts_with("POST "))
            .expect("batch request");
        assert!(
            batch.line.contains("/owner/repo.git/info/lfs/objects/batch"),
            "{}",
            batch.line
        );
        assert!(
            batch
                .headers
                .to_ascii_lowercase()
                .contains("authorization: basic "),
            "{}",
            batch.headers
        );
        let batch_body = String::from_utf8_lossy(&batch.body).to_string();
        assert!(batch_body.contains("\"operation\":\"upload\""), "{batch_body}");
        assert!(batch_body.contains(&oid), "{batch_body}");

        let put = recorded
            .iter()
            .find(|request| request.line.starts_with("PUT "))
            .expect("upload request");
        assert!(put.line.contains(&oid), "{}", put.line);
        assert_eq!(put.body, content.to_vec());
        // The batch action's headers are forwarded to the upload request.
        assert!(
            put.headers.to_ascii_lowercase().contains("x-mock-upload: 1"),
            "{}",
            put.headers
        );
    }

    #[test]
    fn lfs_upload_skips_remotes_without_an_lfs_endpoint() {
        let dir = tempdir().unwrap();
        let store = make_store(&dir);
        let notebook = store.notebook_dir("nb").unwrap();
        std::fs::create_dir_all(&notebook).unwrap();

        // Local (file://) remotes have no LFS endpoint: nothing is attempted.
        assert_eq!(
            upload_lfs_objects(&notebook, "file:///tmp/remote.git", None).unwrap(),
            0
        );

        // An http remote with an empty cache returns early without a request.
        let (remote_url, recorded) = spawn_lfs_mock();
        assert_eq!(upload_lfs_objects(&notebook, &remote_url, None).unwrap(), 0);
        assert!(recorded.lock().unwrap().is_empty());
    }
}
