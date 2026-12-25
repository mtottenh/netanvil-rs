//! Encode/decode helpers for TCP framing modes.
//!
//! The write side is synchronous and refuses payloads the framing cannot
//! represent: a truncated length or an embedded delimiter would make the peer
//! see different messages from the ones being measured. The read side only
//! determines how long a response is; its content is discarded unless the caller
//! collects it.

use std::cell::RefCell;
use std::io;

use bytes::Bytes;
use compio::io::AsyncRead;
use netanvil_net::{find, invalid_request, Message, StreamReader};
use netanvil_types::ExecutionError;

use crate::spec::TcpFraming;

/// The last large payload that was found not to contain the delimiter.
///
/// To search one takes a good part of the time spent on its request, and most
/// tests always send the same.
#[derive(Default)]
pub struct Searched(RefCell<Option<(Bytes, Vec<u8>)>>);

/// Payloads of at least this size are remembered.
const LARGE: usize = 16 * 1024;

impl Searched {
    /// Whether a message of `payload` and `delimiter` ends where it should.
    fn is_unambiguous(&self, payload: &Bytes, delimiter: &[u8]) -> bool {
        if let Some((known, by)) = &*self.0.borrow() {
            // The memory of `known` cannot have been reused for something else.
            if known.as_ptr() == payload.as_ptr() && known.len() == payload.len() && by == delimiter
            {
                return true;
            }
        }
        // The end of the payload can combine with the delimiter into an earlier
        // match.
        let tail = &payload[payload.len().saturating_sub(delimiter.len() - 1)..];
        let unambiguous = find(payload, delimiter).is_none()
            && find(&[tail, delimiter].concat(), delimiter) == Some(tail.len());
        if unambiguous && payload.len() >= LARGE {
            self.0.replace(Some((payload.clone(), delimiter.to_vec())));
        }
        unambiguous
    }
}

/// Append `payload`, framed according to `framing`, to `out`.
pub fn encode_frame(
    out: &mut Message,
    payload: &Bytes,
    framing: &TcpFraming,
    searched: &Searched,
) -> Result<(), ExecutionError> {
    match framing {
        TcpFraming::Raw => out.push(payload),

        TcpFraming::LengthPrefixed { width } => {
            let too_long = || {
                invalid_request(format!(
                    "payload of {} bytes does not fit a {width}-byte length prefix",
                    payload.len()
                ))
            };
            match width {
                1 => out.copy(&[u8::try_from(payload.len()).map_err(|_| too_long())?]),
                2 => out.copy(
                    &u16::try_from(payload.len())
                        .map_err(|_| too_long())?
                        .to_be_bytes(),
                ),
                4 => out.copy(
                    &u32::try_from(payload.len())
                        .map_err(|_| too_long())?
                        .to_be_bytes(),
                ),
                _ => return Err(unsupported_width(*width)),
            }
            out.push(payload);
        }

        TcpFraming::Delimiter(delimiter) => {
            if delimiter.is_empty() {
                return Err(invalid_request("empty delimiter"));
            }
            if !searched.is_unambiguous(payload, delimiter) {
                return Err(invalid_request("payload contains the delimiter"));
            }
            out.push(payload);
            out.copy(delimiter);
        }

        TcpFraming::FixedSize(size) => {
            if payload.len() > *size {
                return Err(invalid_request(format!(
                    "payload of {} bytes exceeds the fixed message size {size}",
                    payload.len()
                )));
            }
            out.push(payload);
            out.pad(size - payload.len());
        }
    }
    Ok(())
}

fn unsupported_width(width: u8) -> ExecutionError {
    invalid_request(format!(
        "unsupported length-prefix width {width} (expected 1, 2 or 4)"
    ))
}

/// Read one framed response.
///
/// `sent` is the number of bytes written, which is what a raw echo returns.
/// `max_bytes` limits responses whose size the server decides. Bytes beyond
/// the response stay in `reader`.
///
/// `body` gets to see the response in parts, without what the framing adds:
/// neither length prefix nor delimiter. Padding to a fixed size cannot be told
/// from the content.
pub async fn read_framed<S: AsyncRead>(
    stream: &mut S,
    reader: &mut StreamReader,
    framing: &TcpFraming,
    sent: usize,
    max_bytes: usize,
    body: impl FnMut(&[u8]),
) -> io::Result<()> {
    match framing {
        TcpFraming::Raw => reader.skip(stream, sent, body).await,
        TcpFraming::Delimiter(delimiter) => {
            let skip = reader.skip_until(stream, delimiter, max_bytes, body);
            skip.await.map_err(|e| match e.kind() {
                io::ErrorKind::InvalidData => io::Error::new(
                    e.kind(),
                    format!("{e}; check --delimiter, or raise --max-response-bytes"),
                ),
                _ => e,
            })
        }
        TcpFraming::LengthPrefixed { width } => {
            let header = reader.take(stream, *width as usize).await?;
            let len = header
                .iter()
                .fold(0usize, |len, byte| len << 8 | usize::from(*byte));
            if len > max_bytes {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "response of {len} bytes exceeds the limit of {max_bytes}; \
                         check --framing, or raise --max-response-bytes"
                    ),
                ));
            }
            reader.skip(stream, len, body).await
        }
        TcpFraming::FixedSize(size) => reader.skip(stream, *size, body).await,
    }
}

/// What to tell the user when the end of a reply that `framing` expects does not
/// come.
pub fn mismatch_hint(framing: &TcpFraming) -> &'static str {
    match framing {
        TcpFraming::Raw => {
            "raw framing expects the server to echo the request; \
             use --framing for servers with replies of their own"
        }
        TcpFraming::Delimiter(_) => "no delimiter arrived; check --framing and --delimiter",
        TcpFraming::LengthPrefixed { .. } => {
            "the reply does not match its length prefix; check --framing"
        }
        TcpFraming::FixedSize(_) => "the reply is not of the fixed size; check --framing",
    }
}

/// What to tell the user when replies go on after the end that `framing` found.
pub fn surplus_hint(framing: &TcpFraming) -> &'static str {
    match framing {
        TcpFraming::Delimiter(_) => {
            "replies go on after the first delimiter; check --framing and --delimiter"
        }
        _ => mismatch_hint(framing),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use compio::buf::IoVectoredBuf;
    use netanvil_types::ClientError;

    fn encode(payload: &[u8], framing: TcpFraming) -> Result<Vec<u8>, ExecutionError> {
        let mut out = Message::default();
        encode_frame(
            &mut out,
            &Bytes::copy_from_slice(payload),
            &framing,
            &Searched::default(),
        )?;
        Ok(bytes(&out))
    }

    fn bytes(message: &Message) -> Vec<u8> {
        message.iter_slice().collect::<Vec<_>>().concat()
    }

    fn assert_invalid(result: Result<Vec<u8>, ExecutionError>) {
        assert!(
            matches!(
                result,
                Err(ExecutionError::Client(ClientError::InvalidRequest(_)))
            ),
            "{result:?}"
        );
    }

    #[test]
    fn encode_raw_is_identity() {
        assert_eq!(encode(b"hello", TcpFraming::Raw).unwrap(), b"hello");
    }

    #[test]
    fn encode_length_prefixed() {
        let encode = |width| encode(b"hi", TcpFraming::LengthPrefixed { width });
        assert_eq!(encode(1).unwrap(), b"\x02hi");
        assert_eq!(encode(2).unwrap(), b"\0\x02hi");
        assert_eq!(encode(4).unwrap(), b"\0\0\0\x02hi");
    }

    #[test]
    fn length_prefix_never_truncates() {
        let width = |width| TcpFraming::LengthPrefixed { width };
        assert!(encode(&[0; 255], width(1)).is_ok());
        assert_invalid(encode(&[0; 256], width(1)));
        assert!(encode(&[0; 65535], width(2)).is_ok());
        assert_invalid(encode(&[0; 65536], width(2)));
        assert_invalid(encode(b"hi", width(3)));
        assert_invalid(encode(b"hi", width(0)));
    }

    #[test]
    fn encode_delimiter_appends() {
        let crlf = || TcpFraming::Delimiter(b"\r\n".to_vec());
        assert_eq!(encode(b"PING", crlf()).unwrap(), b"PING\r\n");
        assert_eq!(encode(b"PING\r", crlf()).unwrap(), b"PING\r\r\n");
        assert_eq!(encode(b"", crlf()).unwrap(), b"\r\n");
    }

    #[test]
    fn delimiter_must_be_unambiguous() {
        assert_invalid(encode(b"a\nb", TcpFraming::Delimiter(b"\n".to_vec())));
        // "ab" + "bb": the first match is one byte early.
        assert_invalid(encode(b"ab", TcpFraming::Delimiter(b"bb".to_vec())));
        assert_invalid(encode(b"ab", TcpFraming::Delimiter(vec![])));
    }

    #[test]
    fn only_the_same_payload_is_not_searched_again() {
        let searched = Searched::default();
        let payload = |last| Bytes::from([&[b'a'; LARGE][..], &[last]].concat());
        let (good, bad) = (payload(b'a'), payload(b'\n'));
        for _ in 0..2 {
            assert!(searched.is_unambiguous(&good, b"\n"));
            // The payload is remembered, but not for this delimiter.
            assert!(!searched.is_unambiguous(&good, b"a"));
            assert!(!searched.is_unambiguous(&bad, b"\n"));
            assert!(searched.is_unambiguous(&bad.slice(..LARGE), b"\n"));
            assert!(!searched.is_unambiguous(&bad, b"\n"));
        }
        assert!(searched.is_unambiguous(&good, b"\n"));
        let known = searched.0.borrow();
        assert_eq!(known.as_ref().unwrap().0.as_ptr(), good.as_ptr());
    }

    #[test]
    fn encode_fixed_size_pads_but_does_not_truncate() {
        assert_eq!(
            encode(b"AB", TcpFraming::FixedSize(5)).unwrap(),
            b"AB\0\0\0"
        );
        assert_invalid(encode(b"ABCDEF", TcpFraming::FixedSize(3)));
    }

    #[test]
    fn frames_are_appended() {
        let mut out = Message::new(Vec::new());
        out.copy(b"header");
        let framing = TcpFraming::Delimiter(b"\n".to_vec());
        encode_frame(&mut out, &"x".into(), &framing, &Searched::default()).unwrap();
        assert_eq!(bytes(&out), b"headerx\n");
    }

    #[compio::test]
    async fn read_length_prefixed() {
        let mut stream = &b"\0\x05helloNEXT"[..];
        let mut reader = StreamReader::new();
        let framing = TcpFraming::LengthPrefixed { width: 2 };
        let mut body = Vec::new();
        let read = read_framed(&mut stream, &mut reader, &framing, 0, 100, |part| {
            body.extend_from_slice(part)
        });
        read.await.unwrap();
        assert_eq!(body, b"hello");
        assert_eq!(reader.buffered(), b"NEXT");
    }

    #[compio::test]
    async fn read_length_prefixed_enforces_limit() {
        let mut stream = &b"\xff\xff\xff\xff"[..];
        let framing = TcpFraming::LengthPrefixed { width: 4 };
        let mut reader = StreamReader::new();
        let e = read_framed(&mut stream, &mut reader, &framing, 0, 100, |_| ()).await;
        assert_eq!(e.unwrap_err().kind(), io::ErrorKind::InvalidData);
    }
}
