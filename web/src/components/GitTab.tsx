import { useEffect, useState } from "react";
import { useAtomValue } from "jotai";

import { api, ApiError } from "../api/client";
import type { GitState, GitSyncDirection } from "../api/types";
import { relativeTime } from "../lib/format";
import { activeNotebookIdAtom } from "../state/atoms";
import { IconCheck, IconGithub } from "./Icons";

type SaveStatus = "idle" | "saving" | "saved" | "error";
type Notice = { tone: "ok" | "error"; text: string } | null;
type Busy = "commit" | "sync" | null;

const INPUT =
  "w-full rounded border border-line bg-white px-3 py-2 font-sans text-[14px] text-ink outline-none transition focus:border-accent";
const FIELD_LABEL = "font-sans text-[14px] font-semibold text-ink";
const PRIMARY_BUTTON =
  "rounded-lg bg-accent-strong px-3.5 py-2 font-sans text-[14px] font-medium text-white transition hover:bg-accent disabled:opacity-50";
const GHOST_BUTTON =
  "rounded border border-line px-3 py-2 font-sans text-[14px] text-muted transition hover:bg-panel disabled:opacity-50";

function errorText(cause: unknown): string {
  if (cause instanceof ApiError) return cause.message;
  return cause instanceof Error ? cause.message : "Request failed";
}

function shaShort(sha: string): string {
  return sha.slice(0, 8);
}

/**
 * Per-notebook Git settings: identity and commit interval, the GitHub remote,
 * and the manual commit/sync actions. All of it goes through the notebook git
 * endpoints — none of it is part of the sparse app settings.
 */
export function GitTab() {
  const notebookId = useAtomValue(activeNotebookIdAtom);

  const [state, setState] = useState<GitState | null>(null);
  const [loading, setLoading] = useState(false);
  const [loadError, setLoadError] = useState<string | null>(null);

  // Repository draft.
  const [enabled, setEnabled] = useState(false);
  const [userName, setUserName] = useState("");
  const [userEmail, setUserEmail] = useState("");
  const [intervalMinutes, setIntervalMinutes] = useState("5");
  const [repoStatus, setRepoStatus] = useState<SaveStatus>("idle");
  const [repoError, setRepoError] = useState<string | null>(null);

  // Remote draft. The token is write-only: blank keeps the stored one.
  const [remoteUrl, setRemoteUrl] = useState("");
  const [remoteUser, setRemoteUser] = useState("");
  const [token, setToken] = useState("");
  const [remoteStatus, setRemoteStatus] = useState<SaveStatus>("idle");
  const [remoteError, setRemoteError] = useState<string | null>(null);

  const [busy, setBusy] = useState<Busy>(null);
  const [notice, setNotice] = useState<Notice>(null);

  function applyState(loaded: GitState) {
    setState(loaded);
    setEnabled(loaded.enabled);
    setUserName(loaded.git_user_name);
    setUserEmail(loaded.git_user_email);
    setIntervalMinutes(String(loaded.interval_minutes));
    setRemoteUrl(loaded.remote_url);
    setRemoteUser(loaded.remote_username);
  }

  useEffect(() => {
    if (!notebookId) {
      setState(null);
      setLoadError(null);
      return;
    }
    let stale = false;
    setLoading(true);
    setLoadError(null);
    api
      .gitState(notebookId)
      .then((loaded) => {
        if (stale) return;
        applyState(loaded);
        setToken("");
        setRepoStatus("idle");
        setRemoteStatus("idle");
        setNotice(null);
      })
      .catch((cause) => {
        if (!stale) setLoadError(errorText(cause));
      })
      .finally(() => {
        if (!stale) setLoading(false);
      });
    return () => {
      stale = true;
    };
    // applyState is a stable closure over the setters; the effect follows the
    // notebook only.
  }, [notebookId]);

  async function saveRepository() {
    if (!notebookId || repoStatus === "saving") return;
    const minutes = Math.max(1, Number.parseInt(intervalMinutes, 10) || 1);
    setIntervalMinutes(String(minutes));
    setRepoStatus("saving");
    setRepoError(null);
    try {
      const saved = await api.updateGit(notebookId, {
        enabled,
        git_user_name: userName.trim(),
        git_user_email: userEmail.trim(),
        interval_minutes: minutes,
      });
      applyState(saved);
      setRepoStatus("saved");
    } catch (cause) {
      setRepoStatus("error");
      setRepoError(errorText(cause));
    }
  }

  async function saveRemote() {
    if (!notebookId || remoteStatus === "saving") return;
    setRemoteStatus("saving");
    setRemoteError(null);
    try {
      const body: Parameters<typeof api.updateGit>[1] = {
        remote_url: remoteUrl.trim(),
        remote_username: remoteUser.trim(),
      };
      const trimmed = token.trim();
      if (trimmed) body.remote_token = trimmed;
      const saved = await api.updateGit(notebookId, body);
      applyState(saved);
      setToken("");
      setRemoteStatus("saved");
    } catch (cause) {
      setRemoteStatus("error");
      setRemoteError(errorText(cause));
    }
  }

  async function forgetToken() {
    if (!notebookId || remoteStatus === "saving") return;
    setRemoteStatus("saving");
    setRemoteError(null);
    try {
      const saved = await api.updateGit(notebookId, { remote_token: "" });
      applyState(saved);
      setToken("");
      setRemoteStatus("saved");
    } catch (cause) {
      setRemoteStatus("error");
      setRemoteError(errorText(cause));
    }
  }

  async function commitNow() {
    if (!notebookId || busy) return;
    setBusy("commit");
    setNotice(null);
    try {
      const result = await api.commitGit(notebookId);
      applyState(await api.gitState(notebookId));
      setNotice({
        tone: "ok",
        text: result.committed
          ? result.sha
            ? `Committed ${shaShort(result.sha)}.`
            : "Committed."
          : "No changes to commit.",
      });
    } catch (cause) {
      setNotice({ tone: "error", text: errorText(cause) });
    } finally {
      setBusy(null);
    }
  }

  async function syncGit(direction: GitSyncDirection) {
    if (!notebookId || busy) return;
    setBusy("sync");
    setNotice(null);
    try {
      const result = await api.syncGit(notebookId, direction);
      applyState(await api.gitState(notebookId));
      setNotice({ tone: result.conflicts ? "error" : "ok", text: result.message });
    } catch (cause) {
      setNotice({ tone: "error", text: errorText(cause) });
    } finally {
      setBusy(null);
    }
  }

  if (!notebookId) {
    return (
      <p className="max-w-2xl rounded border border-line bg-white/60 px-3 py-2.5 font-sans text-[14px] leading-relaxed text-muted">
        Open a notebook to configure its git settings.
      </p>
    );
  }

  if (loading && !state) {
    return (
      <p className="font-sans text-[14px] text-muted">Loading git settings…</p>
    );
  }

  if (loadError && !state) {
    return (
      <p className="max-w-2xl rounded bg-danger/10 px-3 py-2 font-sans text-[14px] text-danger">
        {loadError}
      </p>
    );
  }

  if (!state) return null;

  const hasRemote = state.remote_url.trim().length > 0;
  const identityReady =
    userName.trim().length > 0 && userEmail.trim().length > 0;
  // The server requires both: sync and manual commit follow the same
  // enabled flag, and a commit needs an identity to sign with.
  const canCommit = state.enabled && identityReady;
  const canSync = state.enabled && hasRemote;

  return (
    <section className="max-w-2xl space-y-7">
      {/* Status: last commit and pending-work indicator. */}
      <div className="rounded-lg border border-line bg-panel/50 px-4 py-3">
        <div className="flex flex-wrap items-baseline justify-between gap-x-3 gap-y-1">
          <span className="font-sans text-[14px] text-muted">
            {state.last_commit_at > 0 ? (
              <>
                Last commit{" "}
                {relativeTime(new Date(state.last_commit_at * 1000).toISOString())}
              </>
            ) : (
              "No commits yet"
            )}
            {state.last_commit_sha && (
              <>
                {" · "}
                <span className="font-mono text-[13px] text-faint">
                  {shaShort(state.last_commit_sha)}
                </span>
              </>
            )}
          </span>
          <span
            className={`font-mono text-[13px] ${
              state.pending_changes ? "text-warning" : "text-faint"
            }`}
          >
            {state.pending_changes ? "uncommitted changes" : "working tree clean"}
          </span>
        </div>
      </div>

      {/* Repository: toggle, identity, interval. */}
      <div className="space-y-3">
        <h3 className="font-sans text-[16px] font-semibold text-ink">
          Repository
        </h3>
        <label className="flex cursor-pointer items-start gap-3 rounded-lg border border-line bg-white/60 px-3 py-2.5 transition hover:border-line-strong hover:bg-white">
          <input
            type="checkbox"
            checked={enabled}
            onChange={(event) => setEnabled(event.target.checked)}
            className="mt-0.5 accent-accent"
          />
          <span className="min-w-0">
            <span className="block font-sans text-[14px] font-medium text-ink">
              Commit this notebook automatically
            </span>
            <span className="mt-0.5 block font-sans text-[14px] leading-relaxed text-faint">
              A checkpoint commit on an interval when there are changes. Files
              stay in the notebook folder; the repository sits next to them.
            </span>
          </span>
        </label>

        <div className="grid gap-3 sm:grid-cols-2">
          <label className="block">
            <span className={FIELD_LABEL}>Your name</span>
            <input
              value={userName}
              onChange={(event) => setUserName(event.target.value)}
              placeholder="Ada Lovelace"
              autoComplete="off"
              spellCheck={false}
              className={`mt-1 ${INPUT}`}
            />
          </label>
          <label className="block">
            <span className={FIELD_LABEL}>Your email</span>
            <input
              type="email"
              value={userEmail}
              onChange={(event) => setUserEmail(event.target.value)}
              placeholder="ada@example.com"
              autoComplete="off"
              spellCheck={false}
              className={`mt-1 ${INPUT}`}
            />
          </label>
        </div>
        <p className="font-sans text-[14px] leading-relaxed text-faint">
          Both are required for commits; the commit loop skips notebooks
          without them.
        </p>

        <label className="flex items-center gap-2">
          <span className="font-sans text-[14px] text-muted">Commit every</span>
          <input
            type="number"
            min={1}
            value={intervalMinutes}
            onChange={(event) => setIntervalMinutes(event.target.value)}
            className="w-20 rounded border border-line bg-white px-2.5 py-1.5 font-mono text-[14px] text-ink outline-none transition focus:border-accent"
            aria-label="Commit interval in minutes"
          />
          <span className="font-sans text-[14px] text-muted">minutes</span>
        </label>

        <div className="flex flex-wrap items-center gap-3">
          <button
            type="button"
            onClick={() => void saveRepository()}
            disabled={repoStatus === "saving"}
            className={PRIMARY_BUTTON}
          >
            {repoStatus === "saving" ? "Saving…" : "Save"}
          </button>
          {repoStatus === "saved" && (
            <span className="flex items-center gap-1 font-mono text-[13px] text-faint">
              <IconCheck className="h-3.5 w-3.5" />
              Saved
            </span>
          )}
          {repoStatus === "error" && repoError && (
            <span className="font-sans text-[14px] text-danger">{repoError}</span>
          )}
        </div>
      </div>

      {/* GitHub remote. */}
      <div className="space-y-3">
        <h3 className="flex items-center gap-2 font-sans text-[16px] font-semibold text-ink">
          <IconGithub className="h-4 w-4 text-muted" />
          GitHub remote
        </h3>
        <p className="font-sans text-[14px] leading-relaxed text-muted">
          Sync over HTTPS with a Fine-Grained Personal Access Token scoped to
          one repository (<span className="font-mono">Contents: Read and write</span>).
          The token is encrypted on the server and never sent back to the
          browser.
        </p>

        <label className="block">
          <span className={FIELD_LABEL}>Repository URL</span>
          <input
            value={remoteUrl}
            onChange={(event) => setRemoteUrl(event.target.value)}
            placeholder="https://github.com/you/repo.git"
            autoComplete="off"
            spellCheck={false}
            inputMode="url"
            className={`mt-1 ${INPUT}`}
          />
        </label>

        <div className="grid gap-3 sm:grid-cols-2">
          <label className="block">
            <span className={FIELD_LABEL}>Username</span>
            <input
              value={remoteUser}
              onChange={(event) => setRemoteUser(event.target.value)}
              placeholder="you"
              autoComplete="off"
              spellCheck={false}
              className={`mt-1 ${INPUT}`}
            />
          </label>
          <label className="block">
            <span className={FIELD_LABEL}>Personal access token</span>
            <input
              type="password"
              value={token}
              onChange={(event) => setToken(event.target.value)}
              placeholder={
                state.has_credential ? "Stored — leave blank to keep" : "github_pat_…"
              }
              autoComplete="off"
              spellCheck={false}
              className={`mt-1 ${INPUT}`}
            />
          </label>
        </div>

        <div className="flex flex-wrap items-center gap-2">
          <button
            type="button"
            onClick={() => void saveRemote()}
            disabled={remoteStatus === "saving"}
            className={PRIMARY_BUTTON}
          >
            {remoteStatus === "saving" ? "Saving…" : "Save remote"}
          </button>
          {state.has_credential && (
            <button
              type="button"
              onClick={() => void forgetToken()}
              disabled={remoteStatus === "saving"}
              className={GHOST_BUTTON}
            >
              Forget token
            </button>
          )}
          {remoteStatus === "saved" && (
            <span className="flex items-center gap-1 font-mono text-[13px] text-faint">
              <IconCheck className="h-3.5 w-3.5" />
              Saved
            </span>
          )}
          {remoteStatus === "error" && remoteError && (
            <span className="font-sans text-[14px] text-danger">
              {remoteError}
            </span>
          )}
        </div>
      </div>

      {/* Manual actions. */}
      <div className="space-y-3">
        <h3 className="font-sans text-[16px] font-semibold text-ink">Actions</h3>
        <div className="flex flex-wrap items-center gap-2">
          <button
            type="button"
            onClick={() => void commitNow()}
            disabled={busy !== null || !canCommit}
            className={PRIMARY_BUTTON}
          >
            {busy === "commit" ? "Committing…" : "Commit now"}
          </button>
          <button
            type="button"
            onClick={() => void syncGit("pull")}
            disabled={busy !== null || !canSync}
            className={GHOST_BUTTON}
          >
            {busy === "sync" ? "Syncing…" : "Pull"}
          </button>
          <button
            type="button"
            onClick={() => void syncGit("push")}
            disabled={busy !== null || !canSync}
            className={GHOST_BUTTON}
          >
            Push
          </button>
          <button
            type="button"
            onClick={() => void syncGit("both")}
            disabled={busy !== null || !canSync}
            className={GHOST_BUTTON}
          >
            Pull &amp; push
          </button>
        </div>
        {!state.enabled && (
          <p className="font-sans text-[14px] leading-relaxed text-faint">
            Turn on automatic commits above — manual commit and sync follow
            that setting.
          </p>
        )}
        {state.enabled && !hasRemote && (
          <p className="font-sans text-[14px] leading-relaxed text-faint">
            Add a remote above to enable sync. Pull is always first; a push is
            never forced over work the remote already has.
          </p>
        )}
        {notice && (
          <p
            className={`flex items-start gap-1.5 rounded px-3 py-2 font-sans text-[14px] leading-relaxed ${
              notice.tone === "ok"
                ? "bg-mint/10 text-mint"
                : "bg-danger/10 text-danger"
            }`}
          >
            {notice.tone === "ok" && (
              <IconCheck className="mt-0.5 h-3.5 w-3.5 shrink-0" />
            )}
            <span className="break-words">{notice.text}</span>
          </p>
        )}
      </div>
    </section>
  );
}
