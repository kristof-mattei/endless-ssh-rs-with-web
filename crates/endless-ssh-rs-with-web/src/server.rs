use std::net::SocketAddr;

use axum::Router;
use color_eyre::eyre::{self, Context as _};
use tokio_util::sync::CancellationToken;
use tracing::{Level, event};

/// Set up server on socket, with a router, and a cancellation token for graceful shutdown.
///
/// # Errors
/// * The socket cannot bind to `bind_to`
/// * Server failure
pub(crate) async fn setup_server(
    bind_to: SocketAddr,
    router: Router,
    cancellation_token: CancellationToken,
) -> Result<(), eyre::Report> {
    event!(Level::INFO, ?bind_to, "Trying to bind");

    let listener = tokio::net::TcpListener::bind(bind_to)
        .await
        .wrap_err_with(|| format!("Failed to bind the webserver to {}", bind_to))?;

    event!(Level::INFO, ?bind_to, "Webserver bound successfully");

    axum::serve(listener, router)
        .with_graceful_shutdown(cancellation_token.cancelled_owned())
        .await
        .map_err(Into::into)
}
