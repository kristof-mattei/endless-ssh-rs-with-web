use std::io::ErrorKind;

use tracing::{Level, event};

use crate::line::randline_from;
use crate::random::GetRandom;

pub(crate) fn sendline<T>(
    target: &mut T,
    rng: impl GetRandom,
    max_length: usize,
) -> impl Future<Output = Result<usize, ()>>
where
    T: tokio::io::AsyncWriteExt + Unpin + std::fmt::Debug,
{
    // the client task in `listener.rs` must be `Send`, and a `Send` future cannot hold `ThreadRng`, so we make the line outside the future
    write_line(target, randline_from(rng, max_length))
}

async fn write_line<T>(target: &mut T, bytes: Box<[u8]>) -> Result<usize, ()>
where
    T: tokio::io::AsyncWriteExt + Unpin + std::fmt::Debug,
{
    match target.write_all(&bytes).await {
        Ok(()) => {
            event!(
                Level::TRACE,
                ?target,
                line_bytes_sent = bytes.len(),
                "Data sent",
            );

            Ok(bytes.len())
        },
        Err(error) => {
            if matches!(
                error.kind(),
                ErrorKind::ConnectionReset | ErrorKind::TimedOut | ErrorKind::BrokenPipe
            ) {
                event!(
                    Level::INFO,
                    ?error,
                    "Failed to send data to client, client gone",
                );
            } else {
                event!(
                    Level::WARN,
                    ?target,
                    ?error,
                    "Failed to send data to client"
                );
            }

            Err(())
        },
    }
}

#[cfg(test)]
mod tests {
    use std::io::ErrorKind;

    use pretty_assertions::assert_eq;

    use crate::sender::sendline;
    use crate::test_utils::mock_rng;

    const MAX_LENGTH: usize = 100;

    #[derive(Debug)]
    struct ErrorWrite {
        error: ErrorKind,
    }

    impl tokio::io::AsyncWrite for ErrorWrite {
        fn poll_write(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            _buf: &[u8],
        ) -> std::task::Poll<Result<usize, std::io::Error>> {
            std::task::Poll::Ready(Err(std::io::Error::from(self.error)))
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), std::io::Error>> {
            unreachable!()
        }

        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), std::io::Error>> {
            unreachable!()
        }
    }

    #[tokio::test]
    async fn sendline_writes_all_bytes_in_partial_writes() {
        // a maximum of 2 bytes in each poll, so one line takes more than one poll
        const MAX_BYTES_PER_POLL: usize = 2;

        #[derive(Debug)]
        struct PartialWrite {
            received: Vec<u8>,
        }

        impl tokio::io::AsyncWrite for PartialWrite {
            fn poll_write(
                self: std::pin::Pin<&mut Self>,
                _cx: &mut std::task::Context<'_>,
                buf: &[u8],
            ) -> std::task::Poll<Result<usize, std::io::Error>> {
                let accepted = buf.len().min(MAX_BYTES_PER_POLL);

                self.get_mut().received.extend_from_slice(&buf[..accepted]);

                std::task::Poll::Ready(Ok(accepted))
            }

            fn poll_flush(
                self: std::pin::Pin<&mut Self>,
                _cx: &mut std::task::Context<'_>,
            ) -> std::task::Poll<Result<(), std::io::Error>> {
                unreachable!()
            }

            fn poll_shutdown(
                self: std::pin::Pin<&mut Self>,
                _cx: &mut std::task::Context<'_>,
            ) -> std::task::Poll<Result<(), std::io::Error>> {
                unreachable!()
            }
        }

        let mut partial_write = PartialWrite {
            received: Vec::new(),
        };

        let r = sendline(
            &mut partial_write,
            mock_rng(*b"abc", MAX_LENGTH),
            MAX_LENGTH,
        )
        .await;

        assert_eq!(Ok(5), r);
        assert_eq!(b"abc\r\n".as_slice(), partial_write.received);
    }

    #[tokio::test]
    async fn fail_not_connected() {
        let error_not_connected = ErrorWrite {
            error: ErrorKind::NotConnected,
        };

        tokio::pin!(error_not_connected);

        let r = sendline(
            &mut error_not_connected,
            mock_rng(*b"abc", MAX_LENGTH),
            MAX_LENGTH,
        )
        .await;

        assert_eq!(Err(()), r);
    }

    #[tokio::test]
    async fn error_connection_reset() {
        let error_connection_reset = ErrorWrite {
            error: ErrorKind::ConnectionReset,
        };

        tokio::pin!(error_connection_reset);

        let r = sendline(
            &mut error_connection_reset,
            mock_rng(*b"abc", MAX_LENGTH),
            MAX_LENGTH,
        )
        .await;

        assert_eq!(Err(()), r);
    }
}
