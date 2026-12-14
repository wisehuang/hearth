use anyhow::{Context, Result};
use std::sync::Arc;
use std::time::Duration;

use hearth::AppState;
use hearth::config::Config;
use tokio::net::TcpListener;
use tokio::signal::unix::{SignalKind, signal};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> Result<()> {
    // Local development only; on Railway the file is absent. A malformed .env
    // must fail loudly rather than silently boot into pairing mode.
    if let Err(e) = dotenvy::dotenv()
        && !e.not_found()
    {
        return Err(e).context("load .env");
    }

    tracing_subscriber::fmt()
        .json()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let config = Config::from_env()?;
    tracing::info!(
        port = config.port,
        tz = config.tz.iana_name(),
        pairing_mode = config.allowed_group_id.is_none(),
        ai_enabled = config.openai_api_key.is_some(),
        ai_model = %config.openai_model,
        ai_effort = %config.openai_reasoning_effort,
        memory_enabled = config.mem0_api_key.is_some(),
        "starting hearth"
    );
    if config.openai_api_key.is_none() {
        // Every request is understood by the AI; only 完成 buttons still work.
        tracing::warn!("OPENAI_API_KEY is not set: the bot cannot act on any message");
    }

    let db = hearth::db::connect(&config.database_url).await?;
    hearth::domain::identity::apply_overrides(&db, &config.account_overrides).await?;

    // Railway routes to 0.0.0.0:$PORT.
    let listener = TcpListener::bind(("0.0.0.0", config.port))
        .await
        .with_context(|| format!("bind 0.0.0.0:{}", config.port))?;
    let state = Arc::new(AppState {
        channel_secret: config.channel_secret,
        allowed_group_id: config.allowed_group_id,
        db,
        line: hearth::line::client::LineClient::new(config.channel_access_token),
        ai: config.openai_api_key.map(|key| {
            hearth::ai::AiClient::new(key, config.openai_model.clone())
                .with_effort(config.openai_reasoning_effort.clone())
        }),
        memory: config
            .mem0_api_key
            .map(|key| hearth::memory::MemoryClient::new(key, config.mem0_base_url)),
        tz: config.tz,
        tasks: TaskTracker::new(),
    });
    // Tracked like webhook work, so shutdown lets a tick in progress finish.
    let stop_scheduler = CancellationToken::new();
    state.tasks.spawn(hearth::scheduler::run(
        state.clone(),
        stop_scheduler.clone(),
    ));

    axum::serve(listener, hearth::app(state.clone()))
        .with_graceful_shutdown(shutdown_signal())
        .await?;

    // Events already acknowledged with 200 won't be redelivered: finish them.
    // Bounded so a stuck task can't hang the deploy.
    stop_scheduler.cancel();
    state.tasks.close();
    if tokio::time::timeout(Duration::from_secs(10), state.tasks.wait())
        .await
        .is_err()
    {
        tracing::warn!(
            pending = state.tasks.len(),
            "shutdown: abandoning unfinished event tasks"
        );
    }
    tracing::info!("shut down");
    Ok(())
}

/// Railway stops containers with SIGTERM; Ctrl-C covers local runs.
async fn shutdown_signal() {
    let mut term = signal(SignalKind::terminate()).expect("install SIGTERM handler");
    tokio::select! {
        _ = term.recv() => {}
        _ = tokio::signal::ctrl_c() => {}
    }
}
