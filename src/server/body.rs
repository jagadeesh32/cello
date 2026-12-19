//! Response bodies: an in-memory buffer, or a file streamed from disk.
//!
//! Most responses are a single buffer (`Full`). A large file (static files,
//! `Response.sendfile`, `Response.file_range`) is streamed in fixed-size chunks
//! instead, so serving it costs one chunk of memory per connection rather than
//! the whole file.

use bytes::Bytes;
use futures_core::Stream;
use http_body_util::{Either, Full};
use hyper::body::{Body, Frame, SizeHint};
use std::pin::Pin;
use std::task::{Context, Poll};
use tokio_util::io::ReaderStream;

/// The body type every response is built with.
pub type ResBody = Either<Full<Bytes>, StreamedBody>;

pub use crate::response::channel::ChannelBody;

/// Wrap a buffer.
#[inline]
pub fn full(bytes: impl Into<Bytes>) -> ResBody {
    Either::Left(Full::new(bytes.into()))
}

/// Files at most this large are read into memory (so compression, ETag and
/// caching middleware see the bytes); larger ones are streamed.
pub const STREAM_THRESHOLD: u64 = 1024 * 1024;

/// Read size per chunk when streaming.
const CHUNK: usize = 64 * 1024;

/// A file (or a byte range of one) streamed in `CHUNK`-sized frames. The exact
/// length is known up front, so hyper sends a `Content-Length`.
pub struct FileBody {
    stream: ReaderStream<tokio::io::Take<tokio::fs::File>>,
    remaining: u64,
}

impl FileBody {
    /// Stream `len` bytes of `file` from its current position.
    pub fn new(file: tokio::fs::File, len: u64) -> Self {
        use tokio::io::AsyncReadExt;
        FileBody {
            stream: ReaderStream::with_capacity(file.take(len), CHUNK),
            remaining: len,
        }
    }

    /// Bytes still to be sent.
    pub fn remaining(&self) -> u64 {
        self.remaining
    }
}

impl Body for FileBody {
    type Data = Bytes;
    type Error = std::io::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Self::Error>>> {
        if self.remaining == 0 {
            return Poll::Ready(None);
        }
        match Pin::new(&mut self.stream).poll_next(cx) {
            Poll::Ready(Some(Ok(chunk))) => {
                self.remaining = self.remaining.saturating_sub(chunk.len() as u64);
                Poll::Ready(Some(Ok(Frame::data(chunk))))
            }
            Poll::Ready(Some(Err(e))) => Poll::Ready(Some(Err(e))),
            // The file shrank after its length was taken: fail the body rather
            // than end it short of the declared `Content-Length`.
            Poll::Ready(None) => Poll::Ready(Some(Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "file truncated while streaming",
            )))),
            Poll::Pending => Poll::Pending,
        }
    }

    fn is_end_stream(&self) -> bool {
        self.remaining == 0
    }

    fn size_hint(&self) -> SizeHint {
        SizeHint::with_exact(self.remaining)
    }
}

/// A body sent after the response head: a streamed file or a live channel.
///
/// hyper resolves the service future as soon as the head is returned, so the
/// per-request accounting (shutdown drain count, idle-watchdog in-flight
/// count, latency) would end before a single body byte went out. The server
/// moves that accounting into `guard`, which is dropped when the body ends or
/// is dropped (client gone), and every frame is counted in `bytes_sent`.
pub struct StreamedBody {
    inner: Either<FileBody, ChannelBody>,
    bytes_sent: Option<std::sync::Arc<std::sync::atomic::AtomicU64>>,
    guard: Option<super::RequestGuard>,
}

impl StreamedBody {
    pub fn file(file: FileBody) -> Self {
        StreamedBody {
            inner: Either::Left(file),
            bytes_sent: None,
            guard: None,
        }
    }

    pub fn channel(channel: ChannelBody) -> Self {
        StreamedBody {
            inner: Either::Right(channel),
            bytes_sent: None,
            guard: None,
        }
    }

    /// Count every frame sent into `counter`.
    pub fn count_into(mut self, counter: std::sync::Arc<std::sync::atomic::AtomicU64>) -> Self {
        self.bytes_sent = Some(counter);
        self
    }

    /// Keep `guard` alive until the body is finished or dropped.
    pub(crate) fn attach(&mut self, guard: super::RequestGuard) {
        self.guard = Some(guard);
    }
}

impl Body for StreamedBody {
    type Data = Bytes;
    type Error = std::io::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Self::Error>>> {
        let this = &mut *self;
        let polled = match &mut this.inner {
            Either::Left(file) => Pin::new(file).poll_frame(cx),
            Either::Right(channel) => Pin::new(channel).poll_frame(cx),
        };
        match &polled {
            Poll::Ready(Some(Ok(frame))) => {
                if let (Some(counter), Some(data)) = (&this.bytes_sent, frame.data_ref()) {
                    counter.fetch_add(data.len() as u64, std::sync::atomic::Ordering::Relaxed);
                }
            }
            // Finished (or failed): the request is over.
            Poll::Ready(_) => this.guard = None,
            Poll::Pending => {}
        }
        polled
    }

    fn is_end_stream(&self) -> bool {
        match &self.inner {
            Either::Left(f) => f.is_end_stream(),
            Either::Right(c) => c.is_end_stream(),
        }
    }

    fn size_hint(&self) -> SizeHint {
        match &self.inner {
            Either::Left(f) => f.size_hint(),
            Either::Right(c) => c.size_hint(),
        }
    }
}
