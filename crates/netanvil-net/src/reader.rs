//! Buffered reads for framed protocols.

use std::io;

use compio::buf::{BufResult, IntoInner, IoBuf};
use compio::io::AsyncRead;

/// Smallest and largest amount of room offered to a single read.
const MIN_READ: usize = 4 * 1024;
const MAX_READ: usize = 64 * 1024;

/// Bytes received on a connection but not yet consumed.
///
/// The reader belongs to the connection, not to a request: whatever a request
/// leaves behind is visible through [`buffered`](Self::buffered), so the owner
/// can tell that the connection is no longer at a message boundary.
///
/// A read that is dropped before it completes takes the buffer with it. The
/// connection must then be discarded, which is what happens to a pooled
/// connection whose lease is dropped.
#[derive(Default)]
pub struct StreamReader {
    buf: Vec<u8>,
    pos: usize,
}

impl StreamReader {
    pub fn new() -> Self {
        Self::default()
    }

    /// Received bytes that were not consumed yet.
    pub fn buffered(&self) -> &[u8] {
        &self.buf[self.pos..]
    }

    /// Mark the first `n` buffered bytes as consumed.
    pub fn consume(&mut self, n: usize) {
        assert!(
            n <= self.buf.len() - self.pos,
            "consumed more than buffered"
        );
        self.pos += n;
    }

    /// Read once from `stream`, waiting for at least one byte. `want` is how
    /// much more the caller expects and only sizes the read.
    ///
    /// The peer closing the connection is an error: callers only read while
    /// they are owed data.
    pub async fn fill<S: AsyncRead>(&mut self, stream: &mut S, want: usize) -> io::Result<usize> {
        let mut buf = std::mem::take(&mut self.buf);
        buf.drain(..std::mem::take(&mut self.pos));
        let len = buf.len();
        buf.reserve(want.clamp(MIN_READ, MAX_READ));

        let BufResult(result, slice) = stream.read(buf.slice(len..)).await;
        self.buf = slice.into_inner();
        match result {
            Ok(0) => Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "connection closed by peer",
            )),
            other => other,
        }
    }

    /// Consume exactly `n` bytes, reading as needed. They are discarded, except
    /// that `consumed` gets to see them, in parts, as they arrive.
    pub async fn skip<S: AsyncRead>(
        &mut self,
        stream: &mut S,
        n: usize,
        mut consumed: impl FnMut(&[u8]),
    ) -> io::Result<()> {
        let mut left = n;
        loop {
            let take = left.min(self.buffered().len());
            if take > 0 {
                consumed(&self.buffered()[..take]);
                self.consume(take);
                left -= take;
            }
            if left == 0 {
                return Ok(());
            }
            // With room for the end of a line, which often follows and would
            // otherwise take a read of its own.
            self.fill(stream, left + 2).await?;
        }
    }

    /// Consume and return exactly `n` bytes.
    pub async fn take<S: AsyncRead>(&mut self, stream: &mut S, n: usize) -> io::Result<Vec<u8>> {
        while self.buffered().len() < n {
            let missing = n - self.buffered().len();
            self.fill(stream, missing).await?;
        }
        let out = self.buffered()[..n].to_vec();
        self.consume(n);
        Ok(out)
    }

    /// Consume everything up to and including `delimiter`. `consumed` gets to
    /// see what is before it, in parts, as it arrives. Fails if that is more
    /// than `max` bytes.
    pub async fn skip_until<S: AsyncRead>(
        &mut self,
        stream: &mut S,
        delimiter: &[u8],
        max: usize,
        mut consumed: impl FnMut(&[u8]),
    ) -> io::Result<()> {
        let mut left = max;
        loop {
            let found = find(self.buffered(), delimiter);
            // The delimiter may straddle this read and the next.
            let before =
                found.unwrap_or((self.buffered().len() + 1).saturating_sub(delimiter.len()));
            left = left.checked_sub(before).ok_or_else(|| too_long(max))?;
            if before > 0 {
                consumed(&self.buffered()[..before]);
                self.consume(before);
            }
            if found.is_some() {
                self.consume(delimiter.len());
                return Ok(());
            }
            // A reply that was long so far probably goes on.
            self.fill(stream, max - left).await?;
        }
    }

    /// Read until `delimiter` is buffered, without consuming anything, and
    /// return the number of bytes before it. Fails if that is more than `max`.
    pub async fn fill_until<S: AsyncRead>(
        &mut self,
        stream: &mut S,
        delimiter: &[u8],
        max: usize,
    ) -> io::Result<usize> {
        let mut searched = 0;
        loop {
            if let Some(at) = find(&self.buffered()[searched..], delimiter) {
                let len = searched + at;
                return if len > max {
                    Err(too_long(max))
                } else {
                    Ok(len)
                };
            }
            // The delimiter may straddle this read and the next.
            searched = (self.buffered().len() + 1).saturating_sub(delimiter.len());
            if searched > max {
                return Err(too_long(max));
            }
            self.fill(stream, 0).await?;
        }
    }
}

fn too_long(max: usize) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("no delimiter within {max} bytes"),
    )
}

/// Position of the first occurrence of a non-empty `needle`.
pub fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    memchr::memmem::find(haystack, needle)
}

#[cfg(test)]
mod tests {
    use super::*;
    use compio::buf::{IoBufMut, IoVectoredBufMut};

    /// Hands out one scripted chunk per read, then EOF.
    struct Chunks(std::collections::VecDeque<&'static [u8]>);

    impl Chunks {
        fn new(chunks: &[&'static [u8]]) -> Self {
            Self(chunks.iter().copied().collect())
        }
    }

    impl AsyncRead for Chunks {
        async fn read<B: IoBufMut>(&mut self, buf: B) -> BufResult<usize, B> {
            let mut chunk = self.0.pop_front().unwrap_or(b"");
            chunk.read(buf).await
        }

        async fn read_vectored<V: IoVectoredBufMut>(&mut self, _: V) -> BufResult<usize, V> {
            unreachable!()
        }
    }

    #[compio::test]
    async fn delimiter_split_across_reads() {
        let mut s = Chunks::new(&[b"ab", b"c\r", b"\nde\r\nf"]);
        let mut r = StreamReader::new();
        for (before, rest) in [(&b"abc"[..], &b"de\r\nf"[..]), (b"de", b"f")] {
            let mut seen = Vec::new();
            let skip = r.skip_until(&mut s, b"\r\n", 100, |part| seen.extend_from_slice(part));
            skip.await.unwrap();
            assert_eq!((&seen[..], r.buffered()), (before, rest));
        }
    }

    #[compio::test]
    async fn delimiter_limit_is_enforced() {
        let mut s = Chunks::new(&[b"abcdef", b"ghi\n"]);
        let mut r = StreamReader::new();
        let e = r.skip_until(&mut s, b"\n", 4, |_| ()).await.unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData);
    }

    #[compio::test]
    async fn exact_reads_leave_the_rest_buffered() {
        let mut s = Chunks::new(&[b"abc", b"defgh"]);
        let mut r = StreamReader::new();
        assert_eq!(r.take(&mut s, 5).await.unwrap(), b"abcde");
        r.skip(&mut s, 2, |_| ()).await.unwrap();
        assert_eq!(r.buffered(), b"h");
    }

    #[compio::test]
    async fn eof_is_an_error() {
        let mut s = Chunks::new(&[b"abc"]);
        let mut r = StreamReader::new();
        let mut received = Vec::new();
        let skip = r.skip(&mut s, 4, |part| received.extend_from_slice(part));
        let e = skip.await.unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::UnexpectedEof);
        assert_eq!(received, b"abc");
    }
}
