use keepsake_server::{
    config::Config,
    db, health, http, lifecycle, notifications, router_with_mcp,
    telemetry::{Requests, Telemetry},
};
use std::{sync::Arc, time::Duration};
use tokio_util::sync::CancellationToken;
use tracing_subscriber::EnvFilter;

fn main() -> anyhow::Result<()> {
    if std::env::args().nth(1).as_deref() == Some(health::FLAG) {
        return health::probe();
    }
    tracing_subscriber::fmt()
        .with_ansi(false)
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();
    let config = Config::from_env()?;
    let telemetry = Telemetry::from_env()?;
    let requests = telemetry.as_ref().map(Telemetry::requests);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let result = runtime.block_on(lifecycle::run(config.shutdown_grace, |shutdown| {
        serve(config, shutdown, requests)
    }));
    // A filesystem operation on Tokio's blocking pool must not make a forced stop unbounded.
    runtime.shutdown_timeout(Duration::from_secs(1));
    if let Some(telemetry) = telemetry {
        telemetry.shutdown();
    }
    result
}

async fn serve(
    config: Config,
    shutdown: CancellationToken,
    requests: Option<Requests>,
) -> anyhow::Result<()> {
    tracing::info!("starting keepsake");
    let pool = db::connect(&config.database_url).await?;
    // Work left in tmp/ by a previous run is incomplete by definition.
    let tidied = keepsake_core::media::housekeeping(&pool).await?;
    tracing::info!(
        tmp_removed = tidied.tmp_removed,
        orphans_removed = tidied.orphans_removed,
        "media directory tidied"
    );
    let result = async {
        if shutdown.is_cancelled() {
            return Ok(());
        }
        let listener = tokio::net::TcpListener::bind(config.bind_addr).await?;
        tracing::info!(address = %listener.local_addr()?, "keepsake is listening");
        let notifier = Arc::new(notifications::Notifier::new(pool.clone(), config.push)?);
        // A child token also stops reminders if serving fails before a shutdown signal.
        let reminders_stop = shutdown.child_token();
        let reminders = tokio::spawn(notifications::run(notifier.clone(), reminders_stop.clone()));
        let app = router_with_mcp(
            pool.clone(),
            &config.web_dir,
            config.limits,
            notifier,
            config.mcp,
        );
        let app = match requests {
            Some(requests) => app.layer(axum::Extension(requests)),
            None => app,
        };
        let served = http::serve(listener, app, config.http, shutdown).await;
        reminders_stop.cancel();
        if let Err(error) = reminders.await {
            tracing::warn!(%error, "reminder task failed");
        }
        served
    }
    .await;
    pool.close().await;
    tracing::info!("database pool closed");
    result
}
