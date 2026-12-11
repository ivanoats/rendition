use bytes::{Bytes, BytesMut};
use futures_util::stream::{self, Stream};
use std::{io, ops::Range, pin::Pin, time::Duration};
use tokio::io::{AsyncRead, AsyncReadExt};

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
        }
    }

    /// Bound memory and each pending storage read independently of client backpressure.
    /// A truncated object must terminate the transfer with an error after headers are sent.
    pub fn into_stream(self, length: u64) -> impl Stream<Item = io::Result<Bytes>> + Send {
        stream::try_unfold((self, length), |(mut media, remaining)| async move {
            if remaining == 0 {
                return Ok(None);
            }
            let mut chunk = BytesMut::with_capacity(remaining.min(64 * 1024) as usize);
            let mut reader = media.reader.as_mut().take(remaining);
            let read = reader.read_buf(&mut chunk);
            let n = match media.read_timeout {
                Some(timeout) => tokio::time::timeout(timeout, read).await??,
                None => read.await?,
            };
            if n == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            Ok(Some((chunk.freeze(), (media, remaining - n as u64))))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::{pin_mut, TryStreamExt};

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
