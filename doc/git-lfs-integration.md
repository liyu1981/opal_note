# Git + Git LFS integration for notebooks

- Status: implemented (items 1–6 complete; remote push/pull is phase 2)
- Date: 2026-11-30
- Related: `doc/architecture.md`, `doc/adr/0001-durable-server-state.md`, `src/settings.rs`, `src/system_db.rs`, `src/store/files.rs`, `src/store/mod.rs`, `src/store/git.rs`, `src/routes/git.rs`

## Goal

Make each notebook optionally a git repository, managed entirely in-process:

- Opt-in per notebook (`.git` lives **inside** `data/notebooks/<notebook>/`).
- OpalNote periodically commits changes (default every 5 minutes, configurable).
- Files larger than the LFS threshold (default 25 MiB; `OPALNOTE_GIT_LFS_THRESHOLD_BYTES`) (assets, media) are stored with Git LFS instead of in the regular tree.
- Pure Rust: [gitoxide (`gix`)](https://github.com/GitoxideLabs/gitoxide) for git operations + a small own Git LFS client for local cache and Batch API transfer. No external `git` binary required.

Non-goals (for now): push/pull to remote backends (GitHub, etc.) is out of scope
for this phase — this is a **local client**: repo init, commit, status,
and `.gitattributes`-driven LFS. Remote push/pull is a follow-up phase.

## Implementation status

Items 1–6 are implemented (see commits `75232da` and `f1b4d91`):

1. **Per-notebook git state** — `notebook_git` relation in `opalnote.db` (migration v2), `GitStore` wrapper in `src/store/git.rs`.
2. **Settings surface** — `GET/PUT /api/notebooks/{id}/git` in `src/routes/git.rs`, plus manual `POST /api/notebooks/{id}/git/commit`.
3. **Commit loop** — `spawn_commit_loop()` in `src/main.rs` ticks every minute, sweeps enabled notebooks, honors per-notebook interval, skips unchanged notebooks.
4. **LFS client** — `clean()`, `smudge_pointers()`, `batch()`, `upload()` in `src/store/git.rs`; smudge-after-commit keeps the working tree usable.
5. **Remote columns** — migration v3 adds `remote_url`, `remote_username`, `remote_token_encrypted` to `notebook_git` (durable home for phase 2).
6. **Interactions** — verified: trash outside notebooks, LFS cleaning at commit time, thumbnails outside notebooks, agent tools unchanged.

## Design

### 1. Per-notebook git state

New durable record in `opalnote.db` (durable server state, not notebooks/, not
the index). New relation:

```
:create notebook_git {
    notebook: String => enabled: Bool,
                        git_user_name: String,
                        git_user_email: String,
                        interval_minutes: Int,   // default 5 (minutes)
                        last_commit_at: Float,   // epoch seconds, 0 = never
                        last_commit_sha: String, // hex sha, "" = never
                        updated_at: Float,
                        remote_url: String,      // phase 2
                        remote_username: String, // phase 2
                        remote_token_encrypted: String // phase 2
}
```

- `enabled` is the toggle. The actual `.git/` folder is created lazily, inside
  the notebook folder, only when the user enables git for it — never otherwise.
- Defaults when enabling: `git_user_name`/`git_user_email` (empty, requiring the
  user to fill them in before the first commit), `interval_minutes = 5` (5 min).
- A `.gitattributes` file is written once at init at the notebook folder root
  (the whole notebook is tracked; `data/index/` is outside notebooks and never
  needs a rule). The doc mentions `.gitignore` but the implementation uses
  `.gitattributes` for LFS filter rules.
- Migration v3 (remote columns) uses create-copy-drop: `notebook_git_v2` → copy → drop → recreate.

### 2. Settings surface

Per-notebook git config lives in the durable DB (not in `notebooks/<name>/.git/config`
or a settings.json next to the notebook). Exposed via a per-notebook endpoint pair:

```
GET /api/notebooks/{id}/git        → { enabled, gitUserName, gitUserEmail, intervalMinutes, lastCommitAt, lastCommitSha, pendingChanges, remoteUrl, remoteUsername, remoteTokenEncrypted }
PUT /api/notebooks/{id}/git        → body { enabled, gitUserName, gitUserEmail, intervalMinutes, remoteUrl, remoteUsername, remoteTokenEncrypted }
POST /api/notebooks/{id}/git/commit → manual "Commit now", body { message? }
```

UI: a new "Git" section in the notebook's Settings area (or a dedicated page) —
UI not yet implemented (server API only).

- Enable/disable toggle (creates `.git` on enable lazily at first commit,
  leaves the folder in place on disable — history is kept).
- Git user name / email (required for commit; commits are refused with a clear
  error if empty).
- Interval picker stored as integer minutes; common presets are a UI concern.
- Status line: last commit time/sha + pending-change indicator.
- Manual "Commit now" button bumps `last_commit_at` / `last_commit_sha`.

The interval is honored globally via a minute-tick commit loop
(see §3); there is no separate timer per notebook.

### 3. Commit loop

A scheduled pass (every minute) walks notebooks with `enabled = true` and,
per enabled notebook:

1. Read git state from the DB.
2. `gix::open(notebook_dir)` (create if missing — enables init).
3. Clean files ≥ threshold into LFS (`.git/lfs/objects/aa/bb/<oid>`), rewrite
   as pointers (see §4).
4. Build the tree from the working tree; compare with HEAD's tree. If equal,
   skip (no commit).
5. Commit with the configured name/email and current timestamp.
6. Update `last_commit_at` / `last_commit_sha` in the DB.
7. Smudge LFS pointers back to real bytes so the working tree stays usable.
8. All failure paths are logged but never crash the loop; `enabled` stays intact
   for retry.

Commit message: `"OpalNote auto-checkpoint <ISO timestamp>"` — deterministic
and greppable. Commit only when there are changes; unchanged notebooks do not
bump `last_commit_at`.

### 4. LFS client (own, ~100–200 lines)

Module `src/store/git.rs` (Rust):

- `Pointer { oid: String, size: u64 }`, `parse_pointer(&[u8]) -> Option<Pointer>`.
- `clean(path) -> Pointer`: hash file (SHA-256, streamed), copy to
  `.git/lfs/objects/<oid[0..2]>/<oid[2..4]>/<oid>`, return `Pointer`.
- `clean_lfs_files(notebook, threshold)`: cleans every file ≥ threshold in a
  notebook, rewriting working-tree files as LFS pointers.
- `smudge_pointers(notebook)`: parse pointers, copy from local cache → working
  tree (download from remote is a no-op until a remote is configured).
- `batch(http, remote_url, token, operation, ptrs)`: Git LFS Batch API request
  (`operation`, `transfers: ["basic"]`, `objects: [{oid,size}]`) with optional
  bearer auth.
- `upload(http, remote_url, token, ptrs, object_data)`: calls upload action,
  streams object bytes to the upload URL, verifies 2xx.
- Streaming transfer uses `std::fs::File` + `reqwest` body streams for ≥25 MB
  files (never buffer whole file in memory).

`.gitattributes` is written at init and covers the ≥25 MB file types. Files
below the size threshold are committed as regular blobs.

### 5. Remote (deferred, but shaped here)

Phase 1 (this plan) = local client: init, commit, status, LFS pointer handling,
`.gitattributes` rules. Remote push/pull and LFS upload/download over HTTP are
designed for but **not wired up** in phase 1.

**Remote design (GitHub Fine-Grained PAT over HTTPS only):**

- **Credential source:** GitHub Fine-Grained Personal Access Token (PAT), created
  at GitHub Settings > Developer settings > Personal access tokens > Fine-grained
  tokens. The token is scoped to a single repository with `Contents: Read and
  write` (or Read-only for pull-only notebooks).
- **Remote URL format:** `https://<TOKEN>@github.com/<USERNAME>/<REPO_NAME>.git`
  — the token is embedded in the URL userinfo, transmitted over HTTPS only.
  No `git://`, `ssh://`, or `file://` schemes are accepted.
- **Credential storage (best effort, not strong security):** The PAT is stored
  encrypted in `notebook_git.remote_token_encrypted`. The encryption key is
  derived server-side from `remote git addr + username` (e.g. a KDF over
  `https://github.com/<USERNAME>/<REPO_NAME>.git:<USERNAME>`). This is **not**
  strong security — anyone who can derive the same key can decrypt — but it
  ensures the token is never stored in plain text in `opalnote.db`.
- **Remote columns:** `remote_url` (the full HTTPS URL with token userinfo),
  `remote_username`, and `remote_token_encrypted` (the encrypted PAT) were added
  to `notebook_git` in migration v3 (see §7).
- **Sync flow:** `fetch` from remote → merge into a temp ref → if no conflicts,
  fast-forward or merge into the local branch → push local changes. Pull-first,
  never force-push. Merge conflicts are surfaced to the user and abort the sync
  without auto-resolving.
- **Direction:** Push, pull, or both, selected per sync call.
- **Network safety:** Hard timeouts per sync (e.g., 30s connect, 120s total);
  credentials are redacted from logs and error messages; redirects are limited
  to the same host.

**API (planned, not yet implemented):**

```
GET /api/notebooks/{id}/git/remote
  → { remoteUrl, remoteUsername, hasCredential, lastSyncAt, lastSyncStatus, syncError? }

PUT /api/notebooks/{id}/git/remote
  → body { remoteUrl, remoteUsername, remoteTokenEncrypted }

POST /api/notebooks/{id}/git/sync
  → body { direction: "push" | "pull" | "both" }
  → { synced: bool, localSha, remoteSha, conflicts: [] }
```

The sync endpoint decrypts the PAT using the key derived from
`remote addr + username`, then performs the git operation via `gix` + `reqwest`
over HTTPS. A failed sync logs the error (without the token) and leaves
`enabled` intact for retry.

### 6. Interaction with existing flows

- **Files are still canonical**: every mutation writes the markdown file, then
  re-indexes; git is an additional layer on top, never a replacement.
- **Trash**: deletions move assets/notebooks to `.trash/` — git must *not* track
  trashed files. Since `data/.trash/` lives outside `notebooks/`, no change is
  needed; `git add -A` in the commit loop is scoped to the notebook directory
  (`.git/` is skipped during tree building).
- **Assets**: asset uploads at ≥ the configured threshold (default 25 MiB) are
  LFS-cleaned at commit time. On `POST /api/notebooks/{id}/assets`, we do **not**
  clean inline — cleaning happens in the commit pass so the upload path stays
  simple.
- **Reindex / thumbnails**: thumbnails live in `data/index/thumbs/` — outside
  notebooks, untracked, fine. Do not add a `.gitignore` rule — everything under
  the notebook is tracked.
- **Agent tools**: no changes.

### 7. Migrations

Migration v2 (`src/system_db.rs`): creates `notebook_git`.

Migration v3 (`src/system_db.rs`): add remote columns via create-copy-drop:

```
:create notebook_git_v2 { ... remote_url, remote_username, remote_token_encrypted ... }
:put notebook_git_v2 (copy from notebook_git with empty remote fields)
:drop notebook_git
:create notebook_git (with remote columns)
```

No data backfill needed. `last_commit_at` default 0 = never.

### 8. Dependencies (Cargo.toml)

```toml
gix = { version = "0.80", default-features = false, features = ["index", "status", "worktree-mutation"] }
sha2 = "0.10"
reqwest = { version = "0.12", default-features = false, features = ["json", "stream"] }
```

`hex` is not used (was considered but dropped). `serde`/`serde_json` were
already present. Keep `gix` to minimal features; no networking, no SSH, no HTTP
client in the binary beyond what LFS needs (`reqwest`).

### 9. Rollout order (for implementers)

1. DB schema + durable relation + `GitStore` wrapper. ✔
2. Init helper (`git init` equivalent: `.git` + `.gitattributes` + `HEAD` ref). ✔
3. Commit pass + scheduled housekeeping integration. ✔
4. LFS clean/smudge + batch API (download/upload), streaming. ✔
5. Settings API + per-notebook Settings → Git section. ✔ (server API only)
6. Manual "Commit now" + pending-changes indicator. ✔ (server API only)
7. Remote push/pull + LFS upload/download (phase 2): GitHub Fine-Grained PAT
   over HTTPS, credential encrypted with key derived from `remote addr +
   username`, pull-first never force-push. (not started)

Each step has unit tests (tempfile-backed, like `src/store/mod.rs` tests).

### 10. Decisions

- Disabling git does **not** remove the repository — `.git/` stays in the notebook folder.
- `.gitattributes` (not `.gitignore`) is written once at init, at the notebook
  folder root (the whole notebook is tracked; `data/index/` is outside
  notebooks).
- A manual "Commit now" bumps `last_commit_at` / `last_commit_sha` (it records the
  last successful commit, not just scheduled passes).
- The LFS threshold is **not** per-notebook and **not** in UI settings — it comes
  from `OPALNOTE_GIT_LFS_THRESHOLD_BYTES` (default 25 MiB).
- `src/store/git.rs` was chosen over the planned `src/git_lfs.rs` to keep
  git-related code co-located; this is an internal detail.
- Remote sync uses **GitHub Fine-Grained PAT over HTTPS only** — no SSH, no
  `git://`, no generic Git remote. Token scoped to a single repo with
  `Contents: Read and write`.
- Remote credentials are encrypted server-side with a key derived from
  `remote addr + username`; this is **best effort only** — not strong security
  but avoids plaintext storage in `opalnote.db`.
- Pull-first, never force-push; merge conflicts abort the sync and are surfaced
  to the user.
