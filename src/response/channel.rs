//! Channel-backed streaming bodies (`Response.stream_channel`).
//!
//! A handler gets a `(Response, StreamWriter)` pair. It returns the response
//! straight away and keeps writing chunks through the writer (from a task on
//! the event loop); the server sends each chunk to the client as it arrives.
//! This is what live token streaming (`cello.agent`) and any other long-lived
//! SSE stream are built on.
//!
//! * The channel is bounded, so a slow client applies back-pressure:
//!   `await writer.send(..)` waits until there is room.
//! * When the client disconnects, the body (and with it the receiver) is
//!   dropped and `send` resolves to `False`, so the producer can stop.
//! * Closing the writer (or dropping it) ends the body, also while another
//!   task is blocked in `send` (that send resolves to `False`).

use std::fmt;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll};

use bytes::Bytes;
use hyper::body::{Body, Frame};
use parking_lot::Mutex;
use pyo3::prelude::*;
use pyo3::types::{PyBytes, PyString};
use tokio::sync::{mpsc, Notify};

/// The receiving half, held by the response until the server takes it.
/// Shared (`Arc`) because `Response` is `Clone`; only one clone can take it.
#[derive(Clone)]
pub struct ChannelSlot(Arc<Mutex<Option<mpsc::Receiver<Bytes>>>>);

impl ChannelSlot {
    /// Take the receiver. `None` when another clone already took it.
    pub fn take(&self) -> Option<mpsc::Receiver<Bytes>> {
        self.0.lock().take()
    }
}

impl fmt::Debug for ChannelSlot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ChannelSlot")
    }
}

/// Make a bounded channel: the writer for Python and the slot for the response.
pub fn channel(capacity: usize) -> (StreamWriter, ChannelSlot) {
    // Tokio panics on capacities above `usize::MAX >> 3`; anything past a few
    // thousand chunks defeats backpressure anyway.
    let (tx, rx) = mpsc::channel(capacity.clamp(1, 65_536));
    (
        StreamWriter {
            tx: Arc::new(Mutex::new(Some(tx))),
            cancel: Arc::new(Cancel::default()),
        },
        ChannelSlot(Arc::new(Mutex::new(Some(rx)))),
    )
}

/// Writes chunks to a streaming response.
///
/// ```python
/// response, writer = Response.stream_channel()
///
/// async def produce():
///     try:
///         for i in range(10):
///             if not await writer.send(f"data: {i}\n\n"):
///                 break          # client went away
///     finally:
///         writer.close()
///
/// asyncio.get_running_loop().create_task(produce())
/// return response
/// ```
#[pyclass(name = "StreamWriter")]
pub struct StreamWriter {
    tx: Arc<Mutex<Option<mpsc::Sender<Bytes>>>>,
    cancel: Arc<Cancel>,
}

/// Set by `close()`. Sends blocked on a full channel each hold a clone of the
/// sender, which would keep the body open; they wake on this and give up.
#[derive(Default)]
struct Cancel {
    closed: AtomicBool,
    notify: Notify,
}

impl Cancel {
    fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        self.notify.notify_waiters();
    }
}

/// Queue one chunk, giving up (and dropping the sender) when the writer is
/// closed meanwhile. `true` once queued.
async fn send_chunk(tx: Option<mpsc::Sender<Bytes>>, cancel: Arc<Cancel>, chunk: Bytes) -> bool {
    let Some(tx) = tx else { return false };
    // Register before checking the flag so a close() in between is not missed
    // (a `Notified` receives `notify_waiters` from the moment it is created).
    let cancelled = cancel.notify.notified();
    if cancel.closed.load(Ordering::SeqCst) {
        return false;
    }
    tokio::select! {
        r = tx.send(chunk) => r.is_ok(),
        _ = cancelled => false,
    }
}

#[pymethods]
impl StreamWriter {
    /// Send one chunk (`str` is sent as UTF-8). Returns an awaitable that
    /// resolves to `True` once the chunk is queued, or `False` when the stream
    /// is closed or the client has disconnected.
    fn send<'py>(&self, py: Python<'py>, data: &PyAny) -> PyResult<&'py PyAny> {
        let chunk = if let Ok(s) = data.downcast::<PyString>() {
            Bytes::copy_from_slice(s.to_str()?.as_bytes())
        } else if let Ok(b) = data.downcast::<PyBytes>() {
            Bytes::copy_from_slice(b.as_bytes())
        } else {
            return Err(pyo3::exceptions::PyTypeError::new_err(
                "StreamWriter.send() takes str or bytes",
            ));
        };
        let tx = self.tx.lock().clone();
        let cancel = self.cancel.clone();
        crate::async_bridge::future_into_py(
            py,
            async move { Ok(send_chunk(tx, cancel, chunk).await) },
        )
    }

    /// End the stream. Further `send` calls, and any still waiting for room,
    /// resolve to `False`. Chunks already queued are still delivered.
    fn close(&self) {
        self.tx.lock().take();
        self.cancel.close();
    }

    /// `True` once the writer is closed or the client has disconnected.
    #[getter]
    fn closed(&self) -> bool {
        match self.tx.lock().as_ref() {
            Some(tx) => tx.is_closed(),
            None => true,
        }
    }
}

/// Response body fed by a [`StreamWriter`]. Ends when every writer is closed.
pub struct ChannelBody {
    rx: mpsc::Receiver<Bytes>,
}

impl ChannelBody {
    pub fn new(rx: mpsc::Receiver<Bytes>) -> Self {
        ChannelBody { rx }
    }
}

impl Body for ChannelBody {
    type Data = Bytes;
    type Error = std::io::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Self::Error>>> {
        match self.rx.poll_recv(cx) {
            Poll::Ready(Some(chunk)) => Poll::Ready(Some(Ok(Frame::data(chunk)))),
            Poll::Ready(None) => Poll::Ready(None),
            Poll::Pending => Poll::Pending,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use http_body_util::BodyExt;

    #[tokio::test]
    async fn body_yields_chunks_then_ends_when_writer_closes() {
        let (writer, slot) = channel(4);
        let tx = writer.tx.lock().clone().unwrap();
        tx.send(Bytes::from_static(b"a")).await.unwrap();
        tx.send(Bytes::from_static(b"b")).await.unwrap();
        drop(tx);
        writer.close();
        let body = ChannelBody::new(slot.take().unwrap());
        let collected = body.collect().await.unwrap().to_bytes();
        assert_eq!(&collected[..], b"ab");
    }

    #[test]
    fn slot_can_be_taken_once() {
        let (_w, slot) = channel(1);
        let clone = slot.clone();
        assert!(slot.take().is_some());
        assert!(clone.take().is_none());
    }

    #[tokio::test]
    async fn close_ends_the_body_while_a_send_is_blocked() {
        let (writer, slot) = channel(1);
        let tx = writer.tx.lock().clone();
        assert!(send_chunk(tx.clone(), writer.cancel.clone(), Bytes::from_static(b"a")).await);
        // The channel is full: this send waits for room, holding a sender.
        let blocked = tokio::spawn(send_chunk(
            tx,
            writer.cancel.clone(),
            Bytes::from_static(b"b"),
        ));
        tokio::task::yield_now().await;
        writer.close();
        assert!(!blocked.await.unwrap());
        let body = ChannelBody::new(slot.take().unwrap());
        let collected = tokio::time::timeout(std::time::Duration::from_secs(2), body.collect())
            .await
            .expect("body did not end after close()")
            .unwrap()
            .to_bytes();
        assert_eq!(&collected[..], b"a");
        let late = writer.tx.lock().clone();
        assert!(!send_chunk(late, writer.cancel.clone(), Bytes::from_static(b"c")).await);
    }

    #[tokio::test]
    async fn dropped_body_makes_writer_closed() {
        let (writer, slot) = channel(1);
        drop(slot.take());
        assert!(writer.closed());
    }
}
