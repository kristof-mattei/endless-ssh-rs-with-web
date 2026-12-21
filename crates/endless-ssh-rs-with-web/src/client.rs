use std::net::SocketAddr;
use std::os::fd::{AsRawFd, FromRawFd as _, OwnedFd};
use std::sync::Arc;
use std::time::Duration;

use dashmap::DashMap;
use jiff::SignedDuration;
use tokio::io::Interest;
use tokio::io::unix::{AsyncFd, AsyncFdReadyGuard};
use tokio::net::TcpStream;
use tokio::sync::mpsc::Sender;
use tokio::sync::{OwnedSemaphorePermit, broadcast};
use tokio::time::{Instant, sleep};
use tokio_util::sync::CancellationToken;
use tracing::{Level, event};

use crate::config::Config;
use crate::events::{
    ActiveConnectionInfo, ClosedConnection, ConnectionEvent, ConnectionFrame,
    broadcast_connection_event,
};
use crate::geoip::GeoIpReader;
use crate::sender;
use crate::utils::serde::Timestamp;

const INTERESTED_EVENTS: u32 = (libc::EPOLLRDHUP | libc::EPOLLERR | libc::EPOLLHUP).cast_unsigned();

#[derive(Clone)]
pub(crate) struct ClientContext {
    pub cancellation_token: CancellationToken,
    pub geo_ip_reader: Arc<GeoIpReader>,
    pub active_connections: Arc<DashMap<SocketAddr, ActiveConnectionInfo>>,
    pub ws_broadcast_tx: broadcast::Sender<ConnectionFrame>,
    pub closed_connections_tx: Sender<ClosedConnection>,
}

/// Creates an epoll fd that monitors `socket_fd` for `EPOLLRDHUP | EPOLLERR | EPOLLHUP`, but NOT `EPOLLIN`, and registers it with the tokio reactor.
/// This allows us to detect the client closing the connection or shutting down its writing half, without reading what it sends.
fn make_disconnect_epoll(socket_fd: i32) -> Result<AsyncFd<OwnedFd>, std::io::Error> {
    // SAFETY: `epoll_create1(2)` has no preconditions
    let epfd = unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) };

    if epfd < 0 {
        return Err(std::io::Error::last_os_error());
    }

    // SAFETY: epfd is a valid fd we now own; wrap it immediately so it is closed on any subsequent error path
    let owned_epfd = unsafe { OwnedFd::from_raw_fd(epfd) };

    let mut ev = libc::epoll_event {
        events: INTERESTED_EVENTS,
        u64: 0,
    };

    // SAFETY: owned_epfd holds a valid epoll fd; socket_fd is a valid fd owned by the caller; ev is fully initialized
    let ret = unsafe {
        libc::epoll_ctl(
            owned_epfd.as_raw_fd(),
            libc::EPOLL_CTL_ADD,
            socket_fd,
            &raw mut ev,
        )
    };

    if ret != 0 {
        return Err(std::io::Error::last_os_error());
    }

    // SAFETY: `OwnedFd` keeps the epoll fd open and returns it from `as_raw_fd` until dropped
    let async_epfd = unsafe { AsyncFd::register_with_interest(owned_epfd, Interest::READABLE) }?;

    Ok(async_epfd)
}

async fn await_async_epfd<T>(async_fd: Option<&'_ AsyncFd<T>>) -> AsyncFdReadyGuard<'_, T>
where
    T: AsRawFd,
{
    let Some(fd) = async_fd else {
        return std::future::pending().await;
    };

    match fd.readable().await {
        Ok(guard) => std::future::ready(guard).await,
        Err(error) => {
            event!(Level::TRACE, ?error, "epoll readable failed");

            std::future::pending().await
        },
    }
}

async fn listen_forever(
    mut stream: TcpStream,
    addr: SocketAddr,
    connected_at: jiff::Timestamp,
    config: &Config,
    context: &ClientContext,
) -> (Duration, usize) {
    // use monotonic time to measure elapsed time of how long client is connected
    let connected_instant = Instant::now();
    let mut send_next = connected_instant + config.delay;
    let mut time_spent = Duration::ZERO;
    let mut bytes_sent = 0_usize;

    // register the stream for disconnect events only, failures are non-fatal and disable disconnect detection for this client (i.e. falls back to send-based detection)
    let async_epfd = make_disconnect_epoll(stream.as_raw_fd())
        .inspect_err(|error| {
            event!(Level::WARN, %addr, ?error, "epoll setup failed, disconnect detection disabled");
        })
        .ok();

    loop {
        let wait_started_at = Instant::now();

        if wait_started_at < send_next {
            let until_ready = send_next.duration_since(wait_started_at);

            event!(Level::TRACE, %addr, ?until_ready, "Scheduled client");

            let guard = tokio::select! {
                biased;
                () = context.cancellation_token.cancelled() => {
                    return (time_spent, bytes_sent);
                },
                guard = await_async_epfd(async_epfd.as_ref()) => {
                    Some(guard)
                },
                () = sleep(until_ready) => {
                    None
                }
            };

            if let Some(mut guard) = guard {
                let mut ev = libc::epoll_event { events: 0, u64: 0 };

                // SAFETY: async_epfd holds a valid epoll fd, ev is a valid output buffer
                let n = unsafe {
                    // only one event
                    const EVENTS: i32 = 1;

                    // don't block, the fd is ready based on this future firing
                    const TIMEOUT: i32 = 0;

                    libc::epoll_wait(guard.get_ref().as_raw_fd(), &raw mut ev, EVENTS, TIMEOUT)
                };

                guard.clear_ready();

                if n < 0 {
                    let error = std::io::Error::last_os_error();

                    if error.raw_os_error() == Some(libc::EINTR) {
                        event!(Level::TRACE, %addr, "epoll_wait interrupted (EINTR), retrying");
                    } else {
                        event!(Level::WARN, %addr, ?error, "epoll_wait failed, retrying");
                    }

                    continue;
                }

                if n > 0 && ev.events & INTERESTED_EVENTS != 0 {
                    let partial = wait_started_at.elapsed();

                    time_spent += partial;

                    event!(Level::TRACE, %addr, %connected_at, ?time_spent, bytes_sent, send_next = %(connected_at + time_spent + config.delay), "Client gone");

                    return (time_spent, bytes_sent);
                }

                // n == 0 (no events yet) or n > 0 with no matching flags means a spurious wakeup, so retry
                continue;
            }
        }

        event!(Level::DEBUG, %addr, "Processing client");

        let send_result = tokio::select! {
            biased;
            () = context.cancellation_token.cancelled() => {
                return (time_spent, bytes_sent);
            },
            result = sender::sendline(&mut stream, config.max_line_length.get().into()) => {
                result
            },
        };

        if let Ok(sent) = send_result {
            time_spent += config.delay;
            bytes_sent += sent;

            if let Some(mut info) = context.active_connections.get_mut(&addr) {
                info.bytes_sent = bytes_sent;
            }

            broadcast_connection_event(
                &context.ws_broadcast_tx,
                ConnectionEvent::BytesSent {
                    ip: addr.ip(),
                    port: addr.port(),
                    bytes_sent,
                },
            );

            send_next = Instant::now() + config.delay;
        } else {
            // Send failed, ergo client is gone. If epoll was active it would have fired during the wait had the client disconnected then, so we can credit the full delay. Without epoll we have no proof the client was alive through the wait, so we don't count it.
            if async_epfd.is_some() {
                time_spent += config.delay;
            }

            event!(Level::TRACE, %addr, ?time_spent, bytes_sent, "Client gone");

            return (time_spent, bytes_sent);
        }
    }
}

pub(crate) async fn handle_client(
    stream: TcpStream,
    addr: SocketAddr,
    connected_at: jiff::Timestamp,
    permit: OwnedSemaphorePermit,
    config: Arc<Config>,
    context: ClientContext,
) {
    register_active_connection(addr, connected_at, &context);

    let (time_spent, bytes_sent) =
        listen_forever(stream, addr, connected_at, &config, &context).await;

    event!(
        Level::INFO,
        %addr,
        ?time_spent,
        bytes_sent,
        "Dropping client...",
    );

    let disconnected_at = jiff::Timestamp::now();

    let available_slots = permit.semaphore().available_permits();

    drop(permit);

    event!(Level::INFO, available_slots = available_slots + 1);

    // the entry can already belong to a reconnect from the same address
    context
        .active_connections
        .remove_if(&addr, |_, info| info.connected_at.0 == connected_at);

    let closed_connection = ClosedConnection {
        addr,
        connected_at,
        disconnected_at,
        time_spent: SignedDuration::try_from(time_spent).unwrap_or(SignedDuration::MAX),
        bytes_sent,
    };

    if let Err(error) = context.closed_connections_tx.try_send(closed_connection) {
        event!(
            Level::ERROR,
            ?error,
            %addr,
            "Failed to queue the closed connection, dropping its record"
        );
    }
}

fn register_active_connection(
    addr: SocketAddr,
    connected_at: jiff::Timestamp,
    context: &ClientContext,
) {
    let mut geo = context.geo_ip_reader.lookup(addr.ip());

    let info = ActiveConnectionInfo {
        ip: addr.ip(),
        port: addr.port(),
        connected_at: Timestamp(connected_at),
        bytes_sent: 0,
        coordinates: geo.as_ref().and_then(|g| g.coordinates),
        country: geo.as_ref().and_then(|g| g.country.clone()),
        city: geo.as_ref().and_then(|g| g.city.clone()),
    };

    let country = geo.as_mut().and_then(|geo| geo.country.take());
    let city = geo.as_mut().and_then(|geo| geo.city.take());

    let connection_event = ConnectionEvent::Connected {
        ip: info.ip,
        port: info.port,
        connected_at: info.connected_at,
        country,
        city,
        coordinates: info.coordinates,
    };

    context.active_connections.insert(addr, info);

    broadcast_connection_event(&context.ws_broadcast_tx, connection_event);
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;
    use std::net::Shutdown;
    use std::os::fd::AsRawFd as _;
    use std::os::unix::net::UnixStream;
    use std::time::Duration;

    use tokio::time::timeout;

    use super::make_disconnect_epoll;

    #[cfg_attr(not(miri), tokio::test)]
    #[cfg_attr(miri, expect(unused, reason = "This test doesn't work with Miri"))]
    async fn make_disconnect_epoll_ignores_received_data() {
        let (local, mut peer) = UnixStream::pair().unwrap();

        let async_epfd = make_disconnect_epoll(local.as_raw_fd()).unwrap();

        peer.write_all(b"SSH-2.0-client\r\n").unwrap();

        timeout(Duration::from_millis(100), async_epfd.readable())
            .await
            .expect_err("received data made the disconnect epoll fd readable");
    }

    #[cfg_attr(not(miri), tokio::test)]
    #[cfg_attr(miri, expect(unused, reason = "This test doesn't work with Miri"))]
    async fn make_disconnect_epoll_wakes_on_peer_close() {
        let (local, peer) = UnixStream::pair().unwrap();

        let async_epfd = make_disconnect_epoll(local.as_raw_fd()).unwrap();

        drop(peer);

        let _guard = timeout(Duration::from_secs(5), async_epfd.readable())
            .await
            .expect("peer close did not make the disconnect epoll fd readable")
            .unwrap();
    }

    #[cfg_attr(not(miri), tokio::test)]
    #[cfg_attr(miri, expect(unused, reason = "This test doesn't work with Miri"))]
    async fn make_disconnect_epoll_wakes_on_peer_write_shutdown() {
        let (local, peer) = UnixStream::pair().unwrap();

        let async_epfd = make_disconnect_epoll(local.as_raw_fd()).unwrap();

        peer.shutdown(Shutdown::Write).unwrap();

        let _guard = timeout(Duration::from_secs(5), async_epfd.readable())
            .await
            .expect("peer write shutdown did not make the disconnect epoll fd readable")
            .unwrap();
    }
}
