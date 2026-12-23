//! Encode/decode helpers for TCP framing modes.
//!
//! The write side is synchronous and refuses payloads the framing cannot
//! represent: a truncated length or an embedded delimiter would make the peer
//! see different messages from the ones being measured. The read side only
//! determines how long a response is; its content is discarded.

use std::io;

use compio::io::AsyncRead;
use netanvil_net::{invalid_request, StreamReader};
use netanvil_types::ExecutionError;

use crate::spec::TcpFraming;

/// Append `payload`, framed according to `framing`, to `out`.
pub fn encode_frame(
    out: &mut Vec<u8>,
    payload: &[u8],
    framing: &TcpFraming,
) -> Result<(), ExecutionError> {
    match framing {
        TcpFraming::Raw => out.extend_from_slice(payload),

        TcpFraming::LengthPrefixed { width } => {
            let too_long = || {
                invalid_request(format!(
                    "payload of {} bytes does not fit a {width}-byte length prefix",
                    payload.len()
                ))
            };
            match width {
                1 => out.push(u8::try_from(payload.len()).map_err(|_| too_long())?),
                2 => out.extend_from_slice(
                    &u16::try_from(payload.len())
                        .map_err(|_| too_long())?
                        .to_be_bytes(),
                ),
                4 => out.extend_from_slice(
                    &u32::try_from(payload.len())
                        .map_err(|_| too_long())?
                        .to_be_bytes(),
                ),
                _ => return Err(unsupported_width(*width)),
            }
            out.extend_from_slice(payload);
        }

        TcpFraming::Delimiter(delimiter) => {
            if delimiter.is_empty() {
                return Err(invalid_request("empty delimiter"));
            }
            let start = out.len();
            out.extend_from_slice(payload);
            out.extend_from_slice(delimiter);
            // Search payload and delimiter together: the end of the payload
            // can combine with the delimiter into an earlier match.
            let first = out[start..]
                .windows(delimiter.len())
                .position(|w| w == delimiter);
            if first != Some(payload.len()) {
                return Err(invalid_request("payload contains the delimiter"));
            }
        }

        TcpFraming::FixedSize(size) => {
            if payload.len() > *size {
                return Err(invalid_request(format!(
                    "payload of {} bytes exceeds the fixed message size {size}",
                    payload.len()
                )));
            }
            out.extend_from_slice(payload);
            out.resize(out.len() + size - payload.len(), 0);
        }
    }
    Ok(())
}

fn unsupported_width(width: u8) -> ExecutionError {
    invalid_request(format!(
        "unsupported length-prefix width {width} (expected 1, 2 or 4)"
    ))
}

/// Read one framed response, reporting its payload bytes to `progress` as they
/// arrive.
///
/// `sent` is the number of bytes written, which is what a raw echo returns.
/// `max_bytes` limits responses whose size the server decides. Bytes beyond
/// the response stay in `reader`.
pub async fn read_framed<S: AsyncRead>(
    stream: &mut S,
    reader: &mut StreamReader,
    framing: &TcpFraming,
    sent: usize,
    max_bytes: usize,
    progress: impl FnMut(usize),
) -> io::Result<()> {
    match framing {
        TcpFraming::Raw => reader.skip(stream, sent, progress).await,
        TcpFraming::Delimiter(delimiter) => {
            let skip = reader.skip_until(stream, delimiter, max_bytes, progress);
            skip.await
        }
        TcpFraming::LengthPrefixed { width } => {
            let header = reader.take(stream, *width as usize).await?;
            let len = header
                .iter()
                .fold(0usize, |len, byte| len << 8 | usize::from(*byte));
            if len > max_bytes {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("response of {len} bytes exceeds the limit of {max_bytes}"),
                ));
            }
            reader.skip(stream, len, progress).await
        }
        TcpFraming::FixedSize(size) => reader.skip(stream, *size, progress).await,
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
    use netanvil_types::ClientError;

    fn encode(payload: &[u8], framing: TcpFraming) -> Result<Vec<u8>, ExecutionError> {
        let mut out = Vec::new();
        encode_frame(&mut out, payload, &framing).map(|()| out)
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
    }

    #[test]
    fn delimiter_must_be_unambiguous() {
        assert_invalid(encode(b"a\nb", TcpFraming::Delimiter(b"\n".to_vec())));
        // "ab" + "bb": the first match is one byte early.
        assert_invalid(encode(b"ab", TcpFraming::Delimiter(b"bb".to_vec())));
        assert_invalid(encode(b"ab", TcpFraming::Delimiter(vec![])));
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
        let mut out = b"header".to_vec();
        encode_frame(&mut out, b"x", &TcpFraming::Delimiter(b"\n".to_vec())).unwrap();
        assert_eq!(out, b"headerx\n");
    }

    #[compio::test]
    async fn read_length_prefixed() {
        let mut stream = &b"\0\x05helloNEXT"[..];
        let mut reader = StreamReader::new();
        let framing = TcpFraming::LengthPrefixed { width: 2 };
        let mut len = 0;
        let read = read_framed(&mut stream, &mut reader, &framing, 0, 100, |n| len += n);
        read.await.unwrap();
        assert_eq!(len, 5);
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
