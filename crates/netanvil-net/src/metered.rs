//! Counts the bytes of a request.

use std::io;

use compio::buf::{BufResult, IoBuf, IoBufMut, IoVectoredBuf, IoVectoredBufMut};
use compio::io::{AsyncRead, AsyncWrite};

use crate::attempt::Attempt;

/// A connection that tells an [`Attempt`] what was written and read, so that a
/// request that fails or times out halfway counts as much as it got done.
pub struct Metered<'a, S> {
    stream: S,
    /// Nothing is counted without one.
    attempt: Option<&'a Attempt>,
}

impl<'a, S> Metered<'a, S> {
    pub fn new(stream: S, attempt: Option<&'a Attempt>) -> Self {
        Self { stream, attempt }
    }

    fn count_read<B>(&self, done: BufResult<usize, B>) -> BufResult<usize, B> {
        if let (Some(attempt), Ok(n)) = (self.attempt, &done.0) {
            attempt.received(*n as u64);
        }
        done
    }

    fn count_written<B>(&self, done: BufResult<usize, B>) -> BufResult<usize, B> {
        if let (Some(attempt), Ok(n)) = (self.attempt, &done.0) {
            attempt.wrote(*n as u64);
        }
        done
    }
}

impl<S: AsyncRead> AsyncRead for Metered<'_, S> {
    async fn read<B: IoBufMut>(&mut self, buf: B) -> BufResult<usize, B> {
        let done = self.stream.read(buf).await;
        self.count_read(done)
    }

    async fn read_vectored<V: IoVectoredBufMut>(&mut self, buf: V) -> BufResult<usize, V> {
        let done = self.stream.read_vectored(buf).await;
        self.count_read(done)
    }
}

impl<S: AsyncWrite> AsyncWrite for Metered<'_, S> {
    async fn write<T: IoBuf>(&mut self, buf: T) -> BufResult<usize, T> {
        let done = self.stream.write(buf).await;
        self.count_written(done)
    }

    async fn write_vectored<T: IoVectoredBuf>(&mut self, buf: T) -> BufResult<usize, T> {
        let done = self.stream.write_vectored(buf).await;
        self.count_written(done)
    }

    async fn flush(&mut self) -> io::Result<()> {
        self.stream.flush().await
    }

    async fn shutdown(&mut self) -> io::Result<()> {
        self.stream.shutdown().await
    }
}
