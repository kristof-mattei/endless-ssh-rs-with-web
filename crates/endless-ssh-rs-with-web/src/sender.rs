use std::io::ErrorKind;

use tracing::{Level, event};

/// Advances `line` past the bytes that `target` accepts, also when the send fails or the future is dropped.
pub(crate) async fn sendline<T>(target: &mut T, line: &mut &[u8]) -> Result<(), ()>
where
    T: tokio::io::AsyncWriteExt + Unpin + std::fmt::Debug,
{
    let line_length = line.len();

    match target.write_all_buf(line).await {
        Ok(()) => {
            event!(
                Level::TRACE,
                ?target,
                line_bytes_sent = line_length,
                "Data sent",
            );

            Ok(())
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

        let r = sendline(&mut partial_write, &mut b"abc\r\n".as_slice()).await;

        assert_eq!(Ok(()), r);
        assert_eq!(b"abc\r\n".as_slice(), partial_write.received);
    }

    #[tokio::test]
    async fn fail_not_connected() {
        let mut error_not_connected = ErrorWrite {
            error: ErrorKind::NotConnected,
        };

        let r = sendline(&mut error_not_connected, &mut b"abc\r\n".as_slice()).await;

        assert_eq!(Err(()), r);
    }

    #[tokio::test]
    async fn error_connection_reset() {
        let mut error_connection_reset = ErrorWrite {
            error: ErrorKind::ConnectionReset,
        };

        let r = sendline(&mut error_connection_reset, &mut b"abc\r\n".as_slice()).await;

        assert_eq!(Err(()), r);
    }
}
