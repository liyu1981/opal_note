//! Per-notebook git settings API.
//!
//! GET    /api/notebooks/{id}/git              → current git state
//! PUT    /api/notebooks/{id}/git              → update git state
//! GET    /api/notebooks/{id}/git/remote       → remote config (no token)
//! PUT    /api/notebooks/{id}/git/remote       → set remote config
//! POST   /api/notebooks/{id}/git/sync         → manual sync
//! POST   /api/notebooks/{id}/git/commit       → manual commit

use axum::extract::{Path, State};
use axum::Json;

use crate::error::{ApiResult, AppError};
use crate::routes::db_call;
use crate::state::AppState;
use crate::store::git::{SyncDirection, SyncResult};
use crate::system_db::NotebookGitState;

#[derive(Debug, serde::Deserialize)]
pub struct GitUpdateRequest {
    pub enabled: Option<bool>,
    pub git_user_name: Option<String>,
    pub git_user_email: Option<String>,
    pub interval_minutes: Option<i64>,
    pub remote_url: Option<String>,
    pub remote_username: Option<String>,
    /// Plaintext Git LFS/GitHub token. Server encrypts it before storing.
    /// Never returned in responses.
    pub remote_token: Option<String>,
}

#[derive(Debug, serde::Serialize)]
pub struct GitStateResponse {
    pub enabled: bool,
    pub git_user_name: String,
    pub git_user_email: String,
    pub interval_minutes: i64,
    pub last_commit_at: f64,
    pub last_commit_sha: String,
    pub pending_changes: bool,
    pub remote_url: String,
    pub remote_username: String,
    /// Whether a credential is stored (the token itself is never returned).
    pub has_credential: bool,
}

#[derive(Debug, serde::Deserialize)]
pub struct RemoteUpdateRequest {
    pub remote_url: Option<String>,
    pub remote_username: Option<String>,
    /// Plaintext GitHub Fine-Grained PAT. Server encrypts it before storing.
    pub remote_token: Option<String>,
}

#[derive(Debug, serde::Serialize)]
pub struct RemoteResponse {
    pub remote_url: String,
    pub remote_username: String,
    pub has_credential: bool,
}

#[derive(Debug, serde::Deserialize)]
pub struct SyncRequest {
    #[serde(default = "default_sync_direction")]
    pub direction: SyncDirection,
}

fn default_sync_direction() -> SyncDirection {
    SyncDirection::Both
}

#[derive(Debug, serde::Serialize)]
pub struct SyncApiResponse {
    pub synced: bool,
    pub direction: String,
    pub local_sha: String,
    pub remote_sha: String,
    pub conflicts: bool,
    pub message: String,
}

/// The state reported for a notebook that has never touched git: every field
/// default and `enabled` off. A partial update must not silently turn git on.
fn initial_git_state(id: &str) -> NotebookGitState {
    let mut state = NotebookGitState::enabled_defaults(id);
    state.enabled = false;
    state
}

pub async fn get(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<Json<GitStateResponse>> {
    let store = state.store.clone();
    let git = state.git.clone();
    let git_after = git.clone();
    let id_for_pending = id.clone();
    let outcome = db_call(
        move || -> anyhow::Result<Option<NotebookGitState>> {
            if !store.notebook_exists(&id)? {
                return Ok(None);
            }
            Ok(Some(
                git.state(&id)?.unwrap_or_else(|| initial_git_state(&id)),
            ))
        },
        AppError::Internal,
    )
    .await?;

    let state = outcome.ok_or_else(|| AppError::not_found("notebook not found"))?;
    let pending = git_after.pending_changes(&id_for_pending).unwrap_or(false);
    Ok(Json(GitStateResponse {
        enabled: state.enabled,
        git_user_name: state.git_user_name,
        git_user_email: state.git_user_email,
        interval_minutes: state.interval_minutes,
        last_commit_at: state.last_commit_at,
        last_commit_sha: state.last_commit_sha,
        pending_changes: pending,
        remote_url: state.remote_url,
        remote_username: state.remote_username,
        has_credential: !state.remote_token_encrypted.is_empty(),
    }))
}

pub async fn put(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<GitUpdateRequest>,
) -> ApiResult<Json<GitStateResponse>> {
    // A malformed URL is the caller's mistake: report it as a 400 with the
    // reason instead of a generic internal error.
    if let Some(url) = &body.remote_url {
        crate::store::git::strip_token_from_url(url)
            .map_err(|err| AppError::bad_request(err.to_string()))?;
    }
    let store = state.store.clone();
    let git = state.git.clone();
    let git_after = git.clone();
    let id_for_pending = id.clone();
    let outcome = db_call(
        move || -> anyhow::Result<Option<NotebookGitState>> {
            if !store.notebook_exists(&id)? {
                return Ok(None);
            }
            let mut current = git
                .state(&id)?
                .unwrap_or_else(|| initial_git_state(&id));
            if let Some(enabled) = body.enabled {
                current.enabled = enabled;
                // Creating the repo is lazy; it happens on first commit.
                if enabled {
                    git.init(&id)?;
                }
            }
            if let Some(name) = body.git_user_name {
                current.git_user_name = name;
            }
            if let Some(email) = body.git_user_email {
                current.git_user_email = email;
            }
            if let Some(interval) = body.interval_minutes {
                current.interval_minutes = interval;
            }
            if let Some(url) = body.remote_url {
                current.remote_url = crate::store::git::strip_token_from_url(&url)?;
            }
            if let Some(username) = body.remote_username {
                current.remote_username = username;
            }
            if let Some(token) = body.remote_token {
                if token.is_empty() {
                    // An empty token forgets the stored credential.
                    current.remote_token_encrypted = String::new();
                } else {
                    let base_url = current.remote_url.clone();
                    let username = current.remote_username.clone();
                    current.remote_token_encrypted =
                        crate::store::git::encrypt_credential(&base_url, &username, &token)?;
                }
            }
            git.save_state(&id, &current)?;
            Ok(Some(current))
        },
        AppError::Internal,
    )
    .await?;

    let state = outcome.ok_or_else(|| AppError::not_found("notebook not found"))?;
    let pending = git_after.pending_changes(&id_for_pending).unwrap_or(false);
    Ok(Json(GitStateResponse {
        enabled: state.enabled,
        git_user_name: state.git_user_name,
        git_user_email: state.git_user_email,
        interval_minutes: state.interval_minutes,
        last_commit_at: state.last_commit_at,
        last_commit_sha: state.last_commit_sha,
        pending_changes: pending,
        remote_url: state.remote_url,
        remote_username: state.remote_username,
        has_credential: !state.remote_token_encrypted.is_empty(),
    }))
}

/// Remote configuration: GET current, PUT update.
pub async fn remote_get(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<Json<RemoteResponse>> {
    let store = state.store.clone();
    let git = state.git.clone();
    let outcome = db_call(
        move || -> anyhow::Result<Option<NotebookGitState>> {
            if !store.notebook_exists(&id)? {
                return Ok(None);
            }
            Ok(Some(
                git.state(&id)?.unwrap_or_else(|| initial_git_state(&id)),
            ))
        },
        AppError::Internal,
    )
    .await?;

    let state = outcome.ok_or_else(|| AppError::not_found("notebook not found"))?;
    Ok(Json(RemoteResponse {
        remote_url: state.remote_url,
        remote_username: state.remote_username,
        has_credential: !state.remote_token_encrypted.is_empty(),
    }))
}

pub async fn remote_put(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<RemoteUpdateRequest>,
) -> ApiResult<Json<RemoteResponse>> {
    // A malformed URL is the caller's mistake: report it as a 400 with the
    // reason instead of a generic internal error.
    if let Some(url) = &body.remote_url {
        crate::store::git::strip_token_from_url(url)
            .map_err(|err| AppError::bad_request(err.to_string()))?;
    }
    let store = state.store.clone();
    let git = state.git.clone();
    let outcome = db_call(
        move || -> anyhow::Result<Option<NotebookGitState>> {
            if !store.notebook_exists(&id)? {
                return Ok(None);
            }
            let mut current = git
                .state(&id)?
                .unwrap_or_else(|| initial_git_state(&id));
            if let Some(url) = body.remote_url {
                current.remote_url = crate::store::git::strip_token_from_url(&url)?;
            }
            if let Some(username) = body.remote_username {
                current.remote_username = username;
            }
            if let Some(token) = body.remote_token {
                if token.is_empty() {
                    // An empty token forgets the stored credential.
                    current.remote_token_encrypted = String::new();
                } else {
                    let base_url = current.remote_url.clone();
                    let username = current.remote_username.clone();
                    current.remote_token_encrypted =
                        crate::store::git::encrypt_credential(&base_url, &username, &token)?;
                }
            }
            git.save_state(&id, &current)?;
            Ok(Some(current))
        },
        AppError::Internal,
    )
    .await?;

    let state = outcome.ok_or_else(|| AppError::not_found("notebook not found"))?;
    Ok(Json(RemoteResponse {
        remote_url: state.remote_url,
        remote_username: state.remote_username,
        has_credential: !state.remote_token_encrypted.is_empty(),
    }))
}

/// Manual "Commit now" endpoint.
#[derive(Debug, serde::Deserialize)]
pub struct CommitRequest {
    #[serde(default)]
    pub message: Option<String>,
}

pub async fn commit(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<CommitRequest>,
) -> ApiResult<Json<CommitResponse>> {
    let store = state.store.clone();
    let git = state.git.clone();
    let id_check = id.clone();
    // Verify the notebook exists before attempting a commit.
    let notebook_exists = db_call(
        move || store.notebook_exists(&id_check),
        AppError::Internal,
    )
    .await?;
    if !notebook_exists {
        return Err(AppError::not_found("notebook not found"));
    }
    let outcome = db_call(
        move || -> anyhow::Result<Option<String>> {
            let state = git.state(&id)?.ok_or_else(|| {
                anyhow::anyhow!("git is not enabled for notebook `{id}`")
            })?;
            if !state.enabled {
                return Ok(None);
            }
            if state.git_user_name.trim().is_empty() || state.git_user_email.trim().is_empty() {
                return Err(anyhow::anyhow!(
                    "git user name and email are required for commit"
                ));
            }
            let message = body
                .message
                .as_deref()
                .unwrap_or("OpalNote manual checkpoint")
                .to_string();
            let sha = git.commit(&id, &state.git_user_name, &state.git_user_email, &message)?;
            if let Some(sha) = &sha {
                let mut next = state.clone();
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs_f64())
                    .unwrap_or(0.0);
                next.last_commit_at = now;
                next.last_commit_sha = sha.clone();
                next.updated_at = now;
                git.save_state(&id, &next)?;
            }
            Ok(sha)
        },
        |err| {
            tracing::warn!(error = %err, "git commit failed");
            AppError::bad_request(err.to_string())
        },
    )
    .await?;

    match outcome {
        Some(sha) => Ok(Json(CommitResponse { committed: true, sha: Some(sha) })),
        None => Ok(Json(CommitResponse { committed: false, sha: None })),
    }
}

/// Manual "Sync now" endpoint.
pub async fn sync(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<SyncRequest>,
) -> ApiResult<Json<SyncApiResponse>> {
    let store = state.store.clone();
    let git = state.git.clone();
    let id_check = id.clone();
    // Verify the notebook exists before attempting a sync.
    let notebook_exists = db_call(
        move || store.notebook_exists(&id_check),
        AppError::Internal,
    )
    .await?;
    if !notebook_exists {
        return Err(AppError::not_found("notebook not found"));
    }
    let outcome = db_call(
        move || -> anyhow::Result<SyncResult> {
            let state = git.state(&id)?.ok_or_else(|| {
                anyhow::anyhow!("git is not enabled for notebook `{id}`")
            })?;
            if !state.enabled {
                return Err(anyhow::anyhow!(
                    "git is not enabled for notebook `{id}`"
                ));
            }
            git.sync(&id, body.direction)
        },
        |err| {
            tracing::warn!(error = %err, "git sync failed");
            AppError::bad_request(err.to_string())
        },
    )
    .await?;

    Ok(Json(SyncApiResponse {
        synced: outcome.synced,
        direction: outcome.direction,
        local_sha: outcome.local_sha,
        remote_sha: outcome.remote_sha,
        conflicts: outcome.conflicts,
        message: outcome.message,
    }))
}

#[derive(Debug, serde::Serialize)]
pub struct CommitResponse {
    pub committed: bool,
    pub sha: Option<String>,
}
