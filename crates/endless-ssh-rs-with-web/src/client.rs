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
use crate::line::randline_from;
use crate::utils::serde::Timestamp;
use crate::{random, sender};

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

/// Resolves when the disconnect epoll fd has an `EPOLLRDHUP`, `EPOLLERR` or `EPOLLHUP` event. Without a disconnect epoll fd, the future does not resolve.
async fn disconnected(async_epfd: Option<&AsyncFd<OwnedFd>>, addr: SocketAddr) {
    loop {
        let mut guard = await_async_epfd(async_epfd).await;

        let mut ev = libc::epoll_event { events: 0, u64: 0 };

        // SAFETY: async_epfd holds a valid epoll fd, ev is a valid output buffer
        let n = unsafe {
            // only one event
            const EVENTS: i32 = 1;

            // do not block, the fd is ready because `await_async_epfd` resolved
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
            return;
        }

        // n == 0 (no events yet) or n > 0 with no matching flags means a spurious wakeup, so retry
    }
}

async fn listen_forever(
    mut stream: TcpStream,
    addr: SocketAddr,
    config: &Config,
    context: &ClientContext,
) -> (Duration, usize) {
    // use monotonic time to measure elapsed time of how long client is connected
    let connected_instant = Instant::now();
    let mut send_next = connected_instant + config.delay;
    let mut last_sent_at = connected_instant;
    let mut bytes_sent = 0_usize;

    // register the stream for disconnect events only, failures are non-fatal and disable disconnect detection for this client (i.e. falls back to send-based detection)
    let async_epfd = make_disconnect_epoll(stream.as_raw_fd())
        .inspect_err(|error| {
            event!(Level::WARN, %addr, ?error, "epoll setup failed, disconnect detection disabled");
        })
        .ok();

    let ended_at = loop {
        let now = Instant::now();

        if now < send_next {
            let until_ready = send_next.duration_since(now);

            event!(Level::TRACE, %addr, ?until_ready, "Scheduled client");

            tokio::select! {
                biased;
                () = context.cancellation_token.cancelled() => {
                    break Instant::now();
                },
                () = disconnected(async_epfd.as_ref(), addr) => {
                    event!(Level::TRACE, %addr, bytes_sent, "Client gone");

                    break Instant::now();
                },
                () = sleep(until_ready) => {},
            }
        }

        event!(Level::DEBUG, %addr, "Processing client");

        let line = randline_from(random::thread_rng(), config.max_line_length.get().into());
        let mut unsent = &*line;

        let send_result = tokio::select! {
            biased;
            () = context.cancellation_token.cancelled() => None,
            result = sender::sendline(&mut stream, &mut unsent) => Some(result),
            () = disconnected(async_epfd.as_ref(), addr) => Some(Err(())),
        };

        // a blocked or failed send can write a part of the line
        bytes_sent += line.len() - unsent.len();

        match send_result {
            Some(Ok(())) => {},
            Some(Err(())) => {
                event!(Level::TRACE, %addr, bytes_sent, "Client gone");

                break Instant::now();
            },
            None => break Instant::now(),
        }

        last_sent_at = Instant::now();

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

        send_next = last_sent_at + config.delay;
    };

    // without the disconnect epoll, only a send failure detects a disconnect, so the time stops at the last send without an error
    let open_until = if async_epfd.is_some() {
        ended_at
    } else {
        last_sent_at
    };

    (open_until.duration_since(connected_instant), bytes_sent)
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

    let (time_spent, bytes_sent) = listen_forever(stream, addr, &config, &context).await;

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
    use std::net::{Ipv4Addr, Shutdown, SocketAddr};
    use std::num::NonZeroU8;
    use std::os::fd::AsRawFd as _;
    use std::os::unix::net::UnixStream;
    use std::sync::Arc;
    use std::time::Duration;

    use dashmap::DashMap;
    use pretty_assertions::assert_eq;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::{TcpSocket, TcpStream};
    use tokio::sync::broadcast::error::RecvError;
    use tokio::sync::{broadcast, mpsc};
    use tokio::task::JoinHandle;
    use tokio::time::{Instant, timeout};
    use tokio_util::sync::CancellationToken;

    use super::{ClientContext, listen_forever, make_disconnect_epoll};
    use crate::config::Config;
    use crate::geoip::GeoIpReader;

    /// Spawns `listen_forever` with a peer that does not read, and returns after 200 ms without a send.
    /// Also returns the peer, and the time of the first send.
    async fn spawn_blocked_listen_forever() -> (TcpStream, JoinHandle<(Duration, usize)>, Instant) {
        // the kernel increases the buffer size 1 to its minimum, so the send queue is full after a small number of lines
        let peer_socket = TcpSocket::new_v4().unwrap();
        peer_socket.set_recv_buffer_size(1).unwrap();
        peer_socket
            .bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .unwrap();
        let peer_listener = peer_socket.listen(1).unwrap();

        let socket = TcpSocket::new_v4().unwrap();
        socket.set_send_buffer_size(1).unwrap();
        let stream = socket
            .connect(peer_listener.local_addr().unwrap())
            .await
            .unwrap();
        let (peer, _) = peer_listener.accept().await.unwrap();
        let addr = stream.peer_addr().unwrap();

        let config = Config {
            delay: Duration::from_millis(1),
            max_line_length: NonZeroU8::MAX,
            ..Config::new()
        };

        let (ws_broadcast_tx, mut ws_broadcast_rx) = broadcast::channel(16);
        let (closed_connections_tx, _closed_connections_rx) = mpsc::channel(1);

        let context = ClientContext {
            cancellation_token: CancellationToken::new(),
            geo_ip_reader: Arc::new(GeoIpReader::empty()),
            active_connections: Arc::new(DashMap::new()),
            ws_broadcast_tx,
            closed_connections_tx,
        };

        let listen_forever =
            tokio::spawn(async move { listen_forever(stream, addr, &config, &context).await });

        ws_broadcast_rx.recv().await.unwrap();

        let first_sent_at = Instant::now();

        // with a delay of 1 ms, 200 ms without a send means that the send is blocked
        while let Ok(Ok(_) | Err(RecvError::Lagged(_))) =
            timeout(Duration::from_millis(200), ws_broadcast_rx.recv()).await
        {}

        (peer, listen_forever, first_sent_at)
    }

    #[cfg_attr(not(miri), tokio::test)]
    #[cfg_attr(miri, expect(unused, reason = "This test doesn't work with Miri"))]
    async fn listen_forever_counts_blocked_send_until_peer_reset() {
        let (peer, listen_forever, first_sent_at) = spawn_blocked_listen_forever().await;

        peer.set_zero_linger().unwrap();

        let reset_at = Instant::now();

        drop(peer);

        let (time_spent, _) = timeout(Duration::from_secs(5), listen_forever)
            .await
            .expect("peer reset did not end listen_forever")
            .unwrap();

        let minimum = reset_at.duration_since(first_sent_at);

        assert!(
            time_spent >= minimum,
            "time_spent {:?} is less than {:?}",
            time_spent,
            minimum
        );
    }

    #[cfg_attr(not(miri), tokio::test)]
    #[cfg_attr(miri, expect(unused, reason = "This test doesn't work with Miri"))]
    async fn listen_forever_ends_blocked_send_on_peer_write_shutdown() {
        let (mut peer, listen_forever, first_sent_at) = spawn_blocked_listen_forever().await;

        let shutdown_at = Instant::now();

        peer.shutdown().await.unwrap();

        let (time_spent, _) = timeout(Duration::from_secs(5), listen_forever)
            .await
            .expect("peer write shutdown did not end listen_forever")
            .unwrap();

        let minimum = shutdown_at.duration_since(first_sent_at);

        assert!(
            time_spent >= minimum,
            "time_spent {:?} is less than {:?}",
            time_spent,
            minimum
        );
    }

    #[cfg_attr(not(miri), tokio::test)]
    #[cfg_attr(miri, expect(unused, reason = "This test doesn't work with Miri"))]
    async fn listen_forever_counts_accepted_bytes_of_blocked_send() {
        let (mut peer, listen_forever, _) = spawn_blocked_listen_forever().await;

        peer.shutdown().await.unwrap();

        let (_, bytes_sent) = timeout(Duration::from_secs(5), listen_forever)
            .await
            .expect("peer write shutdown did not end listen_forever")
            .unwrap();

        let mut received = Vec::new();

        peer.read_to_end(&mut received).await.unwrap();

        assert_eq!(received.len(), bytes_sent);
    }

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
