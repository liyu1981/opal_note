# Git + Git LFS integration for notebooks

- Status: implemented (items 1–7 complete, including remote push/pull)
- Date: 2026-11-30
- Related: `doc/architecture.md`, `doc/adr/0001-durable-server-state.md`, `src/settings.rs`, `src/system_db.rs`, `src/store/files.rs`, `src/store/mod.rs`, `src/store/git.rs`, `src/routes/git.rs`

## Goal

Make each notebook optionally a git repository, managed entirely in-process:

- Opt-in per notebook (`.git` lives **inside** `data/notebooks/<notebook>/`).
- OpalNote periodically commits changes (default every 5 minutes, configurable).
- Files larger than the LFS threshold (default 25 MiB; `OPALNOTE_GIT_LFS_THRESHOLD_BYTES`) (assets, media) are stored with Git LFS instead of in the regular tree.
- Pure Rust: [`grit-lib`](https://github.com/gitbutlerapp/grit) (grit, the
  pure-Rust git implementation) for all git plumbing **and** the smart-HTTP /
  local remote transport, plus a small own Git LFS client for the local cache
  and Batch API transfer. No external `git` binary required.

Non-goals: LFS object **download** over HTTP — a pull that brings pointers the
local cache lacks leaves them as pointers. SSH and non-GitHub remotes are out
of scope: authenticated sync accepts only `https://github.com/...` with a
Fine-Grained PAT. Upload is wired: every push whose tip the remote now shares
mirrors the local `.git/lfs/objects/` cache to the remote's LFS endpoint, so a
clone gets bytes with its pointers.

## Implementation status

Items 1–7 are implemented (see commits `75232da`, `f1b4d91` and the grit
migration):

1. **Per-notebook git state** — `notebook_git` relation in `opalnote.db` (migration v2), `GitStore` wrapper in `src/store/git.rs`.
2. **Settings surface** — `GET/PUT /api/notebooks/{id}/git` in `src/routes/git.rs`, plus manual `POST /api/notebooks/{id}/git/commit`.
3. **Commit loop** — `spawn_commit_loop()` in `src/main.rs` ticks every minute, sweeps enabled notebooks, honors per-notebook interval, skips unchanged notebooks.
4. **LFS client** — `clean()`, `smudge_pointers()`, `batch()`, `upload_lfs_objects()` in `src/store/git.rs`; large files become pointer blobs at tree-build time, so commits never rewrite the working tree, and a successful push mirrors the LFS cache to the remote.
5. **Remote columns** — migration v3 adds `remote_url`, `remote_username`, `remote_token_encrypted` to `notebook_git`.
6. **Interactions** — verified: trash outside notebooks, LFS pointer handling at commit time, thumbnails outside notebooks, agent tools unchanged.
7. **Remote sync** — `GET/PUT /api/notebooks/{id}/git/remote` and `POST /api/notebooks/{id}/git/sync` in `src/routes/git.rs`, backed by grit's `Remote` (list/fetch/push) in `GitStore::sync`. Implemented, covered by local-remote tests; LFS object upload over HTTP still pending.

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
2. Open the notebook's repository (grit `Repository::open`; create via
   `GitStore::init` if missing).
3. Build the tree from the working tree. Files ≥ the LFS threshold contribute
   pointer blobs: their bytes are streamed into `.git/lfs/objects/aa/bb/<oid>`
   and the tree holds `pointer_content`, but the **working-tree file is left
   untouched** (see §4).
4. Compare with HEAD's tree. If equal, skip (no commit).
5. Commit with the configured name/email and current timestamp (grit
   `NewCommit` + ref update).
6. Update `last_commit_at` / `last_commit_sha` in the DB.
7. No smudge is needed after a commit — the working tree never held pointers.
   Smudge runs after a **pull**, where the checked-out tree brings remote
   pointer files back.
8. All failure paths are logged but never crash the loop; `enabled` stays intact
   for retry.

Commit message: `"OpalNote auto-checkpoint <ISO timestamp>"` — deterministic
and greppable. Commit only when there are changes; unchanged notebooks do not
bump `last_commit_at`.

### 4. LFS client (own, ~100–200 lines)

Module `src/store/git.rs` (Rust):

- `Pointer { oid: String, size: u64 }`, `parse_pointer(&[u8]) -> Option<Pointer>`.
- `clean(path) -> Pointer`: hash file (SHA-256, streamed), described as a
  `Pointer`. The file itself is not modified.
- `store_lfs_object(path, lfs_root)`: `clean()` + copy the bytes to
  `.git/lfs/objects/<oid[0..2]>/<oid[2..4]>/<oid>` (idempotent).
- `git_blob_bytes(path, lfs_root, threshold)`: the blob a tree entry gets —
  a small file's own bytes, otherwise `pointer_content` over the streamed hash.
  An already-pointer file (freshly pulled, object not local) is its own bytes:
  the pointer *is* the blob. Called during tree building, so **commits and
  pending-change checks never rewrite working-tree files** — the tree matches
  what a clean-filtered `git add` would produce while the file stays usable on
  disk. (`clean_lfs_files`, the worktree-rewriting variant, is test-only.)
- `smudge_pointers(notebook)`: parse pointers, copy from local cache → working
  tree; pointers whose object is not in the local cache are left alone (remote
  download is not implemented).
- `batch(client, remote_url, auth, operation, ptrs)`: Git LFS Batch API request
  (`operation`, `transfers: ["basic"]`, `objects: [{oid,size}]`) POSTed to
  `<remote-url>/info/lfs/objects/batch`, with `Accept:
  application/vnd.git-lfs+json` and Basic auth from the configured credential —
  never the token in the URL.
- `upload_lfs_objects(notebook, remote_url, auth)`: collects the notebook's
  `.git/lfs/objects/` cache (files are named by their SHA-256, sized from
  disk), asks the batch endpoint which objects the remote is missing, and PUTs
  only those. Each body streams from disk via `reqwest::blocking::Body::sized`
  (Content-Length, not chunked); response-supplied upload headers (GitHub's
  short-lived credentials) are forwarded, with the repository token as
  fallback. HTTP(S) only — local `file://` remotes have no LFS endpoint and
  return early. Called after every push whose tip the remote now shares; a
  failure is logged and appended to the sync message but never fails the push,
  and the next sync retries (the server dedups).
- Streaming hash uses `std::fs::File` in 8 KiB chunks (never buffers a whole
  large file).

`.gitattributes` is written at init and covers the ≥25 MB file types. Files
below the size threshold are committed as regular blobs.

### 5. Remote (implemented: GitHub Fine-Grained PAT over HTTPS only)

Remote sync is wired up end to end: `GitStore::sync` drives grit's `Remote`
(`list_refs` → conditional `fetch` → `push`), exposed through
`POST /api/notebooks/{id}/git/sync`, and a successful push also mirrors the
local LFS cache to `<remote-url>/info/lfs/objects/batch` (LFS *download* on
pull is still open — see non-goals).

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
- **Sync flow:** checkpoint uncommitted work first (a checkout must never
  silently overwrite local edits) → list the remote tip (`list_refs`, no
  object transfer) → fetch objects only when the tips differ, so ancestry is
  decided locally → **pull-first**: fast-forward when the remote is ahead
  (checkout the tree, then move the branch), populate an empty local history
  from the remote, report divergence as a conflict instead of merging →
  **push**: update the remote branch with force-with-lease — the observed
  remote tip is the lease (`expected_old`), or `expect_absent` when creating
  the branch — and `force` is always `false`. A remote that moved in between
  is rejected as stale, never overwritten.
- **Direction:** Push, pull, or both, selected per sync call; `Both` pulls
  first and pushes only when the pull left no conflict.
- **URL handling:** the stored `remote_url` has no credentials; the sync call
  decrypts the token and builds `<username>:<token>@github.com/...` userinfo
  (empty username falls back to `x-access-token`), which grit's HTTP transport
  turns into a Basic header — userinfo is stripped before the request hits the
  wire. A token-carrying remote must parse as `https://github.com/owner/repo`.
- **Network safety:** credentials are redacted from logs and error messages
  (`strip_token_from_url` on the way in); transport timeouts come from grit's
  HTTP client defaults, and the LFS upload client sets a 30 s connect timeout
  with proxies disabled (the credential goes direct, never through an ambient
  proxy).

**API (implemented):**

```
GET /api/notebooks/{id}/git/remote
  → { remote_url, remote_username, has_credential }

PUT /api/notebooks/{id}/git/remote
  → body { remote_url?, remote_username?, remote_token? }   // token encrypted on write

POST /api/notebooks/{id}/git/sync
  → body { direction: "push" | "pull" | "both" }            // default "both"
  → { synced, direction, local_sha, remote_sha, conflicts, message }
```

The sync endpoint decrypts the PAT using the key derived from
`remote addr + username`, then performs the git operation via grit over HTTPS
(or grit's local transport for `file://` remotes, used by tests). A failed sync
returns the error (without the token) and leaves `enabled` intact for retry;
`conflicts: true` means history diverged and nothing was written on either
side.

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
grit-lib = { git = "https://github.com/gitbutlerapp/grit.git", version = "0.6.0", features = ["http-ureq"] }
sha2 = "0.10"
reqwest = { version = "0.12", default-features = false, features = ["json", "stream"] }
aes-gcm = "0.10"   # token encryption at rest
base64 = "0.22"
```

`grit-lib` replaces the earlier `gix` dependency: it provides the object/ref
plumbing **and** the fetch/push transports, which `gix` 0.80 did not (push was
the reason for the switch). The `http-ureq` feature is off by default upstream
and must be enabled — without it grit's smart-HTTP transport returns
`HttpUnavailable`. The `http-ureq` stack pulls rustls for HTTPS; `reqwest`
stays only for the (not yet wired) LFS Batch API. `hex` is not used (was
considered but dropped). `serde`/`serde_json` were already present.

### 9. Rollout order (for implementers)

1. DB schema + durable relation + `GitStore` wrapper. ✔
2. Init helper (`git init` equivalent: `.git` + `.gitattributes` + `HEAD` ref). ✔
3. Commit pass + scheduled housekeeping integration. ✔
4. LFS clean/smudge + batch API (download/upload), streaming. ✔
5. Settings API + per-notebook Settings → Git section. ✔ (server API only)
6. Manual "Commit now" + pending-changes indicator. ✔ (server API only)
7. Remote push/pull (phase 2): GitHub Fine-Grained PAT over HTTPS, credential
   encrypted with key derived from `remote addr + username`, pull-first never
   force-push — implemented via grit `Remote` (`list_refs`/`fetch`/`push` with
   force-with-lease), tested against a local bare remote. ✔ LFS object upload
   after push ✔ (batch API + streamed PUT, mock-server tested); LFS download
   on pull still open.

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
  to the user. Pushes carry a force-with-lease on the observed remote tip
  (or require absence when creating the branch), so a remote that changed
  since the listing is rejected rather than overwritten.
- Sync checkpoints uncommitted work first (when a git identity is configured,
  otherwise it refuses with a clear error), so a fast-forward checkout can
  only touch files the remote actually changed.
- LFS pointer substitution happens at **tree-build** time: commits never
  rewrite working-tree files, which keeps `pending_changes` truthful for
  notebooks with large files (the old clean-then-smudge cycle reported
  perpetual changes and could leave pointer files on disk).
- LFS upload after push lists the **whole local cache** and lets the server
  decide what is missing (`batch` operation `upload`), rather than tracking
  per-object upload state; a failed upload is retried by the next sync.
