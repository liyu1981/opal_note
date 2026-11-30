mod agent;
mod assets;
mod auth;
mod backgrounds;
mod build_info;
mod config;
mod error;
mod migrations;
mod plugins;
mod routes;
mod session;
mod settings;
mod state;
mod store;
mod system_db;
mod update;

use std::sync::Arc;

use std::net::SocketAddr;
use std::time::Duration;

use axum_server::tls_rustls::RustlsConfig;
use axum_server::Handle;
use clap::Parser;
use tracing_subscriber::EnvFilter;

use crate::backgrounds::BackgroundRegistry;
use crate::config::{Cli, Command};
use crate::plugins::PluginRegistry;
use crate::session::SessionStore;
use crate::settings::SettingsStore;
use crate::state::{AppState, AppStateInit};
use crate::store::Store;
use crate::store::git::GitStore;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    init_tracing();
    let cli = Cli::parse();

    let serve = match cli.command {
        Command::Serve(args) => args,
        Command::Update(args) => {
            let args = args.resolve(cli.config.as_deref())?;
            let channel = update::UpdateChannel::parse(&args.update_channel)?;
            update::run_update(&args.update_dir, &args.update_repo, channel)?;
            return Ok(());
        }
        Command::Config(args) => {
            config::run_config(args, cli.config.as_deref())?;
            return Ok(());
        }
        Command::InstallService(args) => {
            config::run_install_service(args, cli.config.as_deref())?;
            return Ok(());
        }
    };

    let args = serve.resolve(cli.config.as_deref())?;

    if !args.no_self_update && !cfg!(debug_assertions) {
        match update::apply_pending(&args.update_dir) {
            Ok(Some(update)) => {
                tracing::info!(
                    version = %update.version,
                    commit = %update.commit,
                    commit_time = update.commit_time,
                    "self-update applied; re-executing the new binary"
                );
                // The candidate is on disk; swap this process for it so the
                // update lands on this start rather than the next restart.
                update::restart_in_place(&update.executable);
            }
            Ok(None) => {}
            Err(err) => tracing::warn!(error = %err, "self-update check failed"),
        }
    }

    let store = Arc::new(Store::open(&args.data_dir, args.query_timeout_secs)?);
    store.ping()?;
    let system = Arc::new(crate::system_db::SystemDb::open(&args.data_dir)?);
    let git = Arc::new(GitStore::new(args.data_dir.clone(), system.clone()));
    match crate::system_db::import_legacy_settings(&args.data_dir, &system) {
        Ok(true) => tracing::info!("imported settings.json into opalnote.db"),
        Ok(false) => {}
        Err(err) => tracing::warn!(error = %err, "importing legacy settings failed"),
    }
    tracing::debug!(path = %system.path().display(), "server database ready");
    let settings = Arc::new(SettingsStore::new(system.clone())?);
    tracing::debug!(path = %settings.path().display(), "settings ready");
    let plugins = Arc::new(PluginRegistry::new(&args.data_dir)?);
    tracing::debug!(path = %plugins.directory().display(), "plugins ready");
    let backgrounds = Arc::new(BackgroundRegistry::new(&args.data_dir)?);
    tracing::debug!(path = %backgrounds.directory().display(), "backgrounds ready");
    let sessions = Arc::new(SessionStore::new(crate::session::SESSION_TTL));

    let token = args.token();
    if token.is_none() {
        tracing::warn!(
            "no OPALNOTE_TOKEN configured: the API is open to anyone who can reach the port"
        );
    }

    // A stale static library would decode the wrong AST shape; fail at startup
    // rather than mis-index notes.
    crate::store::lutez::check();

    tracing::debug!(data_dir = %store.data_dir().display(), "store ready");
    let state = AppState::new(AppStateInit {
        store,
        settings,
        plugins,
        backgrounds,
        sessions,
        system,
        git,
        token,
        secure_cookies: !args.no_tls,
        query_timeout_secs: args.query_timeout_secs,
        plugin_timeout_secs: args.plugin_timeout_secs,
        csp_hosts: args.csp_hosts.clone(),
    });
    spawn_trash_purger(state.clone());
    spawn_commit_loop(state.clone());
    let app = routes::router(state, args.dev_cors);

    let address: SocketAddr = args
        .bind
        .parse()
        .map_err(|err| anyhow::anyhow!("invalid bind address {}: {err}", args.bind))?;
    let scheme = if args.no_tls { "http" } else { "https" };
    tracing::info!(
        address = %address,
        scheme = scheme,
        data_dir = %args.data_dir.display(),
        auth = args.token().is_some(),
        "opalnote listening"
    );

    let handle = Handle::new();
    let shutdown_handle = handle.clone();
    tokio::spawn(async move {
        shutdown_signal().await;
        shutdown_handle.graceful_shutdown(Some(Duration::from_secs(10)));
    });

    if args.no_tls {
        axum_server::bind(address)
            .handle(handle)
            .serve(app.into_make_service())
            .await?;
    } else {
        let tls = RustlsConfig::from_pem_file(&args.tls_cert, &args.tls_key)
            .await
            .map_err(|err| {
                anyhow::anyhow!(
                    "loading TLS certificate {} / key {}: {err}; run `pnpm certs` to generate local certificates, or pass --no-tls",
                    args.tls_cert.display(),
                    args.tls_key.display()
                )
            })?;
        axum_server::bind_rustls(address, tls)
            .handle(handle)
            .serve(app.into_make_service())
            .await?;
    }
    tracing::info!("opalnote stopped");
    Ok(())
}

/// Permanently remove expired trash entries even when nobody opens the bin.
/// The first tick runs immediately, so startup also applies the current
/// retention setting.
fn spawn_trash_purger(state: AppState) {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(Duration::from_secs(3_600));
        loop {
            ticker.tick().await;
            let settings = state.settings.clone();
            let store = state.store.clone();
            let outcome = tokio::task::spawn_blocking(move || {
                let days = settings.trash_retention_days();
                store.purge_expired_trash(days)
            })
            .await;
            match outcome {
                Ok(Ok(0)) => {}
                Ok(Ok(removed)) => {
                    tracing::info!(removed, "permanently deleted expired trash entries");
                }
                Ok(Err(err)) => tracing::warn!(error = %err, "trash purge failed"),
                Err(err) => tracing::warn!(error = %err, "trash purge task failed"),
            }
        }
    });
}

/// Periodically commit changes in notebooks that have git enabled.
///
/// The pass runs every minute. Per-notebook, a commit is only made when the
/// configured interval has elapsed since the last commit and there are
/// changes to commit. Failures are logged but never crash the loop.
fn spawn_commit_loop(state: AppState) {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(Duration::from_secs(60));
        loop {
            ticker.tick().await;
            let git = state.git.clone();
            let outcome = tokio::task::spawn_blocking(move || {
                let Ok(enabled) = git.enabled_notebooks() else {
                    return;
                };
                for state in enabled {
                    // Honor the per-notebook interval.
                    let since = now_secs() - state.last_commit_at;
                    if since < state.interval_minutes as f64 * 60.0 {
                        continue;
                    }
                    // A commit requires a configured user name and email.
                    if state.git_user_name.trim().is_empty()
                        || state.git_user_email.trim().is_empty()
                    {
                        continue;
                    }
                    let notebook = state.notebook.clone();
                    if let Err(err) = git.init(&notebook) {
                        tracing::warn!(notebook, error = %err, "git init failed");
                        continue;
                    }
                    let message = format!(
                        "OpalNote auto-checkpoint {}",
                        chrono::Utc::now().to_rfc3339()
                    );
                    match git.commit(
                        &notebook,
                        &state.git_user_name,
                        &state.git_user_email,
                        &message,
                    ) {
                        Ok(Some(sha)) => {
                            let mut next = state.clone();
                            next.last_commit_at = now_secs();
                            next.last_commit_sha = sha.clone();
                            next.updated_at = now_secs();
                            if let Err(err) = git.save_state(&notebook, &next) {
                                tracing::warn!(notebook, error = %err, "failed to record git state");
                            }
                            tracing::info!(notebook, sha = %sha, "git auto-commit");
                        }
                        Ok(None) => {} // no changes
                        Err(err) => {
                            tracing::warn!(notebook, error = %err, "git commit failed");
                        }
                    }
                }
            })
            .await;
            if let Err(err) = outcome {
                tracing::warn!(error = %err, "git commit loop task failed");
            }
        }
    });
}

fn now_secs() -> f64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs_f64())
        .unwrap_or_default()
}

fn init_tracing() {
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("opalnote=info,tower_http=warn"));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .init();
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(err) => tracing::error!(error = %err, "failed to install SIGTERM handler"),
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
    tracing::info!("shutdown signal received");
}
