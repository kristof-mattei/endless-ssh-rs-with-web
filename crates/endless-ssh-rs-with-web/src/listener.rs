use std::sync::Arc;
use std::time::Duration;

use color_eyre::eyre::{self, Context as _};
use jiff::Timestamp;
use tokio::net::TcpListener;
use tokio::sync::{Semaphore, TryAcquireError};
use tokio::time::sleep;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tracing::{Level, event};

use crate::SIZE_IN_BYTES;
use crate::client::{ClientContext, handle_client};
use crate::config::Config;
use crate::ffi_wrapper::set_receive_buffer_size;
use crate::task_tracker_ext::TaskTrackerExt as _;

const ACCEPT_RETRY_DELAY: Duration = Duration::from_secs(1);

#[cfg_attr(test, derive(Debug, PartialEq))]
enum AcceptErrorAction {
    /// The error is about one connection, so an immediate retry is possible.
    Retry,
    /// No free file descriptors or memory. The connection stays in the queue, so an immediate retry fails again.
    RetryAfterDelay,
    /// The listening socket is not usable, or the error is unknown.
    Stop,
}

impl From<&std::io::Error> for AcceptErrorAction {
    fn from(error: &std::io::Error) -> Self {
        match error.raw_os_error() {
            Some(
                libc::ECONNABORTED
                | libc::EINTR
                | libc::EPERM
                // accept(2): treat the pending network errors of the new socket like EAGAIN
                | libc::EHOSTDOWN
                | libc::EHOSTUNREACH
                | libc::ENETDOWN
                | libc::ENETUNREACH
                | libc::ENONET
                | libc::ENOPROTOOPT
                | libc::EOPNOTSUPP
                | libc::EPROTO
                | libc::ETIMEDOUT,
            ) => Self::Retry,
            Some(libc::EMFILE | libc::ENFILE | libc::ENOBUFS | libc::ENOMEM) => Self::RetryAfterDelay,
            _ => Self::Stop,
        }
    }
}

struct Listener {
    config: Arc<Config>,
    #[expect(clippy::struct_field_names, reason = "Clarity")]
    tcp_listener: TcpListener,
    client_task_tracker: TaskTracker,
    client_context: ClientContext,
    semaphore: Arc<Semaphore>,
}

pub(crate) async fn listen_for_new_connections(
    config: Arc<Config>,
    cancellation_token: CancellationToken,
    client_task_tracker: TaskTracker,
    client_context: ClientContext,
    semaphore: Arc<Semaphore>,
) -> Result<(), eyre::Report> {
    let listener = Listener::bind(
        Arc::clone(&config),
        client_task_tracker,
        client_context,
        semaphore,
    )
    .await
    .wrap_err_with(|| {
        format!(
            "Failed to bind the SSH listener to {}",
            config.ssh_listen_address
        )
    })?;

    event!(Level::INFO, listener = ?listener.tcp_listener, "Bound and listening!");

    // listen forever, accept new clients
    loop {
        tokio::select! {
            biased;
            () = cancellation_token.cancelled() => {
                return Ok(());
            },
            result = listener.accept() => {
                result.wrap_err("Failed to accept a new connection")?;
            },
        }
    }
}

impl Listener {
    pub(crate) async fn bind(
        config: Arc<Config>,
        client_task_tracker: TaskTracker,
        client_context: ClientContext,
        semaphore: Arc<Semaphore>,
    ) -> Result<Self, eyre::Report> {
        let listener = TcpListener::bind(config.ssh_listen_address).await?;

        Ok(Self {
            config,
            tcp_listener: listener,
            client_task_tracker,
            client_context,
            semaphore,
        })
    }

    pub(crate) async fn accept(&self) -> Result<(), eyre::Report> {
        let accept = self.tcp_listener.accept().await;

        match accept {
            Ok((socket, addr)) => {
                // Set the smallest possible receive buffer. This reduces local resource usage and slows down the remote end.
                if let Err(error) = set_receive_buffer_size(&socket, SIZE_IN_BYTES) {
                    event!(
                        Level::ERROR,
                        ?error,
                        "Failed to set the tcp stream's receive buffer",
                    );
                } else {
                    // at capacity the connection is dropped instead of queued
                    match Arc::clone(&self.semaphore).try_acquire_owned() {
                        Ok(permit) => {
                            let connected_at = Timestamp::now();

                            self.client_task_tracker.spawn_with_name(
                                &format!("client-{}", addr),
                                handle_client(
                                    socket,
                                    addr,
                                    connected_at,
                                    permit,
                                    Arc::clone(&self.config),
                                    self.client_context.clone(),
                                ),
                            );

                            let current_clients = usize::from(self.config.max_clients.get())
                                - self.semaphore.available_permits();

                            event!(
                                Level::INFO,
                                addr = ?addr,
                                current_clients,
                                max_clients = self.config.max_clients,
                                "Accepted new client",
                            );
                        },
                        Err(TryAcquireError::NoPermits) => {
                            event!(Level::WARN, ?addr, "Queue full, not accepting new client");
                        },
                        Err(error @ TryAcquireError::Closed) => {
                            return Err(eyre::Report::new(error)
                                .wrap_err("Queue gone, not accepting new client"));
                        },
                    }
                }
            },
            Err(error) => match AcceptErrorAction::from(&error) {
                AcceptErrorAction::Retry => {
                    event!(Level::INFO, ?error, "Unable to accept new connection");
                },
                AcceptErrorAction::RetryAfterDelay => {
                    event!(
                        Level::WARN,
                        ?error,
                        retry_in = %humantime::format_duration(ACCEPT_RETRY_DELAY),
                        "Unable to accept new connection"
                    );

                    sleep(ACCEPT_RETRY_DELAY).await;
                },
                AcceptErrorAction::Stop => {
                    return Err(
                        eyre::Report::new(error).wrap_err("Unable to accept new connection")
                    );
                },
            },
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::io::Error;

    use pretty_assertions::assert_eq;

    use super::AcceptErrorAction;

    fn action(errno: i32) -> AcceptErrorAction {
        AcceptErrorAction::from(&Error::from_raw_os_error(errno))
    }

    #[test]
    fn accept_error_action_is_retry_for_pending_network_errors() {
        // the TCP/IP errors that accept(2) lists for a retry
        for errno in [
            libc::ENETDOWN,
            libc::EPROTO,
            libc::ENOPROTOOPT,
            libc::EHOSTDOWN,
            libc::ENONET,
            libc::EHOSTUNREACH,
            libc::EOPNOTSUPP,
            libc::ENETUNREACH,
        ] {
            assert_eq!(AcceptErrorAction::Retry, action(errno));
        }
    }

    #[test]
    fn accept_error_action_is_retry_after_delay_for_exhausted_resources() {
        for errno in [libc::EMFILE, libc::ENFILE, libc::ENOBUFS, libc::ENOMEM] {
            assert_eq!(AcceptErrorAction::RetryAfterDelay, action(errno));
        }
    }

    #[test]
    fn accept_error_action_is_stop_for_invalid_socket() {
        for errno in [libc::EBADF, libc::EINVAL, libc::ENOTSOCK] {
            assert_eq!(AcceptErrorAction::Stop, action(errno));
        }
    }
}
