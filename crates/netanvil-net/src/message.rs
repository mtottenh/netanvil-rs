//! What a request sends, without copying the large parts of it.

use std::fmt;
use std::io::Write;

use bytes::Bytes;
use compio::buf::{BufResult, IoVectoredBuf};
use compio::io::{AsyncWrite, AsyncWriteExt};
use compio::net::UdpSocket;

use crate::fast_open::write_opening;

/// Parts of at least this size are shared, not copied. Below it, copying costs
/// no more than handing the kernel one more buffer.
const SHARE_FROM: usize = 16 * 1024;

/// The kernel takes up to 1024 buffers at once, and there may be text before,
/// between and after the shared parts.
const MAX_SHARED: usize = 500;

static ZEROS: [u8; 64 * 1024] = [0; 64 * 1024];

/// A message put together from headers and payloads.
///
/// A payload is often the same for all requests, and can be large. Copying it
/// for each of them would take a good part of the time spent on a request.
#[derive(Default)]
pub struct Message {
    /// Everything that is not shared.
    copied: Vec<u8>,
    /// The shared parts, each with its place in `copied`.
    shared: Vec<(usize, Bytes)>,
    len: usize,
}

impl Message {
    /// An empty message that puts what it copies into `buf`, which is empty.
    pub fn new(buf: Vec<u8>) -> Self {
        debug_assert!(buf.is_empty());
        Self {
            copied: buf,
            ..Self::default()
        }
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Append a copy of `bytes`.
    pub fn copy(&mut self, bytes: &[u8]) {
        self.copied.extend_from_slice(bytes);
        self.len += bytes.len();
    }

    /// Append formatted text.
    pub fn text(&mut self, text: fmt::Arguments<'_>) {
        let before = self.copied.len();
        self.copied.write_fmt(text).expect("writing to memory");
        self.len += self.copied.len() - before;
    }

    /// Append `bytes`, which are not copied if they are large.
    pub fn push(&mut self, bytes: &Bytes) {
        if bytes.len() < SHARE_FROM || self.shared.len() == MAX_SHARED {
            return self.copy(bytes);
        }
        self.shared.push((self.copied.len(), bytes.clone()));
        self.len += bytes.len();
    }

    /// Append `n` zeros.
    pub fn pad(&mut self, mut n: usize) {
        while n > 0 {
            let some = n.min(ZEROS.len());
            self.push(&Bytes::from_static(&ZEROS[..some]));
            n -= some;
        }
    }

    /// Put a copy of `bytes` in front of everything else.
    pub fn prepend(&mut self, bytes: &[u8]) {
        self.copied.splice(0..0, bytes.iter().copied());
        for (at, _) in &mut self.shared {
            *at += bytes.len();
        }
        self.len += bytes.len();
    }

    /// Write everything to `stream`. The buffer comes back for the next message.
    pub async fn write_to(self, stream: &mut impl AsyncWrite) -> BufResult<(), Vec<u8>> {
        let write = async |message: Self| message.write_once(stream).await;
        let BufResult(result, message) = write_opening(self, write).await;
        BufResult(result, message.copied)
    }

    async fn write_once(mut self, stream: &mut impl AsyncWrite) -> BufResult<(), Self> {
        if !self.shared.is_empty() {
            return stream.write_vectored_all(self).await;
        }
        let BufResult(result, copied) = stream.write_all(self.copied).await;
        self.copied = copied;
        BufResult(result, self)
    }

    /// Send everything as one datagram. The buffer comes back for the next
    /// message.
    pub async fn send_on(self, socket: &UdpSocket) -> BufResult<usize, Vec<u8>> {
        if self.shared.is_empty() {
            return socket.send(self.copied).await;
        }
        let BufResult(result, message) = socket.send_vectored(self).await;
        BufResult(result, message.copied)
    }
}

impl IoVectoredBuf for Message {
    fn iter_slice(&self) -> impl Iterator<Item = &[u8]> {
        let mut from = 0;
        let parts = self.shared.iter().flat_map(move |(at, shared)| {
            let copied = &self.copied[std::mem::replace(&mut from, *at)..*at];
            [copied, shared]
        });
        let last = self.shared.last().map_or(0, |(at, _)| *at);
        parts
            .chain([&self.copied[last..]])
            .filter(|part| !part.is_empty())
    }

    fn total_len(&self) -> usize {
        self.len
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use compio::buf::IoBuf;
    use std::io;

    fn parts(message: &Message) -> Vec<&[u8]> {
        message.iter_slice().collect()
    }

    #[test]
    fn only_large_parts_are_shared_and_all_stay_in_order() {
        let large = Bytes::from(vec![b'x'; SHARE_FROM]);
        let mut message = Message::new(Vec::new());
        assert!(message.is_empty() && parts(&message).is_empty());
        message.push(&Bytes::from_static(b"small"));
        assert!(message.shared.is_empty());
        message.push(&large);
        message.push(&large);
        message.copy(b"end");
        message.prepend(b"first ");
        assert_eq!(parts(&message), [b"first small", &*large, &large, b"end"]);
        assert_eq!(parts(&message)[1].as_ptr(), large.as_ptr());
        assert_eq!(message.len(), 14 + 2 * SHARE_FROM);
        assert_eq!(message.copied, b"first smallend");
    }

    /// Takes a few bytes at a time, as a socket with a full buffer does.
    struct Reluctant(Vec<u8>);

    impl AsyncWrite for Reluctant {
        async fn write<T: IoBuf>(&mut self, buf: T) -> BufResult<usize, T> {
            let n = buf.as_init().len().min(1000);
            self.0.extend_from_slice(&buf.as_init()[..n]);
            BufResult(Ok(n), buf)
        }

        async fn write_vectored<T: IoVectoredBuf>(&mut self, buf: T) -> BufResult<usize, T> {
            let before = self.0.len();
            // More than the first part has, but not everything.
            let some = buf.iter_slice().flatten().take(1000);
            self.0.extend(some);
            BufResult(Ok(self.0.len() - before), buf)
        }

        async fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }

        async fn shutdown(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[compio::test]
    async fn short_writes_are_continued() {
        let large: Bytes = (0..SHARE_FROM).map(|i| (i % 251) as u8).collect();
        let small = Bytes::copy_from_slice(&large[..5000]);
        for payloads in [vec![&small], vec![&large], vec![&large, &small, &large]] {
            let mut message = Message::new(Vec::new());
            let mut expected = Vec::new();
            for payload in payloads {
                message.copy(b"head");
                message.push(payload);
                message.copy(b"tail");
                expected.extend_from_slice(&[b"head", &payload[..], b"tail"].concat());
            }
            let copied = message.copied.clone();
            let mut stream = Reluctant(Vec::new());
            let BufResult(result, buf) = message.write_to(&mut stream).await;
            result.unwrap();
            assert!(stream.0 == expected);
            assert_eq!(buf, copied);
        }
    }

    #[test]
    fn padding_can_be_of_any_size() {
        for n in [0, 1, SHARE_FROM, ZEROS.len(), 3 * ZEROS.len() + 1] {
            let mut message = Message::new(Vec::new());
            message.pad(n);
            assert_eq!(parts(&message).concat(), vec![0; n]);
            assert_eq!(message.len(), n);
        }
    }

    #[test]
    fn the_kernel_never_gets_too_many_parts() {
        let large = Bytes::from(vec![b'x'; SHARE_FROM]);
        let mut message = Message::new(Vec::new());
        for _ in 0..600 {
            message.copy(b"-");
            message.push(&large);
        }
        assert!(parts(&message).len() <= 1024);
        let one = [b"-", &*large].concat();
        assert_eq!(parts(&message).concat(), one.repeat(600));
    }
}
