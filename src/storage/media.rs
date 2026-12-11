use bytes::{Bytes, BytesMut};
use futures_util::stream::{self, Stream};
use std::{io, ops::Range, pin::Pin, time::Duration};
use tokio::io::{AsyncRead, AsyncReadExt};

/// Reject known oversize inputs before reading. Probe one byte past the
/// boundary so a missing or stale length cannot bypass the limit.
pub(super) async fn read_bounded(
    reader: impl AsyncRead + Unpin,
    reported_size: Option<u64>,
    max_bytes: u64,
) -> Result<Vec<u8>, super::StorageError> {
    if reported_size.is_some_and(|size| size > max_bytes) {
        return Err(super::StorageError::TooLarge);
    }
    let mut data = Vec::new();
    reader
        .take(max_bytes.saturating_add(1))
        .read_to_end(&mut data)
        .await
        .map_err(|err| super::StorageError::Other {
            source: Box::new(err),
        })?;
    if data.len() as u64 > max_bytes {
        return Err(super::StorageError::TooLarge);
    }
    Ok(data)
}

/// Bytes requested from one representation. End positions are inclusive.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ByteSelection {
    All,
    From {
        first: u64,
        last: Option<u64>,
    },
    Suffix(u64),
    /// Read only the length, for instance for HEAD or a rejected range.
    None,
}

impl ByteSelection {
    /// The half-open interval in an object of this length. An empty object can
    /// be served in full, but has no satisfiable byte ranges.
    pub fn resolve(self, len: u64) -> Option<Range<u64>> {
        match self {
            Self::All => Some(0..len),
            Self::From { first, last } if first < len => {
                let end = last.map_or(len, |n| n.saturating_add(1).min(len));
                (first < end).then_some(first..end)
            }
            Self::Suffix(n) if n > 0 && len > 0 => Some(len.saturating_sub(n)..len),
            _ => None,
        }
    }
}

/// Length of the complete representation and a reader for just the selected bytes.
pub struct MediaRead {
    pub total: u64,
    reader: Pin<Box<dyn AsyncRead + Send>>,
    read_timeout: Option<Duration>,
    on_finish: Option<Box<dyn FnOnce(super::Outcome) + Send>>,
}

impl MediaRead {
    pub fn new(
        total: u64,
        reader: impl AsyncRead + Send + 'static,
        read_timeout: Option<Duration>,
    ) -> Self {
        Self {
            total,
            reader: Box::pin(reader),
            read_timeout,
            on_finish: None,
        }
    }

    pub(super) fn on_finish(&mut self, callback: impl FnOnce(super::Outcome) + Send + 'static) {
        self.on_finish = Some(Box::new(callback));
    }

    async fn read_chunk(&mut self, remaining: u64) -> io::Result<Bytes> {
        let mut chunk = BytesMut::with_capacity(remaining.min(64 * 1024) as usize);
        let read = self.reader.read_buf(&mut chunk);
        let n = match self.read_timeout {
            Some(timeout) => tokio::time::timeout(timeout, read).await??,
            None => read.await?,
        };
        if n == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        if n as u64 >= remaining {
            // Some readers (including Smithy checksums) report errors only at EOF.
            let mut extra = [0];
            let probe = self.reader.read(&mut extra);
            let more = match self.read_timeout {
                Some(timeout) => tokio::time::timeout(timeout, probe).await??,
                None => probe.await?,
            };
            if more != 0 || n as u64 > remaining {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "media exceeds advertised length",
                ));
            }
        }
        Ok(chunk.freeze())
    }

    pub fn into_stream(self, length: u64) -> impl Stream<Item = io::Result<Bytes>> + Send {
        stream::try_unfold((self, length), |(mut media, remaining)| async move {
            if remaining == 0 {
                return Ok(None);
            }
            let chunk = media.read_chunk(remaining).await;
            let outcome = match &chunk {
                Ok(bytes) if bytes.len() as u64 == remaining => Some(super::Outcome::Success),
                Err(e) if e.kind() == io::ErrorKind::TimedOut => Some(super::Outcome::Timeout),
                Err(_) => Some(super::Outcome::Unavailable),
                _ => None,
            };
            if let Some(outcome) = outcome {
                if let Some(callback) = media.on_finish.take() {
                    callback(outcome);
                }
            }
            let bytes = chunk?;
            let remaining = remaining - bytes.len() as u64;
            Ok(Some((bytes, (media, remaining))))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::{pin_mut, TryStreamExt};

    use proptest::prelude::*;

    proptest! {
        #[test]
        fn bounded_input_checks_reported_and_streamed_sizes(
            payload in prop::collection::vec(any::<u8>(), 0..256),
            limit in 0u64..300,
            reported in prop::option::of(0u64..300),
        ) {
            let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
            let length = payload.len() as u64;
            for limit in [0, limit, length, u64::MAX] {
                for size_hint in [None, reported, Some(length), Some(u64::MAX)] {
                    let mut reader = io::Cursor::new(&payload);
                    let result = runtime.block_on(read_bounded(&mut reader, size_hint, limit));
                    if size_hint.is_some_and(|size| size > limit) {
                        prop_assert_eq!(reader.position(), 0);
                        prop_assert_eq!(result, Err(crate::storage::StorageError::TooLarge));
                    } else if length > limit {
                        prop_assert_eq!(reader.position(), limit.saturating_add(1));
                        prop_assert_eq!(result, Err(crate::storage::StorageError::TooLarge));
                    } else {
                        prop_assert_eq!(reader.position(), length);
                        prop_assert_eq!(result.unwrap(), payload.as_slice());
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn checksum_error_at_eof_withholds_last_chunk_and_records_failure() {
        struct InvalidChecksum;
        impl AsyncRead for InvalidChecksum {
            fn poll_read(
                self: Pin<&mut Self>,
                _: &mut std::task::Context<'_>,
                _: &mut tokio::io::ReadBuf<'_>,
            ) -> std::task::Poll<io::Result<()>> {
                std::task::Poll::Ready(Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "checksum mismatch",
                )))
            }
        }
        let reader = std::io::Cursor::new(b"abc").chain(InvalidChecksum);
        let mut media = MediaRead::new(3, reader, None);
        let (send, outcome) = tokio::sync::oneshot::channel();
        media.on_finish(move |result| {
            send.send(result).unwrap();
        });
        let stream = media.into_stream(3);
        pin_mut!(stream);
        assert_eq!(
            stream.try_next().await.unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(outcome.await.unwrap(), crate::storage::Outcome::Unavailable);
    }

    #[tokio::test]
    async fn short_media_is_reported_before_a_successful_end_of_stream() {
        let stream = MediaRead::new(5, std::io::Cursor::new(b"abc"), None).into_stream(5);
        pin_mut!(stream);
        assert_eq!(stream.try_next().await.unwrap().unwrap().as_ref(), b"abc");
        assert_eq!(
            stream.try_next().await.unwrap_err().kind(),
            io::ErrorKind::UnexpectedEof
        );
    }

    #[tokio::test(start_paused = true)]
    async fn stalled_media_read_times_out() {
        let (reader, _writer) = tokio::io::duplex(8);
        let stream = MediaRead::new(8, reader, Some(Duration::from_secs(1))).into_stream(8);
        pin_mut!(stream);
        assert_eq!(
            stream.try_next().await.unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
    }
}
