//! Rendition — open source enterprise media CDN
//!
//! Entry point: initialises logging, loads configuration from `RENDITION_*`
//! environment variables, and starts the Axum HTTP server.  Application
//! logic lives in the `rendition` library crate.

use rendition::config::AppConfig;
use std::{future::IntoFuture, process::ExitCode};
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

#[tokio::main]
async fn main() -> ExitCode {
    // Keep correlation fields on warnings and errors when INFO access events are
    // filtered out. This internal target contains only the request span.
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| "rendition=debug,tower_http=debug".into())
        .add_directive(
            "rendition::request_context=info"
                .parse()
                .expect("static trace directive"),
        );
    tracing_subscriber::registry()
        .with(filter)
        .with(
            tracing_subscriber::fmt::layer()
                .json()
                .with_current_span(false)
                .with_writer(std::io::stdout),
        )
        .init();

    // Fail-fast configuration load. Any error must prevent the process from
    // binding its listeners — there is no graceful degradation for
    // misconfiguration (FR-02).
    let config = match AppConfig::load() {
        Ok(c) => c,
        Err(err) => {
            tracing::error!("configuration error: {err}");
            return ExitCode::from(1);
        }
    };

    tracing::info!(storage = ?config.storage_backend, "configuration loaded");

    let (cdn, admin) = match rendition::build_routers(&config).await {
        Ok(app) => app,
        Err(err) => {
            tracing::error!("failed to build application: {err}");
            return ExitCode::from(1);
        }
    };

    let result: std::io::Result<()> = async {
        let public = tokio::net::TcpListener::bind(config.bind_addr).await?;
        if let Some(admin) = admin {
            let internal = tokio::net::TcpListener::bind(config.admin_bind_addr).await?;
            tracing::info!(cdn = %public.local_addr()?, admin = %internal.local_addr()?, "Rendition listeners ready");
            tokio::try_join!(axum::serve(public, cdn).into_future(), axum::serve(internal, admin).into_future())?;
        } else {
            tracing::info!(cdn = %public.local_addr()?, "Rendition CDN ready");
            axum::serve(public, cdn).await?;
        }
        Ok(())
    }.await;
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            tracing::error!(%err, "listener error");
            ExitCode::FAILURE
        }
    }
}
